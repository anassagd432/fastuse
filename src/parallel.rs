//! True Parallel Multitasking Engine: Acyclic Task DAG, Topological Dependency Resolver,
//! Multi-Worker Thread Pool (4 to 8+ concurrent workers), Resource & Foreground Exclusivity
//! Locks, Adaptive GPU/Creative-App Throttling, Smart Goal Decomposition, and Live Color-Coded
//! Virtual Cursor Telemetry.
//!
//! Guarantees:
//! - Independent workers execute concurrently without touching or time-slicing the physical OS cursor.
//! - Dependent tasks wait for verified upstream prerequisites and receive structured outputs.
//! - Resource locks (`BrowserScope`, `BrowserTab`, `DesktopWindow`, `FilePath`,
//!   `ExclusiveForegroundInput`) prevent any two workers from colliding on the same target.
//! - Individual workers or roles can be paused, resumed, or cancelled in isolation without
//!   disturbing sibling workers; global emergency stop trips all cancellation tokens in `< 5 ms`.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::control::CancelToken;
use crate::hardware::{self, AdaptiveBudget, HardwareProfile};

/// Distinct high-contrast RGB palette for concurrent worker virtual cursors & HUD badges.
pub const WORKER_PALETTE: &[[u8; 3]] = &[
    [47, 107, 255], // W1: FastUse Cobalt (#2F6BFF)
    [16, 185, 129], // W2: Emerald (#10B981)
    [245, 158, 11], // W3: Amber (#F59E0B)
    [139, 92, 246], // W4: Violet (#8B5CF6)
    [6, 182, 212],  // W5: Cyan (#06B6D4)
    [236, 72, 153], // W6: Rose (#EC4899)
    [249, 115, 22], // W7: Orange (#F97316)
    [132, 204, 22], // W8: Lime (#84CC16)
];

pub fn worker_color(ordinal_0: usize) -> [u8; 3] {
    WORKER_PALETTE[ordinal_0 % WORKER_PALETTE.len()]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorkerRole {
    BrowserSession,
    DesktopApp,
    FileProcessor,
    Research,
    DownloadMonitor,
    Verification,
    Terminal,
}

impl WorkerRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkerRole::BrowserSession => "browser_session",
            WorkerRole::DesktopApp => "desktop_app",
            WorkerRole::FileProcessor => "file_processor",
            WorkerRole::Research => "research",
            WorkerRole::DownloadMonitor => "download_monitor",
            WorkerRole::Verification => "verification",
            WorkerRole::Terminal => "terminal",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "browser" | "browser_session" => WorkerRole::BrowserSession,
            "desktop" | "desktop_app" => WorkerRole::DesktopApp,
            "file" | "file_processor" | "organize" => WorkerRole::FileProcessor,
            "research" => WorkerRole::Research,
            "download" | "download_monitor" | "monitor" => WorkerRole::DownloadMonitor,
            "verify" | "verification" => WorkerRole::Verification,
            "terminal" | "shell" => WorkerRole::Terminal,
            _ => WorkerRole::BrowserSession,
        }
    }

    pub fn matches_keyword(&self, kw: &str) -> bool {
        let k = kw.trim().to_ascii_lowercase();
        match self {
            WorkerRole::DownloadMonitor => {
                k.contains("download") || k.contains("monitor") || k.contains("video")
            }
            WorkerRole::Research => k.contains("research"),
            WorkerRole::BrowserSession => k.contains("browser") || k.contains("download"),
            WorkerRole::FileProcessor => k.contains("file") || k.contains("folder"),
            WorkerRole::DesktopApp => k.contains("desktop") || k.contains("window"),
            WorkerRole::Verification => k.contains("verif"),
            WorkerRole::Terminal => k.contains("term") || k.contains("shell"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerState {
    Queued,
    WaitingDeps,
    Running,
    Paused,
    Succeeded,
    Failed,
    Cancelled,
}

impl WorkerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkerState::Queued => "queued",
            WorkerState::WaitingDeps => "waiting_deps",
            WorkerState::Running => "running",
            WorkerState::Paused => "paused",
            WorkerState::Succeeded => "succeeded",
            WorkerState::Failed => "failed",
            WorkerState::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            WorkerState::Succeeded | WorkerState::Failed | WorkerState::Cancelled
        )
    }

    pub fn symbol(&self, role: WorkerRole) -> &'static str {
        match self {
            WorkerState::Succeeded => "✓",
            WorkerState::Running if role == WorkerRole::DownloadMonitor => "↓",
            WorkerState::Running => "◉",
            WorkerState::Paused => "⏸",
            WorkerState::Failed | WorkerState::Cancelled => "✕",
            WorkerState::Queued | WorkerState::WaitingDeps => "·",
        }
    }
}

/// Exclusive resource lock keys preventing two concurrent workers from colliding on the same
/// active window, browser tab, file path, or physical foreground input stream.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ResourceKey {
    BrowserScope(String),
    BrowserTab(i64),
    DesktopWindow(i64),
    FilePath(String),
    ExclusiveForegroundInput,
}

impl ResourceKey {
    pub fn from_json(v: &Value) -> Option<Self> {
        let s = v.as_str()?.trim();
        if s == "foreground" || s == "exclusive_foreground" {
            return Some(ResourceKey::ExclusiveForegroundInput);
        }
        if let Some(rest) = s.strip_prefix("browser_scope:") {
            return Some(ResourceKey::BrowserScope(rest.to_string()));
        }
        if let Some(rest) = s.strip_prefix("tab:") {
            if let Ok(id) = rest.parse::<i64>() {
                return Some(ResourceKey::BrowserTab(id));
            }
        }
        if let Some(rest) = s.strip_prefix("window:") {
            if let Ok(id) = rest.parse::<i64>() {
                return Some(ResourceKey::DesktopWindow(id));
            }
        }
        if let Some(rest) = s.strip_prefix("file:") {
            return Some(ResourceKey::FilePath(rest.to_ascii_lowercase()));
        }
        Some(ResourceKey::BrowserScope(s.to_string()))
    }
}

/// Deadlock-free ordered resource lock manager.
/// Workers acquire their required `ResourceKey`s in canonical sorted order and release on drop.
#[derive(Default)]
pub struct ResourceLockManager {
    held: Mutex<HashMap<ResourceKey, String>>, // resource -> owning worker_id
    cv: Condvar,
    conflicts_prevented: AtomicU64,
}

pub struct ResourceLease<'a> {
    mgr: &'a ResourceLockManager,
    worker_id: String,
    keys: Vec<ResourceKey>,
}

impl Drop for ResourceLease<'_> {
    fn drop(&mut self) {
        if let Ok(mut g) = self.mgr.held.lock() {
            for k in &self.keys {
                if g.get(k).is_some_and(|owner| owner == &self.worker_id) {
                    g.remove(k);
                }
            }
            self.mgr.cv.notify_all();
        }
    }
}

impl ResourceLockManager {
    pub fn acquire<'a>(
        &'a self,
        worker_id: &str,
        raw_keys: &[ResourceKey],
        cancel: &CancelToken,
    ) -> Result<ResourceLease<'a>, String> {
        if raw_keys.is_empty() {
            return Ok(ResourceLease {
                mgr: self,
                worker_id: worker_id.to_string(),
                keys: Vec::new(),
            });
        }
        let mut keys: Vec<ResourceKey> = raw_keys.to_vec();
        keys.sort_by_key(|k| format!("{k:?}"));
        keys.dedup();

        let mut logged_conflict = false;
        let mut g = self
            .held
            .lock()
            .map_err(|_| "resource lock mutex poisoned".to_string())?;
        loop {
            cancel.check()?;
            let busy = keys
                .iter()
                .any(|k| g.get(k).is_some_and(|owner| owner.as_str() != worker_id));
            if !busy {
                for k in &keys {
                    g.insert(k.clone(), worker_id.to_string());
                }
                return Ok(ResourceLease {
                    mgr: self,
                    worker_id: worker_id.to_string(),
                    keys,
                });
            }
            if !logged_conflict {
                self.conflicts_prevented.fetch_add(1, Ordering::Relaxed);
                logged_conflict = true;
            }
            let (ng, _) = self
                .cv
                .wait_timeout(g, Duration::from_millis(20))
                .map_err(|_| "resource lock wait poisoned".to_string())?;
            g = ng;
        }
    }

    pub fn conflicts_prevented(&self) -> u64 {
        self.conflicts_prevented.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug)]
pub struct DagNode {
    pub node_id: String,
    pub title: String,
    pub role: WorkerRole,
    pub target: String,
    pub depends_on: Vec<String>,
    pub resources: Vec<ResourceKey>,
    pub priority: u8,
    pub retry_budget: usize,
    pub payload: Value,
    pub virtual_pos: Option<(i32, i32)>,
}

impl DagNode {
    pub fn from_json(v: &Value, idx: usize) -> Result<Self, String> {
        let node_id = v
            .get("id")
            .or_else(|| v.get("node_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("node_{}", idx + 1));
        let title = v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&node_id)
            .to_string();
        let role = v
            .get("role")
            .and_then(Value::as_str)
            .map(WorkerRole::parse)
            .unwrap_or(WorkerRole::BrowserSession);
        let target = v
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("background")
            .to_string();
        let depends_on = v
            .get("depends_on")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let resources = v
            .get("resources")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(ResourceKey::from_json).collect())
            .unwrap_or_default();
        let priority = v
            .get("priority")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .min(255) as u8;
        let retry_budget = v
            .get("retry_budget")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .min(3) as usize;
        let virtual_pos = match (
            v.get("cursor_x").and_then(Value::as_i64),
            v.get("cursor_y").and_then(Value::as_i64),
        ) {
            (Some(x), Some(y)) => Some((x as i32, y as i32)),
            _ => None,
        };
        Ok(Self {
            node_id,
            title,
            role,
            target,
            depends_on,
            resources,
            priority,
            retry_budget,
            payload: v.get("payload").cloned().unwrap_or_else(|| v.clone()),
            virtual_pos,
        })
    }
}

#[derive(Clone, Debug)]
pub struct TaskGraph {
    pub graph_id: String,
    pub goal: String,
    pub nodes: Vec<DagNode>,
}

impl TaskGraph {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let graph_id = v
            .get("graph_id")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| {
                format!(
                    "dag-{}",
                    crate::fsutil::random_hex(6).unwrap_or_else(|_| "0001".into())
                )
            });
        let goal = v
            .get("goal")
            .and_then(Value::as_str)
            .unwrap_or("parallel workflow")
            .to_string();
        let arr = v
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or("parallel DAG requires non-empty `nodes` array")?;
        if arr.is_empty() {
            return Err("parallel DAG `nodes` cannot be empty".into());
        }
        let mut nodes = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            nodes.push(DagNode::from_json(item, i)?);
        }
        let g = Self {
            graph_id,
            goal,
            nodes,
        };
        g.validate_acyclic()?;
        Ok(g)
    }

    /// Verify unique node IDs, valid dependency references, and zero cycles via Kahn's algorithm.
    pub fn validate_acyclic(&self) -> Result<Vec<String>, String> {
        let mut id_set = HashSet::new();
        for n in &self.nodes {
            if !id_set.insert(n.node_id.clone()) {
                return Err(format!("duplicate DAG node_id '{}'", n.node_id));
            }
        }
        let mut in_deg: HashMap<&str, usize> = HashMap::new();
        let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
        for n in &self.nodes {
            in_deg.insert(&n.node_id, n.depends_on.len());
            for dep in &n.depends_on {
                if !id_set.contains(dep) {
                    return Err(format!(
                        "node '{}' depends on unknown node '{}'",
                        n.node_id, dep
                    ));
                }
                adj.entry(dep.as_str()).or_default().push(&n.node_id);
            }
        }
        let mut q: VecDeque<&str> = in_deg
            .iter()
            .filter_map(|(&k, &d)| if d == 0 { Some(k) } else { None })
            .collect();
        let mut order = Vec::with_capacity(self.nodes.len());
        while let Some(u) = q.pop_front() {
            order.push(u.to_string());
            if let Some(children) = adj.get(u) {
                for &v in children {
                    if let Some(d) = in_deg.get_mut(v) {
                        *d -= 1;
                        if *d == 0 {
                            q.push_back(v);
                        }
                    }
                }
            }
        }
        if order.len() != self.nodes.len() {
            return Err("cycle detected in TaskGraph dependencies".into());
        }
        Ok(order)
    }
}

#[derive(Clone)]
pub struct WorkerHandle {
    pub worker_id: String,
    pub ordinal: usize, // 1-based ordinal for voice steering ("stop only the second task")
    pub node_id: String,
    pub title: String,
    pub role: WorkerRole,
    pub target: String,
    pub color: [u8; 3],
    pub cancel: CancelToken,
    pub paused: Arc<AtomicBool>,
    state: Arc<Mutex<WorkerLiveInfo>>,
}

#[derive(Clone, Debug)]
struct WorkerLiveInfo {
    state: WorkerState,
    cursor: Option<(i32, i32)>,
    detail: String,
    verified: bool,
    attempts: usize,
    elapsed_ms: f64,
}

#[derive(Clone, Debug)]
pub struct WorkerStatusSnapshot {
    pub worker_id: String,
    pub ordinal: usize,
    pub node_id: String,
    pub title: String,
    pub role: WorkerRole,
    pub target: String,
    pub color: [u8; 3],
    pub state: WorkerState,
    pub symbol: &'static str,
    pub cursor: Option<(i32, i32)>,
    pub detail: String,
    pub verified: bool,
    pub attempts: usize,
    pub elapsed_ms: f64,
}

impl WorkerStatusSnapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "worker_id": self.worker_id,
            "ordinal": self.ordinal,
            "node_id": self.node_id,
            "title": self.title,
            "role": self.role.as_str(),
            "target": self.target,
            "color": self.color,
            "state": self.state.as_str(),
            "symbol": self.symbol,
            "cursor": self.cursor.map(|(x, y)| json!([x, y])),
            "detail": self.detail,
            "verified": self.verified,
            "attempts": self.attempts,
            "elapsed_ms": (self.elapsed_ms * 100.0).round() / 100.0,
        })
    }
}

impl WorkerHandle {
    fn new(ordinal: usize, node: &DagNode) -> Self {
        let wid = format!("W{ordinal}");
        let color = worker_color(ordinal.saturating_sub(1));
        let init_state = if node.depends_on.is_empty() {
            WorkerState::Queued
        } else {
            WorkerState::WaitingDeps
        };
        Self {
            worker_id: wid,
            ordinal,
            node_id: node.node_id.clone(),
            title: node.title.clone(),
            role: node.role,
            target: node.target.clone(),
            color,
            cancel: CancelToken::new(),
            paused: Arc::new(AtomicBool::new(false)),
            state: Arc::new(Mutex::new(WorkerLiveInfo {
                state: init_state,
                cursor: node.virtual_pos,
                detail: String::new(),
                verified: false,
                attempts: 0,
                elapsed_ms: 0.0,
            })),
        }
    }

    pub fn snapshot(&self) -> WorkerStatusSnapshot {
        let g = self.state.lock().ok();
        let (st, cursor, detail, verified, attempts, elapsed_ms) = match g {
            Some(info) => (
                info.state,
                info.cursor,
                info.detail.clone(),
                info.verified,
                info.attempts,
                info.elapsed_ms,
            ),
            None => (WorkerState::Failed, None, "poisoned".into(), false, 0, 0.0),
        };
        WorkerStatusSnapshot {
            worker_id: self.worker_id.clone(),
            ordinal: self.ordinal,
            node_id: self.node_id.clone(),
            title: self.title.clone(),
            role: self.role,
            target: self.target.clone(),
            color: self.color,
            state: st,
            symbol: st.symbol(self.role),
            cursor,
            detail,
            verified,
            attempts,
            elapsed_ms,
        }
    }

    pub fn set_cursor(&self, x: i32, y: i32) {
        if let Ok(mut g) = self.state.lock() {
            g.cursor = Some((x, y));
        }
        global_dashboard().sync_overlay_cursors();
    }

    pub fn set_detail(&self, detail: impl Into<String>) {
        if let Ok(mut g) = self.state.lock() {
            g.detail = detail.into();
        }
    }

    /// Cooperative pause checkpoint: blocks while `paused == true`, waking within 15 ms on resume or cancel.
    pub fn wait_if_paused_or_cancelled(&self) -> Result<(), String> {
        loop {
            self.cancel.check()?;
            if !self.paused.load(Ordering::SeqCst) {
                return Ok(());
            }
            if let Ok(mut g) = self.state.lock() {
                if g.state == WorkerState::Running {
                    g.state = WorkerState::Paused;
                }
            }
            global_dashboard().sync_overlay_cursors();
            self.cancel.sleep_or_cancel(Duration::from_millis(15))?;
            if !self.paused.load(Ordering::SeqCst) {
                if let Ok(mut g) = self.state.lock() {
                    if g.state == WorkerState::Paused {
                        g.state = WorkerState::Running;
                    }
                }
                global_dashboard().sync_overlay_cursors();
                return Ok(());
            }
        }
    }
}

/// Live shared parallel task registry driving the desktop Companion HUD, voice steering, and
/// color-coded virtual worker cursors. Supports multiple concurrent DAG batches keyed by `graph_id`
/// without clobbering sibling batches.
#[derive(Default)]
pub struct ParallelDashboard {
    batches: Mutex<Vec<(String, Vec<WorkerHandle>)>>,
    history: Mutex<VecDeque<WorkerStatusSnapshot>>,
}

static GLOBAL_DASHBOARD: OnceLock<Arc<ParallelDashboard>> = OnceLock::new();

pub fn global_dashboard() -> &'static Arc<ParallelDashboard> {
    GLOBAL_DASHBOARD.get_or_init(|| Arc::new(ParallelDashboard::default()))
}

impl ParallelDashboard {
    pub fn register_batch(&self, graph_id: &str, handles: &[WorkerHandle]) {
        if let Ok(mut g) = self.batches.lock() {
            g.retain(|(id, _)| id != graph_id);
            g.push((graph_id.to_string(), handles.to_vec()));
        }
        self.sync_overlay_cursors();
    }

    pub fn archive_completed_batch(&self, graph_id: &str) {
        let mut archived = Vec::new();
        if let Ok(mut g) = self.batches.lock() {
            if let Some(pos) = g.iter().position(|(id, _)| id == graph_id) {
                let (_, handles) = g.remove(pos);
                archived = handles.iter().map(WorkerHandle::snapshot).collect();
            }
        }
        if !archived.is_empty() {
            if let Ok(mut h) = self.history.lock() {
                for s in archived {
                    h.push_front(s);
                    if h.len() > 64 {
                        h.pop_back();
                    }
                }
            }
        }
        self.sync_overlay_cursors();
    }

    pub fn snapshots(&self) -> Vec<WorkerStatusSnapshot> {
        self.batches
            .lock()
            .map(|g| {
                g.iter()
                    .flat_map(|(_, ws)| ws.iter().map(WorkerHandle::snapshot))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn recent_history(&self, limit: usize) -> Vec<WorkerStatusSnapshot> {
        self.history
            .lock()
            .map(|h| h.iter().take(limit).cloned().collect())
            .unwrap_or_default()
    }

    pub fn active_count(&self) -> usize {
        self.snapshots()
            .iter()
            .filter(|s| !s.state.is_terminal())
            .count()
    }

    /// Render the compact HUD text representation (`FASTUSE — N active tasks ...`).
    pub fn render_hud_summary(&self) -> String {
        let snaps = self.snapshots();
        let active = snaps.iter().filter(|s| !s.state.is_terminal()).count();
        let mut out = format!("FASTUSE — {active} active tasks\n\n");
        for s in &snaps {
            let suffix = if s.detail.is_empty() {
                String::new()
            } else {
                format!(" ({})", s.detail)
            };
            out.push_str(&format!(
                "{} [{}] {}{}\n",
                s.symbol, s.worker_id, s.title, suffix
            ));
        }
        out
    }

    pub fn pause_ordinal(&self, ordinal_1: usize) -> bool {
        let mut ok = false;
        if let Ok(g) = self.batches.lock() {
            if let Some((_, ws)) = g.last() {
                if let Some(w) = ws.iter().find(|w| w.ordinal == ordinal_1) {
                    w.paused.store(true, Ordering::SeqCst);
                    if let Ok(mut st) = w.state.lock() {
                        if !st.state.is_terminal() {
                            st.state = WorkerState::Paused;
                        }
                    }
                    ok = true;
                }
            }
        }
        self.sync_overlay_cursors();
        ok
    }

    pub fn resume_ordinal(&self, ordinal_1: usize) -> bool {
        let mut ok = false;
        if let Ok(g) = self.batches.lock() {
            if let Some((_, ws)) = g.last() {
                if let Some(w) = ws.iter().find(|w| w.ordinal == ordinal_1) {
                    w.paused.store(false, Ordering::SeqCst);
                    if let Ok(mut st) = w.state.lock() {
                        if st.state == WorkerState::Paused {
                            st.state = WorkerState::Running;
                        }
                    }
                    ok = true;
                }
            }
        }
        self.sync_overlay_cursors();
        ok
    }

    pub fn cancel_ordinal(&self, ordinal_1: usize, reason: &str) -> bool {
        let mut ok = false;
        if let Ok(g) = self.batches.lock() {
            if let Some((_, ws)) = g.last() {
                if let Some(w) = ws.iter().find(|w| w.ordinal == ordinal_1) {
                    w.cancel.cancel(reason);
                    w.paused.store(false, Ordering::SeqCst);
                    if let Ok(mut st) = w.state.lock() {
                        if !st.state.is_terminal() {
                            st.state = WorkerState::Cancelled;
                            st.detail = reason.to_string();
                        }
                    }
                    ok = true;
                }
            }
        }
        self.sync_overlay_cursors();
        ok
    }

    pub fn pause_role(&self, role_kw: &str) -> usize {
        let mut n = 0usize;
        if let Ok(g) = self.batches.lock() {
            for (_, ws) in g.iter() {
                for w in ws.iter() {
                    if w.role.matches_keyword(role_kw)
                        || w.title
                            .to_ascii_lowercase()
                            .contains(&role_kw.to_ascii_lowercase())
                    {
                        w.paused.store(true, Ordering::SeqCst);
                        if let Ok(mut st) = w.state.lock() {
                            if !st.state.is_terminal() {
                                st.state = WorkerState::Paused;
                            }
                        }
                        n += 1;
                    }
                }
            }
        }
        self.sync_overlay_cursors();
        n
    }

    pub fn resume_role(&self, role_kw: &str) -> usize {
        let mut n = 0usize;
        if let Ok(g) = self.batches.lock() {
            for (_, ws) in g.iter() {
                for w in ws.iter() {
                    if w.role.matches_keyword(role_kw)
                        || w.title
                            .to_ascii_lowercase()
                            .contains(&role_kw.to_ascii_lowercase())
                    {
                        w.paused.store(false, Ordering::SeqCst);
                        if let Ok(mut st) = w.state.lock() {
                            if st.state == WorkerState::Paused {
                                st.state = WorkerState::Running;
                            }
                        }
                        n += 1;
                    }
                }
            }
        }
        self.sync_overlay_cursors();
        n
    }

    pub fn pause_all(&self) -> usize {
        let mut n = 0usize;
        if let Ok(g) = self.batches.lock() {
            for (_, ws) in g.iter() {
                for w in ws.iter() {
                    w.paused.store(true, Ordering::SeqCst);
                    if let Ok(mut st) = w.state.lock() {
                        if !st.state.is_terminal() {
                            st.state = WorkerState::Paused;
                            n += 1;
                        }
                    }
                }
            }
        }
        self.sync_overlay_cursors();
        n
    }

    pub fn resume_all(&self) -> usize {
        let mut n = 0usize;
        if let Ok(g) = self.batches.lock() {
            for (_, ws) in g.iter() {
                for w in ws.iter() {
                    w.paused.store(false, Ordering::SeqCst);
                    if let Ok(mut st) = w.state.lock() {
                        if st.state == WorkerState::Paused {
                            st.state = WorkerState::Running;
                            n += 1;
                        }
                    }
                }
            }
        }
        self.sync_overlay_cursors();
        n
    }

    /// Global emergency stop (`< 5 ms` dispatch, `<< 50 ms` SLA): cancels every active worker
    /// atomically and clears virtual cursors immediately.
    pub fn emergency_stop_all(&self, reason: &str) -> (usize, f64) {
        let t0 = Instant::now();
        let mut stopped = 0usize;
        if let Ok(g) = self.batches.lock() {
            for (_, ws) in g.iter() {
                for w in ws.iter() {
                    w.cancel.cancel(reason);
                    w.paused.store(false, Ordering::SeqCst);
                    if let Ok(mut st) = w.state.lock() {
                        if !st.state.is_terminal() {
                            st.state = WorkerState::Cancelled;
                            st.detail = reason.to_string();
                            stopped += 1;
                        }
                    }
                }
            }
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            crate::overlay::set_worker_cursors(Vec::new());
        }
        (stopped, t0.elapsed().as_secs_f64() * 1000.0)
    }

    pub fn sync_overlay_cursors(&self) {
        #[cfg(any(windows, target_os = "macos"))]
        {
            if !crate::overlay::enabled() {
                return;
            }
            let snaps = self.snapshots();
            let specs: Vec<crate::overlay::WorkerCursorSpec> = snaps
                .into_iter()
                .filter_map(|s| {
                    if s.state == WorkerState::Running {
                        s.cursor.map(|(x, y)| crate::overlay::WorkerCursorSpec {
                            worker_id: s.worker_id.clone(),
                            label: format!(
                                "{}:{}",
                                s.worker_id,
                                s.role.as_str().split('_').next().unwrap_or("")
                            ),
                            color: s.color,
                            x,
                            y,
                            active: true,
                        })
                    } else {
                        None
                    }
                })
                .collect();
            crate::overlay::set_worker_cursors(specs);
        }
    }
}

#[derive(Clone, Debug)]
pub struct NodeExecutionOutput {
    pub output: Value,
    pub detail: String,
    pub verified: bool,
    /// True if a side effect may have been partially dispatched (blocks automatic retry!).
    pub ambiguous: bool,
}

#[derive(Clone, Debug)]
pub struct ParallelRunSummary {
    pub graph_id: String,
    pub wall_ms: f64,
    pub sum_worker_ms: f64,
    pub speedup_factor: f64,
    pub max_concurrency_used: usize,
    pub throttled_reason: Option<String>,
    pub conflicts_prevented: u64,
    pub workers: Vec<WorkerStatusSnapshot>,
    pub outputs: HashMap<String, Value>,
    pub all_succeeded: bool,
}

impl ParallelRunSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "graph_id": self.graph_id,
            "all_succeeded": self.all_succeeded,
            "wall_ms": (self.wall_ms * 100.0).round() / 100.0,
            "sum_worker_ms": (self.sum_worker_ms * 100.0).round() / 100.0,
            "speedup_factor": (self.speedup_factor * 100.0).round() / 100.0,
            "max_concurrency_used": self.max_concurrency_used,
            "throttled_reason": self.throttled_reason,
            "conflicts_prevented": self.conflicts_prevented,
            "workers": self.workers.iter().map(WorkerStatusSnapshot::to_json).collect::<Vec<_>>(),
            "outputs": self.outputs,
        })
    }
}

struct SharedDagState {
    completed_outputs: HashMap<String, Value>,
    node_states: HashMap<String, WorkerState>,
    in_flight: usize,
    peak_in_flight: usize,
}

/// Resource-aware multi-worker DAG scheduler.
pub struct ParallelScheduler {
    pub budget: AdaptiveBudget,
    pub locks: Arc<ResourceLockManager>,
    pub dashboard: Arc<ParallelDashboard>,
}

impl ParallelScheduler {
    pub fn detect_adaptive() -> Self {
        let hw = HardwareProfile::detect();
        let procs = hardware::list_running_exe_names();
        let budget = hw.recommend_budget(&procs);
        Self {
            budget,
            locks: Arc::new(ResourceLockManager::default()),
            dashboard: global_dashboard().clone(),
        }
    }

    pub fn with_budget(budget: AdaptiveBudget) -> Self {
        Self {
            budget,
            locks: Arc::new(ResourceLockManager::default()),
            dashboard: global_dashboard().clone(),
        }
    }

    pub fn with_dashboard(mut self, dashboard: Arc<ParallelDashboard>) -> Self {
        self.dashboard = dashboard;
        self
    }

    /// Execute `graph` concurrently across up to `budget.max_total_workers` OS worker threads,
    /// respecting dependency prerequisites, priority order, resource locks, pause/resume, and
    /// individual or global cancellation.
    pub fn execute_dag<F>(
        &self,
        graph: &TaskGraph,
        parent_cancel: Option<&CancelToken>,
        worker_fn: F,
    ) -> Result<ParallelRunSummary, String>
    where
        F: Fn(
                &DagNode,
                &WorkerHandle,
                &HashMap<String, Value>,
            ) -> Result<NodeExecutionOutput, String>
            + Send
            + Sync,
    {
        graph.validate_acyclic()?;
        let t0 = Instant::now();
        let max_workers = self.budget.max_total_workers.clamp(1, 16);

        let handles: Vec<WorkerHandle> = graph
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| WorkerHandle::new(i + 1, n))
            .collect();
        self.dashboard.register_batch(&graph.graph_id, &handles);

        let mut init_states = HashMap::new();
        for (n, h) in graph.nodes.iter().zip(handles.iter()) {
            let st = if n.depends_on.is_empty() {
                WorkerState::Queued
            } else {
                WorkerState::WaitingDeps
            };
            init_states.insert(n.node_id.clone(), st);
            if let Some(pc) = parent_cancel {
                if pc.is_cancelled() {
                    h.cancel
                        .cancel(&pc.reason().unwrap_or_else(|| "parent cancelled".into()));
                }
            }
        }

        let shared = Arc::new((
            Mutex::new(SharedDagState {
                completed_outputs: HashMap::new(),
                node_states: init_states,
                in_flight: 0,
                peak_in_flight: 0,
            }),
            Condvar::new(),
        ));

        let node_map: HashMap<String, (DagNode, WorkerHandle)> = graph
            .nodes
            .iter()
            .cloned()
            .zip(handles.iter().cloned())
            .map(|(n, h)| (n.node_id.clone(), (n, h)))
            .collect();

        let worker_fn_ref = &worker_fn;
        let locks_ref = &self.locks;

        std::thread::scope(|scope| {
            loop {
                if let Some(pc) = parent_cancel {
                    if pc.is_cancelled() {
                        let reason = pc.reason().unwrap_or_else(|| "cancelled".into());
                        self.dashboard.emergency_stop_all(&reason);
                    }
                }

                let mut ready_to_launch: Vec<(DagNode, WorkerHandle, HashMap<String, Value>)> =
                    Vec::new();
                {
                    let (lock, cv) = &*shared;
                    let mut st = lock.lock().unwrap();

                    // Check if any waiting nodes now have failed/cancelled dependencies -> fail/cancel downstream cleanly.
                    let mut changed = true;
                    while changed {
                        changed = false;
                        for (nid, (node, handle)) in &node_map {
                            let cur = st
                                .node_states
                                .get(nid)
                                .copied()
                                .unwrap_or(WorkerState::Failed);
                            if matches!(cur, WorkerState::Queued | WorkerState::WaitingDeps) {
                                if handle.cancel.is_cancelled() {
                                    st.node_states.insert(nid.clone(), WorkerState::Cancelled);
                                    if let Ok(mut winfo) = handle.state.lock() {
                                        winfo.state = WorkerState::Cancelled;
                                        winfo.detail = handle
                                            .cancel
                                            .reason()
                                            .unwrap_or_else(|| "cancelled".into());
                                    }
                                    changed = true;
                                    continue;
                                }
                                let any_dep_failed = node.depends_on.iter().any(|d| {
                                    matches!(
                                        st.node_states.get(d),
                                        Some(WorkerState::Failed | WorkerState::Cancelled)
                                    )
                                });
                                if any_dep_failed {
                                    st.node_states.insert(nid.clone(), WorkerState::Cancelled);
                                    if let Ok(mut winfo) = handle.state.lock() {
                                        winfo.state = WorkerState::Cancelled;
                                        winfo.detail =
                                            "skipped: upstream prerequisite failed/cancelled"
                                                .into();
                                    }
                                    changed = true;
                                    continue;
                                }
                                let all_deps_ok = node.depends_on.iter().all(|d| {
                                    st.node_states.get(d) == Some(&WorkerState::Succeeded)
                                });
                                if all_deps_ok && cur == WorkerState::WaitingDeps {
                                    st.node_states.insert(nid.clone(), WorkerState::Queued);
                                    if let Ok(mut winfo) = handle.state.lock() {
                                        winfo.state = WorkerState::Queued;
                                    }
                                    changed = true;
                                }
                            }
                        }
                    }

                    // Are all nodes terminal?
                    if st.node_states.values().all(WorkerState::is_terminal) && st.in_flight == 0 {
                        break;
                    }

                    // Collect ready `Queued` nodes ordered by descending priority, then ordinal.
                    let avail_slots = max_workers.saturating_sub(st.in_flight);
                    if avail_slots > 0 {
                        let mut candidates: Vec<(DagNode, WorkerHandle)> = node_map
                            .iter()
                            .filter(|(nid, _)| {
                                st.node_states.get(*nid) == Some(&WorkerState::Queued)
                            })
                            .map(|(_, pair)| pair.clone())
                            .collect();
                        candidates.sort_by(|a, b| {
                            b.0.priority
                                .cmp(&a.0.priority)
                                .then_with(|| a.1.ordinal.cmp(&b.1.ordinal))
                        });

                        for (node, handle) in candidates.into_iter().take(avail_slots) {
                            st.node_states
                                .insert(node.node_id.clone(), WorkerState::Running);
                            st.in_flight += 1;
                            st.peak_in_flight = st.peak_in_flight.max(st.in_flight);
                            let mut dep_inputs = HashMap::new();
                            for dep in &node.depends_on {
                                if let Some(val) = st.completed_outputs.get(dep) {
                                    dep_inputs.insert(dep.clone(), val.clone());
                                }
                            }
                            ready_to_launch.push((node, handle, dep_inputs));
                        }
                    }

                    if ready_to_launch.is_empty() {
                        let _ = cv.wait_timeout(st, Duration::from_millis(20));
                        continue;
                    }
                }

                for (node, handle, dep_inputs) in ready_to_launch {
                    let shared_c = shared.clone();
                    let dash_c = self.dashboard.clone();
                    scope.spawn(move || {
                        let w_t0 = Instant::now();
                        if let Ok(mut winfo) = handle.state.lock() {
                            winfo.state = WorkerState::Running;
                        }
                        dash_c.sync_overlay_cursors();

                        let mut attempts = 0usize;
                        let max_attempts = 1 + node.retry_budget;
                        let final_res: Result<NodeExecutionOutput, String> = loop {
                            if let Err(e) = handle.wait_if_paused_or_cancelled() {
                                break Err(e);
                            }
                            let lease = match locks_ref.acquire(
                                &handle.worker_id,
                                &node.resources,
                                &handle.cancel,
                            ) {
                                Ok(l) => l,
                                Err(e) => break Err(e),
                            };
                            attempts += 1;
                            let res = worker_fn_ref(&node, &handle, &dep_inputs);
                            drop(lease);

                            match res {
                                Ok(out) => {
                                    if out.ambiguous {
                                        // Never retry ambiguous side effects!
                                        break Err(format!(
                                            "ambiguous outcome on '{}' (retry forbidden): {}",
                                            node.node_id, out.detail
                                        ));
                                    }
                                    break Ok(out);
                                }
                                Err(e) => {
                                    if handle.cancel.is_cancelled()
                                        || e.contains("cancelled")
                                        || e.contains("ambiguous")
                                        || attempts >= max_attempts
                                    {
                                        break Err(e);
                                    }
                                    std::thread::sleep(Duration::from_millis(40));
                                }
                            }
                        };

                        let elapsed_ms = w_t0.elapsed().as_secs_f64() * 1000.0;
                        let (final_state, out_val, detail, verified) = match final_res {
                            Ok(ok) => (
                                WorkerState::Succeeded,
                                Some(ok.output),
                                ok.detail,
                                ok.verified,
                            ),
                            Err(err_msg) => {
                                let st = if handle.cancel.is_cancelled()
                                    || err_msg.contains("cancelled")
                                {
                                    WorkerState::Cancelled
                                } else {
                                    WorkerState::Failed
                                };
                                (st, None, err_msg, false)
                            }
                        };

                        if let Ok(mut winfo) = handle.state.lock() {
                            winfo.state = final_state;
                            winfo.detail = detail;
                            winfo.verified = verified;
                            winfo.attempts = attempts;
                            winfo.elapsed_ms = elapsed_ms;
                            winfo.cursor = None;
                        }
                        dash_c.sync_overlay_cursors();

                        let (lock, cv) = &*shared_c;
                        if let Ok(mut st) = lock.lock() {
                            st.in_flight = st.in_flight.saturating_sub(1);
                            st.node_states.insert(node.node_id.clone(), final_state);
                            if let Some(v) = out_val {
                                st.completed_outputs.insert(node.node_id.clone(), v);
                            }
                            cv.notify_all();
                        }
                    });
                }
            }
        });

        let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let snaps: Vec<WorkerStatusSnapshot> = handles.iter().map(WorkerHandle::snapshot).collect();
        let sum_worker_ms: f64 = snaps.iter().map(|s| s.elapsed_ms).sum();
        let speedup_factor = if wall_ms > 0.05 {
            (sum_worker_ms / wall_ms).max(1.0)
        } else {
            1.0
        };
        let (peak_in_flight, outputs) = {
            let (lock, _) = &*shared;
            let st = lock.lock().unwrap();
            (st.peak_in_flight, st.completed_outputs.clone())
        };
        let all_succeeded = snaps.iter().all(|s| s.state == WorkerState::Succeeded);

        let summary = ParallelRunSummary {
            graph_id: graph.graph_id.clone(),
            wall_ms,
            sum_worker_ms,
            speedup_factor,
            max_concurrency_used: peak_in_flight,
            throttled_reason: self.budget.throttled_reason.clone(),
            conflicts_prevented: self.locks.conflicts_prevented(),
            workers: snaps,
            outputs,
            all_succeeded,
        };
        self.dashboard.archive_completed_batch(&graph.graph_id);
        Ok(summary)
    }
}

/// Smart Task Decomposer (Feature 14.E): converts complex multi-objective natural instructions
/// (such as course resource downloads + folder organization + documentation research + background
/// video-generation monitoring + verification) into a concurrent & dependency-linked `TaskGraph`.
pub fn decompose_goal_to_dag(goal: &str) -> TaskGraph {
    let lower = goal.to_ascii_lowercase();
    let graph_id = format!(
        "dag-{}",
        crate::fsutil::random_hex(6).unwrap_or_else(|_| "auto".into())
    );

    // Classic 6-worker multi-objective decomposition pattern (course downloads + folder + research + monitor + verify)
    let has_dl = lower.contains("download");
    let has_organize = lower.contains("organize") || lower.contains("folder");
    let has_research = lower.contains("research");
    let has_monitor = lower.contains("video")
        || lower.contains("generation")
        || lower.contains("keep checking")
        || lower.contains("monitor");

    if has_dl && (has_organize || has_research || has_monitor) {
        let count = if lower.contains("four") || lower.contains(" 4 ") {
            4usize
        } else if lower.contains("three") || lower.contains(" 3 ") {
            3usize
        } else {
            2usize
        };
        let mut nodes = Vec::new();
        let mut dl_ids = Vec::new();
        for i in 1..=count {
            let nid = format!("download_resource_{i}");
            dl_ids.push(nid.clone());
            nodes.push(DagNode {
                node_id: nid,
                title: format!("Locate & download resource {i}"),
                role: WorkerRole::BrowserSession,
                target: format!("browser_scope:dl_{i}"),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::BrowserScope(format!("dl_session_{i}"))],
                priority: 80,
                retry_budget: 1,
                payload: json!({"op": "download_resource", "index": i}),
                virtual_pos: Some((220 + (i as i32) * 80, 180 + (i as i32) * 40)),
            });
        }
        if has_organize {
            nodes.push(DagNode {
                node_id: "prepare_folder".into(),
                title: "Prepare destination folder & monitor file completion".into(),
                role: WorkerRole::FileProcessor,
                target: "filesystem:dest_folder".into(),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::FilePath("dest_folder".into())],
                priority: 85,
                retry_budget: 1,
                payload: json!({"op": "prepare_folder"}),
                virtual_pos: None,
            });
        }
        if has_research {
            nodes.push(DagNode {
                node_id: "research_docs".into(),
                title: "Research relevant documentation".into(),
                role: WorkerRole::Research,
                target: "browser_scope:research".into(),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::BrowserScope("research_session".into())],
                priority: 70,
                retry_budget: 1,
                payload: json!({"op": "research_docs", "goal": goal}),
                virtual_pos: Some((860, 260)),
            });
        }
        if has_monitor {
            nodes.push(DagNode {
                node_id: "monitor_job".into(),
                title: "Monitor background generation status".into(),
                role: WorkerRole::DownloadMonitor,
                target: "browser_scope:monitor".into(),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::BrowserScope("monitor_session".into())],
                priority: 65,
                retry_budget: 1,
                payload: json!({"op": "monitor_status"}),
                virtual_pos: Some((1080, 220)),
            });
        }
        let mut verify_deps = dl_ids;
        if has_organize {
            verify_deps.push("prepare_folder".into());
        }
        if has_research {
            verify_deps.push("research_docs".into());
        }
        nodes.push(DagNode {
            node_id: "verify_and_summarize".into(),
            title: "Verify completed downloads & summarize results".into(),
            role: WorkerRole::Verification,
            target: "verifier".into(),
            depends_on: verify_deps,
            resources: Vec::new(),
            priority: 90,
            retry_budget: 0,
            payload: json!({"op": "verify_all"}),
            virtual_pos: None,
        });
        return TaskGraph {
            graph_id,
            goal: goal.to_string(),
            nodes,
        };
    }

    // Fallback clause-based parallel fan-out for comma/and-separated independent sub-goals.
    let parts: Vec<&str> = goal
        .split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let nodes = if parts.len() > 1 {
        parts
            .iter()
            .enumerate()
            .map(|(i, p)| DagNode {
                node_id: format!("task_{}", i + 1),
                title: (*p).to_string(),
                role: if p.to_ascii_lowercase().contains("research") {
                    WorkerRole::Research
                } else {
                    WorkerRole::BrowserSession
                },
                target: format!("browser_scope:w_{}", i + 1),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::BrowserScope(format!("w_{}", i + 1))],
                priority: 50,
                retry_budget: 1,
                payload: json!({"subgoal": p}),
                virtual_pos: None,
            })
            .collect()
    } else {
        vec![DagNode {
            node_id: "task_1".into(),
            title: goal.to_string(),
            role: WorkerRole::BrowserSession,
            target: "browser_scope:w_1".into(),
            depends_on: Vec::new(),
            resources: vec![ResourceKey::BrowserScope("w_1".into())],
            priority: 50,
            retry_budget: 1,
            payload: json!({"subgoal": goal}),
            virtual_pos: None,
        }]
    };
    TaskGraph {
        graph_id,
        goal: goal.to_string(),
        nodes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_worker_parallel_speedup_exceeds_3x_and_verify_waits_for_deps() {
        let mut nodes = Vec::new();
        for i in 1..=4 {
            nodes.push(DagNode {
                node_id: format!("dl_{i}"),
                title: format!("Download file {i}"),
                role: WorkerRole::BrowserSession,
                target: format!("tab:{i}"),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::BrowserTab(i)],
                priority: 80,
                retry_budget: 0,
                payload: json!({"idx": i}),
                virtual_pos: Some((100 * i as i32, 200)),
            });
        }
        nodes.push(DagNode {
            node_id: "verify".into(),
            title: "Verify all 4 downloads".into(),
            role: WorkerRole::Verification,
            target: "fs".into(),
            depends_on: vec!["dl_1".into(), "dl_2".into(), "dl_3".into(), "dl_4".into()],
            resources: Vec::new(),
            priority: 90,
            retry_budget: 0,
            payload: json!({}),
            virtual_pos: None,
        });

        let graph = TaskGraph {
            graph_id: "test-4x".into(),
            goal: "4 concurrent downloads + verify".into(),
            nodes,
        };
        let sched = ParallelScheduler::with_budget(AdaptiveBudget {
            max_total_workers: 8,
            max_browser_workers: 8,
            max_desktop_workers: 4,
            allow_local_gpu_inference: true,
            recommended_llm_ctx: 8192,
            throttled_reason: None,
            active_heavy_apps: Vec::new(),
        })
        .with_dashboard(Arc::new(ParallelDashboard::default()));

        let summary = sched
            .execute_dag(&graph, None, |node, _handle, deps| {
                if node.node_id == "verify" {
                    assert_eq!(deps.len(), 4, "verify must receive all 4 upstream outputs");
                    Ok(NodeExecutionOutput {
                        output: json!({"verified_count": deps.len()}),
                        detail: "4/4 verified".into(),
                        verified: true,
                        ambiguous: false,
                    })
                } else {
                    std::thread::sleep(Duration::from_millis(120));
                    Ok(NodeExecutionOutput {
                        output: json!({"done": node.node_id}),
                        detail: "downloaded".into(),
                        verified: true,
                        ambiguous: false,
                    })
                }
            })
            .unwrap();

        assert!(summary.all_succeeded);
        assert_eq!(summary.max_concurrency_used, 4);
        assert!(
            summary.speedup_factor >= 3.1,
            "expected >=3x parallel speedup on 4-task workload, got {:.2}x (wall={:.1}ms, sum={:.1}ms)",
            summary.speedup_factor,
            summary.wall_ms,
            summary.sum_worker_ms
        );
    }

    #[test]
    fn pause_and_cancel_individual_worker_while_siblings_continue_and_resource_locks_serialize() {
        let nodes = vec![
            DagNode {
                node_id: "w1_fast".into(),
                title: "Research topic 1".into(),
                role: WorkerRole::Research,
                target: "s1".into(),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::DesktopWindow(55)], // shares window 55 with w3!
                priority: 80,
                retry_budget: 0,
                payload: json!({}),
                virtual_pos: None,
            },
            DagNode {
                node_id: "w2_cancel_target".into(),
                title: "Download large archive".into(),
                role: WorkerRole::DownloadMonitor,
                target: "s2".into(),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::BrowserScope("s2".into())],
                priority: 80,
                retry_budget: 0,
                payload: json!({}),
                virtual_pos: None,
            },
            DagNode {
                node_id: "w3_pause_resume".into(),
                title: "Research topic 2".into(),
                role: WorkerRole::Research,
                target: "s3".into(),
                depends_on: Vec::new(),
                resources: vec![ResourceKey::DesktopWindow(55)], // contends on window 55!
                priority: 75,
                retry_budget: 0,
                payload: json!({}),
                virtual_pos: None,
            },
        ];
        let graph = TaskGraph {
            graph_id: "test-steer".into(),
            goal: "pause/cancel isolation".into(),
            nodes,
        };
        let dash = Arc::new(ParallelDashboard::default());
        let sched = ParallelScheduler::detect_adaptive().with_dashboard(dash.clone());

        // Spawn controller thread that pauses W3, cancels W2 ("stop only the second task"), then resumes W3.
        let dash_ctrl = dash.clone();
        let controller = std::thread::spawn(move || {
            for _ in 0..40 {
                if dash_ctrl.snapshots().len() == 3 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(dash_ctrl.pause_ordinal(3));
            assert!(dash_ctrl.cancel_ordinal(2, "user stopped second task"));
            std::thread::sleep(Duration::from_millis(70));
            assert!(dash_ctrl.resume_ordinal(3));
        });

        let active_in_win55 = Arc::new(AtomicU64::new(0));
        let overlap_violations = Arc::new(AtomicU64::new(0));

        let summary = sched
            .execute_dag(&graph, None, |node, handle, _| {
                if node.node_id == "w2_cancel_target" {
                    // Long task that checks cancellation promptly.
                    for _ in 0..40 {
                        handle.wait_if_paused_or_cancelled()?;
                        handle.cancel.sleep_or_cancel(Duration::from_millis(20))?;
                    }
                    Ok(NodeExecutionOutput {
                        output: json!({}),
                        detail: "done".into(),
                        verified: true,
                        ambiguous: false,
                    })
                } else {
                    let prev = active_in_win55.fetch_add(1, Ordering::SeqCst);
                    if prev > 0 {
                        overlap_violations.fetch_add(1, Ordering::SeqCst);
                    }
                    let iters = if node.node_id == "w1_fast" { 9 } else { 3 };
                    for _ in 0..iters {
                        handle.wait_if_paused_or_cancelled()?;
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    active_in_win55.fetch_sub(1, Ordering::SeqCst);
                    Ok(NodeExecutionOutput {
                        output: json!({"ok": true}),
                        detail: "completed".into(),
                        verified: true,
                        ambiguous: false,
                    })
                }
            })
            .unwrap();
        controller.join().unwrap();

        assert_eq!(
            overlap_violations.load(Ordering::SeqCst),
            0,
            "ResourceLockManager must prevent concurrent access to DesktopWindow(55)"
        );
        assert!(summary.conflicts_prevented >= 1);
        let s1 = summary.workers.iter().find(|w| w.ordinal == 1).unwrap();
        let s2 = summary.workers.iter().find(|w| w.ordinal == 2).unwrap();
        let s3 = summary.workers.iter().find(|w| w.ordinal == 3).unwrap();
        assert_eq!(s1.state, WorkerState::Succeeded);
        assert_eq!(s2.state, WorkerState::Cancelled);
        assert_eq!(s3.state, WorkerState::Succeeded);
    }

    #[test]
    fn smart_decomposer_builds_6_worker_course_dag_and_rejects_cycles() {
        let prompt = "Download the last two resources from this course, organize them in a folder, research the best way to use them, and keep checking whether my video generation has finished.";
        let dag = decompose_goal_to_dag(prompt);
        assert_eq!(dag.nodes.len(), 6);
        let order = dag.validate_acyclic().unwrap();
        assert_eq!(order.last().unwrap(), "verify_and_summarize");

        // Verify cycle detection rejects cyclic graph.
        let bad = TaskGraph {
            graph_id: "cyc".into(),
            goal: "bad".into(),
            nodes: vec![
                DagNode {
                    node_id: "a".into(),
                    title: "A".into(),
                    role: WorkerRole::Research,
                    target: "t".into(),
                    depends_on: vec!["b".into()],
                    resources: Vec::new(),
                    priority: 50,
                    retry_budget: 0,
                    payload: json!({}),
                    virtual_pos: None,
                },
                DagNode {
                    node_id: "b".into(),
                    title: "B".into(),
                    role: WorkerRole::Research,
                    target: "t".into(),
                    depends_on: vec!["a".into()],
                    resources: Vec::new(),
                    priority: 50,
                    retry_budget: 0,
                    payload: json!({}),
                    virtual_pos: None,
                },
            ],
        };
        assert!(bad.validate_acyclic().is_err());
    }
}
