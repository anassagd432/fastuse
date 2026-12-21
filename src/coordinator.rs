//! Explicit cross-app coordination: executes ordered browser and desktop stages with typed
//! shared state passed between stages, stopping immediately on unclear or failed transitions.

use std::collections::HashMap;
use std::time::Instant;

use serde_json::{json, Value};

use crate::control::{emit_progress, CancelToken, ProgressEvent, ProgressSink};
use crate::metrics::{self, MetricRecord};
use crate::playbook::expand_steps;
use crate::server::Server;

pub fn execute(
    srv: &mut Server,
    args: &Value,
    cancel: Option<&CancelToken>,
    progress: Option<&ProgressSink>,
) -> Result<String, String> {
    let t0 = Instant::now();
    let stages = args
        .get("stages")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty())
        .ok_or("coordinate requires non-empty `stages` array")?;

    let mut state: HashMap<String, String> = HashMap::new();
    if let Some(init) = args.get("initial_state").and_then(|v| v.as_object()) {
        for (k, v) in init {
            if let Some(s) = v.as_str() {
                state.insert(k.clone(), s.to_string());
            } else {
                state.insert(k.clone(), v.to_string());
            }
        }
    }

    let mut log = Vec::new();
    let total = stages.len();
    for (idx, stage) in stages.iter().enumerate() {
        if let Some(c) = cancel {
            if let Err(reason) = c.check() {
                record_cross_app_metric("cancelled", total, t0.elapsed().as_secs_f64() * 1000.0);
                return Err(format!("coordinate cancelled at stage {}: {reason}", idx + 1));
            }
        }
        let kind = stage
            .get("kind")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("stage {} missing `kind` (expected 'browser' or 'desktop')", idx + 1))?;
        let name = stage
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(kind);

        emit_progress(
            progress,
            ProgressEvent {
                step: idx + 1,
                total,
                tool: format!("stage:{kind}"),
                phase: "transition".into(),
                detail: name.to_string(),
                surface: "cross_app".into(),
            },
        );

        let state_val = Value::Object(
            state
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect(),
        );

        let stage_res = match kind {
            "browser" => run_browser_stage(srv, stage, &state_val, &mut state, cancel, progress),
            "desktop" => run_desktop_stage(srv, stage, &state_val, &mut state, cancel, progress),
            other => Err(format!("unknown stage kind '{other}' (expected 'browser' or 'desktop')")),
        };

        match stage_res {
            Ok(summary) => {
                log.push(format!("[stage {}/{} {} ({kind})] ok: {summary}", idx + 1, total, name));
            }
            Err(e) => {
                log.push(format!("[stage {}/{} {} ({kind})] FAILED: {e}", idx + 1, total, name));
                let outcome = if e.contains("cancelled") {
                    "cancelled"
                } else if e.contains("AMBIGUOUS") || e.contains("ambiguous") {
                    "ambiguous"
                } else {
                    "failed"
                };
                record_cross_app_metric(outcome, idx + 1, t0.elapsed().as_secs_f64() * 1000.0);
                return Err(format!(
                    "coordinate stopped at stage {}/{} ({name}): {e}\ntrace:\n{}\nstate={}",
                    idx + 1,
                    total,
                    log.join("\n"),
                    serde_json::to_string(&state).unwrap_or_default()
                ));
            }
        }
    }

    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    record_cross_app_metric("ok", total, ms);
    Ok(format!(
        "coordinate: {total}/{total} stage(s) verified, {ms:.0} ms\n{}\nstate={}",
        log.join("\n"),
        serde_json::to_string(&state).unwrap_or_default()
    ))
}

fn record_cross_app_metric(outcome: &str, steps: usize, completion_ms: f64) {
    metrics::record(&MetricRecord {
        surface: "cross_app".into(),
        operation: "coordinate".into(),
        mode: "mixed".into(),
        bridge_state: "na".into(),
        visibility: "na".into(),
        outcome: outcome.into(),
        steps,
        completion_ms,
        ..Default::default()
    });
}

fn run_browser_stage(
    srv: &mut Server,
    stage: &Value,
    state_val: &Value,
    state: &mut HashMap<String, String>,
    cancel: Option<&CancelToken>,
    progress: Option<&ProgressSink>,
) -> Result<String, String> {
    let mut steps = stage
        .get("steps")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if let Some(ext) = stage.get("extract") {
        let mut ex_step = ext.clone();
        if let Some(obj) = ex_step.as_object_mut() {
            obj.insert("tool".into(), json!("extract"));
            if let Some(var) = obj.remove("var") {
                obj.insert("save_as".into(), var);
            }
        }
        steps.push(ex_step);
    }
    let expanded = expand_steps(&steps, state_val, 0);
    let mut summary_parts = Vec::new();
    let mut need_state = stage.get("verify").is_some();

    if !expanded.is_empty() {
        let mut act_args = json!({
            "steps": expanded,
            "observe": need_state,
        });
        for k in ["tab", "session_id", "annotations"] {
            if let Some(v) = stage.get(k) {
                act_args[k] = v.clone();
            }
        }
        let (out, meta) = srv.browser_act_stage(&act_args, cancel, progress)?;
        for (k, v) in meta.extracted {
            state.insert(k, v);
        }
        summary_parts.push(format!("{} browser step(s)", expanded.len()));
        if need_state {
            if let Some(v) = stage.get("verify") {
                verify_browser_output(&out, v, state)?;
                need_state = false;
            }
        }
    }

    if need_state {
        let mut st_args = json!({"text": true});
        for k in ["tab", "session_id"] {
            if let Some(v) = stage.get(k) {
                st_args[k] = v.clone();
            }
        }
        let (st_text, _) = srv.browser_state_stage(&st_args)?;
        if let Some(v) = stage.get("verify") {
            verify_browser_output(&st_text, v, state)?;
        }
    }

    Ok(summary_parts.join(", "))
}

fn verify_browser_output(text: &str, verify: &Value, state: &HashMap<String, String>) -> Result<(), String> {
    if let Some(u) = verify.get("expect_url_contains").and_then(|v| v.as_str()) {
        if !text.to_lowercase().contains(&u.to_lowercase()) {
            return Err(format!("transition verify failed: browser output does not contain URL '{u}'"));
        }
    }
    if let Some(t) = verify.get("expect_text").and_then(|v| v.as_str()) {
        if !text.contains(t) {
            return Err(format!("transition verify failed: browser page missing '{t}'"));
        }
    }
    verify_state_keys(verify, state)?;
    Ok(())
}

fn run_desktop_stage(
    srv: &mut Server,
    stage: &Value,
    state_val: &Value,
    state: &mut HashMap<String, String>,
    cancel: Option<&CancelToken>,
    progress: Option<&ProgressSink>,
) -> Result<String, String> {
    // Transition check: verify target desktop window exists before acting!
    let mut base_args = json!({});
    for k in ["window", "window_id", "pid"] {
        if let Some(v) = stage.get(k) {
            base_args[k] = v.clone();
        }
    }
    let w = srv.resolve_window_public(&base_args)?;
    if let Some(exp_win) = stage
        .get("verify")
        .and_then(|v| v.get("expect_window"))
        .and_then(|v| v.as_str())
    {
        if !w.title.to_lowercase().contains(&exp_win.to_lowercase()) {
            return Err(format!(
                "unclear transition: resolved window '{}' does not match expect_window '{exp_win}'",
                w.title
            ));
        }
    }

    let steps = stage
        .get("steps")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let expanded = expand_steps(&steps, state_val, 0);
    let mut count = 0usize;

    if !expanded.is_empty() {
        let mut act_args = base_args.clone();
        act_args["steps"] = Value::Array(expanded.clone());
        act_args["observe"] = json!(stage.get("verify").is_some() || stage.get("extract").is_some());
        srv.desktop_act_stage(&act_args, cancel, progress)?;
        count = expanded.len();
    }

    if let Some(ext) = stage.get("extract") {
        let var = ext
            .get("var")
            .and_then(|v| v.as_str())
            .ok_or("desktop extract requires `var`")?;
        let target = ext
            .get("target")
            .and_then(|v| v.as_str())
            .ok_or("desktop extract requires `target`")?;
        let val = srv.extract_desktop_target(&base_args, target)?;
        state.insert(var.to_string(), val);
    }

    if let Some(verify) = stage.get("verify") {
        let tree_txt = srv.desktop_state_public(&base_args)?;
        if let Some(t) = verify.get("expect_text").and_then(|v| v.as_str()) {
            if !tree_txt.contains(t) {
                return Err(format!(
                    "destination verification failed: desktop window '{}' missing '{t}'",
                    w.title
                ));
            }
        }
        verify_state_keys(verify, state)?;
    }

    Ok(format!("window \"{}\" ({count} step(s))", w.title))
}

fn verify_state_keys(verify: &Value, state: &HashMap<String, String>) -> Result<(), String> {
    if let Some(keys) = verify.get("expect_state_nonempty").and_then(|v| v.as_array()) {
        for k in keys {
            if let Some(ks) = k.as_str() {
                if state.get(ks).map_or(true, |v| v.trim().is_empty()) {
                    return Err(format!("transition verify failed: extracted state '{ks}' is empty"));
                }
            }
        }
    }
    Ok(())
}
