//! Zero-think playbooks: parameterized multi-item batch expansion (`items` + `{{var}}`),
//! verified workflow recording with stable selectors, and safe exactly-once recovery.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Playbook {
    /// One step-list per item (length 1 when `items` is omitted).
    pub batches: Vec<Vec<Value>>,
    /// Human-readable label for each batch item when `items` was passed.
    pub item_labels: Vec<String>,
    /// Whether to continue to the next item (or next step) when an error occurs.
    pub continue_on_error: bool,
    /// Optional note if a macro was saved or loaded.
    pub macro_note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepExecState {
    Pending,
    Dispatched,
    Verified,
    SkippedOptional,
    LookupFailed,
    Ambiguous,
}

#[derive(Clone, Debug)]
pub struct WorkflowMeta {
    pub name: String,
    pub surface: String, // "browser" | "desktop" | "cross_app"
    pub verified: bool,
    pub version: u32,
    pub steps: Vec<Value>,
}

/// Tracks per-step dispatch and post-action verification so a dispatched or ambiguous
/// side-effecting action is never replayed automatically.
#[derive(Clone, Debug)]
pub struct WorkflowLedger {
    pub states: Vec<StepExecState>,
    pub ambiguous_step: Option<usize>,
}

impl WorkflowLedger {
    pub fn new(total: usize) -> Self {
        Self {
            states: vec![StepExecState::Pending; total],
            ambiguous_step: None,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn can_retry_lookup(&self, idx: usize) -> bool {
        matches!(
            self.states.get(idx),
            Some(StepExecState::Pending | StepExecState::LookupFailed)
        )
    }

    pub fn mark_dispatched(&mut self, idx: usize) {
        if let Some(s) = self.states.get_mut(idx) {
            *s = StepExecState::Dispatched;
        }
    }

    pub fn mark_verified(&mut self, idx: usize) {
        if let Some(s) = self.states.get_mut(idx) {
            *s = StepExecState::Verified;
        }
    }

    pub fn mark_skipped(&mut self, idx: usize) {
        if let Some(s) = self.states.get_mut(idx) {
            *s = StepExecState::SkippedOptional;
        }
    }

    pub fn mark_lookup_failed(&mut self, idx: usize) {
        if let Some(s) = self.states.get_mut(idx) {
            if *s == StepExecState::Pending {
                *s = StepExecState::LookupFailed;
            }
        }
    }

    pub fn mark_ambiguous(&mut self, idx: usize) {
        if let Some(s) = self.states.get_mut(idx) {
            *s = StepExecState::Ambiguous;
        }
        self.ambiguous_step = Some(idx);
    }

    pub fn safe_to_replay(&self, idx: usize, side_effect: bool) -> bool {
        if self.ambiguous_step.is_some() {
            return false;
        }
        match self.states.get(idx) {
            Some(StepExecState::Pending | StepExecState::LookupFailed) => true,
            Some(
                StepExecState::Dispatched | StepExecState::Verified | StepExecState::Ambiguous,
            ) => !side_effect,
            _ => false,
        }
    }
}

pub fn is_side_effect_tool(tool: &str) -> bool {
    matches!(
        tool,
        "click"
            | "double_click"
            | "right_click"
            | "fill"
            | "type"
            | "type_text"
            | "set_value"
            | "select"
            | "press"
            | "press_key"
            | "hotkey"
    )
}

pub fn macros_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("FASTUSE_MACROS_DIR") {
        return PathBuf::from(custom);
    }
    crate::browser::data_dir().join("macros")
}

fn sanitize_macro_name(name: &str) -> Result<String, String> {
    let clean: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        return Err("macro name cannot be empty".into());
    }
    Ok(clean)
}

fn is_ephemeral_target(t: &str) -> bool {
    let t = t.trim();
    (t.starts_with('[')
        && t.ends_with(']')
        && t[1..t.len() - 1].chars().all(|c| c.is_ascii_digit()))
        || (t.starts_with('#') && t[1..].chars().all(|c| c.is_ascii_digit()))
        || t.split_once(':').is_some_and(|(sid, idx)| {
            sid.starts_with('s')
                && sid.len() > 1
                && sid[1..].chars().all(|c| c.is_ascii_digit())
                && !idx.is_empty()
                && idx.chars().all(|c| c.is_ascii_digit())
        })
}

/// Convert a step + observed stable selectors into a layout-resilient recorded step.
/// Ephemeral snapshot tokens (`s00000001:3`, `[3]`) are stripped when stable selectors exist.
pub fn sanitize_step_for_recording(step: &Value, stable_selectors: &[Value]) -> Value {
    let mut s = step.clone();
    if let Some(obj) = s.as_object_mut() {
        obj.remove("element_token");
        obj.remove("ref");
        let existing_target = obj.get("target").and_then(|v| v.as_str()).map(String::from);
        if !stable_selectors.is_empty() {
            let merged = obj
                .get("selectors")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut combined = stable_selectors.to_vec();
            for item in merged {
                if !combined.contains(&item) {
                    combined.push(item);
                }
            }
            obj.insert("selectors".into(), Value::Array(combined.clone()));
            if existing_target.as_deref().is_none_or(is_ephemeral_target) {
                if let Some(best) = combined.first() {
                    let ty = best["type"].as_str().unwrap_or("");
                    let val = best["value"].as_str().unwrap_or("");
                    if !val.is_empty() {
                        match ty {
                            "id" => {
                                obj.insert("selector".into(), json!(format!("#{val}")));
                                obj.remove("target");
                            }
                            "testid" => {
                                obj.insert(
                                    "selector".into(),
                                    json!(format!("[data-testid=\"{val}\"]")),
                                );
                                obj.remove("target");
                            }
                            "css" => {
                                obj.insert("selector".into(), json!(val));
                                obj.remove("target");
                            }
                            "automation_id" | "role_name" | "aria" | "name" => {
                                obj.insert("target".into(), json!(val));
                            }
                            _ => {}
                        }
                    }
                }
            }
        } else if existing_target.as_deref().is_some_and(is_ephemeral_target) {
            obj.remove("target");
        }
    }
    s
}

#[allow(dead_code)]
pub fn save_macro(name: &str, steps: &[Value]) -> Result<PathBuf, String> {
    save_verified_workflow(name, "auto", steps, false)
}

impl StepExecState {
    pub fn as_str(&self) -> &'static str {
        match self {
            StepExecState::Pending => "pending",
            StepExecState::Dispatched => "dispatched",
            StepExecState::Verified => "verified",
            StepExecState::SkippedOptional => "skipped_optional",
            StepExecState::LookupFailed => "lookup_failed",
            StepExecState::Ambiguous => "ambiguous",
        }
    }

    #[allow(dead_code)]
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "pending" => Ok(StepExecState::Pending),
            "dispatched" => Ok(StepExecState::Dispatched),
            "verified" => Ok(StepExecState::Verified),
            "skipped_optional" => Ok(StepExecState::SkippedOptional),
            "lookup_failed" => Ok(StepExecState::LookupFailed),
            "ambiguous" => Ok(StepExecState::Ambiguous),
            other => Err(format!("unknown step exec state: {other}")),
        }
    }
}

pub fn save_ledger(
    store: &dyn crate::store::TaskStore,
    ledger_id: &str,
    workflow_name: &str,
    task_id: Option<&str>,
    ledger: &WorkflowLedger,
) -> Result<(), String> {
    let payload = json!({
        "states": ledger.states.iter().map(StepExecState::as_str).collect::<Vec<_>>(),
        "ambiguous_step": ledger.ambiguous_step,
    })
    .to_string();
    store.upsert_workflow_ledger(
        ledger_id,
        workflow_name,
        task_id,
        &payload,
        crate::fsutil::now_ms(),
    )
}

#[allow(dead_code)]
pub fn load_ledger(
    store: &dyn crate::store::TaskStore,
    ledger_id: &str,
) -> Result<Option<WorkflowLedger>, String> {
    let Some(raw) = store.get_workflow_ledger(ledger_id)? else {
        return Ok(None);
    };
    let v: Value =
        serde_json::from_str(&raw).map_err(|e| format!("corrupt workflow ledger: {e}"))?;
    let arr = v
        .get("states")
        .and_then(Value::as_array)
        .ok_or("workflow ledger missing `states`")?;
    let mut states = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or("workflow ledger state must be string")?;
        states.push(StepExecState::parse(s)?);
    }
    let ambiguous_step = v
        .get("ambiguous_step")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    Ok(Some(WorkflowLedger {
        states,
        ambiguous_step,
    }))
}

pub fn save_verified_workflow(
    name: &str,
    surface: &str,
    steps: &[Value],
    verified: bool,
) -> Result<PathBuf, String> {
    let clean = sanitize_macro_name(name)?;
    let dir = macros_dir();
    crate::fsutil::private_dir(&dir)?;
    let path = dir.join(format!("{clean}.json"));
    let created_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let redactor = crate::redact::Redactor::from_env();
    let sanitized: Vec<Value> = steps
        .iter()
        .map(|s| {
            let sels = s
                .get("selectors")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let clean_step = sanitize_step_for_recording(s, &sels);
            redactor.redact_step_for_recording(&clean_step)
        })
        .collect();
    let body = serde_json::to_string_pretty(&json!({
        "version": 2,
        "name": clean,
        "surface": surface,
        "verified": verified,
        "created_ms": created_ms,
        "steps": sanitized,
    }))
    .map_err(|e| e.to_string())?;
    crate::fsutil::atomic_write(&path, body.as_bytes(), true)?;
    Ok(path)
}

pub fn load_workflow_meta(name: &str) -> Result<WorkflowMeta, String> {
    let clean = sanitize_macro_name(name)?;
    let path = macros_dir().join(format!("{clean}.json"));
    let raw = std::fs::read_to_string(&path).map_err(|_| {
        let avail = list_macro_names();
        if avail.is_empty() {
            format!("no saved macro named '{clean}' (no macros saved yet; pass steps + macro_save:\"{clean}\" first)")
        } else {
            format!("no saved macro named '{clean}' (available: {})", avail.join(", "))
        }
    })?;
    let v: Value =
        serde_json::from_str(&raw).map_err(|e| format!("corrupt macro '{clean}': {e}"))?;
    let steps = v
        .get("steps")
        .and_then(|s| s.as_array())
        .cloned()
        .ok_or_else(|| format!("macro '{clean}' has no steps array"))?;
    Ok(WorkflowMeta {
        name: clean,
        surface: v
            .get("surface")
            .and_then(|s| s.as_str())
            .unwrap_or("auto")
            .to_string(),
        verified: v.get("verified").and_then(|b| b.as_bool()).unwrap_or(false),
        version: v.get("version").and_then(|n| n.as_u64()).unwrap_or(1) as u32,
        steps,
    })
}

pub fn load_macro(name: &str) -> Result<Vec<Value>, String> {
    load_workflow_meta(name).map(|m| m.steps)
}

pub fn list_macro_names() -> Vec<String> {
    let mut names = Vec::new();
    if let Ok(rd) = std::fs::read_dir(macros_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names.sort();
    names
}

#[derive(Default)]
pub struct WorkflowRecorder {
    pub active: bool,
    pub name: String,
    pub surface: String,
    pub session_id: Option<String>,
    pub window: Option<String>,
    pub steps: Vec<Value>,
}

impl WorkflowRecorder {
    pub fn start(
        &mut self,
        name: &str,
        surface: &str,
        session_id: Option<String>,
        window: Option<String>,
    ) -> Result<(), String> {
        let clean = sanitize_macro_name(name)?;
        self.active = true;
        self.name = clean;
        self.surface = surface.to_string();
        self.session_id = session_id;
        self.window = window;
        self.steps.clear();
        Ok(())
    }

    pub fn push_verified(&mut self, step: Value, stable_selectors: &[Value]) {
        if !self.active {
            return;
        }
        let s = sanitize_step_for_recording(&step, stable_selectors);
        self.steps.push(s);
    }

    pub fn stop_and_save(
        &mut self,
        override_name: Option<&str>,
    ) -> Result<(String, PathBuf, usize), String> {
        if !self.active && override_name.is_none() {
            return Err("no active workflow recording session".into());
        }
        let name = override_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.name)
            .to_string();
        if self.steps.is_empty() {
            self.active = false;
            return Err("recording stopped with 0 verified steps; nothing saved".into());
        }
        let surface = if self.surface.is_empty() {
            "auto"
        } else {
            &self.surface
        };
        let path = save_verified_workflow(&name, surface, &self.steps, true)?;
        let count = self.steps.len();
        self.active = false;
        self.steps.clear();
        Ok((name, path, count))
    }
}

fn val_to_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn lookup_placeholder(key: &str, item: &Value, index: usize) -> Option<String> {
    if key == "index" {
        return Some((index + 1).to_string());
    }
    match item {
        Value::Object(map) => {
            if let Some(sub) = key.strip_prefix("item.") {
                map.get(sub).map(val_to_str)
            } else {
                map.get(key).map(val_to_str)
            }
        }
        other => {
            if key == "item" || key == "value" {
                Some(val_to_str(other))
            } else {
                None
            }
        }
    }
}

/// Single-pass `{{var}}` expander: replacement values are never re-scanned.
fn expand_str(template: &str, item: &Value, index: usize) -> String {
    if !template.contains("{{") {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            out.push_str(&rest[open..]);
            return out;
        };
        let key = &after_open[..close];
        if let Some(val) = lookup_placeholder(key, item, index) {
            out.push_str(&val);
        } else {
            out.push_str("{{");
            out.push_str(key);
            out.push_str("}}");
        }
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    out
}

fn expand_value(v: &Value, item: &Value, index: usize) -> Value {
    match v {
        Value::String(s) => Value::String(expand_str(s, item, index)),
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|x| expand_value(x, item, index)).collect())
        }
        Value::Object(map) => {
            let mut next = serde_json::Map::with_capacity(map.len());
            for (k, val) in map {
                next.insert(k.clone(), expand_value(val, item, index));
            }
            Value::Object(next)
        }
        other => other.clone(),
    }
}

pub fn expand_steps(steps: &[Value], item: &Value, index: usize) -> Vec<Value> {
    steps.iter().map(|s| expand_value(s, item, index)).collect()
}

fn summarize_item(item: &Value, index: usize) -> String {
    let raw = match item {
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .iter()
            .take(2)
            .map(|(k, v)| format!("{k}={}", val_to_str(v)))
            .collect::<Vec<_>>()
            .join(", "),
        other => val_to_str(other),
    };
    let clipped: String = raw.chars().take(50).collect();
    if clipped.is_empty() {
        format!("item {}", index + 1)
    } else {
        clipped
    }
}

pub fn resolve_playbook(a: &Value) -> Result<Playbook, String> {
    let macro_load = a
        .get("macro_name")
        .or_else(|| a.get("macro"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let macro_save_name = a
        .get("macro_save")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let surface_hint =
        if a.get("window").is_some() || a.get("window_id").is_some() || a.get("pid").is_some() {
            "desktop"
        } else {
            "browser"
        };

    let mut macro_note = None;
    let base_steps: Vec<Value> = match a.get("steps").and_then(|s| s.as_array()) {
        Some(arr) if !arr.is_empty() => {
            if let Some(save_as) = macro_save_name {
                save_verified_workflow(save_as, surface_hint, arr, false)?;
                macro_note = Some(format!("saved macro '{save_as}' ({} steps)", arr.len()));
            }
            arr.clone()
        }
        _ => {
            if let Some(name) = macro_load {
                let loaded = load_macro(name)?;
                macro_note = Some(format!("loaded macro '{name}' ({} steps)", loaded.len()));
                loaded
            } else {
                return Err(
                    "steps is required (or pass macro_name to replay a saved macro)".into(),
                );
            }
        }
    };

    let items = a
        .get("items")
        .and_then(|x| x.as_array())
        .filter(|arr| !arr.is_empty());
    let explicit_on_err = a.get("on_error").and_then(|v| v.as_str());
    let continue_on_error = match explicit_on_err {
        Some("continue") => true,
        Some("stop") => false,
        _ => items.is_some_and(|arr| arr.len() > 1),
    };

    if let Some(arr) = items {
        let mut batches = Vec::with_capacity(arr.len());
        let mut labels = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            batches.push(expand_steps(&base_steps, item, idx));
            labels.push(summarize_item(item, idx));
        }
        Ok(Playbook {
            batches,
            item_labels: labels,
            continue_on_error,
            macro_note,
        })
    } else {
        Ok(Playbook {
            batches: vec![base_steps],
            item_labels: Vec::new(),
            continue_on_error,
            macro_note,
        })
    }
}

#[cfg(test)]
pub(crate) static MACROS_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_object_and_scalar_templates() {
        let steps = vec![
            json!({"tool": "navigate", "url": "https://x.com/{{handle}}"}),
            json!({"tool": "fill", "target": "Message", "text": "#{{index}}: {{item.dm}}"}),
        ];
        let item = json!({"handle": "anass", "dm": "Hey there!"});
        let out = expand_steps(&steps, &item, 0);
        assert_eq!(out[0]["url"], "https://x.com/anass");
        assert_eq!(out[1]["text"], "#1: Hey there!");

        let scalar_steps = vec![json!({"tool": "fill", "target": "Search", "text": "{{item}}"})];
        let out2 = expand_steps(&scalar_steps, &json!("fastuse rust"), 2);
        assert_eq!(out2[0]["text"], "fastuse rust");
    }

    #[test]
    fn resolves_multi_item_playbook_with_continue_default() {
        let args = json!({
            "items": [
                {"q": "alpha"},
                {"q": "beta"}
            ],
            "steps": [
                {"tool": "fill", "target": "Search", "text": "{{q}}"}
            ]
        });
        let pb = resolve_playbook(&args).unwrap();
        assert_eq!(pb.batches.len(), 2);
        assert!(pb.continue_on_error);
        assert_eq!(pb.batches[0][0]["text"], "alpha");
        assert_eq!(pb.batches[1][0]["text"], "beta");
    }

    #[test]
    fn saves_and_replays_macro_with_items() {
        let _g = MACROS_ENV_LOCK.lock().unwrap();
        let tmp = std::env::temp_dir().join(format!("fastuse-macros-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("FASTUSE_MACROS_DIR", &tmp);

        let save_args = json!({
            "macro_save": "cold_dm_flow",
            "steps": [
                {"tool": "navigate", "url": "{{url}}"},
                {"tool": "click", "target": "Message"},
                {"tool": "fill", "target": "Start a new message", "text": "{{dm}}"}
            ]
        });
        let pb_save = resolve_playbook(&save_args).unwrap();
        assert!(pb_save
            .macro_note
            .as_deref()
            .unwrap_or("")
            .contains("saved macro 'cold_dm_flow'"));

        let replay_args = json!({
            "macro_name": "cold_dm_flow",
            "items": [
                {"url": "https://x.com/u1", "dm": "msg 1"},
                {"url": "https://x.com/u2", "dm": "msg 2"}
            ]
        });
        let pb_replay = resolve_playbook(&replay_args).unwrap();
        assert_eq!(pb_replay.batches.len(), 2);
        assert_eq!(pb_replay.batches[1][0]["url"], "https://x.com/u2");
        assert_eq!(pb_replay.batches[1][2]["text"], "msg 2");

        std::env::remove_var("FASTUSE_MACROS_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sanitize_recording_replaces_ephemeral_token_and_ledger_blocks_ambiguous_replay() {
        let step =
            json!({"tool": "click", "element_token": "s00000001:4", "target": "s00000001:4"});
        let sels = vec![
            json!({"type": "testid", "value": "submit-btn"}),
            json!({"type": "role_name", "value": "Button:Submit"}),
        ];
        let clean = sanitize_step_for_recording(&step, &sels);
        assert!(clean.get("element_token").is_none());
        assert_eq!(clean["selector"], "[data-testid=\"submit-btn\"]");
        assert_eq!(clean["selectors"].as_array().unwrap().len(), 2);

        let mut ledger = WorkflowLedger::new(2);
        assert!(ledger.safe_to_replay(0, true));
        ledger.mark_lookup_failed(0);
        assert!(ledger.can_retry_lookup(0));
        assert!(ledger.safe_to_replay(0, true));

        ledger.mark_dispatched(0);
        assert!(!ledger.safe_to_replay(0, true)); // dispatched side effect never replayed
        ledger.mark_ambiguous(0);
        assert!(!ledger.safe_to_replay(0, true));
        assert!(!ledger.safe_to_replay(1, false)); // whole ledger halted on ambiguous step
    }

    #[test]
    fn expand_str_is_single_pass_no_double_expansion() {
        let item = json!({"a": "{{b}}", "b": "INJECTED", "c": "ok"});
        assert_eq!(expand_str("{{a}}", &item, 0), "{{b}}");
        assert_eq!(
            expand_str("{{a}}-{{b}}-{{c}}", &item, 0),
            "{{b}}-INJECTED-ok"
        );
        assert_eq!(expand_str("{{item.a}}", &item, 0), "{{b}}");
        assert_eq!(
            expand_str("{{missing}} {{unclosed", &item, 0),
            "{{missing}} {{unclosed"
        );
        assert_eq!(expand_str("#{{index}}:{{a}}", &item, 4), "#5:{{b}}");
    }

    #[test]
    fn persists_workflow_ledger_and_redacts_saved_steps() {
        let _g = MACROS_ENV_LOCK.lock().unwrap();
        let store = crate::store::SqliteStore::open_in_memory().unwrap();
        let mut ledger = WorkflowLedger::new(3);
        ledger.mark_verified(0);
        ledger.mark_dispatched(1);
        ledger.mark_ambiguous(1);
        save_ledger(&store, "led-1", "demo_wf", None, &ledger).unwrap();
        let loaded = load_ledger(&store, "led-1").unwrap().unwrap();
        assert_eq!(loaded.states, ledger.states);
        assert_eq!(loaded.ambiguous_step, Some(1));
        assert!(!loaded.safe_to_replay(2, false));

        let tmp = std::env::temp_dir().join(format!(
            "fastuse-pb-redact-{}",
            crate::fsutil::random_hex(4).unwrap()
        ));
        std::env::set_var("FASTUSE_MACROS_DIR", &tmp);
        let steps = vec![json!({"tool": "fill", "target": "Password", "text": "hunter2_secret"})];
        save_verified_workflow("secret_wf", "browser", &steps, true).unwrap();
        let raw = std::fs::read_to_string(tmp.join("secret_wf.json")).unwrap();
        assert!(!raw.contains("hunter2_secret"));
        assert!(raw.contains("[REDACTED]"));
        std::env::remove_var("FASTUSE_MACROS_DIR");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
