//! Cancellation, desktop takeover detection, and step-level progress streaming.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct ProgressEvent {
    pub step: usize,
    pub total: usize,
    pub tool: String,
    pub phase: String,
    pub detail: String,
    pub surface: String,
}

pub type ProgressSink = Arc<dyn Fn(ProgressEvent) + Send + Sync>;

pub fn emit_progress(sink: Option<&ProgressSink>, ev: ProgressEvent) {
    if let Some(s) = sink {
        s(ev);
    }
}

struct CancelState {
    cancelled: AtomicBool,
    mu: Mutex<Option<String>>,
    cv: Condvar,
    children: Mutex<Vec<Weak<CancelState>>>,
}

/// Thread-safe cooperative cancellation token that wakes pending waits via Condvar.
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<CancelState>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelState {
                cancelled: AtomicBool::new(false),
                mu: Mutex::new(None),
                cv: Condvar::new(),
                children: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Create a linked child token cancelled whenever this parent is cancelled.
    ///
    /// Cancelling the child does NOT cancel the parent (useful for voice barge-in
    /// `TurnEpoch`s inside a long-running task).
    pub fn child_token(&self) -> CancelToken {
        let child = CancelToken::new();
        if let Some(reason) = self.reason() {
            child.cancel(&reason);
            return child;
        }
        if let Ok(mut kids) = self.inner.children.lock() {
            kids.retain(|w| w.strong_count() > 0);
            kids.push(Arc::downgrade(&child.inner));
        }
        // Re-check after registering to close cancel/register race.
        if let Some(reason) = self.reason() {
            child.cancel(&reason);
        }
        child
    }

    pub fn cancel(&self, reason: &str) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.inner.mu.lock() {
            if g.is_none() {
                *g = Some(reason.to_string());
            }
        }
        self.inner.cv.notify_all();
        // Propagate to live child tokens outside lock to avoid lock inversion.
        let to_cancel: Vec<Arc<CancelState>> = self
            .inner
            .children
            .lock()
            .ok()
            .map(|mut kids| {
                let live: Vec<_> = kids.drain(..).filter_map(|w| w.upgrade()).collect();
                live
            })
            .unwrap_or_default();
        for c in to_cancel {
            CancelToken { inner: c }.cancel(reason);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub fn reason(&self) -> Option<String> {
        if !self.is_cancelled() {
            return None;
        }
        self.inner
            .mu
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| Some("cancelled".into()))
    }

    pub fn check(&self) -> Result<(), String> {
        if let Some(r) = self.reason() {
            Err(r)
        } else {
            Ok(())
        }
    }

    /// Sleep for `dur`, waking immediately if cancelled.
    pub fn sleep_or_cancel(&self, dur: Duration) -> Result<(), String> {
        self.check()?;
        if dur.is_zero() {
            return Ok(());
        }
        let deadline = Instant::now() + dur;
        let mut guard = self.inner.mu.lock().unwrap();
        loop {
            if self.inner.cancelled.load(Ordering::SeqCst) {
                return Err(guard.clone().unwrap_or_else(|| "cancelled".into()));
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(());
            };
            if rem.is_zero() {
                return Ok(());
            }
            let (g, res) = self.inner.cv.wait_timeout(guard, rem).unwrap();
            guard = g;
            if self.inner.cancelled.load(Ordering::SeqCst) {
                return Err(guard.clone().unwrap_or_else(|| "cancelled".into()));
            }
            if res.timed_out() {
                return Ok(());
            }
        }
    }
}

pub type CancelHook = Box<dyn Fn(&str) + Send>;

#[derive(Default)]
pub struct RequestRegistry {
    active: Mutex<HashMap<String, (CancelToken, Option<CancelHook>)>>,
}

impl RequestRegistry {
    pub fn register(&self, id_key: String, token: CancelToken, on_cancel: Option<CancelHook>) {
        if let Ok(mut g) = self.active.lock() {
            g.insert(id_key, (token, on_cancel));
        }
    }

    pub fn unregister(&self, id_key: &str) {
        if let Ok(mut g) = self.active.lock() {
            g.remove(id_key);
        }
    }

    pub fn cancel_by_id(&self, id_key: &str, reason: &str) -> bool {
        if let Ok(g) = self.active.lock() {
            if let Some((tok, hook)) = g.get(id_key) {
                tok.cancel(reason);
                if let Some(cb) = hook {
                    cb(reason);
                }
                return true;
            }
        }
        false
    }

    pub fn cancel_all(&self, reason: &str) {
        if let Ok(g) = self.active.lock() {
            for (tok, hook) in g.values() {
                tok.cancel(reason);
                if let Some(cb) = hook {
                    cb(reason);
                }
            }
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskControlState {
    Running,
    Pausing,
    Paused,
    AwaitingInput,
    Stopping,
    Redirected(String),
}

#[allow(dead_code)]
impl TaskControlState {
    pub fn as_str(&self) -> &str {
        match self {
            TaskControlState::Running => "running",
            TaskControlState::Pausing => "pausing",
            TaskControlState::Paused => "paused",
            TaskControlState::AwaitingInput => "awaiting_input",
            TaskControlState::Stopping => "stopping",
            TaskControlState::Redirected(_) => "redirected",
        }
    }
}

/// Live cooperative control handle for a running orchestrator task.
///
/// Links `TurnEpoch` child tokens cleanly via `child_token()` so `task(stop)`
/// cancels any in-flight voice/tool turn while barge-in only cancels the turn.
pub struct TaskControl {
    task_id: String,
    state: Mutex<TaskControlState>,
    cv: Condvar,
    root_token: CancelToken,
}

#[allow(dead_code)]
impl TaskControl {
    pub fn new(task_id: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            task_id: task_id.into(),
            state: Mutex::new(TaskControlState::Running),
            cv: Condvar::new(),
            root_token: CancelToken::new(),
        })
    }

    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn token(&self) -> CancelToken {
        self.root_token.clone()
    }

    pub fn child_token(&self) -> CancelToken {
        self.root_token.child_token()
    }

    pub fn state(&self) -> TaskControlState {
        self.state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(TaskControlState::Stopping)
    }

    pub fn set_state(&self, next: TaskControlState) {
        if let Ok(mut g) = self.state.lock() {
            *g = next;
        }
        self.cv.notify_all();
    }

    pub fn request_pause(&self) {
        if let Ok(mut g) = self.state.lock() {
            if !matches!(*g, TaskControlState::Stopping) {
                *g = TaskControlState::Pausing;
            }
        }
        self.cv.notify_all();
    }

    pub fn resume(&self) {
        if let Ok(mut g) = self.state.lock() {
            if matches!(
                *g,
                TaskControlState::Pausing
                    | TaskControlState::Paused
                    | TaskControlState::AwaitingInput
            ) {
                *g = TaskControlState::Running;
            }
        }
        self.cv.notify_all();
    }

    pub fn redirect(&self, instruction: impl Into<String>) {
        if let Ok(mut g) = self.state.lock() {
            if !matches!(*g, TaskControlState::Stopping) {
                *g = TaskControlState::Redirected(instruction.into());
            }
        }
        self.cv.notify_all();
    }

    pub fn take_redirect(&self) -> Option<String> {
        let mut g = self.state.lock().ok()?;
        match &*g {
            TaskControlState::Redirected(msg) => {
                let out = msg.clone();
                *g = TaskControlState::Running;
                Some(out)
            }
            _ => None,
        }
    }

    pub fn request_stop(&self, reason: &str) {
        if let Ok(mut g) = self.state.lock() {
            *g = TaskControlState::Stopping;
        }
        self.root_token.cancel(reason);
        self.cv.notify_all();
    }

    /// Block while the task is pausing/paused, transitioning `Pausing` -> `Paused`.
    /// Returns `Err(reason)` if `token` or `root_token` is cancelled.
    pub fn wait_if_paused(&self, token: &CancelToken) -> Result<(), String> {
        loop {
            token.check()?;
            self.root_token.check()?;
            let mut g = self
                .state
                .lock()
                .map_err(|_| "task control poisoned".to_string())?;
            match *g {
                TaskControlState::Pausing => {
                    *g = TaskControlState::Paused;
                    self.cv.notify_all();
                }
                TaskControlState::Paused | TaskControlState::AwaitingInput => {}
                TaskControlState::Stopping => {
                    return Err(self
                        .root_token
                        .reason()
                        .unwrap_or_else(|| "task stopped".into()));
                }
                TaskControlState::Running | TaskControlState::Redirected(_) => return Ok(()),
            }
            let (ng, _) = self
                .cv
                .wait_timeout(g, Duration::from_millis(50))
                .map_err(|_| "task control poisoned".to_string())?;
            drop(ng);
        }
    }
}

/// Concurrent registry of active tasks for reader-thread fast-path control ops.
#[derive(Default)]
pub struct TaskRegistry {
    tasks: Mutex<HashMap<String, Arc<TaskControl>>>,
}

#[allow(dead_code)]
impl TaskRegistry {
    pub fn register(&self, ctrl: Arc<TaskControl>) {
        if let Ok(mut g) = self.tasks.lock() {
            g.insert(ctrl.task_id().to_string(), ctrl);
        }
    }

    pub fn get(&self, task_id: &str) -> Option<Arc<TaskControl>> {
        self.tasks.lock().ok().and_then(|g| g.get(task_id).cloned())
    }

    pub fn remove(&self, task_id: &str) -> Option<Arc<TaskControl>> {
        self.tasks.lock().ok().and_then(|mut g| g.remove(task_id))
    }

    pub fn list(&self) -> Vec<(String, TaskControlState)> {
        self.tasks
            .lock()
            .ok()
            .map(|g| g.iter().map(|(k, v)| (k.clone(), v.state())).collect())
            .unwrap_or_default()
    }

    pub fn pause(&self, task_id: &str) -> bool {
        if let Some(c) = self.get(task_id) {
            c.request_pause();
            true
        } else {
            false
        }
    }

    pub fn resume(&self, task_id: &str) -> bool {
        if let Some(c) = self.get(task_id) {
            c.resume();
            true
        } else {
            false
        }
    }

    pub fn redirect(&self, task_id: &str, msg: impl Into<String>) -> bool {
        if let Some(c) = self.get(task_id) {
            c.redirect(msg);
            true
        } else {
            false
        }
    }

    pub fn stop(&self, task_id: &str, reason: &str) -> bool {
        if let Some(c) = self.get(task_id) {
            c.request_stop(reason);
            true
        } else {
            false
        }
    }

    pub fn stop_all(&self, reason: &str) {
        let all: Vec<Arc<TaskControl>> = self
            .tasks
            .lock()
            .ok()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        for c in all {
            c.request_stop(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_or_cancel_wakes_immediately_on_cancel() {
        let tok = CancelToken::new();
        let tok2 = tok.clone();
        let t0 = Instant::now();
        let jh = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            tok2.cancel("user takeover");
        });
        let err = tok.sleep_or_cancel(Duration::from_secs(5)).unwrap_err();
        assert_eq!(err, "user takeover");
        assert!(t0.elapsed() < Duration::from_millis(500));
        jh.join().unwrap();
    }

    #[test]
    fn request_registry_cancels_matching_token() {
        let reg = RequestRegistry::default();
        let tok = CancelToken::new();
        let hit = Arc::new(AtomicBool::new(false));
        let hit2 = hit.clone();
        reg.register(
            "42".into(),
            tok.clone(),
            Some(Box::new(move |_| {
                hit2.store(true, Ordering::SeqCst);
            })),
        );
        assert!(reg.cancel_by_id("42", "aborted"));
        assert!(tok.is_cancelled());
        assert_eq!(tok.reason().as_deref(), Some("aborted"));
        assert!(hit.load(Ordering::SeqCst));
    }

    #[test]
    fn child_token_inherits_parent_cancel_without_killing_parent() {
        let parent = CancelToken::new();
        let child1 = parent.child_token();
        let child2 = parent.child_token();
        child1.cancel("barge-in");
        assert!(child1.is_cancelled());
        assert!(!parent.is_cancelled());
        assert!(!child2.is_cancelled());

        parent.cancel("task stop");
        assert!(child2.is_cancelled());
        assert_eq!(child2.reason().as_deref(), Some("task stop"));
        // Already-cancelled parent produces already-cancelled child.
        let child3 = parent.child_token();
        assert!(child3.is_cancelled());
    }

    #[test]
    fn task_registry_pause_resume_redirect_stop() {
        let reg = TaskRegistry::default();
        let ctrl = TaskControl::new("task-1");
        let turn = ctrl.child_token();
        reg.register(ctrl.clone());
        assert_eq!(reg.list().len(), 1);

        assert!(reg.pause("task-1"));
        assert_eq!(ctrl.state(), TaskControlState::Pausing);

        let c2 = ctrl.clone();
        let t2 = turn.clone();
        let jh = std::thread::spawn(move || c2.wait_if_paused(&t2));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(ctrl.state(), TaskControlState::Paused);
        assert!(reg.resume("task-1"));
        assert!(jh.join().unwrap().is_ok());

        assert!(reg.redirect("task-1", "switch tab"));
        assert_eq!(ctrl.take_redirect().as_deref(), Some("switch tab"));
        assert_eq!(ctrl.state(), TaskControlState::Running);

        assert!(reg.stop("task-1", "user stopped"));
        assert!(turn.is_cancelled());
        assert_eq!(ctrl.state(), TaskControlState::Stopping);
        assert!(reg.remove("task-1").is_some());
        assert!(reg.list().is_empty());
    }
}
