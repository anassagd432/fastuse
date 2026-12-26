//! Offline, self-contained HTML task trace replay (strict zero-script CSP + defense-in-depth redaction).

use std::path::Path;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::fsutil;
use crate::redact::Redactor;
use crate::store::TaskStore;

pub const TRACE_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'none'; img-src data:; base-uri 'none'; form-action 'none'";

fn safe_text(redactor: &Redactor, raw: &str) -> String {
    let redacted = redactor.redact_str(raw);
    let cleaned = fsutil::sanitize_bidi(&redacted);
    fsutil::html_escape(&cleaned)
}

fn safe_json_pretty(redactor: &Redactor, raw_json: &str) -> String {
    let text = match serde_json::from_str::<Value>(raw_json) {
        Ok(val) => {
            let red = redactor.redact_json(&val);
            serde_json::to_string_pretty(&red).unwrap_or_else(|_| redactor.redact_str(raw_json))
        }
        Err(_) => redactor.redact_str(raw_json),
    };
    let cleaned = fsutil::sanitize_bidi(&text);
    fsutil::html_escape(&cleaned)
}

fn extract_verdict(evidence_json: Option<&str>) -> &'static str {
    let Some(raw) = evidence_json else {
        return "PENDING";
    };
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return "UNVERIFIED";
    };
    match val
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_uppercase()
        .as_str()
    {
        "PASS" | "PASSED" | "OK" | "VERIFIED" => "PASS",
        "FAIL" | "FAILED" | "ERROR" => "FAIL",
        _ => "UNVERIFIED",
    }
}

/// Render a standalone offline HTML trace replay for `task_id`.
///
/// Uses a pure-CSS `<details>` + `<input type="checkbox">` stepper so it works
/// with `script-src 'none'` (zero inline or external scripts).
pub fn export_task_trace_html(
    store: &dyn TaskStore,
    task_id: &str,
    redactor: &Redactor,
) -> Result<String, String> {
    let task = store
        .get_task(task_id)?
        .ok_or_else(|| format!("task not found: {task_id}"))?;
    let steps = store.list_steps(task_id)?;
    let events = store.list_events(task_id)?;
    let approvals = store.list_approvals(task_id)?;

    // Build canonical body checksum over redacted snapshot.
    let mut hasher = Sha256::new();
    hasher.update(redactor.redact_str(&task.task_id).as_bytes());
    hasher.update(redactor.redact_str(&task.title).as_bytes());
    hasher.update(task.state.as_str().as_bytes());
    for s in &steps {
        hasher.update(s.step_id.as_bytes());
        hasher.update(s.seq.to_le_bytes());
        hasher.update(redactor.redact_str(&s.redacted_args_json).as_bytes());
        if let Some(o) = &s.redacted_output_json {
            hasher.update(redactor.redact_str(o).as_bytes());
        }
    }
    let checksum = fsutil::hex_encode(&hasher.finalize());

    let mut html = String::with_capacity(8192);
    html.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    html.push_str(&format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"{TRACE_CSP}\">\n"
    ));
    html.push_str(&format!(
        "<meta name=\"fastuse-trace-sha256\" content=\"{checksum}\">\n"
    ));
    html.push_str(&format!(
        "<title>FastUse Trace — {}</title>\n",
        safe_text(redactor, &task.task_id)
    ));
    html.push_str(
        "<style>\n\
body{font-family:ui-sans-serif,system-ui,-apple-system,sans-serif;background:#0f1115;color:#e6e8ec;margin:0;padding:24px;line-height:1.45}\n\
header{border-bottom:1px solid #262a33;padding-bottom:14px;margin-bottom:18px}\n\
h1{font-size:1.25rem;margin:0 0 6px}h2{font-size:1rem;margin:20px 0 10px;color:#b8c0cc}\n\
.meta{font-size:.85rem;color:#9aa3b2;display:flex;flex-wrap:wrap;gap:12px}\n\
.badge{display:inline-block;padding:2px 8px;border-radius:999px;font-size:.72rem;font-weight:700;letter-spacing:.03em;vertical-align:middle}\n\
.b-state{background:#1f334f;color:#90c2ff}\n\
.b-risk{background:#2a2e38;color:#d0d6e0}\n\
.b-overwrite{background:#5a1d24;color:#ff9ba6;border:1px solid #a8323e}\n\
.b-tainted{background:#4d3812;color:#ffd073;border:1px solid #a3741f}\n\
.b-pass{background:#173d2a;color:#7ee2a8}.b-fail{background:#4f1c20;color:#ff9aa2}.b-unverified,.b-pending{background:#2b2f3a;color:#b0b8c5}\n\
.filters{margin:12px 0;font-size:.85rem;color:#b8c0cc;display:flex;gap:16px;align-items:center}\n\
.step{background:#161922;border:1px solid #252a36;border-radius:8px;margin-bottom:10px;overflow:hidden}\n\
.step>summary{padding:10px 14px;cursor:pointer;list-style:none;display:flex;flex-wrap:wrap;gap:8px;align-items:center}\n\
.step>summary::-webkit-details-marker{display:none}\n\
.step-body{padding:0 14px 12px;border-top:1px solid #232733}\n\
pre{background:#0b0d12;border:1px solid #232733;border-radius:6px;padding:10px;overflow-x:auto;font-size:.78rem;color:#c9d1dc;white-space:pre-wrap;word-break:break-word}\n\
#filter-flagged:checked ~ .steps .step:not(.flagged){display:none}\n\
#filter-tainted:checked ~ .steps .step:not(.tainted){display:none}\n\
table{width:100%;border-collapse:collapse;font-size:.82rem}th,td{border-bottom:1px solid #232733;padding:6px 8px;text-align:left;vertical-align:top}\n\
footer{margin-top:24px;padding-top:12px;border-top:1px solid #262a33;font-size:.78rem;color:#828b99}\n\
code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace}\n\
</style>\n</head>\n<body>\n",
    );

    html.push_str("<header>\n");
    html.push_str(&format!(
        "<h1>{} <span class=\"badge b-state\">{}</span></h1>\n",
        safe_text(redactor, &task.title),
        safe_text(redactor, task.state.as_str())
    ));
    html.push_str(&format!(
        "<div class=\"meta\"><span>Task: <code>{}</code></span><span>Steps: {}</span><span>Approvals: {}</span><span>Events: {}</span></div>\n",
        safe_text(redactor, &task.task_id),
        steps.len(),
        approvals.len(),
        events.len()
    ));
    if let Some(err) = &task.error {
        html.push_str(&format!("<pre>{}</pre>\n", safe_text(redactor, err)));
    }
    html.push_str("</header>\n");

    // Pure-CSS interactive filter checkboxes (zero JS!).
    html.push_str(
        "<input type=\"checkbox\" id=\"filter-flagged\"> <label for=\"filter-flagged\">Flagged only (OVERWRITE / TAINTED)</label> &nbsp; \
<input type=\"checkbox\" id=\"filter-tainted\"> <label for=\"filter-tainted\">Tainted only</label>\n",
    );

    html.push_str("<h2>Execution Steps</h2>\n<section class=\"steps\">\n");
    for s in &steps {
        let mut cls = String::from("step");
        if s.is_overwrite || s.tainted_hint {
            cls.push_str(" flagged");
        }
        if s.tainted_hint {
            cls.push_str(" tainted");
        }
        let verdict = extract_verdict(s.evidence_json.as_deref());
        let verdict_cls = match verdict {
            "PASS" => "b-pass",
            "FAIL" => "b-fail",
            "UNVERIFIED" => "b-unverified",
            _ => "b-pending",
        };
        html.push_str(&format!(
            "<details class=\"{cls}\" open>\n<summary><strong>#{}</strong> <code>{}</code> <span class=\"badge b-risk\">{}</span> <span class=\"badge b-state\">{}</span> <span class=\"badge {verdict_cls}\">{verdict}</span>",
            s.seq,
            safe_text(redactor, &s.tool),
            safe_text(redactor, &s.executor),
            safe_text(redactor, &s.state),
        ));
        if let Some(risk) = &s.risk {
            html.push_str(&format!(
                " <span class=\"badge b-risk\">{}</span>",
                safe_text(redactor, risk)
            ));
        }
        if s.is_overwrite {
            html.push_str(" <span class=\"badge b-overwrite\">OVERWRITE</span>");
        }
        if s.tainted_hint {
            html.push_str(" <span class=\"badge b-tainted\">TAINTED</span>");
        }
        html.push_str("</summary>\n<div class=\"step-body\">\n");
        html.push_str(&format!(
            "<div><strong>Args (redacted)</strong></div><pre>{}</pre>\n",
            safe_json_pretty(redactor, &s.redacted_args_json)
        ));
        if let Some(out) = &s.redacted_output_json {
            html.push_str(&format!(
                "<div><strong>Output (redacted)</strong></div><pre>{}</pre>\n",
                safe_json_pretty(redactor, out)
            ));
        }
        if let Some(ev) = &s.evidence_json {
            html.push_str(&format!(
                "<div><strong>Evidence</strong></div><pre>{}</pre>\n",
                safe_json_pretty(redactor, ev)
            ));
        }
        if let Some(err) = &s.error {
            html.push_str(&format!(
                "<div><strong>Error</strong></div><pre>{}</pre>\n",
                safe_text(redactor, err)
            ));
        }
        html.push_str("</div>\n</details>\n");
    }
    html.push_str("</section>\n");

    if !approvals.is_empty() {
        html.push_str("<h2>Approvals</h2>\n<table><thead><tr><th>ID</th><th>Tool</th><th>Risk</th><th>Flags</th><th>Summary</th><th>Outcome</th></tr></thead><tbody>\n");
        for a in &approvals {
            let mut flags = String::new();
            if a.is_overwrite {
                flags.push_str("<span class=\"badge b-overwrite\">OVERWRITE</span> ");
            }
            if a.tainted_hint {
                flags.push_str("<span class=\"badge b-tainted\">TAINTED</span>");
            }
            html.push_str(&format!(
                "<tr><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{flags}</td><td>{}</td><td>{}</td></tr>\n",
                safe_text(redactor, &a.approval_id),
                safe_text(redactor, &a.tool),
                safe_text(redactor, &a.risk),
                safe_text(redactor, &a.summary),
                safe_text(redactor, a.outcome.as_deref().unwrap_or("pending")),
            ));
        }
        html.push_str("</tbody></table>\n");
    }

    if !events.is_empty() {
        html.push_str("<h2>Events</h2>\n<table><thead><tr><th>Timestamp (ms)</th><th>Kind</th><th>Step</th><th>Payload</th></tr></thead><tbody>\n");
        for ev in &events {
            html.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td><code>{}</code></td><td><pre>{}</pre></td></tr>\n",
                ev.ts_ms,
                safe_text(redactor, &ev.kind),
                safe_text(redactor, ev.step_id.as_deref().unwrap_or("-")),
                safe_json_pretty(redactor, &ev.payload_json),
            ));
        }
        html.push_str("</tbody></table>\n");
    }

    html.push_str(&format!(
        "<footer>SHA-256 integrity checksum: <code>{checksum}</code> &middot; FastUse offline trace (zero scripts)</footer>\n</body>\n</html>\n"
    ));
    Ok(html)
}

/// Export an offline HTML trace to `path` atomically (`0o600` on Unix) and return its SHA-256 checksum.
#[allow(dead_code)]
pub fn export_trace_to_file(
    store: &dyn TaskStore,
    task_id: &str,
    redactor: &Redactor,
    path: &Path,
) -> Result<String, String> {
    let html = export_task_trace_html(store, task_id, redactor)?;
    let checksum = fsutil::hex_encode(&Sha256::digest(html.as_bytes()));
    fsutil::atomic_write(path, html.as_bytes(), true)?;
    Ok(checksum)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ApprovalRecord, SqliteStore, TaskRecord, TaskState, TaskStepRecord};

    #[test]
    fn trace_html_escapes_xss_bidi_quotes_and_redacts_secrets() {
        let store = SqliteStore::open_in_memory().unwrap();
        let xss = "</script><img src=x onerror=\"alert('1')\"> javascript:alert(1) \u{202E}rtl\u{2066} sk-proj-99998888777766665555";
        store
            .create_task(&TaskRecord {
                task_id: "t-xss".into(),
                title: xss.into(),
                state: TaskState::Succeeded,
                pid: None,
                workspace_root: None,
                budget_json: None,
                error: Some(xss.into()),
                created_at_ms: 1,
                updated_at_ms: 2,
            })
            .unwrap();
        store
            .upsert_step(&TaskStepRecord {
                step_id: "s1".into(),
                task_id: "t-xss".into(),
                seq: 1,
                executor: "terminal_use".into(),
                tool: "terminal".into(),
                state: "done".into(),
                risk: Some("overwrite".into()),
                is_overwrite: true,
                tainted_hint: true,
                redacted_args_json: serde_json::json!({"cmd": xss, "token": "supersecret99"})
                    .to_string(),
                redacted_output_json: Some(serde_json::json!({"out": xss}).to_string()),
                evidence_json: Some(serde_json::json!({"verdict": "PASS"}).to_string()),
                error: Some(xss.into()),
                started_at_ms: 1,
                finished_at_ms: Some(5),
            })
            .unwrap();
        store
            .insert_approval(&ApprovalRecord {
                approval_id: "apr-1".into(),
                task_id: "t-xss".into(),
                step_id: Some("s1".into()),
                risk: "overwrite".into(),
                tool: "terminal".into(),
                summary: xss.into(),
                redacted_args_json: "{}".into(),
                is_overwrite: true,
                tainted_hint: true,
                outcome: Some("denied".into()),
                decided_by: Some("card".into()),
                expires_at_ms: 100,
                created_at_ms: 1,
                decided_at_ms: Some(2),
            })
            .unwrap();
        store
            .append_event(
                "t-xss",
                Some("s1"),
                "note",
                &serde_json::json!({"msg": xss}).to_string(),
                3,
            )
            .unwrap();

        let html = export_task_trace_html(&store, "t-xss", &Redactor::new()).unwrap();
        assert!(html.contains("script-src 'none'"));
        assert!(!html.contains("<script"));
        assert!(!html.contains("</script>"));
        assert!(!html.contains("<img "));
        assert!(!html.contains("onerror=\""));
        assert!(!html.contains('\u{202E}'));
        assert!(!html.contains('\u{2066}'));
        assert!(!html.contains("99998888777766665555"));
        assert!(!html.contains("supersecret99"));
        assert!(html.contains("OVERWRITE"));
        assert!(html.contains("TAINTED"));
        assert!(html.contains("b-pass"));
        assert!(html.contains("fastuse-trace-sha256"));
    }
}
