//! Durable SQLite task store (`Mutex<rusqlite::Connection>`, WAL, 0o600).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};

use crate::fsutil;

pub const SCHEMA_VERSION: i64 = 1;
#[allow(dead_code)]
pub const DEFAULT_MAX_TASKS: usize = 500;
#[allow(dead_code)]
pub const DEFAULT_MAX_DB_BYTES: u64 = 100 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Planning,
    Running,
    Pausing,
    Paused,
    AwaitingInput,
    Interrupted,
    Succeeded,
    Failed,
    Stopped,
}

impl TaskState {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskState::Planning => "planning",
            TaskState::Running => "running",
            TaskState::Pausing => "pausing",
            TaskState::Paused => "paused",
            TaskState::AwaitingInput => "awaiting_input",
            TaskState::Interrupted => "interrupted",
            TaskState::Succeeded => "succeeded",
            TaskState::Failed => "failed",
            TaskState::Stopped => "stopped",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "planning" => Ok(TaskState::Planning),
            "running" => Ok(TaskState::Running),
            "pausing" => Ok(TaskState::Pausing),
            "paused" => Ok(TaskState::Paused),
            "awaiting_input" => Ok(TaskState::AwaitingInput),
            "interrupted" => Ok(TaskState::Interrupted),
            "succeeded" => Ok(TaskState::Succeeded),
            "failed" => Ok(TaskState::Failed),
            "stopped" => Ok(TaskState::Stopped),
            other => Err(format!("unknown task state: {other}")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdempotencyState {
    InFlight,
    Succeeded,
    Failed,
    Ambiguous,
}

impl IdempotencyState {
    pub fn as_str(&self) -> &'static str {
        match self {
            IdempotencyState::InFlight => "in_flight",
            IdempotencyState::Succeeded => "succeeded",
            IdempotencyState::Failed => "failed",
            IdempotencyState::Ambiguous => "ambiguous",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "in_flight" => Ok(IdempotencyState::InFlight),
            "succeeded" => Ok(IdempotencyState::Succeeded),
            "failed" => Ok(IdempotencyState::Failed),
            "ambiguous" => Ok(IdempotencyState::Ambiguous),
            other => Err(format!("unknown idempotency state: {other}")),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TaskRecord {
    pub task_id: String,
    pub title: String,
    pub state: TaskState,
    pub pid: Option<u32>,
    pub workspace_root: Option<String>,
    pub budget_json: Option<String>,
    pub error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct TaskStepRecord {
    pub step_id: String,
    pub task_id: String,
    pub seq: i64,
    pub executor: String,
    pub tool: String,
    pub state: String,
    pub risk: Option<String>,
    pub is_overwrite: bool,
    pub tainted_hint: bool,
    pub redacted_args_json: String,
    pub redacted_output_json: Option<String>,
    pub evidence_json: Option<String>,
    pub error: Option<String>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct TaskEventRecord {
    pub event_id: i64,
    pub task_id: String,
    pub step_id: Option<String>,
    pub kind: String,
    pub payload_json: String,
    pub ts_ms: u64,
}

#[derive(Clone, Debug)]
pub struct ApprovalRecord {
    pub approval_id: String,
    pub task_id: String,
    pub step_id: Option<String>,
    pub risk: String,
    pub tool: String,
    pub summary: String,
    pub redacted_args_json: String,
    pub is_overwrite: bool,
    pub tainted_hint: bool,
    pub outcome: Option<String>,
    pub decided_by: Option<String>,
    pub expires_at_ms: u64,
    pub created_at_ms: u64,
    pub decided_at_ms: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct IdempotencyRow {
    pub idem_key: String,
    pub task_id: Option<String>,
    pub target_key: Option<String>,
    pub tool: String,
    pub request_sha256: String,
    pub state: IdempotencyState,
    pub response_json: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub interrupted_tasks: usize,
    pub ambiguous_idempotency: usize,
}

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct SkillStatRecord {
    pub skill_name: String,
    pub successes: u64,
    pub failures: u64,
    pub avg_ms: f64,
    pub last_used_ms: u64,
}

/// Object-safe persistent task store trait (`Send + Sync`).
pub trait TaskStore: Send + Sync {
    fn create_task(&self, task: &TaskRecord) -> Result<(), String>;
    fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>, String>;
    fn list_tasks(&self, limit: usize) -> Result<Vec<TaskRecord>, String>;
    fn update_task_state(
        &self,
        task_id: &str,
        state: TaskState,
        error: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<(), String>;

    fn upsert_step(&self, step: &TaskStepRecord) -> Result<(), String>;
    fn list_steps(&self, task_id: &str) -> Result<Vec<TaskStepRecord>, String>;

    fn append_event(
        &self,
        task_id: &str,
        step_id: Option<&str>,
        kind: &str,
        payload_json: &str,
        ts_ms: u64,
    ) -> Result<i64, String>;
    fn list_events(&self, task_id: &str) -> Result<Vec<TaskEventRecord>, String>;

    fn insert_approval(&self, rec: &ApprovalRecord) -> Result<(), String>;
    fn record_approval_outcome(
        &self,
        approval_id: &str,
        outcome: &str,
        decided_by: &str,
        decided_at_ms: u64,
    ) -> Result<(), String>;
    fn list_approvals(&self, task_id: &str) -> Result<Vec<ApprovalRecord>, String>;

    fn get_idempotency(&self, idem_key: &str) -> Result<Option<IdempotencyRow>, String>;
    fn insert_idempotency(&self, row: &IdempotencyRow) -> Result<bool, String>;
    fn update_idempotency(
        &self,
        idem_key: &str,
        state: IdempotencyState,
        response_json: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<(), String>;

    fn upsert_workflow_ledger(
        &self,
        ledger_id: &str,
        workflow_name: &str,
        task_id: Option<&str>,
        state_json: &str,
        updated_at_ms: u64,
    ) -> Result<(), String>;
    #[allow(dead_code)]
    fn get_workflow_ledger(&self, ledger_id: &str) -> Result<Option<String>, String>;

    fn record_skill_result(
        &self,
        skill_name: &str,
        succeeded: bool,
        elapsed_ms: f64,
        ts_ms: u64,
    ) -> Result<(), String>;
    #[allow(dead_code)]
    fn get_skill_stat(&self, skill_name: &str) -> Result<Option<SkillStatRecord>, String>;

    #[allow(dead_code)]
    fn save_checkpoint(
        &self,
        task_id: &str,
        seq: i64,
        state_json: &str,
        created_at_ms: u64,
    ) -> Result<i64, String>;
    #[allow(dead_code)]
    fn latest_checkpoint(&self, task_id: &str) -> Result<Option<(i64, String)>, String>;

    fn recover_interrupted(&self) -> Result<RecoveryReport, String>;
    #[allow(dead_code)]
    fn enforce_retention(&self, max_tasks: usize, max_bytes: u64) -> Result<usize, String>;
}

/// Thread-safe SQLite implementation of `TaskStore`.
///
/// `rusqlite::Connection` is `Send` but `!Sync`; wrapping it in a `Mutex` keeps
/// `SqliteStore` safe to share across the MCP reader thread and worker threads.
/// Never hold the mutex across external callbacks or approval prompts.
pub struct SqliteStore {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_version (
    version INTEGER PRIMARY KEY,
    applied_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN (
        'planning','running','pausing','paused','awaiting_input',
        'interrupted','succeeded','failed','stopped'
    )),
    pid INTEGER,
    workspace_root TEXT,
    budget_json TEXT,
    error TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tasks_state_updated ON tasks(state, updated_at_ms);

CREATE TABLE IF NOT EXISTS task_steps (
    step_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    executor TEXT NOT NULL,
    tool TEXT NOT NULL,
    state TEXT NOT NULL,
    risk TEXT,
    is_overwrite INTEGER NOT NULL DEFAULT 0,
    tainted_hint INTEGER NOT NULL DEFAULT 0,
    redacted_args_json TEXT NOT NULL,
    redacted_output_json TEXT,
    evidence_json TEXT,
    error TEXT,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_steps_task_seq ON task_steps(task_id, seq);

CREATE TABLE IF NOT EXISTS task_events (
    event_id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    step_id TEXT,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    ts_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_events_task_ts ON task_events(task_id, ts_ms);

CREATE TABLE IF NOT EXISTS approvals (
    approval_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    step_id TEXT,
    risk TEXT NOT NULL,
    tool TEXT NOT NULL,
    summary TEXT NOT NULL,
    redacted_args_json TEXT NOT NULL,
    is_overwrite INTEGER NOT NULL DEFAULT 0,
    tainted_hint INTEGER NOT NULL DEFAULT 0,
    outcome TEXT,
    decided_by TEXT,
    expires_at_ms INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    decided_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_approvals_task ON approvals(task_id, created_at_ms);

CREATE TABLE IF NOT EXISTS idempotency_ledger (
    idem_key TEXT PRIMARY KEY,
    task_id TEXT,
    target_key TEXT,
    tool TEXT NOT NULL,
    request_sha256 TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('in_flight','succeeded','failed','ambiguous')),
    response_json TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_idem_task_state ON idempotency_ledger(task_id, state);

CREATE TABLE IF NOT EXISTS workflow_ledgers (
    ledger_id TEXT PRIMARY KEY,
    workflow_name TEXT NOT NULL,
    task_id TEXT,
    state_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS skill_stats (
    skill_name TEXT PRIMARY KEY,
    successes INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    avg_ms REAL NOT NULL DEFAULT 0.0,
    last_used_ms INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS checkpoints (
    checkpoint_id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL REFERENCES tasks(task_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    state_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_checkpoints_task_seq ON checkpoints(task_id, seq);
"#;

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fsutil::private_dir(parent)?;
            }
        }
        // Pre-create with 0o600 on Unix so SQLite never exposes world-readable data.
        #[cfg(unix)]
        if !path.exists() {
            use std::os::unix::fs::OpenOptionsExt;
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path);
        }
        let conn =
            Connection::open(path).map_err(|e| format!("open sqlite {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let store = Self {
            conn: Mutex::new(conn),
            path: Some(path.to_path_buf()),
        };
        store.init_pragmas_and_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn =
            Connection::open_in_memory().map_err(|e| format!("open in-memory sqlite: {e}"))?;
        let store = Self {
            conn: Mutex::new(conn),
            path: None,
        };
        store.init_pragmas_and_schema()?;
        Ok(store)
    }

    fn init_pragmas_and_schema(&self) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;\
             PRAGMA synchronous = FULL;\
             PRAGMA foreign_keys = ON;\
             PRAGMA busy_timeout = 5000;\
             PRAGMA cache_size = -4000;\
             PRAGMA mmap_size = 0;",
        )
        .map_err(|e| format!("sqlite pragmas: {e}"))?;
        conn.execute_batch(SCHEMA_SQL)
            .map_err(|e| format!("sqlite schema init: {e}"))?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_version(version, applied_at_ms) VALUES (?1, ?2)",
            params![SCHEMA_VERSION, fsutil::now_ms() as i64],
        )
        .map_err(|e| format!("sqlite schema_version: {e}"))?;
        Ok(())
    }

    /// Recovery helper accepting a custom PID-liveness predicate for deterministic testing.
    pub fn recover_interrupted_with(
        &self,
        is_pid_alive: impl Fn(u32) -> bool,
    ) -> Result<RecoveryReport, String> {
        let now = fsutil::now_ms() as i64;
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;

        // Snapshot active tasks and check PID liveness.
        let mut stmt = conn
            .prepare(
                "SELECT task_id, pid FROM tasks WHERE state IN ('planning','running','pausing')",
            )
            .map_err(|e| format!("prepare recover tasks: {e}"))?;
        let active: Vec<(String, Option<i64>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| format!("query recover tasks: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("collect recover tasks: {e}"))?;
        drop(stmt);

        let mut dead_task_ids: Vec<String> = Vec::new();
        for (tid, pid) in active {
            let alive = pid
                .and_then(|p| u32::try_from(p).ok())
                .map(&is_pid_alive)
                .unwrap_or(false);
            if !alive {
                dead_task_ids.push(tid);
            }
        }

        let mut report = RecoveryReport::default();
        for tid in &dead_task_ids {
            let changed = conn
                .execute(
                    "UPDATE tasks SET state = 'interrupted', error = COALESCE(error, 'process exited unexpectedly'), updated_at_ms = ?1 WHERE task_id = ?2",
                    params![now, tid],
                )
                .map_err(|e| format!("mark interrupted {tid}: {e}"))?;
            report.interrupted_tasks += changed;
            let idem_changed = conn
                .execute(
                    "UPDATE idempotency_ledger SET state = 'ambiguous', updated_at_ms = ?1 WHERE task_id = ?2 AND state = 'in_flight'",
                    params![now, tid],
                )
                .map_err(|e| format!("mark ambiguous idem {tid}: {e}"))?;
            report.ambiguous_idempotency += idem_changed;
        }
        // Also mark orphaned in_flight idempotency rows with no active task.
        let orphans = conn
            .execute(
                "UPDATE idempotency_ledger SET state = 'ambiguous', updated_at_ms = ?1 \
                 WHERE state = 'in_flight' AND (task_id IS NULL OR task_id NOT IN (SELECT task_id FROM tasks WHERE state IN ('planning','running','pausing')))",
                params![now],
            )
            .map_err(|e| format!("mark orphan ambiguous idem: {e}"))?;
        report.ambiguous_idempotency += orphans;
        Ok(report)
    }

    pub fn db_size_bytes(&self) -> u64 {
        let Some(p) = &self.path else { return 0 };
        let main = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let wal = std::fs::metadata(format!("{}-wal", p.display()))
            .map(|m| m.len())
            .unwrap_or(0);
        main.saturating_add(wal)
    }
}

#[cfg(unix)]
fn default_pid_alive(pid: u32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if pid == 0 {
        return false;
    }
    let Ok(ipid) = i32::try_from(pid) else {
        return false;
    };
    let rc = unsafe { kill(ipid, 0) };
    if rc == 0 {
        return true;
    }
    // EPERM means process exists but owned by another user.
    std::io::Error::last_os_error().raw_os_error() == Some(1)
}

#[cfg(windows)]
fn default_pid_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        ok && code == STILL_ACTIVE
    }
}

impl TaskStore for SqliteStore {
    fn create_task(&self, task: &TaskRecord) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "INSERT INTO tasks (task_id, title, state, pid, workspace_root, budget_json, error, created_at_ms, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                task.task_id,
                task.title,
                task.state.as_str(),
                task.pid.map(|p| p as i64),
                task.workspace_root,
                task.budget_json,
                task.error,
                task.created_at_ms as i64,
                task.updated_at_ms as i64,
            ],
        )
        .map_err(|e| format!("create_task: {e}"))?;
        Ok(())
    }

    fn get_task(&self, task_id: &str) -> Result<Option<TaskRecord>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        let row = conn
            .query_row(
                "SELECT task_id, title, state, pid, workspace_root, budget_json, error, created_at_ms, updated_at_ms FROM tasks WHERE task_id = ?1",
                params![task_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| format!("get_task: {e}"))?;
        match row {
            None => Ok(None),
            Some((id, title, st, pid, ws, budget, err, c, u)) => Ok(Some(TaskRecord {
                task_id: id,
                title,
                state: TaskState::parse(&st)?,
                pid: pid.and_then(|p| u32::try_from(p).ok()),
                workspace_root: ws,
                budget_json: budget,
                error: err,
                created_at_ms: c.max(0) as u64,
                updated_at_ms: u.max(0) as u64,
            })),
        }
    }

    fn list_tasks(&self, limit: usize) -> Result<Vec<TaskRecord>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT task_id, title, state, pid, workspace_root, budget_json, error, created_at_ms, updated_at_ms \
                 FROM tasks ORDER BY updated_at_ms DESC LIMIT ?1",
            )
            .map_err(|e| format!("list_tasks prepare: {e}"))?;
        let raw = stmt
            .query_map(params![limit.min(i64::MAX as usize) as i64], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            })
            .map_err(|e| format!("list_tasks query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("list_tasks collect: {e}"))?;
        let mut out = Vec::with_capacity(raw.len());
        for (id, title, st, pid, ws, budget, err, c, u) in raw {
            out.push(TaskRecord {
                task_id: id,
                title,
                state: TaskState::parse(&st)?,
                pid: pid.and_then(|p| u32::try_from(p).ok()),
                workspace_root: ws,
                budget_json: budget,
                error: err,
                created_at_ms: c.max(0) as u64,
                updated_at_ms: u.max(0) as u64,
            });
        }
        Ok(out)
    }

    fn update_task_state(
        &self,
        task_id: &str,
        state: TaskState,
        error: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "UPDATE tasks SET state = ?1, error = COALESCE(?2, error), updated_at_ms = ?3 WHERE task_id = ?4",
            params![state.as_str(), error, updated_at_ms as i64, task_id],
        )
        .map_err(|e| format!("update_task_state: {e}"))?;
        Ok(())
    }

    fn upsert_step(&self, step: &TaskStepRecord) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "INSERT INTO task_steps (step_id, task_id, seq, executor, tool, state, risk, is_overwrite, tainted_hint, \
             redacted_args_json, redacted_output_json, evidence_json, error, started_at_ms, finished_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) \
             ON CONFLICT(step_id) DO UPDATE SET \
               state=excluded.state, risk=excluded.risk, is_overwrite=excluded.is_overwrite, \
               tainted_hint=excluded.tainted_hint, redacted_output_json=excluded.redacted_output_json, \
               evidence_json=excluded.evidence_json, error=excluded.error, finished_at_ms=excluded.finished_at_ms",
            params![
                step.step_id,
                step.task_id,
                step.seq,
                step.executor,
                step.tool,
                step.state,
                step.risk,
                step.is_overwrite as i64,
                step.tainted_hint as i64,
                step.redacted_args_json,
                step.redacted_output_json,
                step.evidence_json,
                step.error,
                step.started_at_ms as i64,
                step.finished_at_ms.map(|v| v as i64),
            ],
        )
        .map_err(|e| format!("upsert_step: {e}"))?;
        Ok(())
    }

    fn list_steps(&self, task_id: &str) -> Result<Vec<TaskStepRecord>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT step_id, task_id, seq, executor, tool, state, risk, is_overwrite, tainted_hint, \
                 redacted_args_json, redacted_output_json, evidence_json, error, started_at_ms, finished_at_ms \
                 FROM task_steps WHERE task_id = ?1 ORDER BY seq ASC, started_at_ms ASC",
            )
            .map_err(|e| format!("list_steps prepare: {e}"))?;
        let rows = stmt
            .query_map(params![task_id], |r| {
                Ok(TaskStepRecord {
                    step_id: r.get(0)?,
                    task_id: r.get(1)?,
                    seq: r.get(2)?,
                    executor: r.get(3)?,
                    tool: r.get(4)?,
                    state: r.get(5)?,
                    risk: r.get(6)?,
                    is_overwrite: r.get::<_, i64>(7)? != 0,
                    tainted_hint: r.get::<_, i64>(8)? != 0,
                    redacted_args_json: r.get(9)?,
                    redacted_output_json: r.get(10)?,
                    evidence_json: r.get(11)?,
                    error: r.get(12)?,
                    started_at_ms: r.get::<_, i64>(13)?.max(0) as u64,
                    finished_at_ms: r.get::<_, Option<i64>>(14)?.map(|v| v.max(0) as u64),
                })
            })
            .map_err(|e| format!("list_steps query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("list_steps collect: {e}"))?;
        Ok(rows)
    }

    fn append_event(
        &self,
        task_id: &str,
        step_id: Option<&str>,
        kind: &str,
        payload_json: &str,
        ts_ms: u64,
    ) -> Result<i64, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "INSERT INTO task_events (task_id, step_id, kind, payload_json, ts_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task_id, step_id, kind, payload_json, ts_ms as i64],
        )
        .map_err(|e| format!("append_event: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    fn list_events(&self, task_id: &str) -> Result<Vec<TaskEventRecord>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT event_id, task_id, step_id, kind, payload_json, ts_ms \
                 FROM task_events WHERE task_id = ?1 ORDER BY event_id ASC",
            )
            .map_err(|e| format!("list_events prepare: {e}"))?;
        let rows = stmt
            .query_map(params![task_id], |r| {
                Ok(TaskEventRecord {
                    event_id: r.get(0)?,
                    task_id: r.get(1)?,
                    step_id: r.get(2)?,
                    kind: r.get(3)?,
                    payload_json: r.get(4)?,
                    ts_ms: r.get::<_, i64>(5)?.max(0) as u64,
                })
            })
            .map_err(|e| format!("list_events query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("list_events collect: {e}"))?;
        Ok(rows)
    }

    fn insert_approval(&self, rec: &ApprovalRecord) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "INSERT INTO approvals (approval_id, task_id, step_id, risk, tool, summary, redacted_args_json, \
             is_overwrite, tainted_hint, outcome, decided_by, expires_at_ms, created_at_ms, decided_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                rec.approval_id,
                rec.task_id,
                rec.step_id,
                rec.risk,
                rec.tool,
                rec.summary,
                rec.redacted_args_json,
                rec.is_overwrite as i64,
                rec.tainted_hint as i64,
                rec.outcome,
                rec.decided_by,
                rec.expires_at_ms as i64,
                rec.created_at_ms as i64,
                rec.decided_at_ms.map(|v| v as i64),
            ],
        )
        .map_err(|e| format!("insert_approval: {e}"))?;
        Ok(())
    }

    fn record_approval_outcome(
        &self,
        approval_id: &str,
        outcome: &str,
        decided_by: &str,
        decided_at_ms: u64,
    ) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "UPDATE approvals SET outcome = ?1, decided_by = ?2, decided_at_ms = ?3 WHERE approval_id = ?4",
            params![outcome, decided_by, decided_at_ms as i64, approval_id],
        )
        .map_err(|e| format!("record_approval_outcome: {e}"))?;
        Ok(())
    }

    fn list_approvals(&self, task_id: &str) -> Result<Vec<ApprovalRecord>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT approval_id, task_id, step_id, risk, tool, summary, redacted_args_json, \
                 is_overwrite, tainted_hint, outcome, decided_by, expires_at_ms, created_at_ms, decided_at_ms \
                 FROM approvals WHERE task_id = ?1 ORDER BY created_at_ms ASC",
            )
            .map_err(|e| format!("list_approvals prepare: {e}"))?;
        let rows = stmt
            .query_map(params![task_id], |r| {
                Ok(ApprovalRecord {
                    approval_id: r.get(0)?,
                    task_id: r.get(1)?,
                    step_id: r.get(2)?,
                    risk: r.get(3)?,
                    tool: r.get(4)?,
                    summary: r.get(5)?,
                    redacted_args_json: r.get(6)?,
                    is_overwrite: r.get::<_, i64>(7)? != 0,
                    tainted_hint: r.get::<_, i64>(8)? != 0,
                    outcome: r.get(9)?,
                    decided_by: r.get(10)?,
                    expires_at_ms: r.get::<_, i64>(11)?.max(0) as u64,
                    created_at_ms: r.get::<_, i64>(12)?.max(0) as u64,
                    decided_at_ms: r.get::<_, Option<i64>>(13)?.map(|v| v.max(0) as u64),
                })
            })
            .map_err(|e| format!("list_approvals query: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("list_approvals collect: {e}"))?;
        Ok(rows)
    }

    fn get_idempotency(&self, idem_key: &str) -> Result<Option<IdempotencyRow>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        let raw = conn
            .query_row(
                "SELECT idem_key, task_id, target_key, tool, request_sha256, state, response_json, created_at_ms, updated_at_ms \
                 FROM idempotency_ledger WHERE idem_key = ?1",
                params![idem_key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| format!("get_idempotency: {e}"))?;
        match raw {
            None => Ok(None),
            Some((k, tid, tgt, tool, sha, st, resp, c, u)) => Ok(Some(IdempotencyRow {
                idem_key: k,
                task_id: tid,
                target_key: tgt,
                tool,
                request_sha256: sha,
                state: IdempotencyState::parse(&st)?,
                response_json: resp,
                created_at_ms: c.max(0) as u64,
                updated_at_ms: u.max(0) as u64,
            })),
        }
    }

    fn insert_idempotency(&self, row: &IdempotencyRow) -> Result<bool, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO idempotency_ledger \
                 (idem_key, task_id, target_key, tool, request_sha256, state, response_json, created_at_ms, updated_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    row.idem_key,
                    row.task_id,
                    row.target_key,
                    row.tool,
                    row.request_sha256,
                    row.state.as_str(),
                    row.response_json,
                    row.created_at_ms as i64,
                    row.updated_at_ms as i64,
                ],
            )
            .map_err(|e| format!("insert_idempotency: {e}"))?;
        Ok(inserted > 0)
    }

    fn update_idempotency(
        &self,
        idem_key: &str,
        state: IdempotencyState,
        response_json: Option<&str>,
        updated_at_ms: u64,
    ) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "UPDATE idempotency_ledger SET state = ?1, response_json = COALESCE(?2, response_json), updated_at_ms = ?3 WHERE idem_key = ?4",
            params![state.as_str(), response_json, updated_at_ms as i64, idem_key],
        )
        .map_err(|e| format!("update_idempotency: {e}"))?;
        Ok(())
    }

    fn upsert_workflow_ledger(
        &self,
        ledger_id: &str,
        workflow_name: &str,
        task_id: Option<&str>,
        state_json: &str,
        updated_at_ms: u64,
    ) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "INSERT INTO workflow_ledgers (ledger_id, workflow_name, task_id, state_json, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(ledger_id) DO UPDATE SET state_json=excluded.state_json, updated_at_ms=excluded.updated_at_ms",
            params![ledger_id, workflow_name, task_id, state_json, updated_at_ms as i64],
        )
        .map_err(|e| format!("upsert_workflow_ledger: {e}"))?;
        Ok(())
    }

    fn get_workflow_ledger(&self, ledger_id: &str) -> Result<Option<String>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.query_row(
            "SELECT state_json FROM workflow_ledgers WHERE ledger_id = ?1",
            params![ledger_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("get_workflow_ledger: {e}"))
    }

    fn record_skill_result(
        &self,
        skill_name: &str,
        succeeded: bool,
        elapsed_ms: f64,
        ts_ms: u64,
    ) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        let existing: Option<(i64, i64, f64)> = conn
            .query_row(
                "SELECT successes, failures, avg_ms FROM skill_stats WHERE skill_name = ?1",
                params![skill_name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| format!("read skill_stats: {e}"))?;
        let (s, f, avg) = existing.unwrap_or((0, 0, 0.0));
        let total = (s + f) as f64;
        let next_avg = if total <= 0.0 {
            elapsed_ms
        } else {
            ((avg * total) + elapsed_ms) / (total + 1.0)
        };
        let (ns, nf) = if succeeded { (s + 1, f) } else { (s, f + 1) };
        conn.execute(
            "INSERT INTO skill_stats (skill_name, successes, failures, avg_ms, last_used_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(skill_name) DO UPDATE SET successes=excluded.successes, failures=excluded.failures, avg_ms=excluded.avg_ms, last_used_ms=excluded.last_used_ms",
            params![skill_name, ns, nf, next_avg, ts_ms as i64],
        )
        .map_err(|e| format!("record_skill_result: {e}"))?;
        Ok(())
    }

    fn get_skill_stat(&self, skill_name: &str) -> Result<Option<SkillStatRecord>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.query_row(
            "SELECT skill_name, successes, failures, avg_ms, last_used_ms FROM skill_stats WHERE skill_name = ?1",
            params![skill_name],
            |r| {
                Ok(SkillStatRecord {
                    skill_name: r.get(0)?,
                    successes: r.get::<_, i64>(1)?.max(0) as u64,
                    failures: r.get::<_, i64>(2)?.max(0) as u64,
                    avg_ms: r.get(3)?,
                    last_used_ms: r.get::<_, i64>(4)?.max(0) as u64,
                })
            },
        )
        .optional()
        .map_err(|e| format!("get_skill_stat: {e}"))
    }

    fn save_checkpoint(
        &self,
        task_id: &str,
        seq: i64,
        state_json: &str,
        created_at_ms: u64,
    ) -> Result<i64, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.execute(
            "INSERT INTO checkpoints (task_id, seq, state_json, created_at_ms) VALUES (?1, ?2, ?3, ?4)",
            params![task_id, seq, state_json, created_at_ms as i64],
        )
        .map_err(|e| format!("save_checkpoint: {e}"))?;
        Ok(conn.last_insert_rowid())
    }

    fn latest_checkpoint(&self, task_id: &str) -> Result<Option<(i64, String)>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "sqlite mutex poisoned".to_string())?;
        conn.query_row(
            "SELECT seq, state_json FROM checkpoints WHERE task_id = ?1 ORDER BY seq DESC, checkpoint_id DESC LIMIT 1",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("latest_checkpoint: {e}"))
    }

    fn recover_interrupted(&self) -> Result<RecoveryReport, String> {
        self.recover_interrupted_with(default_pid_alive)
    }

    fn enforce_retention(&self, max_tasks: usize, max_bytes: u64) -> Result<usize, String> {
        let mut deleted = 0usize;
        {
            let conn = self
                .conn
                .lock()
                .map_err(|_| "sqlite mutex poisoned".to_string())?;
            let total: i64 = conn
                .query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0))
                .map_err(|e| format!("count tasks: {e}"))?;
            if total as usize > max_tasks {
                let excess = total as usize - max_tasks;
                let n = conn
                    .execute(
                        "DELETE FROM tasks WHERE task_id IN (\
                           SELECT task_id FROM tasks \
                           WHERE state IN ('succeeded','failed','stopped','interrupted') \
                           ORDER BY updated_at_ms ASC LIMIT ?1\
                         )",
                        params![excess as i64],
                    )
                    .map_err(|e| format!("prune tasks: {e}"))?;
                deleted += n;
            }
        }
        // If disk footprint still exceeds max_bytes, prune oldest terminal tasks in batches.
        if self.path.is_some() && max_bytes > 0 {
            for _ in 0..20 {
                if self.db_size_bytes() <= max_bytes {
                    break;
                }
                let n = {
                    let conn = self
                        .conn
                        .lock()
                        .map_err(|_| "sqlite mutex poisoned".to_string())?;
                    let n = conn
                        .execute(
                            "DELETE FROM tasks WHERE task_id IN (\
                               SELECT task_id FROM tasks \
                               WHERE state IN ('succeeded','failed','stopped','interrupted') \
                               ORDER BY updated_at_ms ASC LIMIT 25\
                             )",
                            [],
                        )
                        .map_err(|e| format!("prune tasks by size: {e}"))?;
                    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;");
                    n
                };
                if n == 0 {
                    break;
                }
                deleted += n;
            }
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_task(id: &str, state: TaskState, pid: Option<u32>, ts: u64) -> TaskRecord {
        TaskRecord {
            task_id: id.into(),
            title: format!("Task {id}"),
            state,
            pid,
            workspace_root: Some("/tmp/ws".into()),
            budget_json: None,
            error: None,
            created_at_ms: ts,
            updated_at_ms: ts,
        }
    }

    #[test]
    fn sqlite_store_crud_and_sync_send() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SqliteStore>();

        let store = SqliteStore::open_in_memory().unwrap();
        store
            .create_task(&mk_task(
                "t1",
                TaskState::Planning,
                Some(std::process::id()),
                100,
            ))
            .unwrap();
        store
            .update_task_state("t1", TaskState::Running, None, 200)
            .unwrap();
        assert_eq!(
            store.get_task("t1").unwrap().unwrap().state,
            TaskState::Running
        );

        store
            .upsert_step(&TaskStepRecord {
                step_id: "s1".into(),
                task_id: "t1".into(),
                seq: 1,
                executor: "browser_use".into(),
                tool: "browser_act".into(),
                state: "done".into(),
                risk: Some("browser_write".into()),
                is_overwrite: false,
                tainted_hint: true,
                redacted_args_json: "{}".into(),
                redacted_output_json: Some("{\"ok\":true}".into()),
                evidence_json: Some("{\"verdict\":\"PASS\"}".into()),
                error: None,
                started_at_ms: 210,
                finished_at_ms: Some(250),
            })
            .unwrap();
        assert_eq!(store.list_steps("t1").unwrap().len(), 1);
        store
            .append_event("t1", Some("s1"), "step", "{}", 251)
            .unwrap();
        assert_eq!(store.list_events("t1").unwrap().len(), 1);

        store
            .upsert_workflow_ledger("l1", "wf", Some("t1"), "{\"cursor\":2}", 300)
            .unwrap();
        assert_eq!(
            store.get_workflow_ledger("l1").unwrap().as_deref(),
            Some("{\"cursor\":2}")
        );
        store
            .record_skill_result("login", true, 120.0, 310)
            .unwrap();
        store
            .record_skill_result("login", false, 80.0, 320)
            .unwrap();
        let st = store.get_skill_stat("login").unwrap().unwrap();
        assert_eq!((st.successes, st.failures), (1, 1));
        assert!((st.avg_ms - 100.0).abs() < 0.01);

        store.save_checkpoint("t1", 1, "{\"step\":1}", 330).unwrap();
        assert_eq!(
            store.latest_checkpoint("t1").unwrap(),
            Some((1, "{\"step\":1}".into()))
        );
    }

    #[test]
    fn recover_interrupted_and_retention() {
        let store = SqliteStore::open_in_memory().unwrap();
        store
            .create_task(&mk_task("dead", TaskState::Running, Some(9999), 10))
            .unwrap();
        store
            .create_task(&mk_task("alive", TaskState::Running, Some(42), 20))
            .unwrap();
        store
            .insert_idempotency(&IdempotencyRow {
                idem_key: "k-dead".into(),
                task_id: Some("dead".into()),
                target_key: Some("b-t1-s1".into()),
                tool: "browser_act".into(),
                request_sha256: "abc".into(),
                state: IdempotencyState::InFlight,
                response_json: None,
                created_at_ms: 10,
                updated_at_ms: 10,
            })
            .unwrap();

        let report = store.recover_interrupted_with(|pid| pid == 42).unwrap();
        assert_eq!(report.interrupted_tasks, 1);
        assert_eq!(report.ambiguous_idempotency, 1);
        assert_eq!(
            store.get_task("dead").unwrap().unwrap().state,
            TaskState::Interrupted
        );
        assert_eq!(
            store.get_task("alive").unwrap().unwrap().state,
            TaskState::Running
        );
        assert_eq!(
            store.get_idempotency("k-dead").unwrap().unwrap().state,
            IdempotencyState::Ambiguous
        );

        // Retention prunes oldest terminal task.
        store
            .create_task(&mk_task("done1", TaskState::Succeeded, None, 5))
            .unwrap();
        store
            .create_task(&mk_task("done2", TaskState::Succeeded, None, 30))
            .unwrap();
        let pruned = store.enforce_retention(2, u64::MAX).unwrap();
        assert_eq!(pruned, 2);
        assert!(store.get_task("done1").unwrap().is_none());
        assert!(store.get_task("alive").unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_file_created_with_0600_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fsutil::private_temp_dir()
            .unwrap()
            .join(format!("store-perm-{}", fsutil::random_hex(4).unwrap()));
        let db = dir.join("tasks.db");
        let _store = SqliteStore::open(&db).unwrap();
        let mode = std::fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
