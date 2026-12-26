//! Autonomous task engine: strict 9-state lifecycle, budgets, executor seams,
//! policy-gated orchestration, crash-safe resume, and evidence-backed assessment.

pub mod provider;
pub mod skills;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::control::{emit_progress, CancelToken, ProgressEvent, ProgressSink, TaskControl};
use crate::fsutil;
use crate::policy::{ApprovalBroker, Decision, PolicyEngine, RiskClass, UntrustedContent};
use crate::redact::Redactor;
use crate::state_guard::{begin_idempotent, finish_idempotent, request_sha256, IdempotencyCheck};
use crate::store::{ApprovalRecord, IdempotencyState, TaskRecord, TaskStepRecord, TaskStore};

pub use crate::store::TaskState;

use provider::{ChatMessage, ChatRequest, ModelProvider};
use skills::SkillRegistry;

/// Strict 9-state transition table. Terminal states (`Succeeded`, `Failed`, `Stopped`)
/// never transition in place; `replan` spawns a child task referencing `parent_task_id`.
pub fn can_transition(from: TaskState, to: TaskState) -> bool {
    use TaskState::*;
    match (from, to) {
        (Planning, Running | Pausing | Paused | AwaitingInput | Interrupted | Failed | Stopped) => {
            true
        }
        (
            Running,
            Pausing | Paused | AwaitingInput | Interrupted | Succeeded | Failed | Stopped,
        ) => true,
        (Pausing, Paused | Running | Interrupted | Failed | Stopped) => true,
        (Paused, Running | AwaitingInput | Interrupted | Failed | Stopped) => true,
        (AwaitingInput, Running | Paused | Interrupted | Failed | Stopped) => true,
        (Interrupted, Planning | Running | Failed | Stopped) => true,
        (Succeeded | Failed | Stopped, _) => false,
        _ => false,
    }
}

pub fn is_terminal(state: TaskState) -> bool {
    matches!(
        state,
        TaskState::Succeeded | TaskState::Failed | TaskState::Stopped
    )
}

pub fn transition_state(
    store: &dyn TaskStore,
    task_id: &str,
    from: TaskState,
    to: TaskState,
    error: Option<&str>,
) -> Result<(), String> {
    if !can_transition(from, to) {
        return Err(format!(
            "invalid task state transition: {} -> {} (task {task_id})",
            from.as_str(),
            to.as_str()
        ));
    }
    store.update_task_state(task_id, to, error, fsutil::now_ms())
}

#[derive(Clone, Debug)]
pub struct Budget {
    pub max_turns: usize,
    pub max_steps: usize,
    pub max_wall_ms: u64,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
    /// Retries allowed for pending/lookup failures; ALWAYS 0 for dispatched/ambiguous steps.
    pub max_retries_per_step: usize,
    pub max_replans: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            max_turns: 12,
            max_steps: 40,
            max_wall_ms: 300_000,
            max_input_tokens: 120_000,
            max_output_tokens: 16_000,
            max_retries_per_step: 1,
            max_replans: 3,
        }
    }
}

impl Budget {
    pub fn to_json(&self, parent_task_id: Option<&str>, replan_depth: usize) -> Value {
        json!({
            "max_turns": self.max_turns,
            "max_steps": self.max_steps,
            "max_wall_ms": self.max_wall_ms,
            "max_input_tokens": self.max_input_tokens,
            "max_output_tokens": self.max_output_tokens,
            "max_retries_per_step": self.max_retries_per_step,
            "max_replans": self.max_replans,
            "parent_task_id": parent_task_id,
            "replan_depth": replan_depth,
        })
    }

    pub fn from_json(v: &Value) -> Self {
        let d = Self::default();
        Self {
            max_turns: v
                .get("max_turns")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(d.max_turns),
            max_steps: v
                .get("max_steps")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(d.max_steps),
            max_wall_ms: v
                .get("max_wall_ms")
                .and_then(Value::as_u64)
                .unwrap_or(d.max_wall_ms),
            max_input_tokens: v
                .get("max_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(d.max_input_tokens),
            max_output_tokens: v
                .get("max_output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(d.max_output_tokens),
            max_retries_per_step: v
                .get("max_retries_per_step")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(d.max_retries_per_step),
            max_replans: v
                .get("max_replans")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(d.max_replans),
        }
    }

    pub fn check_usage(
        &self,
        turns: usize,
        steps: usize,
        input_tokens: u64,
        output_tokens: u64,
        elapsed_ms: u64,
    ) -> Result<(), String> {
        if turns > self.max_turns {
            return Err(format!(
                "budget exceeded: turns {turns} > {}",
                self.max_turns
            ));
        }
        if steps > self.max_steps {
            return Err(format!(
                "budget exceeded: steps {steps} > {}",
                self.max_steps
            ));
        }
        if input_tokens > self.max_input_tokens {
            return Err(format!(
                "budget exceeded: input_tokens {input_tokens} > {}",
                self.max_input_tokens
            ));
        }
        if output_tokens > self.max_output_tokens {
            return Err(format!(
                "budget exceeded: output_tokens {output_tokens} > {}",
                self.max_output_tokens
            ));
        }
        if elapsed_ms > self.max_wall_ms {
            return Err(format!(
                "budget exceeded: elapsed_ms {elapsed_ms} > {}",
                self.max_wall_ms
            ));
        }
        Ok(())
    }
}

/// Host execution transport seam (remote daemon intentionally deferred).
pub trait HostTransport: Send + Sync {
    fn id(&self) -> &str;
    #[allow(dead_code)]
    fn is_local(&self) -> bool {
        true
    }
}

#[derive(Default)]
pub struct LocalTransport;

impl HostTransport for LocalTransport {
    fn id(&self) -> &str {
        "local"
    }
}

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutorProfile {
    ComputerUse,
    BrowserUse,
    TerminalUse,
}

impl ExecutorProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            ExecutorProfile::ComputerUse => "computer_use",
            ExecutorProfile::BrowserUse => "browser_use",
            ExecutorProfile::TerminalUse => "terminal_use",
        }
    }

    pub fn for_tool(tool: &str) -> Self {
        match tool {
            "terminal" | "shell" | "exec" => ExecutorProfile::TerminalUse,
            "browser_act" | "browser_state" | "browser_tabs" | "browser_navigate" => {
                ExecutorProfile::BrowserUse
            }
            _ => ExecutorProfile::ComputerUse,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExecutorOutput {
    pub text: String,
    pub exit_code: Option<i32>,
    pub url: Option<String>,
    pub window_title: Option<String>,
    pub state: HashMap<String, String>,
    pub is_error: bool,
    pub dispatched: bool,
    pub ambiguous: bool,
    pub tainted: bool,
}

pub trait ComputerUseExecutor: Send + Sync {
    fn execute(&self, tool: &str, args: &Value, cancel: Option<&CancelToken>) -> ExecutorOutput;
}

pub trait BrowserUseExecutor: Send + Sync {
    fn execute(&self, tool: &str, args: &Value, cancel: Option<&CancelToken>) -> ExecutorOutput;
}

pub trait TerminalUseExecutor: Send + Sync {
    fn execute(&self, tool: &str, args: &Value, cancel: Option<&CancelToken>) -> ExecutorOutput;
}

#[derive(Clone)]
pub struct ExecutorBundle {
    pub computer: Option<Arc<dyn ComputerUseExecutor>>,
    pub browser: Option<Arc<dyn BrowserUseExecutor>>,
    pub terminal: Option<Arc<dyn TerminalUseExecutor>>,
    pub transport: Arc<dyn HostTransport>,
}

impl Default for ExecutorBundle {
    fn default() -> Self {
        Self {
            computer: None,
            browser: None,
            terminal: None,
            transport: Arc::new(LocalTransport),
        }
    }
}

impl ExecutorBundle {
    fn dispatch(
        &self,
        profile: ExecutorProfile,
        tool: &str,
        args: &Value,
        cancel: Option<&CancelToken>,
    ) -> ExecutorOutput {
        match profile {
            ExecutorProfile::ComputerUse => match &self.computer {
                Some(exec) => exec.execute(tool, args, cancel),
                None => ExecutorOutput {
                    text: format!("no ComputerUse executor attached for '{tool}'"),
                    is_error: true,
                    ..Default::default()
                },
            },
            ExecutorProfile::BrowserUse => match &self.browser {
                Some(exec) => exec.execute(tool, args, cancel),
                None => ExecutorOutput {
                    text: format!("no BrowserUse executor attached for '{tool}'"),
                    is_error: true,
                    ..Default::default()
                },
            },
            ExecutorProfile::TerminalUse => match &self.terminal {
                Some(exec) => exec.execute(tool, args, cancel),
                None => ExecutorOutput {
                    text: format!("no TerminalUse executor attached for '{tool}'"),
                    is_error: true,
                    ..Default::default()
                },
            },
        }
    }
}

/// Objective evidence checks evaluated by `Assessor` (never trusting LLM `"done"` text alone).
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvidenceAssertion {
    TextContains(String),
    TextNotContains(String),
    UrlMatches(String),
    WindowTitleMatches(String),
    ExitCodeEquals(i32),
    FileExists(PathBuf),
    FileSha256Matches { path: PathBuf, sha256: String },
    StateKeyNonEmpty(String),
}

impl EvidenceAssertion {
    pub fn to_json(&self) -> Value {
        match self {
            EvidenceAssertion::TextContains(s) => json!({"kind": "text_contains", "value": s}),
            EvidenceAssertion::TextNotContains(s) => {
                json!({"kind": "text_not_contains", "value": s})
            }
            EvidenceAssertion::UrlMatches(s) => json!({"kind": "url_matches", "value": s}),
            EvidenceAssertion::WindowTitleMatches(s) => {
                json!({"kind": "window_title_matches", "value": s})
            }
            EvidenceAssertion::ExitCodeEquals(c) => json!({"kind": "exit_code_equals", "value": c}),
            EvidenceAssertion::FileExists(p) => {
                json!({"kind": "file_exists", "path": p.display().to_string()})
            }
            EvidenceAssertion::FileSha256Matches { path, sha256 } => {
                json!({"kind": "file_sha256_matches", "path": path.display().to_string(), "sha256": sha256})
            }
            EvidenceAssertion::StateKeyNonEmpty(k) => {
                json!({"kind": "state_key_non_empty", "key": k})
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssessmentVerdict {
    Verified,
    Failed(String),
    Ambiguous(String),
}

impl AssessmentVerdict {
    pub fn label(&self) -> &'static str {
        match self {
            AssessmentVerdict::Verified => "VERIFIED",
            AssessmentVerdict::Failed(_) => "FAIL",
            AssessmentVerdict::Ambiguous(_) => "AMBIGUOUS",
        }
    }
}

pub struct Assessor;

impl Assessor {
    pub fn verify(output: &ExecutorOutput, assertions: &[EvidenceAssertion]) -> AssessmentVerdict {
        if output.ambiguous {
            return AssessmentVerdict::Ambiguous(format!(
                "ambiguous execution outcome: {}",
                output.text
            ));
        }
        if output.is_error {
            if output.dispatched {
                return AssessmentVerdict::Failed(format!(
                    "dispatched step failed: {}",
                    output.text
                ));
            }
            return AssessmentVerdict::Failed(output.text.clone());
        }
        for a in assertions {
            if let Err(reason) = check_assertion(output, a) {
                return AssessmentVerdict::Failed(reason);
            }
        }
        AssessmentVerdict::Verified
    }

    /// Final goal check: refuses to trust LLM `"done"` claims when evidence assertions fail
    /// or when any side-effecting step remained ambiguous/unverified.
    pub fn verify_goal(
        last_output: Option<&ExecutorOutput>,
        assertions: &[EvidenceAssertion],
        had_ambiguous: bool,
    ) -> AssessmentVerdict {
        if had_ambiguous {
            return AssessmentVerdict::Ambiguous("one or more steps ended AMBIGUOUS".into());
        }
        if assertions.is_empty() {
            return AssessmentVerdict::Verified;
        }
        let Some(out) = last_output else {
            return AssessmentVerdict::Failed(
                "goal has evidence assertions but no executor output was produced".into(),
            );
        };
        Self::verify(out, assertions)
    }
}

fn check_assertion(output: &ExecutorOutput, assertion: &EvidenceAssertion) -> Result<(), String> {
    match assertion {
        EvidenceAssertion::TextContains(needle) => {
            if output.text.contains(needle.as_str()) {
                Ok(())
            } else {
                Err(format!("TextContains failed: missing '{needle}'"))
            }
        }
        EvidenceAssertion::TextNotContains(needle) => {
            if !output.text.contains(needle.as_str()) {
                Ok(())
            } else {
                Err(format!(
                    "TextNotContains failed: found forbidden '{needle}'"
                ))
            }
        }
        EvidenceAssertion::UrlMatches(pat) => {
            let Some(ref u) = output.url else {
                return Err(format!("UrlMatches failed: no URL observed for '{pat}'"));
            };
            if wildcard_match_ci(pat, u)
                || u.to_ascii_lowercase().contains(&pat.to_ascii_lowercase())
            {
                Ok(())
            } else {
                Err(format!("UrlMatches failed: '{u}' does not match '{pat}'"))
            }
        }
        EvidenceAssertion::WindowTitleMatches(pat) => {
            let Some(ref t) = output.window_title else {
                return Err(format!(
                    "WindowTitleMatches failed: no window title observed for '{pat}'"
                ));
            };
            if wildcard_match_ci(pat, t)
                || t.to_ascii_lowercase().contains(&pat.to_ascii_lowercase())
            {
                Ok(())
            } else {
                Err(format!(
                    "WindowTitleMatches failed: '{t}' does not match '{pat}'"
                ))
            }
        }
        EvidenceAssertion::ExitCodeEquals(expected) => match output.exit_code {
            Some(rc) if rc == *expected => Ok(()),
            other => Err(format!(
                "ExitCodeEquals failed: expected {expected}, got {other:?}"
            )),
        },
        EvidenceAssertion::FileExists(path) => {
            if path.exists() {
                Ok(())
            } else {
                Err(format!("FileExists failed: {}", path.display()))
            }
        }
        EvidenceAssertion::FileSha256Matches { path, sha256 } => {
            let got = sha256_file(path)?;
            if got.eq_ignore_ascii_case(sha256.trim()) {
                Ok(())
            } else {
                Err(format!(
                    "FileSha256Matches failed for {}: expected {sha256}, got {got}",
                    path.display()
                ))
            }
        }
        EvidenceAssertion::StateKeyNonEmpty(key) => {
            if output.state.get(key).is_some_and(|v| !v.trim().is_empty()) {
                Ok(())
            } else {
                Err(format!("StateKeyNonEmpty failed: state['{key}'] is empty"))
            }
        }
    }
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok(fsutil::hex_encode(&digest))
}

/// Simple case-insensitive `*` wildcard matcher (avoids regex dependency).
fn wildcard_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == t[ti] || p[pi] == '?') {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_ti = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Clone, Debug)]
pub struct PlanStep {
    pub step_id: String,
    pub executor: ExecutorProfile,
    pub tool: String,
    pub args: Value,
    pub assertions: Vec<EvidenceAssertion>,
    pub side_effect: bool,
    pub idem_key: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TaskSpec {
    pub task_id: Option<String>,
    pub parent_task_id: Option<String>,
    pub goal: String,
    pub workspace_root: Option<PathBuf>,
    pub budget: Budget,
    pub assertions: Vec<EvidenceAssertion>,
    pub plan_steps: Vec<PlanStep>,
    pub replan_depth: usize,
    pub tools_schema: Vec<Value>,
}

impl TaskSpec {
    pub fn new(goal: impl Into<String>) -> Self {
        Self {
            task_id: None,
            parent_task_id: None,
            goal: goal.into(),
            workspace_root: None,
            budget: Budget::default(),
            assertions: Vec::new(),
            plan_steps: Vec::new(),
            replan_depth: 0,
            tools_schema: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TaskOutcome {
    pub task_id: String,
    pub parent_task_id: Option<String>,
    pub state: TaskState,
    pub summary: String,
    pub steps_executed: usize,
    pub turns: usize,
    #[allow(dead_code)]
    pub input_tokens: u64,
    #[allow(dead_code)]
    pub output_tokens: u64,
    pub elapsed_ms: u64,
    pub deterministic_skill: Option<String>,
    pub ambiguous_step_id: Option<String>,
    pub error: Option<String>,
}

pub struct OrchestratorDeps {
    pub store: Arc<dyn TaskStore>,
    pub policy: Arc<PolicyEngine>,
    pub broker: Arc<dyn ApprovalBroker>,
    pub redactor: Arc<Redactor>,
    pub skills: Arc<SkillRegistry>,
    pub executors: ExecutorBundle,
    pub task_ctrl: Option<Arc<TaskControl>>,
    pub progress: Option<ProgressSink>,
}

pub struct Planner;

impl Planner {
    pub fn build_initial_plan(
        spec: &TaskSpec,
        skills: &SkillRegistry,
    ) -> (Vec<PlanStep>, Option<String>) {
        if !spec.plan_steps.is_empty() {
            return (spec.plan_steps.clone(), None);
        }
        if let Some(skill) = skills.match_deterministic(&spec.goal) {
            let steps = skill
                .steps
                .iter()
                .enumerate()
                .filter_map(|(i, s)| {
                    let tool = s.get("tool")?.as_str()?.to_string();
                    let args = s.get("args").cloned().unwrap_or_else(|| json!({}));
                    let side_effect = !matches!(
                        tool.as_str(),
                        "list_windows" | "get_window_state" | "browser_state" | "browser_tabs"
                    );
                    Some(PlanStep {
                        step_id: format!("skill-{}-{i}", skill.name),
                        executor: ExecutorProfile::for_tool(&tool),
                        tool,
                        args,
                        assertions: Vec::new(),
                        side_effect,
                        idem_key: None,
                    })
                })
                .collect::<Vec<_>>();
            if !steps.is_empty() {
                return (steps, Some(skill.name.clone()));
            }
        }
        (Vec::new(), None)
    }
}

pub struct Orchestrator {
    deps: OrchestratorDeps,
}

impl Orchestrator {
    pub fn new(deps: OrchestratorDeps) -> Self {
        Self { deps }
    }

    pub fn run_task(
        &self,
        spec: &TaskSpec,
        provider: Option<&dyn ModelProvider>,
    ) -> Result<TaskOutcome, String> {
        let task_id = spec.task_id.clone().unwrap_or_else(|| {
            format!(
                "task-{}",
                fsutil::random_hex(8).unwrap_or_else(|_| fsutil::now_ms().to_string())
            )
        });
        let now = fsutil::now_ms();
        let rec = TaskRecord {
            task_id: task_id.clone(),
            title: self.deps.redactor.redact_str(&spec.goal),
            state: TaskState::Planning,
            pid: Some(std::process::id()),
            workspace_root: spec
                .workspace_root
                .as_ref()
                .map(|p| p.display().to_string()),
            budget_json: Some(
                spec.budget
                    .to_json(spec.parent_task_id.as_deref(), spec.replan_depth)
                    .to_string(),
            ),
            error: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        self.deps.store.create_task(&rec)?;
        if let Some(ref pid) = spec.parent_task_id {
            let _ = self.deps.store.append_event(
                &task_id,
                None,
                "replan_from",
                &json!({"parent_task_id": pid, "replan_depth": spec.replan_depth}).to_string(),
                now,
            );
        }
        self.execute_inner(&task_id, TaskState::Planning, spec, provider, &[])
    }

    /// Resume an `Interrupted` / `Paused` task without replaying any `dispatched`, `verified`,
    /// or `ambiguous` step.
    pub fn resume_task(
        &self,
        task_id: &str,
        spec: &TaskSpec,
        provider: Option<&dyn ModelProvider>,
    ) -> Result<TaskOutcome, String> {
        let task = self
            .deps
            .store
            .get_task(task_id)?
            .ok_or_else(|| format!("task not found: {task_id}"))?;
        if is_terminal(task.state) {
            return Err(format!(
                "cannot resume terminal task {task_id} in state '{}'; use replan instead",
                task.state.as_str()
            ));
        }
        let prior_steps = self.deps.store.list_steps(task_id)?;
        // Hard safety gate: if any prior step is `ambiguous` or `dispatched`, halt without replay!
        if let Some(bad) = prior_steps
            .iter()
            .find(|s| matches!(s.state.as_str(), "ambiguous" | "dispatched"))
        {
            let msg = format!(
                "refusing automatic replay of {} step '{}' on resume of task {task_id}",
                bad.state, bad.step_id
            );
            let _ = transition_state(
                self.deps.store.as_ref(),
                task_id,
                task.state,
                TaskState::Interrupted,
                Some(&msg),
            );
            let _ = self.deps.store.append_event(
                task_id,
                Some(&bad.step_id),
                "resume_blocked",
                &json!({"reason": msg, "step_state": bad.state}).to_string(),
                fsutil::now_ms(),
            );
            return Ok(TaskOutcome {
                task_id: task_id.to_string(),
                parent_task_id: spec.parent_task_id.clone(),
                state: TaskState::Interrupted,
                summary: self.deps.redactor.redact_str(&msg),
                steps_executed: 0,
                turns: 0,
                input_tokens: 0,
                output_tokens: 0,
                elapsed_ms: 0,
                deterministic_skill: None,
                ambiguous_step_id: Some(bad.step_id.clone()),
                error: Some(self.deps.redactor.redact_str(&msg)),
            });
        }
        self.execute_inner(task_id, task.state, spec, provider, &prior_steps)
    }

    /// Replan a terminal task by spawning a NEW child task carrying `parent_task_id`.
    pub fn replan_task(
        &self,
        parent_task_id: &str,
        new_goal: &str,
        mut spec: TaskSpec,
        provider: Option<&dyn ModelProvider>,
    ) -> Result<TaskOutcome, String> {
        let parent = self
            .deps
            .store
            .get_task(parent_task_id)?
            .ok_or_else(|| format!("parent task not found: {parent_task_id}"))?;
        if !is_terminal(parent.state) {
            return Err(format!(
                "parent task {parent_task_id} is still '{}' (must be terminal to replan)",
                parent.state.as_str()
            ));
        }
        let parent_depth = parent
            .budget_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.get("replan_depth").and_then(Value::as_u64))
            .unwrap_or(0) as usize;
        let next_depth = parent_depth + 1;
        if next_depth > spec.budget.max_replans {
            return Err(format!(
                "budget exceeded: replan_depth {next_depth} > max_replans {}",
                spec.budget.max_replans
            ));
        }
        spec.task_id = None;
        spec.parent_task_id = Some(parent_task_id.to_string());
        spec.goal = new_goal.to_string();
        spec.replan_depth = next_depth;
        self.run_task(&spec, provider)
    }

    fn execute_inner(
        &self,
        task_id: &str,
        mut cur_state: TaskState,
        spec: &TaskSpec,
        provider: Option<&dyn ModelProvider>,
        prior_steps: &[TaskStepRecord],
    ) -> Result<TaskOutcome, String> {
        let started = Instant::now();
        let red = &self.deps.redactor;
        let cancel = self
            .deps
            .task_ctrl
            .as_ref()
            .map(|c| c.child_token())
            .unwrap_or_default();

        let (plan_steps, matched_skill) = Planner::build_initial_plan(spec, &self.deps.skills);
        let skip_ids: std::collections::HashSet<&str> = prior_steps
            .iter()
            .filter(|s| s.state == "verified")
            .map(|s| s.step_id.as_str())
            .collect();

        transition_state(
            self.deps.store.as_ref(),
            task_id,
            cur_state,
            TaskState::Running,
            None,
        )?;
        cur_state = TaskState::Running;
        let _ = self.deps.store.append_event(
            task_id,
            None,
            "started",
            &json!({
                "goal": red.redact_str(&spec.goal),
                "transport": self.deps.executors.transport.id(),
                "deterministic_skill": matched_skill,
                "planned_steps": plan_steps.len(),
            })
            .to_string(),
            fsutil::now_ms(),
        );

        let mut steps_executed = 0usize;
        let mut turns = 0usize;
        let mut input_tokens = 0u64;
        let mut output_tokens = 0u64;
        let mut last_output: Option<ExecutorOutput> = None;
        let mut tainted_ctx = false;
        let mut seq = prior_steps.len() as i64;

        // 1. Execute deterministic plan / skill fast-path (0 LLM tokens).
        if !plan_steps.is_empty() {
            let total = plan_steps.len();
            for (idx, step) in plan_steps.iter().enumerate() {
                if skip_ids.contains(step.step_id.as_str()) {
                    continue;
                }
                if let Err(reason) = self.check_control_and_cancel(&cancel, task_id, &mut cur_state)
                {
                    let next = TaskState::Stopped;
                    let _ = transition_state(
                        self.deps.store.as_ref(),
                        task_id,
                        cur_state,
                        next,
                        Some(&reason),
                    );
                    return Ok(TaskOutcome {
                        task_id: task_id.to_string(),
                        parent_task_id: spec.parent_task_id.clone(),
                        state: next,
                        summary: red.redact_str(&reason),
                        steps_executed,
                        turns,
                        input_tokens,
                        output_tokens,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        deterministic_skill: matched_skill,
                        ambiguous_step_id: None,
                        error: Some(red.redact_str(&reason)),
                    });
                }
                steps_executed += 1;
                if let Err(b_err) = spec.budget.check_usage(
                    turns,
                    steps_executed,
                    input_tokens,
                    output_tokens,
                    started.elapsed().as_millis() as u64,
                ) {
                    let _ = transition_state(
                        self.deps.store.as_ref(),
                        task_id,
                        cur_state,
                        TaskState::Failed,
                        Some(&b_err),
                    );
                    return Ok(TaskOutcome {
                        task_id: task_id.to_string(),
                        parent_task_id: spec.parent_task_id.clone(),
                        state: TaskState::Failed,
                        summary: b_err.clone(),
                        steps_executed,
                        turns,
                        input_tokens,
                        output_tokens,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        deterministic_skill: matched_skill,
                        ambiguous_step_id: None,
                        error: Some(b_err),
                    });
                }
                seq += 1;
                emit_progress(
                    self.deps.progress.as_ref(),
                    ProgressEvent {
                        step: idx + 1,
                        total,
                        tool: step.tool.clone(),
                        phase: "execute".into(),
                        detail: step.step_id.clone(),
                        surface: step.executor.as_str().into(),
                    },
                );

                let (out, verdict) =
                    self.run_single_step(task_id, seq, step, &spec.budget, tainted_ctx, &cancel);
                if out.tainted {
                    tainted_ctx = true;
                }
                last_output = Some(out.clone());
                match verdict {
                    AssessmentVerdict::Verified => {}
                    AssessmentVerdict::Ambiguous(msg) => {
                        let red_msg = red.redact_str(&msg);
                        let _ = transition_state(
                            self.deps.store.as_ref(),
                            task_id,
                            cur_state,
                            TaskState::Interrupted,
                            Some(&red_msg),
                        );
                        if let Some(ref skill_name) = matched_skill {
                            let _ = self.deps.skills.record_result(
                                self.deps.store.as_ref(),
                                skill_name,
                                false,
                                started.elapsed().as_secs_f64() * 1000.0,
                            );
                        }
                        return Ok(TaskOutcome {
                            task_id: task_id.to_string(),
                            parent_task_id: spec.parent_task_id.clone(),
                            state: TaskState::Interrupted,
                            summary: red_msg.clone(),
                            steps_executed,
                            turns,
                            input_tokens,
                            output_tokens,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            deterministic_skill: matched_skill,
                            ambiguous_step_id: Some(step.step_id.clone()),
                            error: Some(red_msg),
                        });
                    }
                    AssessmentVerdict::Failed(msg) => {
                        let red_msg = red.redact_str(&msg);
                        let _ = transition_state(
                            self.deps.store.as_ref(),
                            task_id,
                            cur_state,
                            TaskState::Failed,
                            Some(&red_msg),
                        );
                        if let Some(ref skill_name) = matched_skill {
                            let _ = self.deps.skills.record_result(
                                self.deps.store.as_ref(),
                                skill_name,
                                false,
                                started.elapsed().as_secs_f64() * 1000.0,
                            );
                        }
                        return Ok(TaskOutcome {
                            task_id: task_id.to_string(),
                            parent_task_id: spec.parent_task_id.clone(),
                            state: TaskState::Failed,
                            summary: red_msg.clone(),
                            steps_executed,
                            turns,
                            input_tokens,
                            output_tokens,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            deterministic_skill: matched_skill,
                            ambiguous_step_id: None,
                            error: Some(red_msg),
                        });
                    }
                }
            }
            if let Some(ref skill_name) = matched_skill {
                let _ = self.deps.skills.record_result(
                    self.deps.store.as_ref(),
                    skill_name,
                    true,
                    started.elapsed().as_secs_f64() * 1000.0,
                );
            }
            let goal_verdict = Assessor::verify_goal(last_output.as_ref(), &spec.assertions, false);
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let (final_state, summary, err) = match goal_verdict {
                AssessmentVerdict::Verified => {
                    let s = last_output
                        .map(|o| red.redact_str(&o.text))
                        .unwrap_or_else(|| "verified".into());
                    (TaskState::Succeeded, s, None)
                }
                AssessmentVerdict::Failed(m) => {
                    let rm = red.redact_str(&m);
                    (TaskState::Failed, rm.clone(), Some(rm))
                }
                AssessmentVerdict::Ambiguous(m) => {
                    let rm = red.redact_str(&m);
                    (TaskState::Interrupted, rm.clone(), Some(rm))
                }
            };
            transition_state(
                self.deps.store.as_ref(),
                task_id,
                cur_state,
                final_state,
                err.as_deref(),
            )?;
            return Ok(TaskOutcome {
                task_id: task_id.to_string(),
                parent_task_id: spec.parent_task_id.clone(),
                state: final_state,
                summary,
                steps_executed,
                turns,
                input_tokens,
                output_tokens,
                elapsed_ms,
                deterministic_skill: matched_skill,
                ambiguous_step_id: None,
                error: err,
            });
        }

        // 2. LLM-driven planning/execution loop when no deterministic skill/plan matched.
        let Some(model) = provider else {
            let msg = "no deterministic plan matched and no ModelProvider supplied".to_string();
            let _ = transition_state(
                self.deps.store.as_ref(),
                task_id,
                cur_state,
                TaskState::Failed,
                Some(&msg),
            );
            return Ok(TaskOutcome {
                task_id: task_id.to_string(),
                parent_task_id: spec.parent_task_id.clone(),
                state: TaskState::Failed,
                summary: msg.clone(),
                steps_executed,
                turns,
                input_tokens,
                output_tokens,
                elapsed_ms: started.elapsed().as_millis() as u64,
                deterministic_skill: None,
                ambiguous_step_id: None,
                error: Some(msg),
            });
        };

        let mut messages = vec![ChatMessage {
            role: "user".into(),
            content: spec.goal.clone(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }];
        let final_text;
        loop {
            if let Err(reason) = self.check_control_and_cancel(&cancel, task_id, &mut cur_state) {
                let _ = transition_state(
                    self.deps.store.as_ref(),
                    task_id,
                    cur_state,
                    TaskState::Stopped,
                    Some(&reason),
                );
                return Ok(TaskOutcome {
                    task_id: task_id.to_string(),
                    parent_task_id: spec.parent_task_id.clone(),
                    state: TaskState::Stopped,
                    summary: red.redact_str(&reason),
                    steps_executed,
                    turns,
                    input_tokens,
                    output_tokens,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    deterministic_skill: None,
                    ambiguous_step_id: None,
                    error: Some(red.redact_str(&reason)),
                });
            }
            if let Some(ref ctrl) = self.deps.task_ctrl {
                if let Some(redirect) = ctrl.take_redirect() {
                    let red_msg = red.redact_str(&redirect);
                    let _ = self.deps.store.append_event(
                        task_id,
                        None,
                        "redirect",
                        &json!({"instruction": red_msg}).to_string(),
                        fsutil::now_ms(),
                    );
                    messages.push(ChatMessage {
                        role: "user".into(),
                        content: format!("Operator redirect: {redirect}"),
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                    });
                }
            }
            turns += 1;
            if let Err(b_err) = spec.budget.check_usage(
                turns,
                steps_executed,
                input_tokens,
                output_tokens,
                started.elapsed().as_millis() as u64,
            ) {
                let _ = transition_state(
                    self.deps.store.as_ref(),
                    task_id,
                    cur_state,
                    TaskState::Failed,
                    Some(&b_err),
                );
                return Ok(TaskOutcome {
                    task_id: task_id.to_string(),
                    parent_task_id: spec.parent_task_id.clone(),
                    state: TaskState::Failed,
                    summary: b_err.clone(),
                    steps_executed,
                    turns,
                    input_tokens,
                    output_tokens,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    deterministic_skill: None,
                    ambiguous_step_id: None,
                    error: Some(b_err),
                });
            }

            let resp = match model.chat(
                &ChatRequest {
                    system: "You are FastUse's autonomous executor. Use tools and verify outcomes objectively; never claim completion without tool evidence.".into(),
                    messages: messages.clone(),
                    tools: spec.tools_schema.clone(),
                    temperature: 0.1,
                    max_tokens: None,
                    think: Some("low".into()),
                    verbose: false,
                },
                Some(&cancel),
            ) {
                Ok(r) => r,
                Err(e) => {
                    let re = red.redact_str(&e);
                    let st = if cancel.is_cancelled() {
                        TaskState::Stopped
                    } else {
                        TaskState::Failed
                    };
                    let _ = transition_state(self.deps.store.as_ref(), task_id, cur_state, st, Some(&re));
                    return Ok(TaskOutcome {
                        task_id: task_id.to_string(),
                        parent_task_id: spec.parent_task_id.clone(),
                        state: st,
                        summary: re.clone(),
                        steps_executed,
                        turns,
                        input_tokens,
                        output_tokens,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        deterministic_skill: None,
                        ambiguous_step_id: None,
                        error: Some(re),
                    });
                }
            };
            input_tokens = input_tokens.saturating_add(resp.input_tokens);
            output_tokens = output_tokens.saturating_add(resp.output_tokens);
            if let Err(b_err) = spec.budget.check_usage(
                turns,
                steps_executed,
                input_tokens,
                output_tokens,
                started.elapsed().as_millis() as u64,
            ) {
                let _ = transition_state(
                    self.deps.store.as_ref(),
                    task_id,
                    cur_state,
                    TaskState::Failed,
                    Some(&b_err),
                );
                return Ok(TaskOutcome {
                    task_id: task_id.to_string(),
                    parent_task_id: spec.parent_task_id.clone(),
                    state: TaskState::Failed,
                    summary: b_err.clone(),
                    steps_executed,
                    turns,
                    input_tokens,
                    output_tokens,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    deterministic_skill: None,
                    ambiguous_step_id: None,
                    error: Some(b_err),
                });
            }

            if resp.tool_calls.is_empty() {
                final_text = red.redact_str(&resp.text);
                break;
            }

            messages.push(ChatMessage {
                role: "assistant".into(),
                content: resp.text.clone(),
                tool_calls: resp.tool_calls.clone(),
                tool_call_id: None,
            });
            for tc in resp.tool_calls {
                steps_executed += 1;
                if let Err(b_err) = spec.budget.check_usage(
                    turns,
                    steps_executed,
                    input_tokens,
                    output_tokens,
                    started.elapsed().as_millis() as u64,
                ) {
                    let _ = transition_state(
                        self.deps.store.as_ref(),
                        task_id,
                        cur_state,
                        TaskState::Failed,
                        Some(&b_err),
                    );
                    return Ok(TaskOutcome {
                        task_id: task_id.to_string(),
                        parent_task_id: spec.parent_task_id.clone(),
                        state: TaskState::Failed,
                        summary: b_err.clone(),
                        steps_executed,
                        turns,
                        input_tokens,
                        output_tokens,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        deterministic_skill: None,
                        ambiguous_step_id: None,
                        error: Some(b_err),
                    });
                }
                seq += 1;
                let side_effect = !matches!(
                    tc.name.as_str(),
                    "list_windows" | "get_window_state" | "browser_state" | "browser_tabs"
                );
                let step = PlanStep {
                    step_id: format!("t{turns}-s{seq}-{}", tc.id),
                    executor: ExecutorProfile::for_tool(&tc.name),
                    tool: tc.name.clone(),
                    args: tc.arguments,
                    assertions: Vec::new(),
                    side_effect,
                    idem_key: None,
                };
                let (out, verdict) =
                    self.run_single_step(task_id, seq, &step, &spec.budget, tainted_ctx, &cancel);
                if out.tainted {
                    tainted_ctx = true;
                }
                last_output = Some(out.clone());
                if let AssessmentVerdict::Ambiguous(msg) = verdict {
                    let rm = red.redact_str(&msg);
                    let _ = transition_state(
                        self.deps.store.as_ref(),
                        task_id,
                        cur_state,
                        TaskState::Interrupted,
                        Some(&rm),
                    );
                    return Ok(TaskOutcome {
                        task_id: task_id.to_string(),
                        parent_task_id: spec.parent_task_id.clone(),
                        state: TaskState::Interrupted,
                        summary: rm.clone(),
                        steps_executed,
                        turns,
                        input_tokens,
                        output_tokens,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        deterministic_skill: None,
                        ambiguous_step_id: Some(step.step_id),
                        error: Some(rm),
                    });
                }
                messages.push(ChatMessage {
                    role: "tool".into(),
                    content: if out.is_error {
                        format!("ERROR: {}", red.redact_str(&out.text))
                    } else {
                        red.redact_str(&out.text)
                    },
                    tool_calls: Vec::new(),
                    tool_call_id: Some(tc.id),
                });
            }
        }

        // Evidence-backed final assessment: never trust LLM `"done"` text alone!
        let verdict = Assessor::verify_goal(last_output.as_ref(), &spec.assertions, false);
        let (final_state, summary, err) = match verdict {
            AssessmentVerdict::Verified => (TaskState::Succeeded, final_text, None),
            AssessmentVerdict::Failed(m) => {
                let rm = red.redact_str(&m);
                (TaskState::Failed, rm.clone(), Some(rm))
            }
            AssessmentVerdict::Ambiguous(m) => {
                let rm = red.redact_str(&m);
                (TaskState::Interrupted, rm.clone(), Some(rm))
            }
        };
        transition_state(
            self.deps.store.as_ref(),
            task_id,
            cur_state,
            final_state,
            err.as_deref(),
        )?;
        Ok(TaskOutcome {
            task_id: task_id.to_string(),
            parent_task_id: spec.parent_task_id.clone(),
            state: final_state,
            summary,
            steps_executed,
            turns,
            input_tokens,
            output_tokens,
            elapsed_ms: started.elapsed().as_millis() as u64,
            deterministic_skill: None,
            ambiguous_step_id: None,
            error: err,
        })
    }

    fn check_control_and_cancel(
        &self,
        cancel: &CancelToken,
        task_id: &str,
        cur_state: &mut TaskState,
    ) -> Result<(), String> {
        cancel.check()?;
        if let Some(ref ctrl) = self.deps.task_ctrl {
            if matches!(
                ctrl.state(),
                crate::control::TaskControlState::Pausing
                    | crate::control::TaskControlState::Paused
            ) {
                let _ = transition_state(
                    self.deps.store.as_ref(),
                    task_id,
                    *cur_state,
                    TaskState::Paused,
                    None,
                );
                *cur_state = TaskState::Paused;
                ctrl.wait_if_paused(cancel)?;
                let _ = transition_state(
                    self.deps.store.as_ref(),
                    task_id,
                    *cur_state,
                    TaskState::Running,
                    None,
                );
                *cur_state = TaskState::Running;
            }
        }
        Ok(())
    }

    fn run_single_step(
        &self,
        task_id: &str,
        seq: i64,
        step: &PlanStep,
        budget: &Budget,
        tainted_ctx: bool,
        cancel: &CancelToken,
    ) -> (ExecutorOutput, AssessmentVerdict) {
        let red = &self.deps.redactor;
        let started_ms = fsutil::now_ms();
        let red_args = red.redact_json(&step.args);
        let red_args_json = red_args.to_string();

        // 1. Persist `in_flight` BEFORE policy check or dispatch.
        let mut srec = TaskStepRecord {
            step_id: step.step_id.clone(),
            task_id: task_id.to_string(),
            seq,
            executor: step.executor.as_str().to_string(),
            tool: step.tool.clone(),
            state: "in_flight".into(),
            risk: None,
            is_overwrite: false,
            tainted_hint: tainted_ctx,
            redacted_args_json: red_args_json.clone(),
            redacted_output_json: None,
            evidence_json: None,
            error: None,
            started_at_ms: started_ms,
            finished_at_ms: None,
        };
        let _ = self.deps.store.upsert_step(&srec);

        // 2. Policy gate + approval broker.
        let decision = self
            .deps
            .policy
            .evaluate(&step.tool, &step.args, tainted_ctx);
        match decision {
            Decision::Allow => {}
            Decision::Deny(reason) => {
                let rm = red.redact_str(&reason);
                srec.state = "denied".into();
                srec.error = Some(rm.clone());
                srec.finished_at_ms = Some(fsutil::now_ms());
                let _ = self.deps.store.upsert_step(&srec);
                return (
                    ExecutorOutput {
                        text: rm.clone(),
                        is_error: true,
                        ..Default::default()
                    },
                    AssessmentVerdict::Failed(rm),
                );
            }
            Decision::RequireApproval(risk) => {
                let is_overwrite = risk == RiskClass::Overwrite;
                srec.risk = Some(risk.as_str().into());
                srec.is_overwrite = is_overwrite;
                let req = self.deps.policy.build_approval_request(
                    task_id,
                    &step.step_id,
                    risk,
                    &step.tool,
                    &format!("{} {}", step.tool, red.redact_str(&step.args.to_string())),
                    &step.args,
                    is_overwrite,
                    tainted_ctx,
                );
                let _ = self.deps.store.insert_approval(&ApprovalRecord {
                    approval_id: req.approval_id.clone(),
                    task_id: task_id.to_string(),
                    step_id: Some(step.step_id.clone()),
                    risk: risk.as_str().into(),
                    tool: step.tool.clone(),
                    summary: req.summary.clone(),
                    redacted_args_json: req.redacted_args.to_string(),
                    is_overwrite,
                    tainted_hint: tainted_ctx,
                    outcome: None,
                    decided_by: None,
                    expires_at_ms: req.expires_at_ms,
                    created_at_ms: fsutil::now_ms(),
                    decided_at_ms: None,
                });
                let outcome = self.deps.broker.request_approval(&req);
                let _ = self.deps.store.record_approval_outcome(
                    &req.approval_id,
                    outcome.as_str(),
                    "broker",
                    fsutil::now_ms(),
                );
                if let Err(reason) = PolicyEngine::enforce_outcome(&req, &outcome) {
                    let rm = red.redact_str(&reason);
                    srec.state = "denied".into();
                    srec.error = Some(rm.clone());
                    srec.finished_at_ms = Some(fsutil::now_ms());
                    let _ = self.deps.store.upsert_step(&srec);
                    return (
                        ExecutorOutput {
                            text: rm.clone(),
                            is_error: true,
                            ..Default::default()
                        },
                        AssessmentVerdict::Failed(rm),
                    );
                }
            }
        }

        // 3. Optional idempotency ledger acquisition.
        let req_sha = step
            .idem_key
            .as_ref()
            .map(|_| request_sha256(&step.tool, Some(step.executor.as_str()), &step.args));
        if let (Some(ref key), Some(ref sha)) = (&step.idem_key, &req_sha) {
            match begin_idempotent(
                self.deps.store.as_ref(),
                key,
                Some(task_id),
                Some(step.executor.as_str()),
                &step.tool,
                sha,
                fsutil::now_ms(),
            ) {
                Ok(IdempotencyCheck::Acquired) => {}
                Ok(IdempotencyCheck::Replay { response_json }) => {
                    let text = response_json.unwrap_or_default();
                    srec.state = "verified".into();
                    srec.redacted_output_json =
                        Some(json!({"replayed": true, "text": red.redact_str(&text)}).to_string());
                    srec.finished_at_ms = Some(fsutil::now_ms());
                    let _ = self.deps.store.upsert_step(&srec);
                    return (
                        ExecutorOutput {
                            text,
                            dispatched: false,
                            ..Default::default()
                        },
                        AssessmentVerdict::Verified,
                    );
                }
                Ok(IdempotencyCheck::Ambiguous) => {
                    let msg = format!("AMBIGUOUS idempotency key '{key}' refuses replay");
                    srec.state = "ambiguous".into();
                    srec.error = Some(msg.clone());
                    srec.finished_at_ms = Some(fsutil::now_ms());
                    let _ = self.deps.store.upsert_step(&srec);
                    return (
                        ExecutorOutput {
                            text: msg.clone(),
                            ambiguous: true,
                            ..Default::default()
                        },
                        AssessmentVerdict::Ambiguous(msg),
                    );
                }
                Ok(IdempotencyCheck::InFlight) => {
                    let msg = format!("AMBIGUOUS idempotency key '{key}' is already in_flight");
                    srec.state = "ambiguous".into();
                    srec.error = Some(msg.clone());
                    srec.finished_at_ms = Some(fsutil::now_ms());
                    let _ = self.deps.store.upsert_step(&srec);
                    return (
                        ExecutorOutput {
                            text: msg.clone(),
                            ambiguous: true,
                            ..Default::default()
                        },
                        AssessmentVerdict::Ambiguous(msg),
                    );
                }
                Ok(IdempotencyCheck::Conflict { .. }) => {
                    let msg = format!("idempotency conflict for key '{key}'");
                    srec.state = "failed".into();
                    srec.error = Some(msg.clone());
                    srec.finished_at_ms = Some(fsutil::now_ms());
                    let _ = self.deps.store.upsert_step(&srec);
                    return (
                        ExecutorOutput {
                            text: msg.clone(),
                            is_error: true,
                            ..Default::default()
                        },
                        AssessmentVerdict::Failed(msg),
                    );
                }
                Err(e) => {
                    let rm = red.redact_str(&e);
                    return (
                        ExecutorOutput {
                            text: rm.clone(),
                            is_error: true,
                            ..Default::default()
                        },
                        AssessmentVerdict::Failed(rm),
                    );
                }
            }
        }

        // 4. Persist `dispatched` BEFORE invoking executor for side-effecting steps.
        if step.side_effect {
            srec.state = "dispatched".into();
            let _ = self.deps.store.upsert_step(&srec);
        }

        let max_attempts = if step.side_effect {
            1
        } else {
            budget.max_retries_per_step.saturating_add(1)
        };
        let mut out = ExecutorOutput::default();
        let mut verdict = AssessmentVerdict::Failed("step did not run".into());
        for attempt in 0..max_attempts {
            out = self
                .deps
                .executors
                .dispatch(step.executor, &step.tool, &step.args, Some(cancel));
            // Scan untrusted executor text for prompt-injection taint.
            if !out.tainted {
                let uc = UntrustedContent::from_raw(step.executor.as_str(), &out.text);
                if uc.tainted {
                    out.tainted = true;
                }
            }
            verdict = Assessor::verify(&out, &step.assertions);
            match &verdict {
                AssessmentVerdict::Verified => break,
                AssessmentVerdict::Ambiguous(_) => break, // 0 retries on AMBIGUOUS!
                AssessmentVerdict::Failed(_) => {
                    if out.dispatched || attempt + 1 >= max_attempts {
                        break; // 0 retries on dispatched side effects!
                    }
                }
            }
        }

        // 5. Persist final step state + evidence + optional idempotency result.
        let red_out_text = red.redact_str(&out.text);
        let (step_state, idem_state, err_opt) = match &verdict {
            AssessmentVerdict::Verified => ("verified", IdempotencyState::Succeeded, None),
            AssessmentVerdict::Ambiguous(m) => (
                "ambiguous",
                IdempotencyState::Ambiguous,
                Some(red.redact_str(m)),
            ),
            AssessmentVerdict::Failed(m) => {
                ("failed", IdempotencyState::Failed, Some(red.redact_str(m)))
            }
        };
        srec.state = step_state.into();
        srec.tainted_hint = tainted_ctx || out.tainted;
        srec.redacted_output_json = Some(
            json!({
                "text": red_out_text,
                "exit_code": out.exit_code,
                "url": out.url.as_deref().map(|u| red.redact_str(u)),
                "window_title": out.window_title.as_deref().map(|t| red.redact_str(t)),
                "tainted": out.tainted,
            })
            .to_string(),
        );
        srec.evidence_json = Some(
            json!({
                "verdict": verdict.label(),
                "assertions": step.assertions.iter().map(EvidenceAssertion::to_json).collect::<Vec<_>>(),
            })
            .to_string(),
        );
        srec.error = err_opt;
        srec.finished_at_ms = Some(fsutil::now_ms());
        let _ = self.deps.store.upsert_step(&srec);

        if let Some(ref key) = step.idem_key {
            let _ = finish_idempotent(
                self.deps.store.as_ref(),
                key,
                idem_state,
                Some(&red_out_text),
                fsutil::now_ms(),
            );
        }
        let _ = self.deps.store.append_event(
            task_id,
            Some(&step.step_id),
            step_state,
            &json!({"tool": step.tool, "verdict": verdict.label()}).to_string(),
            fsutil::now_ms(),
        );

        (out, verdict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{AutoApproveNonOverwriteBroker, DenyAllBroker, PolicyConfig};
    use crate::store::SqliteStore;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingExecutor {
        calls: Arc<AtomicUsize>,
        output: ExecutorOutput,
    }

    impl TerminalUseExecutor for CountingExecutor {
        fn execute(
            &self,
            _tool: &str,
            _args: &Value,
            _cancel: Option<&CancelToken>,
        ) -> ExecutorOutput {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.output.clone()
        }
    }

    struct StubModel {
        responses: std::sync::Mutex<Vec<provider::ChatResponse>>,
    }

    impl ModelProvider for StubModel {
        fn provider_id(&self) -> &str {
            "stub"
        }
        fn model(&self) -> &str {
            "stub-1"
        }
        fn chat(
            &self,
            _req: &ChatRequest,
            _cancel: Option<&CancelToken>,
        ) -> Result<provider::ChatResponse, String> {
            let mut g = self.responses.lock().unwrap();
            if g.is_empty() {
                Ok(provider::ChatResponse {
                    text: "done".into(),
                    tool_calls: Vec::new(),
                    input_tokens: 10,
                    output_tokens: 5,
                    finish_reason: "stop".into(),
                    latency_ms: 1.0,
                })
            } else {
                Ok(g.remove(0))
            }
        }
    }

    fn test_deps(
        store: Arc<dyn TaskStore>,
        exec: Arc<dyn TerminalUseExecutor>,
        approve: bool,
    ) -> OrchestratorDeps {
        let red = Arc::new(Redactor::new());
        let policy = Arc::new(PolicyEngine::new(
            PolicyConfig {
                approve_tools: approve,
                ..Default::default()
            },
            (*red).clone(),
        ));
        let broker: Arc<dyn ApprovalBroker> = if approve {
            Arc::new(AutoApproveNonOverwriteBroker)
        } else {
            Arc::new(DenyAllBroker)
        };
        OrchestratorDeps {
            store,
            policy,
            broker,
            redactor: red,
            skills: Arc::new(SkillRegistry::default()),
            executors: ExecutorBundle {
                terminal: Some(exec),
                ..Default::default()
            },
            task_ctrl: None,
            progress: None,
        }
    }

    #[test]
    fn state_transitions_strict_and_replan_spawns_child() {
        assert!(can_transition(TaskState::Planning, TaskState::Running));
        assert!(can_transition(TaskState::Running, TaskState::Succeeded));
        assert!(can_transition(TaskState::Interrupted, TaskState::Running));
        assert!(!can_transition(TaskState::Succeeded, TaskState::Running));
        assert!(!can_transition(TaskState::Failed, TaskState::Planning));
        assert!(!can_transition(TaskState::Stopped, TaskState::Running));

        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = Arc::new(CountingExecutor {
            calls,
            output: ExecutorOutput {
                text: "ok".into(),
                exit_code: Some(0),
                ..Default::default()
            },
        });
        let orch = Orchestrator::new(test_deps(store.clone(), exec, true));
        let mut spec = TaskSpec::new("first goal");
        spec.plan_steps.push(PlanStep {
            step_id: "s1".into(),
            executor: ExecutorProfile::TerminalUse,
            tool: "terminal".into(),
            args: json!({"command": "echo ok"}),
            assertions: vec![EvidenceAssertion::ExitCodeEquals(0)],
            side_effect: false,
            idem_key: None,
        });
        let parent = orch.run_task(&spec, None).unwrap();
        assert_eq!(parent.state, TaskState::Succeeded);

        let child = orch
            .replan_task(&parent.task_id, "second goal", spec, None)
            .unwrap();
        assert_eq!(
            child.parent_task_id.as_deref(),
            Some(parent.task_id.as_str())
        );
        assert_eq!(child.state, TaskState::Succeeded);
        let events = store.list_events(&child.task_id).unwrap();
        assert!(events.iter().any(|e| e.kind == "replan_from"));
    }

    #[test]
    fn resume_never_replays_dispatched_side_effect() {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = Arc::new(CountingExecutor {
            calls: calls.clone(),
            output: ExecutorOutput {
                text: "ok".into(),
                exit_code: Some(0),
                ..Default::default()
            },
        });
        let now = fsutil::now_ms();
        store
            .create_task(&TaskRecord {
                task_id: "t-crash".into(),
                title: "crash test".into(),
                state: TaskState::Interrupted,
                pid: Some(1),
                workspace_root: None,
                budget_json: None,
                error: Some("crashed".into()),
                created_at_ms: now,
                updated_at_ms: now,
            })
            .unwrap();
        store
            .upsert_step(&TaskStepRecord {
                step_id: "s-side-effect".into(),
                task_id: "t-crash".into(),
                seq: 1,
                executor: "terminal_use".into(),
                tool: "terminal".into(),
                state: "dispatched".into(),
                risk: Some("shell_write".into()),
                is_overwrite: false,
                tainted_hint: false,
                redacted_args_json: "{}".into(),
                redacted_output_json: None,
                evidence_json: None,
                error: None,
                started_at_ms: now,
                finished_at_ms: None,
            })
            .unwrap();

        let orch = Orchestrator::new(test_deps(store, exec, true));
        let mut spec = TaskSpec::new("crash test");
        spec.plan_steps.push(PlanStep {
            step_id: "s-side-effect".into(),
            executor: ExecutorProfile::TerminalUse,
            tool: "terminal".into(),
            args: json!({"command": "echo hi"}),
            assertions: Vec::new(),
            side_effect: true,
            idem_key: None,
        });
        let out = orch.resume_task("t-crash", &spec, None).unwrap();
        assert_eq!(out.state, TaskState::Interrupted);
        assert_eq!(out.ambiguous_step_id.as_deref(), Some("s-side-effect"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "dispatched step must NEVER be replayed"
        );
    }

    #[test]
    fn ambiguous_halts_without_retry() {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = Arc::new(CountingExecutor {
            calls: calls.clone(),
            output: ExecutorOutput {
                text: "connection dropped mid-click".into(),
                dispatched: true,
                ambiguous: true,
                ..Default::default()
            },
        });
        let orch = Orchestrator::new(test_deps(store.clone(), exec, true));
        let mut spec = TaskSpec::new("ambig test");
        spec.budget.max_retries_per_step = 3;
        spec.plan_steps.push(PlanStep {
            step_id: "s-ambig".into(),
            executor: ExecutorProfile::TerminalUse,
            tool: "terminal".into(),
            args: json!({"command": "echo maybe"}),
            assertions: Vec::new(),
            side_effect: false,
            idem_key: None,
        });
        let out = orch.run_task(&spec, None).unwrap();
        assert_eq!(out.state, TaskState::Interrupted);
        assert_eq!(out.ambiguous_step_id.as_deref(), Some("s-ambig"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "AMBIGUOUS must halt with 0 retries"
        );
    }

    #[test]
    fn budget_cap_and_evidence_verification() {
        let store = Arc::new(SqliteStore::open_in_memory().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let exec = Arc::new(CountingExecutor {
            calls,
            output: ExecutorOutput {
                text: "nope".into(),
                exit_code: Some(0),
                url: Some("https://example.com/ok".into()),
                window_title: Some("Terminal — Demo".into()),
                state: HashMap::from([("k".into(), "val".into())]),
                ..Default::default()
            },
        });
        let orch = Orchestrator::new(test_deps(store, exec, true));

        // 1. Model claims "done" with zero executor output, but assertion requires TextContains -> MUST fail!
        let stub = StubModel {
            responses: std::sync::Mutex::new(Vec::new()),
        };
        let mut spec = TaskSpec::new("must verify");
        spec.assertions = vec![EvidenceAssertion::TextContains("verified_marker".into())];
        let out = orch.run_task(&spec, Some(&stub)).unwrap();
        assert_eq!(out.state, TaskState::Failed);

        // 2. Budget cap on max_turns.
        let mut bspec = TaskSpec::new("over budget");
        bspec.budget.max_turns = 0;
        let bout = orch.run_task(&bspec, Some(&stub)).unwrap();
        assert_eq!(bout.state, TaskState::Failed);
        assert!(bout.error.unwrap_or_default().contains("budget exceeded"));

        // 3. All 8 EvidenceAssertion variants verified.
        let tmp = std::env::temp_dir().join(format!(
            "fastuse-assessor-test-{}",
            fsutil::random_hex(4).unwrap()
        ));
        std::fs::write(&tmp, b"abc").unwrap();
        let expected_sha = fsutil::hex_encode(&Sha256::digest(b"abc"));
        let ev_out = ExecutorOutput {
            text: "hello verified world".into(),
            exit_code: Some(0),
            url: Some("https://example.com/dashboard".into()),
            window_title: Some("FastUse Test Window".into()),
            state: HashMap::from([("token".into(), "nonempty".into())]),
            ..Default::default()
        };
        let assertions = vec![
            EvidenceAssertion::TextContains("verified".into()),
            EvidenceAssertion::TextNotContains("ERROR".into()),
            EvidenceAssertion::UrlMatches("https://example.com/*".into()),
            EvidenceAssertion::WindowTitleMatches("*Test*".into()),
            EvidenceAssertion::ExitCodeEquals(0),
            EvidenceAssertion::FileExists(tmp.clone()),
            EvidenceAssertion::FileSha256Matches {
                path: tmp.clone(),
                sha256: expected_sha,
            },
            EvidenceAssertion::StateKeyNonEmpty("token".into()),
        ];
        assert_eq!(
            Assessor::verify(&ev_out, &assertions),
            AssessmentVerdict::Verified
        );
        let _ = std::fs::remove_file(&tmp);
    }
}
