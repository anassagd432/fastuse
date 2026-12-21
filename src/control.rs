//! Cancellation, desktop takeover detection, and step-level progress streaming.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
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
            }),
        }
    }

    pub fn cancel(&self, reason: &str) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.inner.mu.lock() {
            if g.is_none() {
                *g = Some(reason.to_string());
            }
        }
        self.inner.cv.notify_all();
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

type CancelHook = Box<dyn Fn(&str) + Send>;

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
}
