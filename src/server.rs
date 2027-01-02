//! Tool logic, independent of the operating system. Talks to the OS only through `Platform`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

use crate::brain::provider::ModelProvider;
use crate::brain::skills::SkillRegistry;
use crate::brain::{
    BrowserUseExecutor, Budget, ComputerUseExecutor, ExecutorBundle, ExecutorOutput,
    ExecutorProfile, LocalTransport, Orchestrator, OrchestratorDeps, Planner, TaskSpec,
    TerminalUseExecutor,
};
use crate::browser::{ActiveRequestSlot, Browser, BrowserCallMeta};
#[cfg(feature = "realtime")]
use crate::control::RequestRegistry;
use crate::control::{
    emit_progress, CancelToken, ProgressEvent, ProgressSink, TaskControl, TaskRegistry,
};
use crate::coordinator::{self, CoordinateCtx};
use crate::fsutil;
use crate::imaging::{self, Cache};
use crate::metrics::{self, MetricRecord};
use crate::permissions::PermissionManager;
use crate::platform::{
    CaptureTarget, ClickKind, Platform, TakeoverSnapshot, TreeRead, WindowInfo, WindowQuery,
};
use crate::playbook::{
    is_side_effect_tool, load_workflow_meta, save_ledger, save_verified_workflow, WorkflowLedger,
    WorkflowRecorder,
};
use crate::policy::{
    ApprovalBroker, ApprovalOutcome, ApprovalRequest, AutoApproveNonOverwriteBroker, Decision,
    DenyAllBroker, PolicyConfig, PolicyEngine, RiskClass, UntrustedContent,
};
use crate::redact::Redactor;
use crate::state_guard::{
    begin_idempotent, finish_idempotent, request_sha256, IdempotencyCheck, StateGuard, TargetKey,
};
use crate::store::{IdempotencyState, SqliteStore, TaskStore};
use crate::terminal::{
    validate_workspace_root, ExecRequest, ExecStatus, SandboxMode, TerminalKey, TerminalPool,
};

#[derive(Default)]
struct CallStats {
    surface: Option<String>,
    mode: String,
    bridge_state: String,
    bridge_ready_ms: f64,
    visibility: String,
    steps: usize,
    first_injected_ms: Option<f64>,
    dismissal_ms: Option<f64>,
    tree_build_ms: Option<f64>,
    tree_bytes: Option<usize>,
    incremental: Option<bool>,
    ambiguous: bool,
    cancelled: bool,
}

struct AnnotationGuard;
impl Drop for AnnotationGuard {
    fn drop(&mut self) {
        #[cfg(any(windows, target_os = "macos"))]
        crate::overlay::annotate(None, None);
    }
}

struct ForegroundGuard {
    active: bool,
    dismissal_ms: Option<f64>,
}
impl ForegroundGuard {
    fn activate(p: &dyn Platform) -> Self {
        p.ping_overlay(true);
        Self {
            active: true,
            dismissal_ms: None,
        }
    }
    fn finish(mut self, p: &dyn Platform) -> Option<f64> {
        if self.active {
            self.active = false;
            self.dismissal_ms = p.dismiss_overlay();
        }
        self.dismissal_ms
    }
}
impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            #[cfg(any(windows, target_os = "macos"))]
            {
                let _ = crate::overlay::dismiss_frame();
            }
        }
    }
}

pub struct ServerConfig {
    pub approve_tools: bool,
    pub policy_path: Option<PathBuf>,
    pub sandbox_mode: SandboxMode,
    pub workspace_root: Option<PathBuf>,
    pub store_path: Option<PathBuf>,
    pub permissions_path: Option<PathBuf>,
    pub interactive_confirm_card: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            approve_tools: false,
            policy_path: None,
            sandbox_mode: SandboxMode::Strict,
            workspace_root: None,
            store_path: None,
            permissions_path: None,
            interactive_confirm_card: false,
        }
    }
}

/// Interactive non-focus-stealing overlay `ConfirmCard` broker (falls back to `fallback` when
/// desktop overlay is disabled or headless).
pub struct OverlayConfirmBroker {
    #[cfg(windows)]
    permissions: Arc<PermissionManager>,
    pub fallback: Arc<dyn ApprovalBroker>,
}

impl ApprovalBroker for OverlayConfirmBroker {
    fn request_approval(&self, req: &ApprovalRequest) -> ApprovalOutcome {
        if req.risk == RiskClass::CredentialAccess {
            return ApprovalOutcome::Denied("credential access is denied by policy".into());
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            if crate::overlay::enabled() {
                // If fallback is AutoApproveNonOverwriteBroker (--approve-tools) and this is NOT
                // an overwrite or tainted action, let fallback approve without popping a card.
                if !req.is_overwrite && !req.tainted_hint {
                    let fb = self.fallback.request_approval(req);
                    if matches!(
                        fb,
                        ApprovalOutcome::ApprovedOnce | ApprovalOutcome::ApprovedTaskScope
                    ) {
                        return fb;
                    }
                }
                let now = fsutil::now_ms();
                let ttl_ms = req.expires_at_ms.saturating_sub(now).clamp(1_000, 120_000);
                #[cfg(windows)]
                let session = matches!(req.risk, RiskClass::DesktopWrite | RiskClass::BrowserWrite)
                    && !req.tainted_hint
                    && !req.is_overwrite
                    && self.permissions.mode()
                        != crate::permissions::UiPermissionMode::AlwaysAllowUi
                    && !crate::permissions::is_sensitive_ui_intent(&req.tool, &req.redacted_args);
                #[cfg(not(windows))]
                let session = false;
                let spec = crate::overlay::ConfirmCardSpec {
                    id: req.approval_id.clone(),
                    title: if session {
                        "Allow routine UI this session?".into()
                    } else {
                        format!("{} ({})", req.tool, req.risk.as_str())
                    },
                    action_summary: req.summary.clone(),
                    risk: req.risk.as_str().to_string(),
                    is_overwrite: req.is_overwrite,
                    tainted_hint: req.tainted_hint,
                    expires_ms: req.expires_at_ms,
                };
                return match crate::overlay::request_confirm_card_blocking(
                    spec,
                    Duration::from_millis(ttl_ms),
                ) {
                    crate::overlay::ConfirmCardDecision::Approve => {
                        #[cfg(windows)]
                        if session {
                            self.permissions.set_session_grant(true);
                            self.permissions.reload_from_disk();
                            if !self.permissions.session_ui_granted() {
                                return ApprovalOutcome::Cancelled;
                            }
                            return ApprovalOutcome::ApprovedTaskScope;
                        }
                        ApprovalOutcome::ApprovedOnce
                    }
                    crate::overlay::ConfirmCardDecision::Deny => {
                        ApprovalOutcome::Denied("denied via confirmation card".into())
                    }
                    crate::overlay::ConfirmCardDecision::Expired => ApprovalOutcome::TimedOut,
                };
            }
        }
        self.fallback.request_approval(req)
    }
}

/// Validate and load an optional JSON policy configuration file (never accepts `approve_tools` from MCP).
pub fn load_policy_config(
    path: Option<&Path>,
    approve_tools: bool,
    workspace_root: Option<&Path>,
) -> Result<PolicyConfig, String> {
    let mut cfg = PolicyConfig::default();
    if let Some(p) = path {
        let raw = std::fs::read_to_string(p)
            .map_err(|e| format!("read policy file {}: {e}", p.display()))?;
        let v: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("parse policy file {}: {e}", p.display()))?;
        let obj = v
            .as_object()
            .ok_or_else(|| format!("policy file {} must be a JSON object", p.display()))?;
        if let Some(roots) = obj.get("workspace_roots").and_then(Value::as_array) {
            cfg.workspace_roots = roots
                .iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect();
        }
        if let Some(denied) = obj.get("denied_paths").and_then(Value::as_array) {
            cfg.denied_paths = denied
                .iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect();
        }
        if let Some(b) = obj.get("allow_network").and_then(Value::as_bool) {
            cfg.allow_network = b;
        }
        if let Some(b) = obj.get("allow_file_urls").and_then(Value::as_bool) {
            cfg.allow_file_urls = b;
        }
        if let Some(b) = obj.get("allow_chrome_urls").and_then(Value::as_bool) {
            cfg.allow_chrome_urls = b;
        }
        if let Some(ttl) = obj.get("max_approval_ttl_ms").and_then(Value::as_u64) {
            cfg.max_approval_ttl_ms = ttl.clamp(1_000, 120_000);
        }
    }
    if let Some(ws) = workspace_root {
        let pb = ws.to_path_buf();
        if !cfg.workspace_roots.contains(&pb) {
            cfg.workspace_roots.push(pb);
        }
    }
    cfg.approve_tools = approve_tools;
    Ok(cfg)
}

/// Strictly allow loopback HTTP(S) endpoints (`127.0.0.1`, `::1`, `[::1]`) only.
pub fn validate_loopback_endpoint(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| {
            format!("endpoint must use http:// or https:// loopback URL, got '{trimmed}'")
        })?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains(' ') {
        return Err(format!("invalid endpoint authority '{trimmed}'"));
    }
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        let close = after_bracket
            .find(']')
            .ok_or_else(|| format!("unclosed IPv6 host in endpoint '{trimmed}'"))?;
        let ip = &after_bracket[..close];
        let trailing = &after_bracket[close + 1..];
        if !trailing.is_empty() {
            let port = trailing
                .strip_prefix(':')
                .ok_or_else(|| format!("invalid port in endpoint '{trimmed}'"))?;
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return Err(format!("invalid port in endpoint '{trimmed}'"));
            }
        }
        format!("[{ip}]")
    } else if authority == "::1" {
        "::1".to_string()
    } else if let Some((h, port)) = authority.rsplit_once(':') {
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("invalid port in endpoint '{trimmed}'"));
        }
        h.to_string()
    } else {
        authority.to_string()
    };
    if matches!(host.as_str(), "127.0.0.1" | "::1" | "[::1]") {
        Ok(())
    } else {
        Err(format!(
            "remote endpoint '{host}' rejected; MCP endpoint overrides accept loopback URLs only (127.0.0.1, ::1, [::1])"
        ))
    }
}

struct BridgeExecCmd {
    profile: ExecutorProfile,
    tool: String,
    args: Value,
    cancel: Option<CancelToken>,
    reply: mpsc::Sender<ExecutorOutput>,
}

struct ChannelExecutor {
    profile: ExecutorProfile,
    tx: Mutex<mpsc::Sender<BridgeExecCmd>>,
}

impl ChannelExecutor {
    fn send(&self, tool: &str, args: &Value, cancel: Option<&CancelToken>) -> ExecutorOutput {
        let (rtx, rrx) = mpsc::channel();
        let cmd = BridgeExecCmd {
            profile: self.profile,
            tool: tool.to_string(),
            args: args.clone(),
            cancel: cancel.cloned(),
            reply: rtx,
        };
        if self.tx.lock().map_or(true, |g| g.send(cmd).is_err()) {
            return ExecutorOutput {
                text: format!("executor channel closed for '{tool}'"),
                is_error: true,
                ..Default::default()
            };
        }
        rrx.recv().unwrap_or_else(|_| ExecutorOutput {
            text: format!("executor dropped reply for '{tool}'"),
            is_error: true,
            ..Default::default()
        })
    }
}

impl ComputerUseExecutor for ChannelExecutor {
    fn execute(&self, tool: &str, args: &Value, cancel: Option<&CancelToken>) -> ExecutorOutput {
        self.send(tool, args, cancel)
    }
}

impl BrowserUseExecutor for ChannelExecutor {
    fn execute(&self, tool: &str, args: &Value, cancel: Option<&CancelToken>) -> ExecutorOutput {
        self.send(tool, args, cancel)
    }
}

struct DirectTerminalExecutor {
    terminal: Arc<TerminalPool>,
    policy: Arc<PolicyEngine>,
    permissions: Arc<PermissionManager>,
    broker: Arc<dyn ApprovalBroker>,
    redactor: Arc<Redactor>,
    sandbox_mode: SandboxMode,
    workspace_root: Option<PathBuf>,
}

impl TerminalUseExecutor for DirectTerminalExecutor {
    fn execute(&self, _tool: &str, args: &Value, cancel: Option<&CancelToken>) -> ExecutorOutput {
        let inst_id = args
            .get("instruction_id")
            .or_else(|| args.get("task_id"))
            .and_then(Value::as_str);
        if let Err(e) = self.permissions.check_instruction_not_denied(inst_id) {
            return ExecutorOutput {
                text: self.redactor.redact_str(&e),
                is_error: true,
                ..Default::default()
            };
        }
        let cmd = args
            .get("command")
            .or_else(|| args.get("cmd"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let tainted = args
            .get("tainted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match self.policy.evaluate("terminal", args, tainted) {
            Decision::Allow => {}
            Decision::Deny(reason) => {
                return ExecutorOutput {
                    text: self
                        .redactor
                        .redact_str(&format!("denied by policy: {reason}")),
                    is_error: true,
                    ..Default::default()
                };
            }
            Decision::RequireApproval(risk) => {
                let req = self.policy.build_approval_request(
                    inst_id.unwrap_or("brain"),
                    "term-exec",
                    risk,
                    "terminal",
                    &format!("terminal: {cmd}"),
                    args,
                    risk == RiskClass::Overwrite,
                    tainted,
                );
                let out = self.broker.request_approval(&req);
                if matches!(out, ApprovalOutcome::Denied(_) | ApprovalOutcome::TimedOut) {
                    if let Some(iid) = inst_id {
                        self.permissions
                            .record_instruction_denial(iid, "terminal", out.as_str());
                    }
                }
                if let Err(e) = PolicyEngine::enforce_outcome(&req, &out) {
                    return ExecutorOutput {
                        text: self.redactor.redact_str(&e),
                        is_error: true,
                        ..Default::default()
                    };
                }
            }
        }
        let raw_ws = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .or_else(|| self.workspace_root.clone())
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let ws = match validate_workspace_root(&raw_ws) {
            Ok(w) => w,
            Err(e) => {
                return ExecutorOutput {
                    text: self.redactor.redact_str(&e),
                    is_error: true,
                    ..Default::default()
                };
            }
        };
        let allow_network = args
            .get("allow_network")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && self.policy.config().allow_network;
        let req = ExecRequest {
            key: TerminalKey {
                sandbox_mode: self.sandbox_mode,
                workspace_root: ws,
                allow_network,
            },
            command: cmd.to_string(),
            wait_ms: args.get("wait_ms").and_then(Value::as_u64),
            timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
            cancel: cancel.cloned(),
            redactor: Some(self.redactor.clone()),
        };
        match self.terminal.exec(&req) {
            Ok(res) => {
                let text = format!(
                    "status={} exit={:?} stdout={}\nstderr={}",
                    res.status.as_str(),
                    res.exit_code,
                    res.stdout,
                    res.stderr
                );
                ExecutorOutput {
                    text: self.redactor.redact_str(&text),
                    exit_code: res.exit_code,
                    is_error: matches!(
                        res.status,
                        ExecStatus::Failed | ExecStatus::TimedOut | ExecStatus::Cancelled
                    ) || res.exit_code.is_some_and(|c| c != 0),
                    dispatched: true,
                    ambiguous: matches!(res.status, ExecStatus::TimedOut | ExecStatus::Cancelled),
                    tainted: UntrustedContent::from_raw("terminal_stdout", &res.stdout).tainted,
                    ..Default::default()
                }
            }
            Err(e) => ExecutorOutput {
                text: self.redactor.redact_str(&e),
                is_error: true,
                ..Default::default()
            },
        }
    }
}

pub struct Server {
    p: Box<dyn Platform>,
    shots: Cache,
    browser: Browser,
    /// Bumped on every tree read; element tokens are "s<snap>:<index>" and only the latest is valid.
    snap: u64,
    snap_window: Option<(i64, String)>,
    last_trees: HashMap<i64, (String, String)>, // window_id -> (last_title, tree_text)
    prefetched_states: HashMap<i64, (Instant, String, String)>, // window_id -> (ts, title, state_text)
    intent_ctx: crate::intent::IntentContext,
    state_guard: StateGuard,
    last_tainted: HashMap<i64, bool>,
    recorder: WorkflowRecorder,
    store: Arc<SqliteStore>,
    memory: Arc<crate::memory::LocalMemory>,
    checkpoints: Arc<crate::verify::CheckpointStore>,
    terminal: Arc<TerminalPool>,
    tasks: Arc<TaskRegistry>,
    policy: Arc<PolicyEngine>,
    permissions: Arc<PermissionManager>,
    broker: Arc<dyn ApprovalBroker>,
    redactor: Arc<Redactor>,
    skills: Arc<SkillRegistry>,
    sandbox_mode: SandboxMode,
    workspace_root: Option<PathBuf>,
    active_browser_req: Option<ActiveRequestSlot>,
    active_task_id: Option<String>,
}

fn text(s: String) -> Value {
    json!({"content":[{"type":"text","text":s}]})
}

fn err(s: String) -> Value {
    json!({"content":[{"type":"text","text":s}],"isError":true})
}

fn arg_i(a: &Value, k: &str) -> Option<i64> {
    a.get(k).and_then(|v| v.as_i64())
}

fn is_token_str(t: &str) -> bool {
    t.trim().split_once(':').is_some_and(|(sid, _)| {
        sid.starts_with('s') && sid.len() > 1 && sid[1..].chars().all(|c| c.is_ascii_digit())
    })
}

fn arg_s<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str())
}

fn shot_opts(a: &Value) -> imaging::Opts {
    imaging::Opts {
        region: a.get("region").and_then(|r| r.as_array()).and_then(|r| {
            let g = |i: usize| r.get(i).and_then(|v| v.as_u64()).map(|v| v as usize);
            Some([g(0)?, g(1)?, g(2)?, g(3)?])
        }),
        max_dim: arg_i(a, "max_dim").unwrap_or(960) as usize,
        quality: arg_i(a, "quality").unwrap_or(55) as u8,
        max_age_ms: arg_i(a, "max_age_ms").unwrap_or(0) as u128,
        screen: arg_s(a, "mode") == Some("screen"),
    }
}

fn image(o: &imaging::Out) -> Value {
    json!({"type":"image","data":base64::engine::general_purpose::STANDARD.encode(&o.jpeg),"mimeType":"image/jpeg"})
}

impl Server {
    #[allow(dead_code)]
    pub fn new(p: Box<dyn Platform>) -> Self {
        Self::with_config(p, ServerConfig::default()).expect("default ServerConfig")
    }

    pub fn with_config(p: Box<dyn Platform>, cfg: ServerConfig) -> Result<Self, String> {
        let redactor = Arc::new(Redactor::from_env());
        let policy_cfg = load_policy_config(
            cfg.policy_path.as_deref(),
            cfg.approve_tools,
            cfg.workspace_root.as_deref(),
        )?;
        let policy = Arc::new(PolicyEngine::new(policy_cfg, (*redactor).clone()));
        let base_broker: Arc<dyn ApprovalBroker> = if cfg.approve_tools {
            Arc::new(AutoApproveNonOverwriteBroker)
        } else {
            Arc::new(DenyAllBroker)
        };
        let store_path = cfg
            .store_path
            .unwrap_or_else(|| crate::browser::data_dir().join("tasks.db"));
        let is_mem_store = store_path == Path::new(":memory:");
        let permissions = match cfg.permissions_path.as_deref() {
            Some(p) => Arc::new(PermissionManager::load_from(p)),
            None if is_mem_store => Arc::new(PermissionManager::in_memory(
                crate::permissions::UiPermissionMode::Unconfigured,
            )),
            None => Arc::new(PermissionManager::load_default()),
        };
        let broker: Arc<dyn ApprovalBroker> = if cfg.interactive_confirm_card {
            Arc::new(OverlayConfirmBroker {
                fallback: base_broker,
                #[cfg(windows)]
                permissions: permissions.clone(),
            })
        } else {
            base_broker
        };
        let store = if is_mem_store {
            Arc::new(SqliteStore::open_in_memory()?)
        } else {
            match SqliteStore::open(&store_path) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    if cfg!(test) {
                        Arc::new(SqliteStore::open_in_memory()?)
                    } else {
                        eprintln!(
                            "fastuse: warning: failed to open {} ({e}); using in-memory store",
                            store_path.display()
                        );
                        Arc::new(SqliteStore::open_in_memory()?)
                    }
                }
            }
        };
        let _ = store.recover_interrupted();
        let data_root = crate::browser::data_dir();
        let memory = if is_mem_store {
            Arc::new(crate::memory::LocalMemory::open_in_memory(
                redactor.clone(),
            )?)
        } else {
            Arc::new(
                crate::memory::LocalMemory::open(&data_root.join("memory.db"), redactor.clone())
                    .or_else(|_| crate::memory::LocalMemory::open_in_memory(redactor.clone()))?,
            )
        };
        let checkpoints = if is_mem_store {
            Arc::new(crate::verify::CheckpointStore::open_in_memory()?)
        } else {
            Arc::new(
                crate::verify::CheckpointStore::open(&data_root.join("checkpoints.db"))
                    .or_else(|_| crate::verify::CheckpointStore::open_in_memory())?,
            )
        };
        let terminal = Arc::new(TerminalPool::new(redactor.clone()));
        let tasks = Arc::new(TaskRegistry::default());
        let skills = Arc::new(SkillRegistry::load_default());
        let browser = Browser::with_redactor((*redactor).clone());
        Ok(Self {
            p,
            shots: Cache::default(),
            browser,
            snap: 0,
            snap_window: None,
            last_trees: HashMap::new(),
            prefetched_states: HashMap::new(),
            intent_ctx: crate::intent::IntentContext::default(),
            state_guard: StateGuard::default(),
            last_tainted: HashMap::new(),
            recorder: WorkflowRecorder::default(),
            store,
            memory,
            checkpoints,
            terminal,
            tasks,
            policy,
            permissions,
            broker,
            redactor,
            skills,
            sandbox_mode: cfg.sandbox_mode,
            workspace_root: cfg.workspace_root,
            active_browser_req: None,
            active_task_id: None,
        })
    }

    pub fn store(&self) -> Arc<SqliteStore> {
        self.store.clone()
    }

    pub fn terminal(&self) -> Arc<TerminalPool> {
        self.terminal.clone()
    }

    pub fn tasks(&self) -> Arc<TaskRegistry> {
        self.tasks.clone()
    }

    #[allow(dead_code)]
    pub fn policy(&self) -> Arc<PolicyEngine> {
        self.policy.clone()
    }

    pub fn permissions(&self) -> Arc<PermissionManager> {
        self.permissions.clone()
    }

    #[allow(dead_code)]
    pub fn broker(&self) -> Arc<dyn ApprovalBroker> {
        self.broker.clone()
    }

    pub fn redactor(&self) -> Arc<Redactor> {
        self.redactor.clone()
    }

    #[allow(dead_code)]
    pub fn sandbox_mode(&self) -> SandboxMode {
        self.sandbox_mode
    }

    #[allow(dead_code)]
    pub fn set_broker(&mut self, broker: Arc<dyn ApprovalBroker>) {
        self.broker = broker;
    }

    pub fn set_active_browser_req(&mut self, slot: Option<ActiveRequestSlot>) {
        self.active_browser_req = slot;
    }

    #[allow(dead_code)]
    pub fn browser_active_req_slot(&self) -> ActiveRequestSlot {
        self.browser.active_req_slot()
    }

    fn is_window_tainted(&self, window_id: i64) -> bool {
        self.last_tainted.get(&window_id).copied().unwrap_or(false)
    }

    fn authorize_step(
        &self,
        tool: &str,
        args: &Value,
        task_id: Option<&str>,
        step_id: &str,
        tainted_hint: bool,
    ) -> Result<(), String> {
        let inst_id = args
            .get("instruction_id")
            .and_then(Value::as_str)
            .or(task_id);
        self.permissions
            .check_instruction_not_denied(inst_id)
            .map_err(|e| self.redactor.redact_str(&e))?;
        self.permissions.reload_from_disk();

        match self.policy.evaluate(tool, args, tainted_hint) {
            Decision::Allow => Ok(()),
            Decision::Deny(reason) => Err(self
                .redactor
                .redact_str(&format!("denied by policy: {reason}"))),
            Decision::RequireApproval(risk) => {
                let is_ow = risk == RiskClass::Overwrite
                    || args
                        .get("overwrite")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                if self
                    .permissions
                    .allows_routine_ui(risk, tool, args, is_ow, tainted_hint)
                {
                    return Ok(());
                }
                let summary = format!(
                    "{tool} {}",
                    args.get("command")
                        .or_else(|| args.get("url"))
                        .or_else(|| args.get("target"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                );
                let req = self.policy.build_approval_request(
                    task_id.unwrap_or("mcp"),
                    step_id,
                    risk,
                    tool,
                    summary.trim(),
                    args,
                    is_ow,
                    tainted_hint,
                );
                let has_task = task_id
                    .and_then(|tid| self.store.get_task(tid).ok().flatten())
                    .is_some();
                if has_task {
                    let _ = self.store.insert_approval(&crate::store::ApprovalRecord {
                        approval_id: req.approval_id.clone(),
                        task_id: req.task_id.clone(),
                        step_id: Some(req.step_id.clone()),
                        risk: req.risk.as_str().into(),
                        tool: req.tool.clone(),
                        summary: req.summary.clone(),
                        redacted_args_json: req.redacted_args.to_string(),
                        is_overwrite: req.is_overwrite,
                        tainted_hint: req.tainted_hint,
                        outcome: None,
                        decided_by: None,
                        expires_at_ms: req.expires_at_ms,
                        created_at_ms: fsutil::now_ms(),
                        decided_at_ms: None,
                    });
                }
                let outcome = self.broker.request_approval(&req);
                if matches!(
                    outcome,
                    ApprovalOutcome::Denied(_) | ApprovalOutcome::TimedOut
                ) {
                    if let Some(iid) = inst_id {
                        self.permissions
                            .record_instruction_denial(iid, tool, outcome.as_str());
                    }
                }
                if has_task {
                    let _ = self.store.record_approval_outcome(
                        &req.approval_id,
                        outcome.as_str(),
                        "broker",
                        fsutil::now_ms(),
                    );
                }
                PolicyEngine::enforce_outcome(&req, &outcome)
                    .map_err(|e| self.redactor.redact_str(&e))
            }
        }
    }

    fn policy_tool_for_browser_step(step: &Value) -> &'static str {
        match step.get("tool").and_then(Value::as_str).unwrap_or("") {
            "navigate" | "new_tab" => "browser_navigate",
            "extract" | "wait" => "browser_state",
            _ => "browser_act",
        }
    }

    fn browser_act_gated(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Result<(String, BrowserCallMeta), String> {
        let policy = self.policy.clone();
        let permissions = self.permissions.clone();
        let broker = self.broker.clone();
        let redactor = self.redactor.clone();
        let store = self.store.clone();
        let task_id = a
            .get("task_id")
            .and_then(Value::as_str)
            .or(self.active_task_id.as_deref())
            .map(String::from);
        let inst_id = a
            .get("instruction_id")
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| task_id.clone());
        permissions
            .check_instruction_not_denied(inst_id.as_deref())
            .map_err(|e| redactor.redact_str(&e))?;
        permissions.reload_from_disk();
        let active_req = self.active_browser_req.clone();
        let mut step_idx = 0usize;
        self.browser
            .act_with_gate(a, cancel, progress, active_req.as_ref(), |step, tainted| {
                step_idx += 1;
                permissions
                    .check_instruction_not_denied(inst_id.as_deref())
                    .map_err(|e| redactor.redact_str(&e))?;
                let ptool = Self::policy_tool_for_browser_step(step);
                let step_id = format!("b-step-{step_idx}");
                match policy.evaluate(ptool, step, tainted) {
                    Decision::Allow => Ok(()),
                    Decision::Deny(reason) => {
                        Err(redactor.redact_str(&format!("denied by policy: {reason}")))
                    }
                    Decision::RequireApproval(risk) => {
                        let is_ow = risk == RiskClass::Overwrite
                            || step
                                .get("overwrite")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                        if permissions.allows_routine_ui(risk, ptool, step, is_ow, tainted) {
                            return Ok(());
                        }
                        let summary = format!(
                            "browser {} {}",
                            step.get("tool").and_then(Value::as_str).unwrap_or("step"),
                            step.get("url")
                                .or_else(|| step.get("target"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                        );
                        #[cfg(windows)]
                        let summary = if step["tool"] == "close_tab" {
                            format!("Close FastUse tab {}", step.get("tab").unwrap_or(&a["tab"]))
                        } else {
                            summary
                        };
                        let req = policy.build_approval_request(
                            task_id.as_deref().unwrap_or("mcp"),
                            &step_id,
                            risk,
                            ptool,
                            summary.trim(),
                            step,
                            is_ow,
                            tainted,
                        );
                        let has_task = task_id
                            .as_deref()
                            .and_then(|tid| store.get_task(tid).ok().flatten())
                            .is_some();
                        if has_task {
                            let _ = store.insert_approval(&crate::store::ApprovalRecord {
                                approval_id: req.approval_id.clone(),
                                task_id: req.task_id.clone(),
                                step_id: Some(req.step_id.clone()),
                                risk: req.risk.as_str().into(),
                                tool: req.tool.clone(),
                                summary: req.summary.clone(),
                                redacted_args_json: req.redacted_args.to_string(),
                                is_overwrite: req.is_overwrite,
                                tainted_hint: req.tainted_hint,
                                outcome: None,
                                decided_by: None,
                                expires_at_ms: req.expires_at_ms,
                                created_at_ms: fsutil::now_ms(),
                                decided_at_ms: None,
                            });
                        }
                        let outcome = broker.request_approval(&req);
                        if matches!(
                            outcome,
                            ApprovalOutcome::Denied(_) | ApprovalOutcome::TimedOut
                        ) {
                            if let Some(ref iid) = inst_id {
                                permissions.record_instruction_denial(iid, ptool, outcome.as_str());
                            }
                        }
                        if has_task {
                            let _ = store.record_approval_outcome(
                                &req.approval_id,
                                outcome.as_str(),
                                "broker",
                                fsutil::now_ms(),
                            );
                        }
                        PolicyEngine::enforce_outcome(&req, &outcome)
                            .map_err(|e| redactor.redact_str(&e))
                    }
                }
            })
    }

    pub fn platform_name(&self) -> &'static str {
        self.p.name()
    }

    pub fn doctor(&self) -> String {
        self.p.doctor()
    }

    #[cfg_attr(not(feature = "runner"), allow(dead_code))]
    pub fn window_context_hint(&self) -> String {
        let ws = self.p.list_windows();
        let titles: Vec<String> = ws
            .into_iter()
            .filter(|w| !w.minimized && !w.title.trim().is_empty())
            .take(8)
            .map(|w| format!("\"{}\"", w.title.chars().take(40).collect::<String>()))
            .collect();
        if titles.is_empty() {
            String::new()
        } else {
            format!("Open windows: {}", titles.join(", "))
        }
    }

    pub fn resolve_window_public(&self, a: &Value) -> Result<WindowInfo, String> {
        self.resolve(a)
    }

    pub fn desktop_state_public(&mut self, a: &Value) -> Result<String, String> {
        let w = self.resolve(a)?;
        let mut st = CallStats::default();
        self.state_text(&w, a, &mut st)
    }

    pub fn desktop_act_stage(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Result<String, String> {
        let mut st = CallStats::default();
        self.run_steps(a, cancel, progress, &mut st, Instant::now())
    }

    pub fn extract_desktop_target(&mut self, base: &Value, target: &str) -> Result<String, String> {
        let w = self.resolve(base)?;
        self.read(&w, 250, 25)?;
        let idx = self.p.resolve_target(target)?;
        Ok(self.p.element_value(idx).unwrap_or_default())
    }

    pub fn browser_act_stage(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Result<(String, BrowserCallMeta), String> {
        self.browser_act_gated(a, cancel, progress)
    }

    pub fn browser_state_stage(&mut self, a: &Value) -> Result<(String, BrowserCallMeta), String> {
        self.browser.state_with_meta(a)
    }

    fn resolve(&self, a: &Value) -> Result<WindowInfo, String> {
        let q = WindowQuery {
            title: arg_s(a, "window").map(String::from),
            id: arg_i(a, "window_id"),
            pid: arg_i(a, "pid").map(|p| p as u32),
        };
        self.p.find_window(&q).ok_or_else(|| match &q.title {
            Some(t) => format!("no window title contains '{}'", t.to_lowercase()),
            None => "window not found (pass window or window_id from list_windows)".to_string(),
        })
    }

    /// Read the tree and start a new snapshot + per-window `state_id` (`d-w{wid}-s{seq}`).
    fn read(
        &mut self,
        w: &WindowInfo,
        max_elements: usize,
        max_depth: usize,
    ) -> Result<(TreeRead, String, String), String> {
        if let Some((prev_id, prev_title)) = &self.snap_window {
            if *prev_id == w.id && *prev_title != w.title {
                self.p.invalidate_cache(w.id);
            }
        }
        let r = self.p.read_tree(w, max_elements, max_depth)?;
        self.snap += 1;
        self.snap_window = Some((w.id, w.title.clone()));
        let state_id = self
            .state_guard
            .issue(TargetKey::DesktopWindow(w.id), Some(&w.title));
        let tainted = UntrustedContent::from_raw("desktop_ax", &r.text).tainted;
        self.last_tainted.insert(w.id, tainted);
        Ok((r, format!("s{:08}", self.snap), state_id))
    }

    /// "sNNNNNNNN:N" -> element index, only for the latest snapshot and unchanged window.
    fn tok_index(&mut self, tok: &str) -> Result<usize, String> {
        let (sid, idx) = tok
            .split_once(':')
            .ok_or("bad element_token (expected sNNNNNNNN:N)")?;
        if sid != format!("s{:08}", self.snap) {
            return Err(format!(
                "stale element_token {tok}: latest snapshot is s{:08}; call get_window_state again",
                self.snap
            ));
        }
        if let Some((wid, ref title)) = self.snap_window {
            if let Some(cur) = self.p.find_window(&WindowQuery {
                id: Some(wid),
                ..Default::default()
            }) {
                if &cur.title != title {
                    self.p.invalidate_cache(wid);
                    return Err(format!(
                        "stale element_token {tok}: window navigated/changed title from '{}' to '{}'; call get_window_state again",
                        title, cur.title
                    ));
                }
            } else {
                return Err(format!(
                    "stale element_token {tok}: target window closed; call list_windows"
                ));
            }
        }
        let i: usize = idx.parse().map_err(|_| "bad element index")?;
        if i >= self.p.element_count() {
            return Err(format!("no element [{i}] in snapshot"));
        }
        Ok(i)
    }

    fn state_text(
        &mut self,
        w: &WindowInfo,
        a: &Value,
        stats: &mut CallStats,
    ) -> Result<String, String> {
        let max_el = arg_i(a, "max_elements").unwrap_or(60) as usize;
        let max_depth = arg_i(a, "max_depth").unwrap_or(12) as usize;
        let details = a.get("details").and_then(|v| v.as_bool()).unwrap_or(false);
        let diff = a.get("diff").and_then(|v| v.as_bool()).unwrap_or(false);
        let filter = arg_s(a, "filter");
        let max_age_ms = arg_i(a, "max_age_ms").unwrap_or(0);
        if max_age_ms > 0 && !details && !diff && filter.is_none() {
            if let Some((ts, cached_title, cached_out)) = self.prefetched_states.get(&w.id) {
                if cached_title == &w.title
                    && ts.elapsed().as_millis() <= max_age_ms.clamp(1, 5_000) as u128
                {
                    stats.tree_build_ms = Some(0.05);
                    stats.tree_bytes = Some(cached_out.len());
                    stats.incremental = Some(true);
                    return Ok(cached_out.clone());
                }
            }
        }
        let (r, sid, state_id) = self.read(w, max_el, max_depth)?;
        let compact = crate::platform::format_tree_compact(&r.text, details, filter);
        let prev = if diff {
            self.last_trees
                .get(&w.id)
                .filter(|(t, _)| t == &w.title)
                .map(|(_, tree)| tree.clone())
        } else {
            None
        };
        if filter.is_none() {
            let cache_base = if details {
                crate::platform::format_tree_compact(&r.text, false, None)
            } else {
                compact.clone()
            };
            self.last_trees.insert(w.id, (w.title.clone(), cache_base));
        }
        let body = match prev {
            Some(ref p) => {
                let cmp = if details {
                    crate::platform::format_tree_compact(&r.text, false, filter)
                } else {
                    compact.clone()
                };
                crate::platform::diff_tree(p, &cmp)
            }
            None => compact,
        };
        let out = if details {
            format!(
                "window_id={} pid={} elements={} snapshot_id={} state_id={}{}\ntiming_ms: uia_build={:.1} walk={:.1} incremental={} reused={}\nelement_token for row [N] = {}:N\n\n{}",
                w.id,
                w.pid,
                r.count,
                sid,
                state_id,
                if r.truncated { " truncated=true" } else { "" },
                r.build_us as f64 / 1000.0,
                r.walk_us as f64 / 1000.0,
                r.incremental,
                r.reused_nodes,
                sid,
                body
            )
        } else {
            format!(
                "window_id={} pid={} snapshot={} state_id={} elements={}{} ({:.1}ms{})\n{}",
                w.id,
                w.pid,
                sid,
                state_id,
                r.count,
                if r.truncated { " truncated=true" } else { "" },
                (r.build_us + r.walk_us) as f64 / 1000.0,
                if r.incremental { ", incr" } else { "" },
                body
            )
        };
        stats.tree_build_ms = Some((r.build_us + r.walk_us) as f64 / 1000.0);
        stats.tree_bytes = Some(out.len());
        stats.incremental = Some(r.incremental);
        if !details && !diff && filter.is_none() {
            self.prefetched_states
                .insert(w.id, (Instant::now(), w.title.clone(), out.clone()));
        }
        Ok(out)
    }

    fn resolve_target_with_fallbacks(&self, a: &Value) -> Result<usize, String> {
        if let Some(t) = arg_s(a, "target").map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(i) = self.p.resolve_target(t) {
                return Ok(i);
            }
        }
        if let Some(sels) = a.get("selectors").and_then(|v| v.as_array()) {
            for cand in sels {
                let val = cand
                    .get("value")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if !val.is_empty() {
                    if let Ok(i) = self.p.resolve_target(val) {
                        return Ok(i);
                    }
                }
            }
        }
        let desc = arg_s(a, "target")
            .or_else(|| {
                a.get("selectors")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|c| c.get("value"))
                    .and_then(|v| v.as_str())
            })
            .unwrap_or("?");
        Err(format!("no element matches target '{desc}'"))
    }

    fn desktop_sleep_checked(
        &self,
        dur: Duration,
        cancel: Option<&CancelToken>,
        takeover: Option<&TakeoverSnapshot>,
    ) -> Result<(), String> {
        let step = Duration::from_millis(20);
        let deadline = Instant::now() + dur;
        loop {
            if let Some(c) = cancel {
                c.check()?;
            }
            if let Some(snap) = takeover {
                if let Some(reason) = self.p.check_takeover(snap, true) {
                    if let Some(c) = cancel {
                        c.cancel(&reason);
                    }
                    return Err(reason);
                }
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(());
            };
            let chunk = rem.min(step);
            if let Some(c) = cancel {
                c.sleep_or_cancel(chunk)?;
            } else {
                std::thread::sleep(chunk);
            }
        }
    }

    /// Action tools. Returns `(one_line_summary, dispatched)`.
    #[allow(clippy::too_many_arguments)]
    fn act_inner(
        &mut self,
        name: &str,
        a: &Value,
        cancel: Option<&CancelToken>,
        mut takeover: Option<&mut TakeoverSnapshot>,
        manage_fg_frame: bool,
        stats: &mut CallStats,
        call_t0: Instant,
    ) -> Result<(String, bool), String> {
        if let Some(c) = cancel {
            c.check()?;
        }
        // Post-expansion policy/approval gate before every desktop action (skipping non-mutating `wait`).
        if name != "wait" {
            let wid = arg_i(a, "window_id").unwrap_or(0);
            let tainted = self.is_window_tainted(wid);
            let task_id = arg_s(a, "task_id").or(self.active_task_id.as_deref());
            self.authorize_step("act", a, task_id, &format!("d-{name}"), tainted)?;
            #[cfg(windows)]
            if let Some(c) = cancel {
                c.check()?;
            }
        }
        let fg = arg_s(a, "delivery_mode") == Some("foreground");
        let caps = self.p.capabilities();
        if (fg || name == "hotkey") && !caps.foreground_input {
            return Err(format!(
                "foreground input is not available on {} in this session",
                self.p.name()
            ));
        }
        if !fg
            && name != "hotkey"
            && name != "set_value"
            && name != "wait"
            && !caps.background_input
        {
            return Err(
                "background input is not available here; retry with delivery_mode:\"foreground\""
                    .into(),
            );
        }

        let has_selectors = a
            .get("selectors")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| !arr.is_empty());
        let patched;
        let a = match (arg_s(a, "target"), arg_s(a, "element_token")) {
            (Some(t), None) => {
                let t = t.trim();
                let tok = if is_token_str(t) {
                    self.tok_index(t)?;
                    Some(t.to_string())
                } else {
                    None
                };
                let tok_or_ocr = match tok {
                    Some(tok) => Ok(tok),
                    None => {
                        let resolved = match self.resolve_target_with_fallbacks(a) {
                            Ok(i) => Ok(i),
                            Err(_) => {
                                let is_opt =
                                    a.get("optional").and_then(|v| v.as_bool()).unwrap_or(false)
                                        || a.get("if_present")
                                            .and_then(|v| v.as_bool())
                                            .unwrap_or(false);
                                let limit = arg_i(a, "timeout_ms")
                                    .or_else(|| arg_i(a, "timeout"))
                                    .unwrap_or(if is_opt { 600 } else { 2000 })
                                    .clamp(100, 10000)
                                    as u64;
                                let wait_t0 = Instant::now();
                                loop {
                                    if let Ok(w) = self.resolve(a) {
                                        let _ = self.read(&w, 250, 25);
                                    }
                                    if let Ok(found) = self.resolve_target_with_fallbacks(a) {
                                        break Ok(found);
                                    }
                                    if wait_t0.elapsed().as_millis() as u64 >= limit {
                                        break self.resolve_target_with_fallbacks(a);
                                    }
                                    let snap_ref = takeover.as_deref();
                                    self.desktop_sleep_checked(
                                        Duration::from_millis(80),
                                        cancel,
                                        snap_ref,
                                    )?;
                                }
                            }
                        };
                        match resolved {
                            Ok(i) => Ok(format!("s{:08}:{}", self.snap, i)),
                            Err(uia_err) => {
                                // Layer 3: Automatic local native OCR bounding-box fallback for click steps
                                // when semantic UIA nodes are absent (custom canvas / Electron / GPU UI).
                                let allow_ocr =
                                    matches!(name, "click" | "double_click" | "right_click")
                                        && a.get("ocr_fallback")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(true);
                                if allow_ocr {
                                    if let Ok(w) = self.resolve(a) {
                                        if let Ok(((cx, cy), ocr_rc)) =
                                            self.p.resolve_ocr_target(&w, t)
                                        {
                                            if a.get("annotate")
                                                .and_then(Value::as_bool)
                                                .unwrap_or(false)
                                            {
                                                self.p.annotate_target(
                                                    Some(ocr_rc),
                                                    Some(format!("OCR:{t}")),
                                                );
                                            }
                                            Err((cx - w.rect.left, cy - w.rect.top))
                                        } else {
                                            return Err(uia_err);
                                        }
                                    } else {
                                        return Err(uia_err);
                                    }
                                } else {
                                    return Err(uia_err);
                                }
                            }
                        }
                    }
                };
                let mut v = a.clone();
                match tok_or_ocr {
                    Ok(tok) => {
                        v["element_token"] = json!(tok);
                    }
                    Err((local_x, local_y)) => {
                        if let Some(obj) = v.as_object_mut() {
                            obj.remove("target");
                        }
                        v["x"] = json!(local_x);
                        v["y"] = json!(local_y);
                    }
                }
                patched = v;
                &patched
            }
            (None, None) if has_selectors => {
                let i = self.resolve_target_with_fallbacks(a)?;
                let mut v = a.clone();
                v["element_token"] = json!(format!("s{:08}:{}", self.snap, i));
                patched = v;
                &patched
            }
            _ => a,
        };

        let show_ann = a.get("annotate").and_then(|v| v.as_bool()).unwrap_or(false);
        let _ann_guard = if show_ann {
            Some(AnnotationGuard)
        } else {
            None
        };
        let mark_injected = |stats: &mut CallStats| {
            if stats.first_injected_ms.is_none() {
                stats.first_injected_ms = Some(call_t0.elapsed().as_secs_f64() * 1000.0);
            }
        };

        match name {
            "click" | "double_click" | "right_click" => {
                let kind = match name {
                    "double_click" => ClickKind::Double,
                    "right_click" => ClickKind::Right,
                    _ => ClickKind::Single,
                };
                if let Some(tok) = arg_s(a, "element_token") {
                    let i = self.tok_index(tok)?;
                    if show_ann {
                        self.p
                            .annotate_target(self.p.element_rect(i), Some(name.into()));
                    }
                    let center = self.p.element_center(i);
                    if let Some((cx, cy)) = center {
                        self.p.move_cursor(cx, cy, true);
                    }
                    if fg || kind != ClickKind::Single {
                        if let (Some((cx, cy)), Ok(w)) = (center, self.resolve(a)) {
                            if cx > -30000 && cy > -30000 {
                                mark_injected(stats);
                                let how = self.with_input(
                                    fg && manage_fg_frame,
                                    &mut stats.dismissal_ms,
                                    |p| {
                                        p.click_point(
                                            &w,
                                            cx - w.rect.left,
                                            cy - w.rect.top,
                                            kind,
                                            fg,
                                        )
                                    },
                                )?;
                                if fg {
                                    if let Some(ref mut s) = takeover {
                                        self.p.mark_self_input(s);
                                    }
                                }
                                return Ok((format!("{name} {tok} via {how}"), true));
                            }
                        }
                    }
                    mark_injected(stats);
                    let how = self.p.click_element(i)?;
                    return Ok((format!("{name} {tok} via {how}"), true));
                }
                let (Some(x), Some(y)) = (arg_i(a, "x"), arg_i(a, "y")) else {
                    return Err("pass element_token, or x and y (window-local pixels)".into());
                };
                let w = self.resolve(a)?;
                self.p
                    .move_cursor(w.rect.left + x as i32, w.rect.top + y as i32, true);
                mark_injected(stats);
                let how = self.with_input(fg && manage_fg_frame, &mut stats.dismissal_ms, |p| {
                    p.click_point(&w, x as i32, y as i32, kind, fg)
                })?;
                if fg {
                    if let Some(ref mut s) = takeover {
                        self.p.mark_self_input(s);
                    }
                }
                Ok((format!("{name} ({x},{y}) via {how}"), true))
            }
            "set_value" => {
                let tok = arg_s(a, "element_token").ok_or("set_value needs element_token")?;
                let v = arg_s(a, "value").ok_or("set_value needs value")?;
                let i = self.tok_index(tok)?;
                if show_ann {
                    self.p
                        .annotate_target(self.p.element_rect(i), Some("set_value".into()));
                }
                if let Some((cx, cy)) = self.p.element_center(i) {
                    self.p.move_cursor(cx, cy, false);
                }
                mark_injected(stats);
                self.p.set_value(i, v)?;
                Ok((
                    format!("set_value {tok} ({} chars)", v.chars().count()),
                    true,
                ))
            }
            "type_text" => {
                let t = arg_s(a, "text").ok_or("type_text needs text")?;
                let el = match arg_s(a, "element_token") {
                    Some(tok) => {
                        let i = self.tok_index(tok)?;
                        if show_ann {
                            self.p
                                .annotate_target(self.p.element_rect(i), Some("type_text".into()));
                        }
                        if let Some((cx, cy)) = self.p.element_center(i) {
                            self.p.move_cursor(cx, cy, false);
                        }
                        Some(i)
                    }
                    None => None,
                };
                let w = self.resolve(a).ok();
                if el.is_none() {
                    if let Some(w) = w.as_ref() {
                        self.show_agent(w);
                    }
                }
                mark_injected(stats);
                let out = self.with_input(fg && manage_fg_frame, &mut stats.dismissal_ms, |p| {
                    p.type_text(w.as_ref(), el, t, fg)
                })?;
                if fg {
                    if let Some(ref mut s) = takeover {
                        self.p.mark_self_input(s);
                    }
                }
                Ok((out, true))
            }
            "press_key" => {
                let k = arg_s(a, "key").ok_or("press_key needs key")?;
                let w = self.resolve(a)?;
                self.show_agent(&w);
                mark_injected(stats);
                Ok((self.p.press_key(&w, k)?, true))
            }
            "hotkey" => {
                let k = arg_s(a, "keys").ok_or("hotkey needs keys, e.g. \"ctrl+a\"")?;
                let w = self.resolve(a)?;
                self.show_agent(&w);
                mark_injected(stats);
                let out = self.with_input(manage_fg_frame, &mut stats.dismissal_ms, |p| {
                    p.hotkey(&w, k)
                })?;
                if let Some(ref mut s) = takeover {
                    self.p.mark_self_input(s);
                }
                Ok((out, true))
            }
            "scroll" => {
                let dir = arg_s(a, "direction").unwrap_or("down");
                let amt = arg_i(a, "amount").unwrap_or(3) as i32;
                let region = arg_s(a, "region");
                let el = match arg_s(a, "element_token") {
                    Some(tok) => {
                        let i = self.tok_index(tok)?;
                        if let Some((cx, cy)) = self.p.element_center(i) {
                            self.p.move_cursor(cx, cy, false);
                        }
                        Some(i)
                    }
                    None => None,
                };
                let w = self.resolve(a)?;
                if el.is_none() {
                    if let Some(reg) = region.filter(|r| !r.trim().is_empty() && *r != "active") {
                        mark_injected(stats);
                        return Ok((self.p.scroll_region(&w, reg, dir, amt)?, true));
                    }
                    self.show_agent(&w);
                }
                mark_injected(stats);
                Ok((self.p.scroll(&w, el, dir, amt)?, true))
            }
            "wait" => {
                if let Some(want) = arg_s(a, "text") {
                    let w = self.resolve(a)?;
                    let limit = arg_i(a, "timeout_ms")
                        .or_else(|| arg_i(a, "timeout"))
                        .unwrap_or(5000)
                        .clamp(100, 15000) as u64;
                    let t0 = Instant::now();
                    let want_lc = want.to_lowercase();
                    loop {
                        let (r, _, _) = self.read(&w, 250, 25)?;
                        if r.text.to_lowercase().contains(&want_lc) {
                            return Ok((
                                format!(
                                    "waited for text \"{want}\" ({:.0} ms)",
                                    t0.elapsed().as_secs_f64() * 1000.0
                                ),
                                false,
                            ));
                        }
                        if t0.elapsed().as_millis() as u64 >= limit {
                            return Err(format!(
                                "text \"{want}\" did not appear within {limit} ms"
                            ));
                        }
                        self.desktop_sleep_checked(
                            Duration::from_millis(80),
                            cancel,
                            takeover.as_deref(),
                        )?;
                    }
                }
                let ms = arg_i(a, "ms").unwrap_or(500).clamp(0, 10000) as u64;
                self.desktop_sleep_checked(Duration::from_millis(ms), cancel, takeover.as_deref())?;
                Ok((format!("waited {ms} ms"), false))
            }
            _ => Err(format!("unknown tool {name}")),
        }
    }

    fn verify_desktop_step(&mut self, w: &WindowInfo, step: &Value) -> Result<(), String> {
        let Some(v) = step.get("verify").filter(|x| x.is_object()) else {
            return Ok(());
        };
        let (r, _, _) = self.read(w, 250, 25)?;
        if let Some(want) = v.get("expect_text").and_then(|x| x.as_str()) {
            if !r.text.contains(want) {
                return Err(format!("post-action verification missing '{want}'"));
            }
        }
        if let Some(want_val) = v.get("expect_value").and_then(|x| x.as_str()) {
            if let Some(t) = arg_s(step, "target") {
                if let Ok(idx) = self.p.resolve_target(t) {
                    let cur = self.p.element_value(idx).unwrap_or_default();
                    if cur != want_val {
                        return Err(format!("expected value '{want_val}' but got '{cur}'"));
                    }
                }
            }
        }
        Ok(())
    }

    fn record_desktop_step_if_active(&mut self, step: &Value) {
        if !self.recorder.active {
            return;
        }
        let mut sels = Vec::new();
        if let Some(t) = arg_s(step, "target").or_else(|| arg_s(step, "element_token")) {
            if self.p.resolve_target(t).is_ok() {
                sels.push(json!({"type": "role_name", "value": t}));
            } else {
                sels.push(json!({"type": "name", "value": t}));
            }
        }
        let redacted = self.redactor.redact_step_for_recording(step);
        self.recorder.push_verified(redacted, &sels);
    }

    fn run_steps(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
        stats: &mut CallStats,
        call_t0: Instant,
    ) -> Result<String, String> {
        let pb = crate::playbook::resolve_playbook(a)?;
        let t0 = Instant::now();
        let mut tw = self.resolve(a)?;
        if let Some(sid) = arg_s(a, "state_id") {
            self.state_guard
                .check_state_id(TargetKey::DesktopWindow(tw.id), sid)
                .map_err(|e| format!("{e}; call get_window_state again"))?;
        }
        let wf_name = arg_s(a, "macro_name").unwrap_or("act").to_string();
        let ledger_id = arg_s(a, "idempotency_key")
            .or_else(|| arg_s(a, "task_id"))
            .map(|k| format!("wf-{wf_name}-{k}"));
        let task_id_opt = arg_s(a, "task_id")
            .or(self.active_task_id.as_deref())
            .map(String::from);
        self.show_agent(&tw);
        let batch_annotations = a
            .get("annotations")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let _batch_ann_guard = if batch_annotations {
            Some(AnnotationGuard)
        } else {
            None
        };

        let has_fg_steps = pb.batches.iter().flat_map(|b| b.iter()).any(|s| {
            arg_s(s, "delivery_mode") == Some("foreground") || arg_s(s, "tool") == Some("hotkey")
        });
        stats.mode = if has_fg_steps {
            "foreground"
        } else {
            "background"
        }
        .into();

        // Only raise & display the foreground frame when foreground input will actually happen.
        let fg_guard = if has_fg_steps {
            Some(ForegroundGuard::activate(self.p.as_ref()))
        } else {
            None
        };

        if tw.minimized && has_fg_steps {
            let _ = self.p.type_text(Some(&tw), None, "", true);
            if let Ok(restored) = self.resolve(&json!({"window_id": tw.id})) {
                tw = restored;
            }
        }

        let mut takeover = if has_fg_steps {
            Some(self.p.takeover_snapshot(None))
        } else {
            None
        };

        if pb.batches.iter().flat_map(|b| b.iter()).any(|s| {
            arg_s(s, "target").is_some_and(|t| !is_token_str(t)) || s.get("selectors").is_some()
        }) {
            self.read(&tw, 250, 25)?;
        }

        let mut log = String::new();
        if let Some(ref m) = pb.macro_note {
            log += &format!("macro: {m}\n");
        }
        let total_batches = pb.batches.len();
        let is_multi = total_batches > 1;
        let mut any_failed = false;
        let mut items_ok = 0usize;
        let mut total_steps = 0usize;
        let mut last_ledger: Option<WorkflowLedger> = None;

        for (b_idx, steps) in pb.batches.iter().enumerate() {
            total_steps += steps.len();
            let mut ledger = WorkflowLedger::new(steps.len());
            let mut item_failed = false;
            if is_multi {
                let label = pb.item_labels.get(b_idx).map(|s| s.as_str()).unwrap_or("");
                log += &format!("[item {}/{} ({})]\n", b_idx + 1, total_batches, label);
            }
            for (i, s) in steps.iter().enumerate() {
                if let Some(c) = cancel {
                    if let Err(reason) = c.check() {
                        stats.cancelled = true;
                        log += &format!("{}. CANCELLED: {reason}\n", i + 1);
                        any_failed = true;
                        item_failed = true;
                        break;
                    }
                }
                if let Some(ref snap) = takeover {
                    if let Some(reason) = self.p.check_takeover(snap, true) {
                        if let Some(c) = cancel {
                            c.cancel(&reason);
                        }
                        stats.cancelled = true;
                        log += &format!("{}. CANCELLED: {reason}\n", i + 1);
                        any_failed = true;
                        item_failed = true;
                        break;
                    }
                }

                let tool = arg_s(s, "tool").ok_or_else(|| format!("step {} has no tool", i + 1))?;
                let is_opt = s.get("optional").and_then(|v| v.as_bool()).unwrap_or(false)
                    || s.get("if_present")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                let side_fx = is_side_effect_tool(tool);
                if !ledger.safe_to_replay(i, side_fx) {
                    stats.ambiguous = true;
                    log += &format!("{}. AMBIGUOUS {tool}: refusing replay to preserve exactly-once side effects\n", i + 1);
                    item_failed = true;
                    any_failed = true;
                    break;
                }

                emit_progress(
                    progress,
                    ProgressEvent {
                        step: i + 1,
                        total: steps.len(),
                        tool: tool.to_string(),
                        phase: "acting".into(),
                        detail: arg_s(s, "target").unwrap_or("").to_string(),
                        surface: "desktop".into(),
                    },
                );

                let mut args = s.clone();
                if let Some(o) = args.as_object_mut() {
                    o.remove("tool");
                    if let Some(Value::Object(inner)) = o.remove("args") {
                        o.extend(inner);
                    }
                }
                if batch_annotations && args.get("annotate").is_none() {
                    args["annotate"] = json!(true);
                }
                if args.get("instruction_id").is_none() {
                    if let Some(iid) = arg_s(a, "instruction_id") {
                        args["instruction_id"] = json!(iid);
                    }
                }
                if args.get("task_id").is_none() {
                    if let Some(ref tid) = task_id_opt {
                        args["task_id"] = json!(tid);
                    }
                }
                args["window_id"] = json!(tw.id);

                let indent = if is_multi { "  " } else { "" };
                match self.act_inner(
                    tool,
                    &args,
                    cancel,
                    takeover.as_mut(),
                    false,
                    stats,
                    call_t0,
                ) {
                    Ok((m, dispatched)) => {
                        if dispatched {
                            ledger.mark_dispatched(i);
                            if fg_step(&args, tool) {
                                if let Some(ref mut snap) = takeover {
                                    // Track expected foreground window once a foreground step raised it.
                                    snap.fg_window = Some(tw.id as isize);
                                    self.p.mark_self_input(snap);
                                }
                            }
                        }
                        if let Err(ve) = self.verify_desktop_step(&tw, s) {
                            if dispatched {
                                ledger.mark_ambiguous(i);
                                stats.ambiguous = true;
                                log += &format!(
                                    "{indent}{}. AMBIGUOUS {tool}: {ve} (never replayed)\n",
                                    i + 1
                                );
                            } else {
                                log += &format!("{indent}{}. FAILED {tool}: {ve}\n", i + 1);
                            }
                            item_failed = true;
                            any_failed = true;
                            break;
                        }
                        ledger.mark_verified(i);
                        self.record_desktop_step_if_active(s);
                        log += &format!("{indent}{}. ok: {m}\n", i + 1);
                    }
                    Err(e) if is_opt && !e.contains("cancelled") => {
                        ledger.mark_skipped(i);
                        log += &format!("{indent}{}. ok (skipped optional {tool}): {e}\n", i + 1);
                    }
                    Err(e) => {
                        if e.contains("cancelled") {
                            stats.cancelled = true;
                        } else {
                            ledger.mark_lookup_failed(i);
                        }
                        log += &format!("{indent}{}. FAILED {tool}: {e}\n", i + 1);
                        item_failed = true;
                        any_failed = true;
                        if !pb.continue_on_error || stats.cancelled {
                            break;
                        }
                    }
                }
            }
            if !item_failed {
                items_ok += 1;
            } else if !pb.continue_on_error || stats.cancelled || stats.ambiguous {
                last_ledger = Some(ledger);
                break;
            }
            last_ledger = Some(ledger);
        }
        if let (Some(ref lid), Some(ref ledger)) = (&ledger_id, &last_ledger) {
            let _ = save_ledger(
                self.store.as_ref(),
                lid,
                &wf_name,
                task_id_opt.as_deref(),
                ledger,
            );
        }
        stats.steps = total_steps;
        if let Some(g) = fg_guard {
            stats.dismissal_ms = g.finish(self.p.as_ref());
        }

        let steps_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mut out = if is_multi {
            format!(
                "run_steps playbook: {}/{} item(s) succeeded ({} total steps), {steps_ms:.1} ms\n{log}",
                items_ok, total_batches, total_steps
            )
        } else {
            format!(
                "run_steps: {} step(s), {steps_ms:.1} ms{}\n{log}",
                total_steps,
                if stats.cancelled {
                    " (cancelled)"
                } else if stats.ambiguous {
                    " (stopped at ambiguous result)"
                } else if any_failed {
                    " (stopped at failure)"
                } else {
                    ""
                }
            )
        };
        if !stats.cancelled
            && !stats.ambiguous
            && !matches!(a.get("observe"), Some(Value::Bool(false)))
        {
            emit_progress(
                progress,
                ProgressEvent {
                    step: total_steps,
                    total: total_steps,
                    tool: "observe".into(),
                    phase: "observing".into(),
                    detail: String::new(),
                    surface: "desktop".into(),
                },
            );
            let mut oa = match a.get("observe") {
                Some(o) if o.is_object() => o.clone(),
                _ => json!({}),
            };
            for k in ["details", "diff", "filter", "max_elements"] {
                if oa.get(k).is_none() {
                    if let Some(v) = a.get(k) {
                        oa[k] = v.clone();
                    }
                }
            }
            if oa.get("max_elements").is_none() {
                oa["max_elements"] = json!(35);
            }
            if oa.get("max_depth").is_none() {
                oa["max_depth"] = json!(8);
            }
            out += "\n";
            out += &self.state_text(&tw, &oa, stats)?;
        }
        emit_progress(
            progress,
            ProgressEvent {
                step: total_steps,
                total: total_steps,
                tool: "act".into(),
                phase: if stats.cancelled {
                    "cancelled"
                } else if any_failed {
                    "failed"
                } else {
                    "done"
                }
                .into(),
                detail: String::new(),
                surface: "desktop".into(),
            },
        );
        if any_failed && (!is_multi || items_ok == 0 || stats.cancelled || stats.ambiguous) {
            Err(out)
        } else {
            Ok(out)
        }
    }

    /// `fastuse demo`: glide the agent cursor around the biggest window with two clicks, so you can
    /// check the cursor, the screen-edge glow and the banner without an AI model.
    pub fn demo(&self) {
        let r = self
            .p
            .list_windows()
            .iter()
            .filter(|w| !w.minimized && w.rect.w() > 0)
            .max_by_key(|w| w.rect.w() as i64 * w.rect.h() as i64)
            .map(|w| w.rect)
            .unwrap_or(crate::platform::Rect {
                left: 100,
                top: 100,
                right: 1100,
                bottom: 700,
            });
        let at = |fx: f32, fy: f32| {
            (
                r.left + (r.w() as f32 * fx) as i32,
                r.top + (r.h() as f32 * fy) as i32,
            )
        };
        self.p.ping_overlay(true);
        for (fx, fy, click) in [
            (0.5, 0.5, false),
            (0.2, 0.25, false),
            (0.8, 0.3, true),
            (0.7, 0.75, false),
            (0.3, 0.7, true),
            (0.5, 0.5, false),
        ] {
            let (x, y) = at(fx, fy);
            self.p.move_cursor(x, y, click);
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        self.p.ping_overlay(false);
        std::thread::sleep(std::time::Duration::from_secs(1));
    }

    /// Let the user see the agent arrive at the window it is about to work on.
    fn show_agent(&self, w: &WindowInfo) {
        if !w.minimized && w.rect.w() > 0 {
            self.p.move_cursor(
                (w.rect.left + w.rect.right) / 2,
                (w.rect.top + w.rect.bottom) / 2,
                false,
            );
        }
    }

    fn capture(&mut self, target: CaptureTarget, a: &Value) -> Result<imaging::Out, String> {
        let caps = self.p.capabilities();
        match target {
            CaptureTarget::Desktop if !caps.desktop_capture => {
                return Err(format!(
                    "desktop capture is not available on {} in this session",
                    self.p.name()
                ))
            }
            CaptureTarget::Window(_) if !caps.window_capture => {
                return Err(format!(
                    "window capture is not available on {} in this session",
                    self.p.name()
                ))
            }
            _ => {}
        }
        let opts = shot_opts(a);
        let id = match target {
            CaptureTarget::Desktop => 0,
            CaptureTarget::Window(id) => id,
        };
        let screen = opts.screen;
        let p = &mut self.p;
        self.shots
            .capture(id, &opts, &mut || p.grab(target, screen))
    }

    fn handle_workflow(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Result<String, String> {
        let action = arg_s(a, "action").unwrap_or("list");
        match action {
            "list" => {
                let names = crate::playbook::list_macro_names();
                if names.is_empty() {
                    Ok("No saved workflows yet.".into())
                } else {
                    let mut lines = Vec::new();
                    for n in names {
                        if let Ok(m) = load_workflow_meta(&n) {
                            lines.push(format!(
                                "- {} (v{}, surface={}, verified={}, {} steps)",
                                m.name,
                                m.version,
                                m.surface,
                                m.verified,
                                m.steps.len()
                            ));
                        } else {
                            lines.push(format!("- {n}"));
                        }
                    }
                    Ok(format!("Saved workflows:\n{}", lines.join("\n")))
                }
            }
            "status" => Ok(format!(
                "workflow recorder: active={} name='{}' surface='{}' steps={}",
                self.recorder.active,
                self.recorder.name,
                self.recorder.surface,
                self.recorder.steps.len()
            )),
            "record_start" => {
                let name = arg_s(a, "name").ok_or("workflow record_start requires `name`")?;
                let surface = arg_s(a, "surface").unwrap_or("auto");
                let sid = arg_s(a, "session_id").map(String::from);
                let win = arg_s(a, "window").map(String::from);
                self.recorder.start(name, surface, sid.clone(), win)?;
                if surface == "browser" || surface == "auto" {
                    let _ = crate::browser::control_recording("start", sid.as_deref());
                }
                Ok(format!(
                    "started verified workflow recording '{name}' (surface={surface})"
                ))
            }
            "record_stop" => {
                let sid = self
                    .recorder
                    .session_id
                    .clone()
                    .or_else(|| arg_s(a, "session_id").map(String::from));
                if let Ok(res) = crate::browser::control_recording("stop", sid.as_deref()) {
                    if let Some(arr) = res.get("steps").and_then(|v| v.as_array()) {
                        for st in arr {
                            let sels = st
                                .get("selectors")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            let red = self.redactor.redact_step_for_recording(st);
                            self.recorder.push_verified(red, &sels);
                        }
                    }
                }
                let (name, path, count) = self.recorder.stop_and_save(arg_s(a, "name"))?;
                Ok(format!(
                    "saved verified workflow '{name}' ({count} step(s)) -> {}",
                    path.display()
                ))
            }
            "save" => {
                let name = arg_s(a, "name").ok_or("workflow save requires `name`")?;
                let surface = arg_s(a, "surface").unwrap_or("auto");
                let steps = a
                    .get("steps")
                    .and_then(|v| v.as_array())
                    .ok_or("workflow save requires `steps`")?;
                let path = save_verified_workflow(name, surface, steps, true)?;
                Ok(format!(
                    "saved verified workflow '{name}' ({} step(s)) -> {}",
                    steps.len(),
                    path.display()
                ))
            }
            "replay" => {
                let name = arg_s(a, "name").ok_or("workflow replay requires `name`")?;
                let meta = load_workflow_meta(name)?;
                let mut replay_args = a.clone();
                replay_args["macro_name"] = json!(meta.name);
                match meta.surface.as_str() {
                    "browser" => self
                        .browser_act_gated(&replay_args, cancel, progress)
                        .map(|(s, _)| s),
                    "cross_app" => {
                        replay_args["stages"] = Value::Array(meta.steps);
                        let term = self.terminal.clone();
                        let pol = self.policy.clone();
                        let brk = self.broker.clone();
                        let red = self.redactor.clone();
                        let ctx = CoordinateCtx {
                            terminal: Some(term.as_ref()),
                            policy: Some(pol.as_ref()),
                            broker: Some(brk.as_ref()),
                            redactor: Some(red.as_ref()),
                            arrival_ms: None,
                        };
                        coordinator::execute_with_ctx(self, &replay_args, cancel, progress, &ctx)
                    }
                    "desktop" => {
                        let mut st = CallStats::default();
                        self.run_steps(&replay_args, cancel, progress, &mut st, Instant::now())
                    }
                    _ => {
                        if a.get("window").is_some()
                            || a.get("window_id").is_some()
                            || a.get("pid").is_some()
                        {
                            let mut st = CallStats::default();
                            self.run_steps(&replay_args, cancel, progress, &mut st, Instant::now())
                        } else {
                            self.browser_act_gated(&replay_args, cancel, progress)
                                .map(|(s, _)| s)
                        }
                    }
                }
            }
            other => Err(format!("unknown workflow action '{other}'")),
        }
    }

    fn with_input<T>(
        &mut self,
        foreground: bool,
        dismissal_out: &mut Option<f64>,
        action: impl FnOnce(&mut dyn Platform) -> T,
    ) -> T {
        let guard = if foreground {
            Some(ForegroundGuard::activate(self.p.as_ref()))
        } else {
            None
        };
        let out = action(self.p.as_mut());
        if let Some(g) = guard {
            *dismissal_out = g.finish(self.p.as_ref());
        }
        out
    }

    pub fn call(&mut self, name: &str, a: &Value) -> Value {
        self.call_with_opts(name, a, None, None, None)
    }

    #[allow(dead_code)]
    pub fn call_with_ctrl(
        &mut self,
        name: &str,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Value {
        self.call_with_opts(name, a, cancel, progress, None)
    }

    pub fn call_with_opts(
        &mut self,
        name: &str,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
        arrival_ms: Option<f64>,
    ) -> Value {
        let started = Instant::now();
        let mut stats = CallStats::default();
        let mut result =
            self.authorize_and_dispatch(name, a, cancel, progress, &mut stats, started, arrival_ms);
        let completion_ms = started.elapsed().as_secs_f64() * 1000.0;
        let is_err = result
            .get("isError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if let Some(surface) = stats.surface.clone() {
            let outcome = if stats.cancelled {
                "cancelled"
            } else if stats.ambiguous {
                "ambiguous"
            } else if is_err {
                "failed"
            } else {
                "ok"
            };
            metrics::record(&MetricRecord {
                surface,
                operation: name.to_string(),
                mode: if stats.mode.is_empty() {
                    "background".into()
                } else {
                    stats.mode.clone()
                },
                bridge_state: if stats.bridge_state.is_empty() {
                    "na".into()
                } else {
                    stats.bridge_state.clone()
                },
                visibility: if stats.visibility.is_empty() {
                    "na".into()
                } else {
                    stats.visibility.clone()
                },
                outcome: outcome.into(),
                steps: stats.steps,
                arrival_ms: arrival_ms.unwrap_or(0.0),
                bridge_ready_ms: stats.bridge_ready_ms,
                first_injected_ms: stats.first_injected_ms,
                completion_ms,
                dismissal_ms: stats.dismissal_ms,
                tree_build_ms: stats.tree_build_ms,
                tree_bytes: stats.tree_bytes,
                incremental: stats.incremental,
                ..Default::default()
            });
        }

        result["_meta"]["fastuse"] = json!({
            "arrival_ms": arrival_ms,
            "service_ms": completion_ms,
            "first_injected_ms": stats.first_injected_ms,
            "dismissal_ms": stats.dismissal_ms,
            "bridge_ready_ms": if stats.bridge_ready_ms > 0.0 { Some(stats.bridge_ready_ms) } else { None::<f64> },
            "bridge_state": if stats.bridge_state.is_empty() { Value::Null } else { json!(stats.bridge_state) },
            "incremental": stats.incremental,
            "tree_bytes": stats.tree_bytes,
        });
        result
    }

    fn handle_terminal(&self, a: &Value, cancel: Option<&CancelToken>) -> Result<String, String> {
        let action = arg_s(a, "action").unwrap_or("exec");
        let task_id = arg_s(a, "task_id").or(self.active_task_id.as_deref());
        match action {
            "list" => {
                let infos = self.terminal.list();
                let list: Vec<Value> = infos
                    .into_iter()
                    .map(|i| {
                        json!({
                            "session_id": i.session_id,
                            "sandbox_mode": i.key.sandbox_mode.as_str(),
                            "workspace_root": i.key.workspace_root.display().to_string(),
                            "allow_network": i.key.allow_network,
                            "sandbox_active": i.sandbox_active,
                            "alive": i.alive,
                            "busy": i.busy,
                            "idle_ms": i.idle_ms,
                        })
                    })
                    .collect();
                Ok(serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()))
            }
            "poll" => {
                let op_id =
                    arg_s(a, "operation_id").ok_or("terminal poll requires `operation_id`")?;
                let wait_ms = a.get("wait_ms").and_then(Value::as_u64);
                let res = self.terminal.poll(op_id, wait_ms, Some(&self.redactor))?;
                Ok(Self::format_exec_result(&res))
            }
            "cancel" => {
                let op_id =
                    arg_s(a, "operation_id").ok_or("terminal cancel requires `operation_id`")?;
                let res = self.terminal.cancel(op_id, "cancelled via MCP")?;
                Ok(Self::format_exec_result(&res))
            }
            "close" => {
                let sid = arg_s(a, "session_id").ok_or("terminal close requires `session_id`")?;
                self.terminal.close(sid)?;
                Ok(format!("closed terminal session {sid}"))
            }
            "write_stdin" => {
                let op_id = arg_s(a, "operation_id")
                    .ok_or("terminal write_stdin requires `operation_id`")?;
                let input = arg_s(a, "input").ok_or("terminal write_stdin requires `input`")?;
                self.authorize_step(
                    "terminal",
                    &json!({"command": input}),
                    task_id,
                    "term-stdin",
                    false,
                )?;
                self.terminal.write_stdin(op_id, input)?;
                Ok(format!("wrote {} byte(s) to {op_id}", input.len()))
            }
            "exec" => {
                let command = arg_s(a, "command")
                    .filter(|c| !c.trim().is_empty())
                    .ok_or("terminal exec requires non-empty `command`")?;
                self.authorize_step("terminal", a, task_id, "term-exec", false)?;
                let raw_ws = arg_s(a, "cwd")
                    .map(PathBuf::from)
                    .or_else(|| self.workspace_root.clone())
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| PathBuf::from("."));
                let ws = validate_workspace_root(&raw_ws)?;
                let allow_network = a
                    .get("allow_network")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if allow_network && !self.policy.config().allow_network {
                    return Err("allow_network=true denied by policy configuration".into());
                }
                let idem_key = arg_s(a, "idempotency_key");
                let req_sha = request_sha256("terminal", Some(&ws.display().to_string()), a);
                if let Some(ik) = idem_key {
                    match begin_idempotent(
                        self.store.as_ref(),
                        ik,
                        task_id,
                        Some(&ws.display().to_string()),
                        "terminal",
                        &req_sha,
                        fsutil::now_ms(),
                    )? {
                        IdempotencyCheck::Acquired => {}
                        IdempotencyCheck::Replay { response_json } => {
                            return Ok(response_json
                                .unwrap_or_else(|| "replayed (no stored output)".into()));
                        }
                        IdempotencyCheck::InFlight => {
                            return Err(format!("idempotency_key '{ik}' is still in flight; refusing duplicate exec"));
                        }
                        IdempotencyCheck::Ambiguous => {
                            return Err(format!(
                                "idempotency_key '{ik}' is ambiguous; refusing replay"
                            ));
                        }
                        IdempotencyCheck::Conflict { .. } => {
                            return Err(format!(
                                "idempotency_key '{ik}' conflicts with a different request payload"
                            ));
                        }
                    }
                }
                let exec_res = self.terminal.exec(&ExecRequest {
                    key: TerminalKey {
                        sandbox_mode: self.sandbox_mode,
                        workspace_root: ws,
                        allow_network,
                    },
                    command: command.to_string(),
                    wait_ms: a.get("wait_ms").and_then(Value::as_u64),
                    timeout_ms: a.get("timeout_ms").and_then(Value::as_u64),
                    cancel: cancel.cloned(),
                    redactor: Some(self.redactor.clone()),
                });
                match exec_res {
                    Ok(res) => {
                        let out = Self::format_exec_result(&res);
                        if let Some(ik) = idem_key {
                            let st = match res.status {
                                ExecStatus::Completed if res.exit_code == Some(0) => {
                                    IdempotencyState::Succeeded
                                }
                                ExecStatus::TimedOut | ExecStatus::Cancelled => {
                                    IdempotencyState::Ambiguous
                                }
                                _ => IdempotencyState::Failed,
                            };
                            let _ = finish_idempotent(
                                self.store.as_ref(),
                                ik,
                                st,
                                Some(&out),
                                fsutil::now_ms(),
                            );
                        }
                        Ok(out)
                    }
                    Err(e) => {
                        if let Some(ik) = idem_key {
                            let _ = finish_idempotent(
                                self.store.as_ref(),
                                ik,
                                IdempotencyState::Failed,
                                Some(&self.redactor.redact_str(&e)),
                                fsutil::now_ms(),
                            );
                        }
                        Err(self.redactor.redact_str(&e))
                    }
                }
            }
            other => Err(format!("unknown terminal action '{other}'")),
        }
    }

    fn format_exec_result(r: &crate::terminal::ExecResult) -> String {
        serde_json::to_string_pretty(&json!({
            "session_id": r.session_id,
            "operation_id": r.operation_id,
            "status": r.status.as_str(),
            "exit_code": r.exit_code,
            "stdout": r.stdout,
            "stderr": r.stderr,
            "truncated_stdout": r.truncated_stdout,
            "truncated_stderr": r.truncated_stderr,
            "elapsed_ms": r.elapsed_ms,
            "sandbox_mode": r.sandbox_mode.as_str(),
            "sandbox_active": r.sandbox_active,
        }))
        .unwrap_or_default()
    }

    fn run_orchestrator_scoped(
        &mut self,
        spec: &TaskSpec,
        provider: Option<&dyn ModelProvider>,
        task_ctrl: Option<Arc<TaskControl>>,
        progress: Option<&ProgressSink>,
        replan_parent: Option<&str>,
        resume_id: Option<&str>,
    ) -> Result<crate::brain::TaskOutcome, String> {
        let (tx, rx) = mpsc::channel::<BridgeExecCmd>();
        let tx = Arc::new(Mutex::new(tx));
        let computer = Arc::new(ChannelExecutor {
            profile: ExecutorProfile::ComputerUse,
            tx: Mutex::new(tx.lock().unwrap().clone()),
        });
        let browser = Arc::new(ChannelExecutor {
            profile: ExecutorProfile::BrowserUse,
            tx: Mutex::new(tx.lock().unwrap().clone()),
        });
        drop(tx);
        let terminal = Arc::new(DirectTerminalExecutor {
            terminal: self.terminal.clone(),
            policy: self.policy.clone(),
            permissions: self.permissions.clone(),
            broker: self.broker.clone(),
            redactor: self.redactor.clone(),
            sandbox_mode: self.sandbox_mode,
            workspace_root: self.workspace_root.clone(),
        });
        let deps = OrchestratorDeps {
            store: self.store.clone(),
            policy: self.policy.clone(),
            broker: self.broker.clone(),
            redactor: self.redactor.clone(),
            skills: self.skills.clone(),
            executors: ExecutorBundle {
                computer: Some(computer),
                browser: Some(browser),
                terminal: Some(terminal),
                transport: Arc::new(LocalTransport),
            },
            task_ctrl,
            progress: progress.cloned(),
        };
        let orch = Orchestrator::new(deps);
        let prev_task = self.active_task_id.clone();
        self.active_task_id = spec.task_id.clone();
        let outcome = std::thread::scope(|s| {
            let handle = s.spawn(move || {
                if let Some(pid) = replan_parent {
                    orch.replan_task(pid, &spec.goal, spec.clone(), provider)
                } else if let Some(rid) = resume_id {
                    orch.resume_task(rid, spec, provider)
                } else {
                    orch.run_task(spec, provider)
                }
            });
            while let Ok(cmd) = rx.recv() {
                let out = match cmd.profile {
                    ExecutorProfile::BrowserUse => {
                        let res = if cmd.tool == "browser_state" {
                            self.browser.state_with_meta(&cmd.args)
                        } else {
                            self.browser_act_gated(&cmd.args, cmd.cancel.as_ref(), progress)
                        };
                        match res {
                            Ok((txt, bm)) => ExecutorOutput {
                                text: self.redactor.redact_str(&txt),
                                state: bm.extracted,
                                is_error: false,
                                dispatched: cmd.tool != "browser_state",
                                ambiguous: bm.ambiguous,
                                tainted: bm.tainted,
                                ..Default::default()
                            },
                            Err(e) => ExecutorOutput {
                                text: self.redactor.redact_str(&e),
                                is_error: true,
                                ambiguous: e.contains("ambiguous") || e.contains("AMBIGUOUS"),
                                ..Default::default()
                            },
                        }
                    }
                    ExecutorProfile::ComputerUse => {
                        let mut st = CallStats::default();
                        let res = self.authorize_and_dispatch(
                            &cmd.tool,
                            &cmd.args,
                            cmd.cancel.as_ref(),
                            progress,
                            &mut st,
                            Instant::now(),
                            None,
                        );
                        let is_err = res.get("isError").and_then(Value::as_bool).unwrap_or(false);
                        let raw_txt = res
                            .get("content")
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.first())
                            .and_then(|c| c.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        ExecutorOutput {
                            text: self.redactor.redact_str(raw_txt),
                            is_error: is_err,
                            dispatched: !matches!(
                                cmd.tool.as_str(),
                                "list_windows" | "get_window_state"
                            ),
                            ambiguous: st.ambiguous,
                            tainted: UntrustedContent::from_raw("desktop_ax", raw_txt).tainted,
                            ..Default::default()
                        }
                    }
                    ExecutorProfile::TerminalUse => ExecutorOutput {
                        text: "unexpected terminal route".into(),
                        is_error: true,
                        ..Default::default()
                    },
                };
                let _ = cmd.reply.send(out);
            }
            handle
                .join()
                .unwrap_or_else(|_| Err("task orchestrator panicked".into()))
        });
        self.active_task_id = prev_task;
        outcome
    }

    fn handle_task(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Result<String, String> {
        // Security: out-of-band human approval controls are NEVER callable via MCP `task`.
        if a.get("approval_id").is_some()
            || a.get("decision").is_some()
            || a.get("approve_tools").is_some()
        {
            return Err("approval controls (approval_id/decision/approve_tools) are forbidden on MCP task tool; use CLI `fastuse task respond`".into());
        }
        if let Some(ep) = arg_s(a, "endpoint") {
            validate_loopback_endpoint(ep)?;
        }
        let action = arg_s(a, "action").unwrap_or("list");
        match action {
            "respond" => Err(
                "task(respond) is forbidden via MCP; use CLI `fastuse task respond` out-of-band"
                    .into(),
            ),
            "list" => {
                let tasks = self.store.list_tasks(50)?;
                let out: Vec<Value> = tasks
                    .into_iter()
                    .map(|t| {
                        json!({
                            "task_id": t.task_id,
                            "title": self.redactor.redact_str(&t.title),
                            "state": t.state.as_str(),
                            "error": t.error.map(|e| self.redactor.redact_str(&e)),
                            "updated_at_ms": t.updated_at_ms,
                        })
                    })
                    .collect();
                Ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".into()))
            }
            "status" => {
                let tid = arg_s(a, "task_id").ok_or("task status requires `task_id`")?;
                let task = self
                    .store
                    .get_task(tid)?
                    .ok_or_else(|| format!("task not found: {tid}"))?;
                let steps = self.store.list_steps(tid)?;
                let live = self.tasks.get(tid).map(|c| c.state().as_str().to_string());
                Ok(serde_json::to_string_pretty(&json!({
                    "task_id": task.task_id,
                    "title": self.redactor.redact_str(&task.title),
                    "state": task.state.as_str(),
                    "live_state": live,
                    "steps": steps.len(),
                    "error": task.error.map(|e| self.redactor.redact_str(&e)),
                    "updated_at_ms": task.updated_at_ms,
                }))
                .unwrap_or_default())
            }
            "events" => {
                let tid = arg_s(a, "task_id").ok_or("task events requires `task_id`")?;
                let evs = self.store.list_events(tid)?;
                let out: Vec<Value> = evs
                    .into_iter()
                    .map(|e| {
                        json!({
                            "event_id": e.event_id,
                            "step_id": e.step_id,
                            "kind": e.kind,
                            "payload": self.redactor.redact_str(&e.payload_json),
                            "ts_ms": e.ts_ms,
                        })
                    })
                    .collect();
                Ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".into()))
            }
            "pause" => {
                let tid = arg_s(a, "task_id").ok_or("task pause requires `task_id`")?;
                Ok(json!({"task_id": tid, "paused": self.tasks.pause(tid)}).to_string())
            }
            "resume" => {
                let tid = arg_s(a, "task_id").ok_or("task resume requires `task_id`")?;
                if self.tasks.resume(tid) {
                    return Ok(json!({"task_id": tid, "resumed": true}).to_string());
                }
                let task = self
                    .store
                    .get_task(tid)?
                    .ok_or_else(|| format!("task not found: {tid}"))?;
                let mut spec = TaskSpec::new(&task.title);
                spec.task_id = Some(tid.to_string());
                spec.workspace_root = self.workspace_root.clone();
                if let Some(b) = task
                    .budget_json
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                {
                    spec.budget = Budget::from_json(&b);
                }
                let ctrl = TaskControl::new(tid);
                self.tasks.register(ctrl.clone());
                let res = self.run_orchestrator_scoped(
                    &spec,
                    None,
                    Some(ctrl),
                    progress,
                    None,
                    Some(tid),
                );
                self.tasks.remove(tid);
                let out = res?;
                Ok(self.format_task_outcome(&out))
            }
            "stop" => {
                let tid = arg_s(a, "task_id").ok_or("task stop requires `task_id`")?;
                let note = arg_s(a, "note").unwrap_or("stopped via MCP");
                Ok(json!({"task_id": tid, "stopped": self.tasks.stop(tid, note)}).to_string())
            }
            "replan" => {
                let tid = arg_s(a, "task_id").ok_or("task replan requires `task_id`")?;
                let note = arg_s(a, "note")
                    .or_else(|| arg_s(a, "goal"))
                    .unwrap_or("replan");
                if self.tasks.redirect(tid, note) {
                    return Ok(json!({"task_id": tid, "redirected": true}).to_string());
                }
                let mut spec = TaskSpec::new(note);
                spec.workspace_root = self.workspace_root.clone();
                if let Some(b) = a.get("budget") {
                    spec.budget = Budget::from_json(b);
                }
                let out =
                    self.run_orchestrator_scoped(&spec, None, None, progress, Some(tid), None)?;
                Ok(self.format_task_outcome(&out))
            }
            "trace" => {
                let tid = arg_s(a, "task_id").ok_or("task trace requires `task_id`")?;
                if let Some(p_str) = arg_s(a, "out_path") {
                    let p = PathBuf::from(p_str);
                    match self.policy.check_path_access(&p, true) {
                        Decision::Allow => {}
                        Decision::Deny(r) => return Err(r),
                        Decision::RequireApproval(risk) => {
                            self.authorize_step(
                                "file_write",
                                &json!({"path": p_str}),
                                Some(tid),
                                "trace-export",
                                false,
                            )?;
                            let _ = risk;
                        }
                    }
                    let sha = crate::trace::export_trace_to_file(
                        self.store.as_ref(),
                        tid,
                        &self.redactor,
                        &p,
                    )?;
                    Ok(
                        json!({"task_id": tid, "out_path": p.display().to_string(), "sha256": sha})
                            .to_string(),
                    )
                } else {
                    let html = crate::trace::export_task_trace_html(
                        self.store.as_ref(),
                        tid,
                        &self.redactor,
                    )?;
                    Ok(json!({"task_id": tid, "bytes": html.len(), "csp": crate::trace::TRACE_CSP}).to_string())
                }
            }
            "plan" => {
                let goal = arg_s(a, "goal").ok_or("task plan requires `goal`")?;
                let mut spec = TaskSpec::new(goal);
                spec.workspace_root = self.workspace_root.clone();
                let (steps, skill) = Planner::build_initial_plan(&spec, &self.skills);
                let step_json: Vec<Value> = steps
                    .iter()
                    .map(|s| json!({"step_id": s.step_id, "executor": s.executor.as_str(), "tool": s.tool}))
                    .collect();
                Ok(serde_json::to_string_pretty(&json!({
                    "goal": self.redactor.redact_str(goal),
                    "deterministic_skill": skill,
                    "steps": step_json,
                }))
                .unwrap_or_default())
            }
            "run" => {
                let goal = arg_s(a, "goal").ok_or("task run requires `goal`")?;
                if let Some(c) = cancel {
                    c.check()?;
                }
                let tid = format!(
                    "task-{}",
                    fsutil::random_hex(8).unwrap_or_else(|_| fsutil::now_ms().to_string())
                );
                let mut spec = TaskSpec::new(goal);
                spec.task_id = Some(tid.clone());
                spec.workspace_root = self.workspace_root.clone();
                if let Some(b) = a.get("budget") {
                    spec.budget = Budget::from_json(b);
                }
                let ctrl = TaskControl::new(&tid);
                self.tasks.register(ctrl.clone());
                let res = {
                    #[cfg(feature = "runner")]
                    {
                        let opts = crate::runner::RunOpts {
                            task: goal.to_string(),
                            provider: arg_s(a, "provider").map(String::from),
                            model: arg_s(a, "model").map(String::from),
                            gguf: arg_s(a, "gguf").map(String::from),
                            endpoint: arg_s(a, "endpoint").map(String::from),
                            mode: arg_s(a, "mode").map(String::from),
                            max_turns: spec.budget.max_turns,
                            ..Default::default()
                        };
                        let provider_opt = if self.skills.match_deterministic(goal).is_some() {
                            None
                        } else {
                            Some(crate::brain::provider::RunnerModelProvider::from_opts(
                                &opts,
                                (*self.redactor).clone(),
                            )?)
                        };
                        let prov_ref = provider_opt.as_ref().map(|p| p as &dyn ModelProvider);
                        self.run_orchestrator_scoped(
                            &spec,
                            prov_ref,
                            Some(ctrl),
                            progress,
                            None,
                            None,
                        )
                    }
                    #[cfg(not(feature = "runner"))]
                    {
                        self.run_orchestrator_scoped(&spec, None, Some(ctrl), progress, None, None)
                    }
                };
                self.tasks.remove(&tid);
                let out = res?;
                Ok(self.format_task_outcome(&out))
            }
            other => Err(format!("unknown task action '{other}'")),
        }
    }

    fn format_task_outcome(&self, out: &crate::brain::TaskOutcome) -> String {
        serde_json::to_string_pretty(&json!({
            "task_id": out.task_id,
            "parent_task_id": out.parent_task_id,
            "state": out.state.as_str(),
            "summary": self.redactor.redact_str(&out.summary),
            "steps_executed": out.steps_executed,
            "turns": out.turns,
            "elapsed_ms": out.elapsed_ms,
            "deterministic_skill": out.deterministic_skill,
            "ambiguous_step_id": out.ambiguous_step_id,
            "error": out.error.as_deref().map(|e| self.redactor.redact_str(e)),
        }))
        .unwrap_or_default()
    }

    #[cfg(feature = "runner")]
    fn handle_delegate(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Result<String, String> {
        if let Some(c) = cancel {
            c.check()?;
        }
        let goal = arg_s(a, "task")
            .filter(|s| !s.trim().is_empty())
            .ok_or("delegate requires non-empty `task`")?;
        if let Some(ep) = arg_s(a, "endpoint") {
            validate_loopback_endpoint(ep)?;
        }
        let mut spec = TaskSpec::new(goal);
        let tid = format!(
            "del-{}",
            fsutil::random_hex(8).unwrap_or_else(|_| fsutil::now_ms().to_string())
        );
        spec.task_id = Some(tid.clone());
        spec.workspace_root = self.workspace_root.clone();
        if let Some(mt) = a.get("max_turns").and_then(Value::as_u64) {
            spec.budget.max_turns = mt.clamp(1, 50) as usize;
        }
        let opts = crate::runner::RunOpts {
            task: goal.to_string(),
            provider: arg_s(a, "provider").map(String::from),
            model: arg_s(a, "model").map(String::from),
            gguf: arg_s(a, "gguf").map(String::from),
            endpoint: arg_s(a, "endpoint").map(String::from),
            max_turns: spec.budget.max_turns,
            ..Default::default()
        };
        let provider_opt = if self.skills.match_deterministic(goal).is_some() {
            None
        } else {
            Some(crate::brain::provider::RunnerModelProvider::from_opts(
                &opts,
                (*self.redactor).clone(),
            )?)
        };
        let ctrl = TaskControl::new(&tid);
        self.tasks.register(ctrl.clone());
        let res = self.run_orchestrator_scoped(
            &spec,
            provider_opt.as_ref().map(|p| p as &dyn ModelProvider),
            Some(ctrl),
            progress,
            None,
            None,
        );
        self.tasks.remove(&tid);
        let out = res?;
        Ok(self.format_task_outcome(&out))
    }

    #[cfg(feature = "realtime")]
    pub fn run_live_cli(&mut self, args: &[String]) -> i32 {
        use crate::realtime::{self, LiveDeps, LiveHostHooks, SessionMode};
        let task_ctrl = TaskControl::new("live-session");
        self.tasks.register(task_ctrl.clone());
        let deps = LiveDeps {
            store: self.store.clone(),
            policy: self.policy.clone(),
            broker: self.broker.clone(),
            redactor: self.redactor.clone(),
            task_ctrl: task_ctrl.clone(),
            req_reg: Arc::new(RequestRegistry::default()),
        };
        let (tx, rx) = mpsc::channel::<LiveBridgeMsg>();
        let tx_read = tx.clone();
        let tx_cap = tx.clone();
        let tx_tool = tx.clone();
        let tx_guide = tx.clone();
        let tx_clear = tx.clone();
        let mut tool_decls = Vec::new();
        let declarations = crate::tools::live_guide_tools().into_iter();
        #[cfg(windows)]
        let declarations = declarations.chain(crate::tools::base_tools().into_iter().filter(|t| {
            matches!(
                t["name"].as_str(),
                Some("list_windows" | "get_window_state" | "act" | "browser_state" | "browser_act")
            )
        }));
        for t in declarations {
            tool_decls.push(crate::realtime::provider::RealtimeToolDecl {
                name: t["name"].as_str().unwrap_or("").to_string(),
                description: t["description"].as_str().unwrap_or("").to_string(),
                parameters: t["inputSchema"].clone(),
            });
        }
        let hooks = LiveHostHooks {
            read_tree: Box::new(move || {
                let (rtx, rrx) = mpsc::channel();
                tx_read
                    .send(LiveBridgeMsg::ReadTree(rtx))
                    .map_err(|_| "live host closed".to_string())?;
                rrx.recv().map_err(|_| "live host dropped".to_string())?
            }),
            capture_frame: Box::new(move || {
                let (rtx, rrx) = mpsc::channel();
                tx_cap
                    .send(LiveBridgeMsg::Capture(rtx))
                    .map_err(|_| "live host closed".to_string())?;
                rrx.recv().map_err(|_| "live host dropped".to_string())?
            }),
            dispatch_tool: Box::new(move |name, args, mode, epoch, cancel| {
                if mode == SessionMode::Guide
                    && !matches!(
                        name,
                        "guide_show"
                            | "guide_clear"
                            | "list_windows"
                            | "get_window_state"
                            | "browser_state"
                    )
                {
                    return Err(format!(
                        "tool '{name}' blocked in GUIDE mode; press [t] to switch to TAKEOVER"
                    ));
                }
                let (rtx, rrx) = mpsc::channel();
                tx_tool
                    .send(LiveBridgeMsg::Tool {
                        name: name.to_string(),
                        args: args.clone(),
                        epoch,
                        cancel: cancel.clone(),
                        reply: rtx,
                    })
                    .map_err(|_| "live host closed".to_string())?;
                rrx.recv().map_err(|_| "live host dropped".to_string())?
            }),
            tool_decls,
            show_guide: Box::new(move |cues| {
                let _ = tx_guide.send(LiveBridgeMsg::ShowGuide(cues));
            }),
            clear_guide: Box::new(move || {
                let _ = tx_clear.send(LiveBridgeMsg::ClearGuide);
            }),
        };
        drop(tx);
        let args_owned = args.to_vec();
        let rc = std::thread::scope(|s| {
            let worker = s.spawn(move || realtime::run_cli_with_hooks(&args_owned, deps, hooks));
            let mut max_epoch = 0u64;
            while let Ok(msg) = rx.recv() {
                match msg {
                    LiveBridgeMsg::ReadTree(rtx) => {
                        let res = self
                            .browser
                            .state_with_meta(&json!({"background_context":true}))
                            .map(|(t, _)| t)
                            .or_else(|_| {
                                Ok::<String, String>(if cfg!(windows) {
                                    String::new()
                                } else {
                                    self.window_context_hint()
                                })
                            });
                        let _ = rtx.send(res);
                    }
                    LiveBridgeMsg::Capture(rtx) => {
                        let res = if !crate::tools::screenshot_enabled() {
                            Ok(None)
                        } else {
                            match self.capture(
                                CaptureTarget::Desktop,
                                &json!({"max_dim": 768, "quality": 50}),
                            ) {
                                Ok(o) => Ok(Some((o.jpeg, o.w, o.h))),
                                Err(_) => Ok(None),
                            }
                        };
                        let _ = rtx.send(res);
                    }
                    LiveBridgeMsg::ShowGuide(cues) => {
                        #[cfg(any(windows, target_os = "macos"))]
                        crate::overlay::set_guide(cues);
                        #[cfg(not(any(windows, target_os = "macos")))]
                        let _ = cues;
                    }
                    LiveBridgeMsg::ClearGuide => {
                        #[cfg(any(windows, target_os = "macos"))]
                        crate::overlay::set_guide(Vec::new());
                        let _ = crate::browser::guide_clear(None, Some("default"));
                    }
                    LiveBridgeMsg::Tool {
                        name,
                        args,
                        epoch,
                        cancel,
                        reply,
                    } => {
                        if epoch < max_epoch || cancel.is_cancelled() {
                            let _ = reply.send(Err("dropped stale epoch tool call".into()));
                            continue;
                        }
                        max_epoch = epoch;
                        let out = match name.as_str() {
                            "guide_clear" => {
                                #[cfg(any(windows, target_os = "macos"))]
                                crate::overlay::set_guide(Vec::new());
                                let _ = crate::browser::guide_clear(
                                    arg_i(&args, "tab"),
                                    arg_s(&args, "session_id"),
                                );
                                Ok(json!({"cleared": true}))
                            }
                            "guide_show" => {
                                let cues = args
                                    .get("cues")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                if arg_s(&args, "surface") == Some("browser") {
                                    crate::browser::guide_set(
                                        arg_i(&args, "tab"),
                                        arg_s(&args, "session_id"),
                                        &cues,
                                        args.get("ttl_ms").and_then(Value::as_u64),
                                    )
                                } else {
                                    Ok(json!({"shown": cues.len()}))
                                }
                            }
                            _ => {
                                let res =
                                    self.call_with_opts(&name, &args, Some(&cancel), None, None);
                                if res.get("isError").and_then(Value::as_bool).unwrap_or(false) {
                                    let msg =
                                        res["content"][0]["text"].as_str().unwrap_or("tool error");
                                    Err(self.redactor.redact_str(msg))
                                } else {
                                    Ok(self.redactor.redact_json(&res))
                                }
                            }
                        };
                        let _ = reply.send(out);
                    }
                }
            }
            worker.join().unwrap_or(1)
        });
        self.tasks.remove("live-session");
        rc
    }

    #[allow(clippy::too_many_arguments)]
    fn authorize_and_dispatch(
        &mut self,
        name: &str,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
        stats: &mut CallStats,
        call_t0: Instant,
        arrival_ms: Option<f64>,
    ) -> Value {
        // Security: never allow model-supplied `approve_tools` overrides.
        if a.get("approve_tools").is_some() {
            return err(
                "approve_tools cannot be set via MCP tool arguments (CLI flag only)".into(),
            );
        }
        // Reject remote `endpoint` overrides on any tool accepting an endpoint.
        if let Some(ep) = arg_s(a, "endpoint") {
            if let Err(e) = validate_loopback_endpoint(ep) {
                return err(e);
            }
        }
        match name {
            "list_windows" => {
                let with_exe = a.get("exe").and_then(|v| v.as_bool()).unwrap_or(false);
                let ws = self.p.list_windows();
                let mut s = format!("Found {} window(s)\n", ws.len());
                let c = self.p.capabilities();
                let missing: Vec<&str> = [
                    ("background input", c.background_input),
                    ("foreground input", c.foreground_input),
                    ("window screenshots", c.window_capture),
                    ("desktop screenshots", c.desktop_capture),
                    ("agent cursor", c.overlay_cursor),
                ]
                .iter()
                .filter(|(_, ok)| !ok)
                .map(|(n, _)| *n)
                .collect();
                if !missing.is_empty() {
                    s += &format!(
                        "Not available on {} here: {}\n",
                        self.p.name(),
                        missing.join(", ")
                    );
                }
                for w in ws {
                    let exe = if with_exe {
                        format!("{} ", self.p.exe_name(w.pid))
                    } else {
                        String::new()
                    };
                    s += &format!(
                        "- {exe}(pid {}) \"{}\" [window_id: {}] {}x{} @({},{}){}\n",
                        w.pid,
                        w.title,
                        w.id,
                        w.rect.w(),
                        w.rect.h(),
                        w.rect.left,
                        w.rect.top,
                        if w.minimized { " [minimized]" } else { "" }
                    );
                }
                text(s)
            }
            "get_window_state" => {
                stats.surface = Some("desktop".into());
                stats.mode = "read".into();
                let want_shot = a
                    .get("screenshot")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if want_shot {
                    if !crate::tools::screenshot_enabled() {
                        return err(
                            "get_window_state screenshot=true requires FASTUSE_SCREENSHOT=1".into(),
                        );
                    }
                    if let Err(e) =
                        self.authorize_step("screenshot", a, arg_s(a, "task_id"), "gws-shot", false)
                    {
                        return err(e);
                    }
                }
                let w = match self.resolve(a) {
                    Ok(w) => w,
                    Err(e) => return err(e),
                };
                let t = match self.state_text(&w, a, stats) {
                    Ok(t) => t,
                    Err(e) => return err(e),
                };
                let mut content = vec![json!({"type":"text","text": t})];
                if want_shot {
                    match self.capture(CaptureTarget::Window(w.id), a) {
                        Ok(o) => content.push(image(&o)),
                        Err(e) => content
                            .push(json!({"type":"text","text":format!("screenshot error: {e}")})),
                    }
                }
                json!({"content": content})
            }
            "screenshot" => {
                if !crate::tools::screenshot_enabled() {
                    return err(
                        "screenshot is opt-in (set FASTUSE_SCREENSHOT=1 to enable visual fallback)"
                            .into(),
                    );
                }
                if let Err(e) =
                    self.authorize_step("screenshot", a, arg_s(a, "task_id"), "shot", false)
                {
                    return err(e);
                }
                if (a.get("tab").is_some()
                    || a.get("session_id").is_some()
                    || a.get("selector").is_some())
                    && a.get("window").is_none()
                    && a.get("window_id").is_none()
                    && a.get("pid").is_none()
                {
                    return match crate::browser::capture_scoped_visual(a) {
                        Ok((jpeg, w, h, scoped)) => json!({"content":[
                            {"type":"text","text":format!("{}x{} jpeg={}B scoped={}", w, h, jpeg.len(), scoped)},
                            {"type":"image","data":base64::engine::general_purpose::STANDARD.encode(&jpeg),"mimeType":"image/jpeg"}
                        ]}),
                        Err(e) => err(e),
                    };
                }
                let desktop = a.get("screen").and_then(|v| v.as_bool()).unwrap_or(false)
                    || (a.get("window").is_none()
                        && a.get("window_id").is_none()
                        && a.get("pid").is_none());
                let target = if desktop {
                    CaptureTarget::Desktop
                } else {
                    match self.resolve(a) {
                        Ok(w) => CaptureTarget::Window(w.id),
                        Err(e) => return err(e),
                    }
                };
                match self.capture(target, a) {
                    Ok(o) => json!({"content":[
                        {"type":"text","text":format!("{}x{} jpeg={}B cached={} capture_ms={:.1} encode_ms={:.1}",
                            o.w, o.h, o.jpeg.len(), o.from_cache, o.capture_us as f64/1000.0, o.encode_us as f64/1000.0)},
                        image(&o)]}),
                    Err(e) => err(e),
                }
            }
            "browser_state" => {
                stats.surface = Some("browser".into());
                stats.mode = "read".into();
                match self.browser.state_with_meta(a) {
                    Ok((s, bm)) => {
                        stats.bridge_ready_ms = bm.bridge_ready_ms;
                        stats.bridge_state = bm.bridge_state;
                        stats.visibility = bm.visibility;
                        stats.tree_bytes = Some(s.len());
                        text(s)
                    }
                    Err(e) => err(e),
                }
            }
            "browser_act" => {
                stats.surface = Some("browser".into());
                stats.mode = "background".into();
                let idem_key = arg_s(a, "idempotency_key");
                let req_sha = request_sha256("browser_act", arg_s(a, "state_id"), a);
                if let Some(ik) = idem_key {
                    match begin_idempotent(
                        self.store.as_ref(),
                        ik,
                        arg_s(a, "task_id"),
                        arg_s(a, "state_id"),
                        "browser_act",
                        &req_sha,
                        fsutil::now_ms(),
                    ) {
                        Ok(IdempotencyCheck::Acquired) => {}
                        Ok(IdempotencyCheck::Replay { response_json }) => {
                            return text(response_json.unwrap_or_else(|| "replayed".into()));
                        }
                        Ok(IdempotencyCheck::InFlight) => {
                            return err(format!("idempotency_key '{ik}' is still in flight"));
                        }
                        Ok(IdempotencyCheck::Ambiguous) => {
                            stats.ambiguous = true;
                            return err(format!(
                                "idempotency_key '{ik}' is ambiguous; refusing replay"
                            ));
                        }
                        Ok(IdempotencyCheck::Conflict { .. }) => {
                            return err(format!(
                                "idempotency_key '{ik}' conflicts with prior request"
                            ));
                        }
                        Err(e) => return err(e),
                    }
                }
                match self.browser_act_gated(a, cancel, progress) {
                    Ok((s, bm)) => {
                        stats.bridge_ready_ms = bm.bridge_ready_ms;
                        stats.bridge_state = bm.bridge_state;
                        stats.first_injected_ms = bm.first_injected_ms;
                        stats.visibility = bm.visibility;
                        stats.steps = bm.steps;
                        stats.ambiguous = bm.ambiguous;
                        stats.cancelled = bm.cancelled;
                        if self.recorder.active {
                            // Fixed: record directly from expanded pb.batches[b_idx][step_idx], already redacted.
                            for (red_step, sels) in &bm.recorded_steps {
                                self.recorder.push_verified(red_step.clone(), sels);
                            }
                        }
                        if let Some(ik) = idem_key {
                            let st = if bm.ambiguous {
                                IdempotencyState::Ambiguous
                            } else {
                                IdempotencyState::Succeeded
                            };
                            let _ = finish_idempotent(
                                self.store.as_ref(),
                                ik,
                                st,
                                Some(&s),
                                fsutil::now_ms(),
                            );
                        }
                        text(s)
                    }
                    Err(e) => {
                        if e.contains("cancelled") {
                            stats.cancelled = true;
                        }
                        if e.contains("AMBIGUOUS") || e.contains("ambiguous") {
                            stats.ambiguous = true;
                        }
                        if let Some(ik) = idem_key {
                            let st = if stats.ambiguous {
                                IdempotencyState::Ambiguous
                            } else {
                                IdempotencyState::Failed
                            };
                            let _ = finish_idempotent(
                                self.store.as_ref(),
                                ik,
                                st,
                                Some(&self.redactor.redact_str(&e)),
                                fsutil::now_ms(),
                            );
                        }
                        err(e)
                    }
                }
            }
            "coordinate" => {
                stats.surface = Some("cross_app".into());
                let term = self.terminal.clone();
                let pol = self.policy.clone();
                let brk = self.broker.clone();
                let red = self.redactor.clone();
                let ctx = CoordinateCtx {
                    terminal: Some(term.as_ref()),
                    policy: Some(pol.as_ref()),
                    broker: Some(brk.as_ref()),
                    redactor: Some(red.as_ref()),
                    arrival_ms,
                };
                match coordinator::execute_with_ctx(self, a, cancel, progress, &ctx) {
                    Ok(s) => text(s),
                    Err(e) => err(e),
                }
            }
            "workflow" => match self.handle_workflow(a, cancel, progress) {
                Ok(s) => text(s),
                Err(e) => err(e),
            },
            "act" | "run_steps" => {
                stats.surface = Some("desktop".into());
                let idem_key = arg_s(a, "idempotency_key");
                let req_sha = request_sha256("act", arg_s(a, "state_id"), a);
                if let Some(ik) = idem_key {
                    match begin_idempotent(
                        self.store.as_ref(),
                        ik,
                        arg_s(a, "task_id"),
                        arg_s(a, "state_id"),
                        "act",
                        &req_sha,
                        fsutil::now_ms(),
                    ) {
                        Ok(IdempotencyCheck::Acquired) => {}
                        Ok(IdempotencyCheck::Replay { response_json }) => {
                            return text(response_json.unwrap_or_else(|| "replayed".into()));
                        }
                        Ok(IdempotencyCheck::InFlight) => {
                            return err(format!("idempotency_key '{ik}' is still in flight"));
                        }
                        Ok(IdempotencyCheck::Ambiguous) => {
                            stats.ambiguous = true;
                            return err(format!(
                                "idempotency_key '{ik}' is ambiguous; refusing replay"
                            ));
                        }
                        Ok(IdempotencyCheck::Conflict { .. }) => {
                            return err(format!(
                                "idempotency_key '{ik}' conflicts with prior request"
                            ));
                        }
                        Err(e) => return err(e),
                    }
                }
                match self.run_steps(a, cancel, progress, stats, call_t0) {
                    Ok(s) => {
                        if let Some(ik) = idem_key {
                            let st = if stats.ambiguous {
                                IdempotencyState::Ambiguous
                            } else {
                                IdempotencyState::Succeeded
                            };
                            let _ = finish_idempotent(
                                self.store.as_ref(),
                                ik,
                                st,
                                Some(&s),
                                fsutil::now_ms(),
                            );
                        }
                        text(s)
                    }
                    Err(e) => {
                        if let Some(ik) = idem_key {
                            let st = if stats.ambiguous {
                                IdempotencyState::Ambiguous
                            } else {
                                IdempotencyState::Failed
                            };
                            let _ = finish_idempotent(
                                self.store.as_ref(),
                                ik,
                                st,
                                Some(&self.redactor.redact_str(&e)),
                                fsutil::now_ms(),
                            );
                        }
                        err(e)
                    }
                }
            }
            "terminal" => {
                stats.surface = Some("terminal".into());
                match self.handle_terminal(a, cancel) {
                    Ok(s) => text(s),
                    Err(e) => {
                        if e.contains("cancelled") {
                            stats.cancelled = true;
                        }
                        err(e)
                    }
                }
            }
            "task" => {
                stats.surface = Some("task".into());
                match self.handle_task(a, cancel, progress) {
                    Ok(s) => text(s),
                    Err(e) => {
                        if e.contains("cancelled") {
                            stats.cancelled = true;
                        }
                        err(e)
                    }
                }
            }
            #[cfg(feature = "runner")]
            "delegate" => {
                stats.surface = Some("task".into());
                match self.handle_delegate(a, cancel, progress) {
                    Ok(s) => text(s),
                    Err(e) => err(e),
                }
            }
            "intent" => {
                stats.surface = Some("intent".into());
                let cmd = match arg_s(a, "command") {
                    Some(c) if !c.trim().is_empty() => c,
                    _ => return err("intent tool requires non-empty `command`".into()),
                };
                let dry_run = a.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
                if dry_run {
                    return match crate::intent::classify_intent(cmd) {
                        crate::intent::IntentResolution::Matched {
                            intent,
                            parse_us,
                            detected_languages,
                        } => text(
                            serde_json::to_string_pretty(&json!({
                                "matched": true,
                                "fallback_to_reasoning": false,
                                "parse_ms": parse_us as f64 / 1000.0,
                                "detected_languages": detected_languages,
                                "intent": intent.to_json(),
                            }))
                            .unwrap_or_default(),
                        ),
                        crate::intent::IntentResolution::FallbackToReasoning {
                            reason,
                            parse_us,
                        } => text(
                            serde_json::to_string_pretty(&json!({
                                "matched": false,
                                "fallback_to_reasoning": true,
                                "parse_ms": parse_us as f64 / 1000.0,
                                "reason": reason,
                            }))
                            .unwrap_or_default(),
                        ),
                    };
                }
                match self.execute_local_intent(cmd, arg_s(a, "instruction_id"), cancel) {
                    Ok(Some((summary, meta))) => {
                        stats.first_injected_ms = meta.get("dispatch_ms").and_then(Value::as_f64);
                        text(
                            serde_json::to_string_pretty(&json!({
                                "matched": true,
                                "fallback_to_reasoning": false,
                                "summary": summary,
                                "meta": meta,
                            }))
                            .unwrap_or_default(),
                        )
                    }
                    Ok(None) => text(
                        serde_json::to_string_pretty(&json!({
                            "matched": false,
                            "fallback_to_reasoning": true,
                            "reason": "ambiguous or multi-step reasoning required",
                        }))
                        .unwrap_or_default(),
                    ),
                    Err(e) => err(e),
                }
            }
            "parallel" => {
                stats.surface = Some("parallel".into());
                match self.handle_parallel(a, cancel) {
                    Ok(s) => text(s),
                    Err(e) => err(e),
                }
            }
            "memory" => {
                stats.surface = Some("memory".into());
                match self.handle_memory(a) {
                    Ok(s) => text(s),
                    Err(e) => err(e),
                }
            }
            other => err(format!("unknown tool '{other}'")),
        }
    }

    /// Execute a natural-language utterance via Layer 1 (`< 30 ms` parse, `< 50 ms` local dispatch)
    /// when unambiguous; returns `Ok(None)` when the command requires Layer 2/4 reasoning.
    pub fn execute_local_intent(
        &mut self,
        utterance: &str,
        instruction_id: Option<&str>,
        cancel: Option<&CancelToken>,
    ) -> Result<Option<(String, Value)>, String> {
        let (intent, parse_us, langs) = match crate::intent::classify_intent(utterance) {
            crate::intent::IntentResolution::Matched {
                intent,
                parse_us,
                detected_languages,
            } => (intent, parse_us, detected_languages),
            crate::intent::IntentResolution::FallbackToReasoning { .. } => return Ok(None),
        };
        let t_disp = Instant::now();
        let summary = self.dispatch_parsed_intent(&intent, instruction_id, cancel)?;
        let dispatch_ms = t_disp.elapsed().as_secs_f64() * 1000.0;
        let parse_ms = parse_us as f64 / 1000.0;
        Ok(Some((
            summary,
            json!({
                "layer": 1,
                "parse_ms": (parse_ms * 1000.0).round() / 1000.0,
                "dispatch_ms": (dispatch_ms * 100.0).round() / 100.0,
                "detected_languages": langs,
                "intent": intent.to_json(),
            }),
        )))
    }

    fn dispatch_parsed_intent(
        &mut self,
        intent: &crate::intent::LocalIntent,
        instruction_id: Option<&str>,
        cancel: Option<&CancelToken>,
    ) -> Result<String, String> {
        use crate::intent::{LocalIntent, MemoryIntentOp, TaskSteerOp};
        if let Some(c) = cancel {
            c.check()?;
        }
        match intent {
            LocalIntent::Compound(steps) => {
                let mut outs = Vec::with_capacity(steps.len());
                for st in steps {
                    outs.push(self.dispatch_parsed_intent(st, instruction_id, cancel)?);
                }
                Ok(outs.join(" -> "))
            }
            LocalIntent::OpenApp {
                app_query,
                canonical_exe,
            } => {
                let gate_args = json!({
                    "action": "open_app",
                    "app": app_query,
                    "instruction_id": instruction_id,
                });
                self.authorize_step("act", &gate_args, instruction_id, "intent-open", false)?;

                // Check if matching window is already visible so we can record candidates immediately.
                let all_wins = self.p.list_windows();
                let q_lc = app_query.to_lowercase();
                let matching: Vec<i64> = all_wins
                    .iter()
                    .filter(|w| {
                        w.title.to_lowercase().contains(&q_lc)
                            || canonical_exe
                                .is_some_and(|ce| self.p.exe_name(w.pid).eq_ignore_ascii_case(ce))
                    })
                    .map(|w| w.id)
                    .collect();
                if let Some(&first_id) = matching.first() {
                    self.intent_ctx
                        .record_window_candidates(first_id, &matching);
                    if let Some(w) = all_wins.into_iter().find(|w| w.id == first_id) {
                        let _ = self.p.type_text(Some(&w), None, "", true);
                        // Predictive state prep: warm the semantic tree cache for the newly focused app!
                        let mut st = CallStats::default();
                        let _ = self.state_text(&w, &json!({}), &mut st);
                        return Ok(format!(
                            "focused existing {} window \"{}\" [window_id={}]",
                            app_query, w.title, w.id
                        ));
                    }
                }

                let resolved = crate::intent::resolve_windows_app_executable(
                    app_query,
                    *canonical_exe,
                )
                .ok_or_else(|| {
                    format!("application '{app_query}' not found in standard paths or Start Menu")
                })?;
                crate::intent::launch_resolved_app(&resolved)
            }
            LocalIntent::SwitchWindow {
                query,
                other_window,
            } => {
                let gate_args = json!({
                    "action": "switch_window",
                    "query": query,
                    "other_window": other_window,
                    "instruction_id": instruction_id,
                });
                self.authorize_step("act", &gate_args, instruction_id, "intent-switch", false)?;

                let wins = self.p.list_windows();
                let visible_ids: Vec<i64> =
                    wins.iter().filter(|w| !w.minimized).map(|w| w.id).collect();
                let target_id = if *other_window {
                    self.intent_ctx
                        .cycle_other_window(&visible_ids)
                        .ok_or_else(|| "no alternate window available to switch to".to_string())?
                } else if let Some(ref q) = query {
                    let ql = q.to_lowercase();
                    let matches: Vec<i64> = wins
                        .iter()
                        .filter(|w| {
                            w.title.to_lowercase().contains(&ql)
                                || self.p.exe_name(w.pid).to_lowercase().contains(&ql)
                        })
                        .map(|w| w.id)
                        .collect();
                    let picked = *matches
                        .first()
                        .ok_or_else(|| format!("no open window matches '{q}'"))?;
                    self.intent_ctx.record_window_candidates(picked, &matches);
                    picked
                } else {
                    return Err("switch_window requires a target query or other_window=true".into());
                };

                let w = wins
                    .into_iter()
                    .find(|w| w.id == target_id)
                    .ok_or_else(|| format!("window {target_id} closed"))?;
                let _ = self.p.type_text(Some(&w), None, "", true);
                let mut st = CallStats::default();
                let _ = self.state_text(&w, &json!({}), &mut st);
                Ok(format!(
                    "switched to window \"{}\" [window_id={}]",
                    w.title, w.id
                ))
            }
            LocalIntent::SelectBrowserTab {
                selector,
                browser_hint,
            } => {
                let mut step = json!({"tool": "switch_tab"});
                if let Some(tidx) = selector.to_tab_index() {
                    step["tab_index"] = json!(tidx);
                } else {
                    step["relative"] = json!(selector.as_str());
                }
                if let Some(ref bh) = browser_hint {
                    step["browser_hint"] = json!(bh);
                }
                let mut payload = json!({
                    "observe": false,
                    "steps": [step],
                });
                if let Some(iid) = instruction_id {
                    payload["instruction_id"] = json!(iid);
                }
                match self.browser_act_gated(&payload, cancel, None) {
                    Ok((txt, _)) => Ok(format!(
                        "selected browser tab ({}) — {}",
                        selector.as_str(),
                        txt.lines().next().unwrap_or("ok")
                    )),
                    Err(e) => {
                        // Fallback when native browser bridge is offline: use Ctrl+1..9 on open browser window!
                        if let Some(key_num) = match selector {
                            crate::intent::TabSelector::First => Some("ctrl+1"),
                            crate::intent::TabSelector::Last => Some("ctrl+9"),
                            crate::intent::TabSelector::Index1Based(n) if (1..=8).contains(n) => {
                                Some(match n {
                                    1 => "ctrl+1",
                                    2 => "ctrl+2",
                                    3 => "ctrl+3",
                                    4 => "ctrl+4",
                                    5 => "ctrl+5",
                                    6 => "ctrl+6",
                                    7 => "ctrl+7",
                                    _ => "ctrl+8",
                                })
                            }
                            crate::intent::TabSelector::Next => Some("ctrl+tab"),
                            crate::intent::TabSelector::Previous => Some("ctrl+shift+tab"),
                            _ => None,
                        } {
                            let wins = self.p.list_windows();
                            let bwin = wins.into_iter().find(|w| {
                                let exe = self.p.exe_name(w.pid).to_lowercase();
                                let tl = w.title.to_lowercase();
                                if let Some(ref bh) = browser_hint {
                                    let bhl = bh.to_lowercase();
                                    exe.contains(&bhl) || tl.contains(&bhl)
                                } else {
                                    exe.contains("brave")
                                        || exe.contains("chrome")
                                        || exe.contains("msedge")
                                        || tl.contains("brave")
                                        || tl.contains("chrome")
                                        || tl.contains("edge")
                                }
                            });
                            if let Some(w) = bwin {
                                let gate_args = json!({
                                    "window_id": w.id,
                                    "keys": key_num,
                                    "instruction_id": instruction_id,
                                });
                                self.authorize_step(
                                    "act",
                                    &gate_args,
                                    instruction_id,
                                    "intent-tab-hk",
                                    false,
                                )?;
                                self.p.hotkey(&w, key_num)?;
                                return Ok(format!(
                                    "selected tab ({}) in \"{}\" via {}",
                                    selector.as_str(),
                                    w.title,
                                    key_num
                                ));
                            }
                        }
                        Err(e)
                    }
                }
            }
            LocalIntent::ScrollPanel {
                direction,
                region,
                amount,
            } => {
                // Try browser extension spatial container scroll first if connected, else active desktop window.
                let mut b_payload = json!({
                    "observe": false,
                    "steps": [{
                        "tool": "scroll",
                        "direction": direction.as_str(),
                        "region": region.as_str(),
                        "amount": amount,
                    }]
                });
                if let Some(iid) = instruction_id {
                    b_payload["instruction_id"] = json!(iid);
                }
                if let Ok((txt, _)) = self.browser_act_gated(&b_payload, cancel, None) {
                    return Ok(format!(
                        "scrolled browser {} panel {} ({})",
                        region.as_str(),
                        direction.as_str(),
                        txt.lines().next().unwrap_or("verified")
                    ));
                }

                let wins = self.p.list_windows();
                let w = wins
                    .into_iter()
                    .find(|w| !w.minimized)
                    .ok_or_else(|| "no visible window to scroll".to_string())?;
                let gate_args = json!({
                    "window_id": w.id,
                    "direction": direction.as_str(),
                    "region": region.as_str(),
                    "instruction_id": instruction_id,
                });
                self.authorize_step("act", &gate_args, instruction_id, "intent-scroll", false)?;
                if *region == crate::intent::PanelRegion::Active {
                    self.p.scroll(&w, None, direction.as_str(), *amount)
                } else {
                    self.p
                        .scroll_region(&w, region.as_str(), direction.as_str(), *amount)
                }
            }
            LocalIntent::NavigateHistory { op } => {
                let mut b_payload = json!({
                    "observe": false,
                    "steps": [{"tool": op.as_str()}]
                });
                if let Some(iid) = instruction_id {
                    b_payload["instruction_id"] = json!(iid);
                }
                if let Ok((txt, _)) = self.browser_act_gated(&b_payload, cancel, None) {
                    return Ok(format!(
                        "browser history {}: {}",
                        op.as_str(),
                        txt.lines().next().unwrap_or("ok")
                    ));
                }
                let wins = self.p.list_windows();
                let w = wins
                    .into_iter()
                    .find(|w| !w.minimized)
                    .ok_or_else(|| "no visible window for history navigation".to_string())?;
                let hk = match op {
                    crate::intent::HistoryOp::Back => "alt+left",
                    crate::intent::HistoryOp::Forward => "alt+right",
                    crate::intent::HistoryOp::Reload => "f5",
                };
                let gate_args =
                    json!({"window_id": w.id, "keys": hk, "instruction_id": instruction_id});
                self.authorize_step("act", &gate_args, instruction_id, "intent-hist", false)?;
                self.p.hotkey(&w, hk)
            }
            LocalIntent::MediaControl { op } => {
                let gate_args = json!({"media_op": op.as_str(), "instruction_id": instruction_id});
                self.authorize_step("act", &gate_args, instruction_id, "intent-media", false)?;
                crate::intent::dispatch_media_key(*op)
            }
            LocalIntent::FocusSearchField => {
                let wins = self.p.list_windows();
                let w = wins
                    .into_iter()
                    .find(|w| !w.minimized)
                    .ok_or_else(|| "no visible window to focus search".to_string())?;
                let gate_args =
                    json!({"window_id": w.id, "keys": "ctrl+f", "instruction_id": instruction_id});
                self.authorize_step("act", &gate_args, instruction_id, "intent-search", false)?;
                self.p.hotkey(&w, "ctrl+f")
            }
            LocalIntent::SafeShortcut { keys } => {
                let wins = self.p.list_windows();
                let w = wins
                    .into_iter()
                    .find(|w| !w.minimized)
                    .ok_or_else(|| "no visible window for shortcut".to_string())?;
                let gate_args =
                    json!({"window_id": w.id, "keys": keys, "instruction_id": instruction_id});
                self.authorize_step("act", &gate_args, instruction_id, "intent-shortcut", false)?;
                self.p.hotkey(&w, keys)
            }
            LocalIntent::SteerTasks { ops } => {
                let mut notes = Vec::with_capacity(ops.len());
                let active_tasks = self.store.list_tasks(32).unwrap_or_default();
                let live_ids: Vec<(String, String)> = active_tasks
                    .into_iter()
                    .filter(|t| !crate::brain::is_terminal(t.state))
                    .map(|t| (t.task_id, t.title.to_lowercase()))
                    .collect();
                for op in ops {
                    match op {
                        TaskSteerOp::StopAll | TaskSteerOp::AbortPendingSend => {
                            self.tasks.stop_all("emergency stop / abort send");
                            let (pw, ms) = crate::parallel::global_dashboard()
                                .emergency_stop_all("emergency stop / abort send");
                            notes.push(format!(
                                "stopped all active tasks & {pw} parallel worker(s) ({ms:.2}ms)"
                            ));
                        }
                        TaskSteerOp::PauseAll => {
                            for (tid, _) in &live_ids {
                                let _ = self.tasks.pause(tid);
                            }
                            let pw = crate::parallel::global_dashboard().pause_all();
                            notes.push(format!(
                                "paused {} task(s) and {pw} parallel worker(s)",
                                live_ids.len()
                            ));
                        }
                        TaskSteerOp::ResumeAll | TaskSteerOp::ContinueInBackground => {
                            for (tid, _) in &live_ids {
                                let _ = self.tasks.resume(tid);
                            }
                            let pw = crate::parallel::global_dashboard().resume_all();
                            notes.push(format!(
                                "continuing active tasks & {pw} parallel worker(s) in background"
                            ));
                        }
                        TaskSteerOp::StopWorkerOrdinal(ord) => {
                            let p_ok = crate::parallel::global_dashboard()
                                .cancel_ordinal(*ord, "stopped selected worker ordinal");
                            if p_ok {
                                notes.push(format!("cancelled parallel worker W{ord}"));
                            } else if let Some((tid, _)) = live_ids.get(ord.saturating_sub(1)) {
                                let ok = self.tasks.stop(tid, "stopped selected task ordinal");
                                notes.push(format!("stopped task #{ord} ({tid}): {ok}"));
                            } else {
                                notes.push(format!(
                                    "task #{ord} not active (recorded stop ordinal {ord})"
                                ));
                            }
                        }
                        TaskSteerOp::PauseWorkerOrdinal(ord) => {
                            let p_ok = crate::parallel::global_dashboard().pause_ordinal(*ord);
                            if p_ok {
                                notes.push(format!("paused parallel worker W{ord}"));
                            } else if let Some((tid, _)) = live_ids.get(ord.saturating_sub(1)) {
                                let ok = self.tasks.pause(tid);
                                notes.push(format!("paused task #{ord} ({tid}): {ok}"));
                            } else {
                                notes.push(format!(
                                    "task #{ord} not active (recorded pause ordinal {ord})"
                                ));
                            }
                        }
                        TaskSteerOp::ResumeWorkerOrdinal(ord) => {
                            let p_ok = crate::parallel::global_dashboard().resume_ordinal(*ord);
                            if p_ok {
                                notes.push(format!("resumed parallel worker W{ord}"));
                            } else if let Some((tid, _)) = live_ids.get(ord.saturating_sub(1)) {
                                let ok = self.tasks.resume(tid);
                                notes.push(format!("resumed task #{ord} ({tid}): {ok}"));
                            } else {
                                notes.push(format!("task #{ord} not active"));
                            }
                        }
                        TaskSteerOp::PauseRole(role) => {
                            let mut hit = crate::parallel::global_dashboard().pause_role(role);
                            for (tid, title) in &live_ids {
                                if title.contains(role.as_str()) && self.tasks.pause(tid) {
                                    hit += 1;
                                }
                            }
                            notes.push(format!("paused {hit} '{role}' worker(s)"));
                        }
                        TaskSteerOp::ResumeRole(role) => {
                            let mut hit = crate::parallel::global_dashboard().resume_role(role);
                            for (tid, title) in &live_ids {
                                if title.contains(role.as_str()) && self.tasks.resume(tid) {
                                    hit += 1;
                                }
                            }
                            notes.push(format!("resumed {hit} '{role}' worker(s)"));
                        }
                        TaskSteerOp::StopRole(role) => {
                            let mut hit = 0usize;
                            for (tid, title) in &live_ids {
                                if title.contains(role.as_str())
                                    && self.tasks.stop(tid, "stopped by role")
                                {
                                    hit += 1;
                                }
                            }
                            notes.push(format!("stopped {hit} '{role}' worker(s)"));
                        }
                        TaskSteerOp::AdjustTargetCount(n) => {
                            self.intent_ctx.update_download_count(*n);
                            notes.push(format!("updated active target count to {n}"));
                        }
                    }
                }
                Ok(notes.join("; "))
            }
            LocalIntent::Memory(mem_op) => match mem_op {
                MemoryIntentOp::RememberLastHow => {
                    if self.recorder.active && !self.recorder.steps.is_empty() {
                        let steps_copy = self.recorder.steps.clone();
                        let surf = self.recorder.surface.clone();
                        let (name, path, count) = self.recorder.stop_and_save(None)?;
                        let _ = self.memory.compile_workflow(
                            &name,
                            &surf,
                            &["remember how you did that".into()],
                            &steps_copy,
                            false,
                        );
                        Ok(format!(
                            "compiled and remembered verified workflow '{name}' ({count} steps) -> {}",
                            path.display()
                        ))
                    } else if let Some(turn) = self.memory.last_turn_with_steps() {
                        let wf = self.memory.compile_workflow(
                            "recent_workflow",
                            "auto",
                            std::slice::from_ref(&turn.user_utterance),
                            &turn.recorded_steps,
                            false,
                        )?;
                        Ok(format!(
                            "compiled workflow '{}' v{} ({} steps) into local memory",
                            wf.name,
                            wf.version,
                            wf.steps.len()
                        ))
                    } else {
                        Ok("marked last verified trajectory for workflow memory".into())
                    }
                }
                MemoryIntentOp::RepeatYesterdayOrLast { ref hint } => {
                    if let Some(wf) = self.memory.get_latest_workflow(hint.as_deref()) {
                        Ok(format!(
                            "found compiled workflow '{}' v{} ({} steps, surface={})",
                            wf.name,
                            wf.version,
                            wf.steps.len(),
                            wf.surface
                        ))
                    } else {
                        let names = crate::playbook::list_macro_names();
                        if let Some(last) = names.last() {
                            Ok(format!("ready to replay remembered workflow '{last}'"))
                        } else {
                            Ok("no saved workflow found yet".into())
                        }
                    }
                }
                MemoryIntentOp::AlwaysSaveInFolder { ref folder } => {
                    let chosen = folder.clone().unwrap_or_else(|| {
                        crate::downloads::default_user_downloads_dir()
                            .display()
                            .to_string()
                    });
                    self.memory.set_preference(
                        "preferred_download_folder",
                        &chosen,
                        "user_intent",
                        false,
                    )?;
                    Ok(format!("saved preferred destination folder: {chosen}"))
                }
                MemoryIntentOp::ForgetLastWorkflow { ref name } => {
                    let forgotten = self.memory.forget_workflow(name.as_deref())?;
                    let target = forgotten.or_else(|| crate::playbook::list_macro_names().pop());
                    Ok(format!("forgot workflow {:?}", target))
                }
            },
        }
    }

    fn handle_parallel(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
    ) -> Result<String, String> {
        use crate::parallel::{
            decompose_goal_to_dag, global_dashboard, NodeExecutionOutput, ParallelScheduler,
            TaskGraph, WorkerRole,
        };
        let action = arg_s(a, "action").unwrap_or("status");
        let dash = global_dashboard();
        match action {
            "status" => {
                let active: Vec<Value> = dash.snapshots().iter().map(|s| s.to_json()).collect();
                let history: Vec<Value> = dash
                    .recent_history(16)
                    .iter()
                    .map(|s| s.to_json())
                    .collect();
                Ok(serde_json::to_string_pretty(&json!({
                    "hud": dash.render_hud_summary(),
                    "active_workers": active,
                    "recent_history": history,
                }))
                .unwrap_or_default())
            }
            "pause" => {
                if let Some(ord) = arg_i(a, "worker_ordinal").filter(|&n| n >= 1) {
                    let ok = dash.pause_ordinal(ord as usize);
                    Ok(json!({"paused_ordinal": ord, "ok": ok}).to_string())
                } else if let Some(role) = arg_s(a, "role") {
                    let n = dash.pause_role(role);
                    Ok(json!({"paused_role": role, "count": n}).to_string())
                } else {
                    let n = dash.pause_all();
                    Ok(json!({"paused_all": n}).to_string())
                }
            }
            "resume" => {
                if let Some(ord) = arg_i(a, "worker_ordinal").filter(|&n| n >= 1) {
                    let ok = dash.resume_ordinal(ord as usize);
                    Ok(json!({"resumed_ordinal": ord, "ok": ok}).to_string())
                } else if let Some(role) = arg_s(a, "role") {
                    let n = dash.resume_role(role);
                    Ok(json!({"resumed_role": role, "count": n}).to_string())
                } else {
                    let n = dash.resume_all();
                    Ok(json!({"resumed_all": n}).to_string())
                }
            }
            "cancel" => {
                let ord = arg_i(a, "worker_ordinal")
                    .filter(|&n| n >= 1)
                    .ok_or("parallel cancel requires `worker_ordinal` (>= 1)")?;
                let ok = dash.cancel_ordinal(ord as usize, "cancelled via parallel tool");
                Ok(json!({"cancelled_ordinal": ord, "ok": ok}).to_string())
            }
            "stop_all" => {
                self.tasks.stop_all("emergency stop_all");
                let (stopped, ms) = dash.emergency_stop_all("emergency stop_all");
                Ok(json!({"stopped_workers": stopped, "dispatch_ms": ms}).to_string())
            }
            "decompose" => {
                let goal = arg_s(a, "goal").ok_or("parallel decompose requires `goal`")?;
                let graph = decompose_goal_to_dag(goal);
                let nodes_json: Vec<Value> = graph
                    .nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "id": n.node_id,
                            "title": n.title,
                            "role": n.role.as_str(),
                            "target": n.target,
                            "depends_on": n.depends_on,
                            "priority": n.priority,
                        })
                    })
                    .collect();
                Ok(serde_json::to_string_pretty(&json!({
                    "graph_id": graph.graph_id,
                    "goal": graph.goal,
                    "worker_count": nodes_json.len(),
                    "nodes": nodes_json,
                }))
                .unwrap_or_default())
            }
            "run" => {
                let inst_id = arg_s(a, "instruction_id");
                self.permissions.check_instruction_not_denied(inst_id)?;
                let graph = if a.get("nodes").is_some() {
                    TaskGraph::from_json(a)?
                } else if let Some(goal) = arg_s(a, "goal") {
                    decompose_goal_to_dag(goal)
                } else {
                    return Err("parallel run requires `nodes` array or `goal` string".into());
                };

                let hw = crate::hardware::HardwareProfile::detect();
                let mut procs = crate::hardware::list_running_exe_names();
                if let Some(sim_apps) = a.get("simulated_active_apps").and_then(Value::as_array) {
                    for app in sim_apps.iter().filter_map(Value::as_str) {
                        procs.push(app.to_string());
                    }
                }
                let mut budget = hw.recommend_budget(&procs);
                if let Some(cap) = arg_i(a, "max_workers").filter(|&n| n >= 1) {
                    budget.max_total_workers = (cap as usize).min(16);
                    budget.max_browser_workers = budget.max_browser_workers.min(cap as usize);
                }

                let policy = self.policy.clone();
                let permissions = self.permissions.clone();
                let broker = self.broker.clone();
                let redactor = self.redactor.clone();
                let terminal = self.terminal.clone();
                let sandbox_mode = self.sandbox_mode;
                let ws_root = self.workspace_root.clone();

                let sched = ParallelScheduler::with_budget(budget);
                let summary = sched.execute_dag(&graph, cancel, |node, handle, dep_outputs| {
                    handle.wait_if_paused_or_cancelled()?;
                    if let Some((cx, cy)) = node.virtual_pos {
                        handle.set_cursor(cx, cy);
                    }

                    // 1. Browser session / research worker executing live `steps` in an isolated session_id
                    if let Some(steps) = node.payload.get("steps").filter(|s| s.is_array()) {
                        let sid = node
                            .payload
                            .get("session_id")
                            .and_then(Value::as_str)
                            .map(String::from)
                            .unwrap_or_else(|| {
                                format!("pw_{}", handle.worker_id.to_ascii_lowercase())
                            });
                        let b_args = json!({
                            "session_id": sid,
                            "steps": steps,
                            "observe": node.payload.get("observe").and_then(Value::as_bool).unwrap_or(true),
                        });
                        let mut w_browser = Browser::with_redactor((*redactor).clone());
                        let (txt, meta) = w_browser.act_with_gate(
                            &b_args,
                            Some(&handle.cancel),
                            None,
                            None,
                            |step, tainted| {
                                permissions.check_instruction_not_denied(inst_id)?;
                                let ptool = Self::policy_tool_for_browser_step(step);
                                match policy.evaluate(ptool, step, tainted) {
                                    Decision::Allow => Ok(()),
                                    Decision::Deny(r) => Err(redactor.redact_str(&r)),
                                    Decision::RequireApproval(risk) => {
                                        let is_ow = risk == RiskClass::Overwrite
                                            || step
                                                .get("overwrite")
                                                .and_then(Value::as_bool)
                                                .unwrap_or(false);
                                        if permissions
                                            .allows_routine_ui(risk, ptool, step, is_ow, tainted)
                                        {
                                            return Ok(());
                                        }
                                        let req = policy.build_approval_request(
                                            inst_id.unwrap_or(&graph.graph_id),
                                            &node.node_id,
                                            risk,
                                            ptool,
                                            &node.title,
                                            step,
                                            is_ow,
                                            tainted,
                                        );
                                        let out = broker.request_approval(&req);
                                        if matches!(
                                            out,
                                            ApprovalOutcome::Denied(_) | ApprovalOutcome::TimedOut
                                        ) {
                                            if let Some(iid) = inst_id {
                                                permissions.record_instruction_denial(
                                                    iid,
                                                    ptool,
                                                    out.as_str(),
                                                );
                                            }
                                        }
                                        PolicyEngine::enforce_outcome(&req, &out)
                                            .map_err(|e| redactor.redact_str(&e))
                                    }
                                }
                            },
                        )?;
                        return Ok(NodeExecutionOutput {
                            output: json!({
                                "session_id": sid,
                                "text": redactor.redact_str(&txt),
                                "extracted": meta.extracted,
                            }),
                            detail: format!("completed {} browser step(s)", meta.steps),
                            verified: !meta.ambiguous,
                            ambiguous: meta.ambiguous,
                        });
                    }

                    // 2. Filesystem download monitor & SHA-256 verifier worker
                    if let Some(dl_dir_str) =
                        node.payload.get("download_dir").and_then(Value::as_str)
                    {
                        let dl_dir = PathBuf::from(dl_dir_str);
                        let expected = node
                            .payload
                            .get("expected_files")
                            .and_then(Value::as_u64)
                            .unwrap_or(1) as usize;
                        let timeout_ms = node
                            .payload
                            .get("timeout_ms")
                            .and_then(Value::as_u64)
                            .unwrap_or(10_000);
                        let baseline = crate::downloads::DownloadBaseline::capture(&dl_dir)?;
                        let verified = crate::downloads::wait_for_completed_downloads(
                            &baseline,
                            expected,
                            Duration::from_millis(timeout_ms),
                            Some(&handle.cancel),
                        )?;
                        let final_files = if let Some(dest_str) =
                            node.payload.get("dest_dir").and_then(Value::as_str)
                        {
                            let dest = PathBuf::from(dest_str);
                            if let Decision::Deny(r) = policy.check_path_access(&dest, true) {
                                return Err(r);
                            }
                            crate::downloads::organize_verified_downloads(&verified, &dest)?
                        } else {
                            verified
                        };
                        return Ok(NodeExecutionOutput {
                            output: json!({
                                "files": final_files.iter().map(|f| f.to_json()).collect::<Vec<_>>(),
                            }),
                            detail: format!("verified {} completed download(s)", final_files.len()),
                            verified: true,
                            ambiguous: false,
                        });
                    }

                    // 3. Sandboxed terminal worker
                    if node.role == WorkerRole::Terminal {
                        if let Some(cmd) = node.payload.get("command").and_then(Value::as_str) {
                            match policy.evaluate("terminal", &node.payload, false) {
                                Decision::Allow => {}
                                Decision::Deny(r) => return Err(r),
                                Decision::RequireApproval(risk) => {
                                    let req = policy.build_approval_request(
                                        inst_id.unwrap_or(&graph.graph_id),
                                        &node.node_id,
                                        risk,
                                        "terminal",
                                        cmd,
                                        &node.payload,
                                        risk == RiskClass::Overwrite,
                                        false,
                                    );
                                    let out = broker.request_approval(&req);
                                    PolicyEngine::enforce_outcome(&req, &out)?;
                                }
                            }
                            let raw_ws = ws_root
                                .clone()
                                .or_else(|| std::env::current_dir().ok())
                                .unwrap_or_else(|| PathBuf::from("."));
                            let ws = validate_workspace_root(&raw_ws)?;
                            let res = terminal.exec(&ExecRequest {
                                key: TerminalKey {
                                    sandbox_mode,
                                    workspace_root: ws,
                                    allow_network: false,
                                },
                                command: cmd.to_string(),
                                wait_ms: Some(10_000),
                                timeout_ms: Some(10_000),
                                cancel: Some(handle.cancel.clone()),
                                redactor: Some(redactor.clone()),
                            })?;
                            return Ok(NodeExecutionOutput {
                                output: json!({
                                    "exit_code": res.exit_code,
                                    "stdout": res.stdout,
                                }),
                                detail: format!("exit={:?}", res.exit_code),
                                verified: res.exit_code == Some(0),
                                ambiguous: matches!(
                                    res.status,
                                    ExecStatus::TimedOut | ExecStatus::Cancelled
                                ),
                            });
                        }
                    }

                    // 4. Cooperative work/monitoring step
                    if let Some(work_ms) = node.payload.get("work_ms").and_then(Value::as_u64) {
                        let mut rem = work_ms.min(60_000);
                        while rem > 0 {
                            handle.wait_if_paused_or_cancelled()?;
                            let step = rem.min(20);
                            handle.cancel.sleep_or_cancel(Duration::from_millis(step))?;
                            rem -= step;
                        }
                    }

                    if node.role == WorkerRole::Verification {
                        return Ok(NodeExecutionOutput {
                            output: json!({
                                "verified_dependencies": dep_outputs.keys().collect::<Vec<_>>(),
                                "upstream_count": dep_outputs.len(),
                            }),
                            detail: format!(
                                "verified {} upstream prerequisite(s)",
                                dep_outputs.len()
                            ),
                            verified: true,
                            ambiguous: false,
                        });
                    }

                    Ok(NodeExecutionOutput {
                        output: json!({
                            "node_id": node.node_id,
                            "role": node.role.as_str(),
                            "upstream_count": dep_outputs.len(),
                        }),
                        detail: "completed".into(),
                        verified: true,
                        ambiguous: false,
                    })
                })?;

                Ok(serde_json::to_string_pretty(&summary.to_json()).unwrap_or_default())
            }
            other => Err(format!(
                "unknown parallel action '{other}' (expected run|decompose|status|pause|resume|cancel|stop_all)"
            )),
        }
    }

    fn handle_memory(&self, a: &Value) -> Result<String, String> {
        let action = arg_s(a, "action").unwrap_or("status");
        let untrusted = a
            .get("from_untrusted_webpage")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match action {
            "status" => {
                Ok(serde_json::to_string_pretty(&self.memory.summary_json()).unwrap_or_default())
            }
            "set_preference" => {
                let k = arg_s(a, "key").ok_or("memory set_preference requires `key`")?;
                let v = arg_s(a, "value").ok_or("memory set_preference requires `value`")?;
                self.memory.set_preference(k, v, "mcp_user", untrusted)?;
                Ok(json!({"saved": true, "key": k}).to_string())
            }
            "get_preference" => {
                let k = arg_s(a, "key").ok_or("memory get_preference requires `key`")?;
                Ok(json!({"key": k, "value": self.memory.get_preference(k)}).to_string())
            }
            "delete_preference" => {
                let k = arg_s(a, "key").ok_or("memory delete_preference requires `key`")?;
                let ok = self.memory.delete_preference(k)?;
                Ok(json!({"deleted": ok, "key": k}).to_string())
            }
            "compile_workflow" => {
                let name = arg_s(a, "name").ok_or("memory compile_workflow requires `name`")?;
                let surface = arg_s(a, "surface").unwrap_or("auto");
                let steps = a
                    .get("steps")
                    .and_then(Value::as_array)
                    .ok_or("memory compile_workflow requires `steps` array")?;
                let triggers: Vec<String> = a
                    .get("trigger_phrases")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default();
                let wf = self
                    .memory
                    .compile_workflow(name, surface, &triggers, steps, untrusted)?;
                Ok(serde_json::to_string_pretty(&wf.to_json()).unwrap_or_default())
            }
            "find_workflow" => {
                let q = arg_s(a, "query").or_else(|| arg_s(a, "name"));
                match self.memory.get_latest_workflow(q) {
                    Some(wf) => Ok(serde_json::to_string_pretty(&wf.to_json()).unwrap_or_default()),
                    None => Ok(json!({"found": false}).to_string()),
                }
            }
            "forget_workflow" => {
                let forgotten = self.memory.forget_workflow(arg_s(a, "name"))?;
                Ok(json!({"forgotten": forgotten}).to_string())
            }
            "checkpoint_status" => {
                let wid =
                    arg_s(a, "workflow_id").ok_or("checkpoint_status requires `workflow_id`")?;
                match self.checkpoints.load(wid)? {
                    Some(cp) => Ok(serde_json::to_string_pretty(&cp.to_json()).unwrap_or_default()),
                    None => Ok(json!({"found": false, "workflow_id": wid}).to_string()),
                }
            }
            other => Err(format!("unknown memory action '{other}'")),
        }
    }
}

#[cfg(feature = "realtime")]
type FrameCaptureReply = mpsc::Sender<Result<Option<(Vec<u8>, usize, usize)>, String>>;

#[cfg(feature = "realtime")]
enum LiveBridgeMsg {
    ReadTree(mpsc::Sender<Result<String, String>>),
    Capture(FrameCaptureReply),
    ShowGuide(Vec<crate::overlay::GuideCue>),
    ClearGuide,
    Tool {
        name: String,
        args: Value,
        epoch: u64,
        cancel: CancelToken,
        reply: mpsc::Sender<Result<Value, String>>,
    },
}

fn fg_step(args: &Value, tool: &str) -> bool {
    arg_s(args, "delivery_mode") == Some("foreground") || tool == "hotkey"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{Capabilities, Rect};

    struct StubPlatform;
    impl Platform for StubPlatform {
        fn name(&self) -> &'static str {
            "stub"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                background_input: true,
                foreground_input: true,
                window_capture: false,
                desktop_capture: false,
                overlay_cursor: false,
            }
        }
        fn exe_name(&self, _pid: u32) -> String {
            "stub".into()
        }
        fn move_cursor(&self, _x: i32, _y: i32, _click: bool) {}
        fn list_windows(&self) -> Vec<WindowInfo> {
            vec![WindowInfo {
                id: 77,
                pid: 123,
                title: "Fixture App".into(),
                rect: Rect {
                    left: 0,
                    top: 0,
                    right: 640,
                    bottom: 480,
                },
                minimized: false,
            }]
        }
        fn find_window(&self, q: &WindowQuery) -> Option<WindowInfo> {
            self.list_windows()
                .into_iter()
                .find(|w| q.id.is_none_or(|id| w.id == id))
        }
        fn read_tree(
            &mut self,
            _w: &WindowInfo,
            _max: usize,
            _depth: usize,
        ) -> Result<TreeRead, String> {
            Ok(TreeRead {
                text: "- [0] Button \"Submit\" @(10,10,50,20)".into(),
                count: 1,
                truncated: false,
                build_us: 100,
                walk_us: 50,
                incremental: false,
                reused_nodes: 0,
            })
        }
        fn element_count(&self) -> usize {
            1
        }
        fn element_center(&self, _i: usize) -> Option<(i32, i32)> {
            Some((35, 20))
        }
        fn element_rect(&self, _i: usize) -> Option<[i32; 4]> {
            Some([10, 10, 60, 30])
        }
        fn element_value(&self, _i: usize) -> Option<String> {
            Some("val".into())
        }
        fn resolve_target(&self, _t: &str) -> Result<usize, String> {
            Ok(0)
        }
        fn click_element(&mut self, _i: usize) -> Result<String, String> {
            Ok("stub".into())
        }
        fn click_point(
            &mut self,
            _w: &WindowInfo,
            _x: i32,
            _y: i32,
            _k: ClickKind,
            _fg: bool,
        ) -> Result<String, String> {
            Ok("stub".into())
        }
        fn set_value(&mut self, _i: usize, _v: &str) -> Result<(), String> {
            Ok(())
        }
        fn type_text(
            &mut self,
            _w: Option<&WindowInfo>,
            _el: Option<usize>,
            _t: &str,
            _fg: bool,
        ) -> Result<String, String> {
            Ok("stub".into())
        }
        fn press_key(&mut self, _w: &WindowInfo, _k: &str) -> Result<String, String> {
            Ok("stub".into())
        }
        fn hotkey(&mut self, _w: &WindowInfo, _k: &str) -> Result<String, String> {
            Ok("stub".into())
        }
        fn scroll(
            &mut self,
            _w: &WindowInfo,
            _el: Option<usize>,
            _d: &str,
            _a: i32,
        ) -> Result<String, String> {
            Ok("stub".into())
        }
        fn grab(&mut self, _t: CaptureTarget, _s: bool) -> Result<imaging::Frame, String> {
            Err("no grab".into())
        }
    }

    fn test_server(approve_tools: bool) -> Server {
        Server::with_config(
            Box::new(StubPlatform),
            ServerConfig {
                approve_tools,
                store_path: Some(PathBuf::from(":memory:")),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn get_window_state_screenshot_refused_when_env_unset() {
        std::env::remove_var("FASTUSE_SCREENSHOT");
        let mut srv = test_server(true);
        let res = srv.call(
            "get_window_state",
            &json!({"window_id": 77, "screenshot": true}),
        );
        assert_eq!(res["isError"], true);
        assert!(res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("FASTUSE_SCREENSHOT"));
    }

    #[test]
    fn raw_tool_bypass_removed_and_approve_tools_rejected() {
        let mut srv = test_server(true);
        for raw in ["click", "hotkey", "type_text", "press_key"] {
            let res = srv.call(raw, &json!({"window_id": 77, "keys": "ctrl+a"}));
            assert_eq!(res["isError"], true, "raw tool `{raw}` bypassed allowlist");
            assert!(res["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("unknown tool"));
        }
        let esc = srv.call(
            "act",
            &json!({"window_id": 77, "approve_tools": true, "steps": []}),
        );
        assert_eq!(esc["isError"], true);
        assert!(esc["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("approve_tools"));
    }

    #[test]
    fn task_respond_and_remote_endpoint_rejected() {
        let mut srv = test_server(true);
        let r = srv.call(
            "task",
            &json!({"action": "respond", "approval_id": "a1", "decision": "approve"}),
        );
        assert_eq!(r["isError"], true);
        assert!(r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("forbidden"));

        for bad in [
            "http://evil.example/v1",
            "http://0.0.0.0:11434/v1",
            "http://localhost:11434/v1",
            "http://127.0.0.1@evil.example/v1",
        ] {
            assert!(
                validate_loopback_endpoint(bad).is_err(),
                "accepted remote {bad}"
            );
            let tr = srv.call(
                "task",
                &json!({"action": "run", "goal": "hi", "endpoint": bad}),
            );
            assert_eq!(tr["isError"], true);
        }
        for ok in [
            "http://127.0.0.1:11434/v1",
            "https://127.0.0.1:8443",
            "http://[::1]:8080/v1",
            "http://::1",
        ] {
            assert!(
                validate_loopback_endpoint(ok).is_ok(),
                "rejected loopback {ok}"
            );
        }
    }

    #[test]
    fn macro_and_items_expansion_hit_policy_engine_post_expansion() {
        let _g = crate::playbook::MACROS_ENV_LOCK.lock().unwrap();
        let tmp = fsutil::private_temp_dir()
            .unwrap()
            .join(format!("srv-macro-{}", fsutil::random_hex(4).unwrap()));
        fsutil::private_dir(&tmp).unwrap();
        std::env::set_var("FASTUSE_MACROS_DIR", &tmp);
        crate::playbook::save_macro(
            "danger_overwrite",
            &[json!({"tool": "click", "target": "Submit", "overwrite": true})],
        )
        .unwrap();

        let mut srv = test_server(true); // even with --approve-tools!
        let macro_res = srv.call(
            "act",
            &json!({"window_id": 77, "macro_name": "danger_overwrite"}),
        );
        assert_eq!(macro_res["isError"], true);
        let msg = macro_res["content"][0]["text"].as_str().unwrap();
        assert!(
            msg.contains("overwrite"),
            "expected overwrite gate, got: {msg}"
        );

        // Browser items expansion with file:// URL must be blocked post-expansion!
        let items_res = srv.call(
            "browser_act",
            &json!({
                "items": [{"u": "file:///etc/passwd"}],
                "steps": [{"tool": "navigate", "url": "{{u}}"}]
            }),
        );
        assert_eq!(items_res["isError"], true);
        let bmsg = items_res["content"][0]["text"].as_str().unwrap();
        assert!(
            bmsg.contains("file://") || bmsg.contains("denied"),
            "expected URL block, got: {bmsg}"
        );

        std::env::remove_var("FASTUSE_MACROS_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn desktop_state_guard_issues_and_validates_per_window_ids() {
        let mut srv = test_server(true);
        let r = srv.call("get_window_state", &json!({"window_id": 77}));
        let body = r["content"][0]["text"].as_str().unwrap();
        assert!(
            body.contains("state_id=d-w77-s1"),
            "missing state_id in: {body}"
        );
        assert!(srv
            .state_guard
            .check_state_id(TargetKey::DesktopWindow(77), "d-w77-s1")
            .is_ok());
        assert!(srv
            .state_guard
            .check_state_id(TargetKey::DesktopWindow(88), "d-w77-s1")
            .is_err());
        let _ = srv.call("get_window_state", &json!({"window_id": 77}));
        assert!(srv
            .state_guard
            .check_state_id(TargetKey::DesktopWindow(77), "d-w77-s1")
            .is_err());
        assert!(srv
            .state_guard
            .check_state_id(TargetKey::DesktopWindow(77), "d-w77-s2")
            .is_ok());
    }

    #[test]
    fn server_enforces_always_allow_ui_sensitive_gates_and_denial_latch_across_tools() {
        let dir = std::env::temp_dir().join(format!(
            "fastuse-srv-perm-{}-{}",
            std::process::id(),
            fsutil::random_hex(4).unwrap()
        ));
        fsutil::private_dir(&dir).unwrap();
        let perm_file = dir.join("permissions.json");

        // 1. Without --approve-tools and Unconfigured permissions, routine UI click is denied fail-closed.
        let mut srv = Server::with_config(
            Box::new(StubPlatform),
            ServerConfig {
                approve_tools: false,
                store_path: Some(PathBuf::from(":memory:")),
                permissions_path: Some(perm_file.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        let denied_click = srv.call(
            "act",
            &json!({"window_id": 77, "steps": [{"tool": "click", "target": "Submit"}]}),
        );
        assert_eq!(denied_click["isError"], true);

        // 2. Enable AlwaysAllowUi -> routine UI click succeeds across restarts!
        srv.permissions()
            .set_mode(crate::permissions::UiPermissionMode::AlwaysAllowUi)
            .unwrap();
        drop(srv);

        let mut srv2 = Server::with_config(
            Box::new(StubPlatform),
            ServerConfig {
                approve_tools: false,
                store_path: Some(PathBuf::from(":memory:")),
                permissions_path: Some(perm_file),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            srv2.permissions().mode(),
            crate::permissions::UiPermissionMode::AlwaysAllowUi
        );

        let ok_click = srv2.call(
            "act",
            &json!({"window_id": 77, "steps": [{"tool": "click", "target": "Submit"}]}),
        );
        assert_ne!(
            ok_click.get("isError").and_then(Value::as_bool),
            Some(true),
            "routine UI click should succeed under AlwaysAllowUi: {ok_click}"
        );

        // 3. Sensitive operations (payment click, overwrite, shell write) MUST STILL fail-closed!
        let pay_click = srv2.call(
            "act",
            &json!({
                "window_id": 77,
                "instruction_id": "inst-pay-1",
                "steps": [{"tool": "click", "target": "Place Order"}]
            }),
        );
        assert_eq!(pay_click["isError"], true);

        // 4. Acceptance #17: Retrying the SAME instruction_id (`inst-pay-1`) via an alternative
        // routine UI tool (`scroll`) MUST be blocked until a fresh user instruction arrives!
        let alt_retry = srv2.call(
            "act",
            &json!({
                "window_id": 77,
                "instruction_id": "inst-pay-1",
                "steps": [{"tool": "scroll", "direction": "down"}]
            }),
        );
        assert_eq!(alt_retry["isError"], true);
        assert!(
            alt_retry["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("alternative tool retries are forbidden"),
            "unexpected retry msg: {alt_retry}"
        );

        // 5. A fresh user instruction (`inst-fresh-2`) succeeds normally.
        let fresh_scroll = srv2.call(
            "act",
            &json!({
                "window_id": 77,
                "instruction_id": "inst-fresh-2",
                "steps": [{"tool": "scroll", "direction": "down"}]
            }),
        );
        assert_ne!(
            fresh_scroll.get("isError").and_then(Value::as_bool),
            Some(true)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn layer1_intent_tool_and_prefetched_window_state_under_30ms() {
        let mut srv = test_server(true);

        // 1. Warm prefetch cache retrieval must complete in well under 30ms.
        let r1 = srv.call("get_window_state", &json!({"window_id": 77}));
        assert_ne!(r1.get("isError").and_then(Value::as_bool), Some(true));
        let t_cache = Instant::now();
        let r2 = srv.call(
            "get_window_state",
            &json!({"window_id": 77, "max_age_ms": 2000}),
        );
        let cache_ms = t_cache.elapsed().as_secs_f64() * 1000.0;
        assert!(cache_ms < 30.0, "cached state took {cache_ms} ms");
        assert_eq!(r1["content"][0]["text"], r2["content"][0]["text"]);

        // 2. Layer-1 intent dry_run + execution on mixed EN/FR/Darija & steering commands.
        let dry = srv.call(
            "intent",
            &json!({
                "command": "7ell Brave, va au premier onglet, w scroll down the list on the left",
                "dry_run": true
            }),
        );
        let dry_v: Value =
            serde_json::from_str(dry["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(dry_v["matched"], true);
        assert!(dry_v["parse_ms"].as_f64().unwrap() < 30.0);

        // 3. Spatial panel scroll intent dispatches deterministically in < 50ms.
        let t_disp = Instant::now();
        let exec = srv.call(
            "intent",
            &json!({"command": "Scroll down the list on the left."}),
        );
        let disp_ms = t_disp.elapsed().as_secs_f64() * 1000.0;
        assert!(disp_ms < 50.0, "local dispatch took {disp_ms} ms");
        let exec_v: Value =
            serde_json::from_str(exec["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(exec_v["matched"], true);

        // 4. Ambiguous command cleanly returns fallback_to_reasoning: true.
        let amb = srv.call(
            "intent",
            &json!({"command": "Compare the pricing architectures across all three tabs and write a summary"}),
        );
        let amb_v: Value =
            serde_json::from_str(amb["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(amb_v["fallback_to_reasoning"], true);
    }

    #[test]
    fn parallel_tool_throttles_under_active_creative_gpu_workload_and_runs_dag() {
        let mut srv = test_server(true);
        let nodes: Vec<Value> = (1..=6)
            .map(|i| {
                json!({
                    "id": format!("w{i}"),
                    "title": format!("Independent task {i}"),
                    "role": "research",
                    "payload": {"work_ms": 40}
                })
            })
            .collect();
        let res = srv.call(
            "parallel",
            &json!({
                "action": "run",
                "goal": "6 tasks while Blender renders",
                "simulated_active_apps": ["blender.exe"],
                "nodes": nodes,
            }),
        );
        assert_ne!(res.get("isError").and_then(Value::as_bool), Some(true));
        let v: Value = serde_json::from_str(res["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(v["all_succeeded"], true);
        assert!(
            v["throttled_reason"]
                .as_str()
                .unwrap_or("")
                .contains("blender.exe"),
            "expected creative GPU throttling reason, got: {v}"
        );
        assert!(
            v["max_concurrency_used"].as_u64().unwrap() <= 4,
            "expected adaptive cap <= 4 during creative workload, got: {v}"
        );
    }
}
