//! Privacy-safe local timing metrics and combined browser + desktop performance dashboard.
//! Records durations, modes, bridge states, visibility, and outcomes without storing prompts,
//! URLs, titles, or page/window contents.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub struct MetricRecord {
    pub ts_ms: u64,
    pub surface: String,      // "browser" | "desktop" | "cross_app"
    pub operation: String, // "act" | "browser_act" | "get_window_state" | "browser_state" | "coordinate" | "run"
    pub mode: String,      // "background" | "foreground" | "read" | "mixed"
    pub bridge_state: String, // "na" | "warm" | "cold" | "stale_recovered"
    pub visibility: String, // "hidden" | "visible" | "unknown" | "na"
    pub outcome: String,   // "ok" | "failed" | "cancelled" | "ambiguous"
    pub steps: usize,
    pub arrival_ms: f64,
    pub bridge_ready_ms: f64,
    pub first_injected_ms: Option<f64>,
    pub completion_ms: f64,
    pub dismissal_ms: Option<f64>,
    pub tree_build_ms: Option<f64>,
    pub tree_bytes: Option<usize>,
    pub incremental: Option<bool>,
}

impl Default for MetricRecord {
    fn default() -> Self {
        Self {
            ts_ms: now_ms(),
            surface: "desktop".into(),
            operation: "act".into(),
            mode: "background".into(),
            bridge_state: "na".into(),
            visibility: "na".into(),
            outcome: "ok".into(),
            steps: 0,
            arrival_ms: 0.0,
            bridge_ready_ms: 0.0,
            first_injected_ms: None,
            completion_ms: 0.0,
            dismissal_ms: None,
            tree_build_ms: None,
            tree_bytes: None,
            incremental: None,
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn metrics_path() -> PathBuf {
    if let Some(p) = std::env::var_os("FASTUSE_METRICS_PATH") {
        return PathBuf::from(p);
    }
    crate::browser::data_dir().join("metrics.jsonl")
}

pub fn dashboard_path() -> PathBuf {
    if let Some(p) = std::env::var_os("FASTUSE_DASHBOARD_PATH") {
        return PathBuf::from(p);
    }
    crate::browser::data_dir().join("dashboard.html")
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn to_json(r: &MetricRecord) -> Value {
    json!({
        "ts_ms": r.ts_ms,
        "surface": r.surface,
        "operation": r.operation,
        "mode": r.mode,
        "bridge_state": r.bridge_state,
        "visibility": r.visibility,
        "outcome": r.outcome,
        "steps": r.steps,
        "arrival_ms": round2(r.arrival_ms),
        "bridge_ready_ms": round2(r.bridge_ready_ms),
        "first_injected_ms": r.first_injected_ms.map(round2),
        "completion_ms": round2(r.completion_ms),
        "dismissal_ms": r.dismissal_ms.map(round2),
        "tree_build_ms": r.tree_build_ms.map(round2),
        "tree_bytes": r.tree_bytes,
        "incremental": r.incremental,
    })
}

fn from_json(v: &Value) -> Option<MetricRecord> {
    Some(MetricRecord {
        ts_ms: v.get("ts_ms")?.as_u64()?,
        surface: v.get("surface")?.as_str()?.to_string(),
        operation: v.get("operation")?.as_str()?.to_string(),
        mode: v
            .get("mode")
            .and_then(|x| x.as_str())
            .unwrap_or("background")
            .to_string(),
        bridge_state: v
            .get("bridge_state")
            .and_then(|x| x.as_str())
            .unwrap_or("na")
            .to_string(),
        visibility: v
            .get("visibility")
            .and_then(|x| x.as_str())
            .unwrap_or("na")
            .to_string(),
        outcome: v
            .get("outcome")
            .and_then(|x| x.as_str())
            .unwrap_or("ok")
            .to_string(),
        steps: v.get("steps").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
        arrival_ms: v.get("arrival_ms").and_then(|x| x.as_f64()).unwrap_or(0.0),
        bridge_ready_ms: v
            .get("bridge_ready_ms")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0),
        first_injected_ms: v.get("first_injected_ms").and_then(|x| x.as_f64()),
        completion_ms: v
            .get("completion_ms")
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0),
        dismissal_ms: v.get("dismissal_ms").and_then(|x| x.as_f64()),
        tree_build_ms: v.get("tree_build_ms").and_then(|x| x.as_f64()),
        tree_bytes: v
            .get("tree_bytes")
            .and_then(|x| x.as_u64())
            .map(|n| n as usize),
        incremental: v.get("incremental").and_then(|x| x.as_bool()),
    })
}

pub const DEFAULT_MAX_METRICS_BYTES: u64 = 10 * 1024 * 1024;

fn max_metrics_bytes() -> u64 {
    std::env::var("FASTUSE_METRICS_MAX_BYTES")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n >= 64)
        .unwrap_or(DEFAULT_MAX_METRICS_BYTES)
}

/// Append one sanitized metric record to the local JSONL store, rotating to keep
/// the newest complete JSONL tail within `FASTUSE_METRICS_MAX_BYTES` (default 10 MB).
pub fn record(rec: &MetricRecord) {
    if std::env::var_os("FASTUSE_DISABLE_METRICS").is_some() {
        return;
    }
    let path = metrics_path();
    record_to(&path, max_metrics_bytes(), rec);
}

pub fn record_to(path: &Path, max_bytes: u64, rec: &MetricRecord) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut line = to_json(rec).to_string();
    line.push('\n');

    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
    rotate_if_needed(path, max_bytes);
}

fn rotate_if_needed(path: &Path, max_bytes: u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() <= max_bytes {
        return;
    }
    let Ok(data) = std::fs::read(path) else {
        return;
    };
    let cap = max_bytes as usize;
    if data.len() <= cap {
        return;
    }
    // Slice newest `cap` bytes and advance to the next newline so every line stays valid JSONL.
    let tail_start = data.len() - cap;
    let slice = &data[tail_start..];
    let aligned = if tail_start > 0 && data[tail_start - 1] == b'\n' {
        slice
    } else if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
        &slice[nl + 1..]
    } else {
        // Last single record alone exceeds `cap`: preserve that newest line.
        let prev_nl = data[..data.len().saturating_sub(1)]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        &data[prev_nl..]
    };
    let _ = crate::fsutil::atomic_write(path, aligned, true);
}

pub fn load_records(limit: usize) -> Vec<MetricRecord> {
    load_records_from(&metrics_path(), limit)
}

pub fn load_records_from(path: &Path, limit: usize) -> Vec<MetricRecord> {
    let Ok(f) = File::open(path) else {
        return Vec::new();
    };
    let mut all = Vec::new();
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            if let Some(r) = from_json(&v) {
                all.push(r);
            }
        }
    }
    if limit > 0 && all.len() > limit {
        all.drain(..all.len() - limit);
    }
    all
}

#[derive(Clone, Debug, Default)]
pub struct DistStats {
    pub count: usize,
    pub p50: f64,
    pub p95: f64,
    pub min: f64,
    pub max: f64,
}

pub fn calc_stats(vals: &[f64]) -> Option<DistStats> {
    if vals.is_empty() {
        return None;
    }
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = s.len();
    let idx = |q: f64| -> usize {
        ((n as f64 * q).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1)
    };
    let p50 = if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    };
    Some(DistStats {
        count: n,
        p50: round2(p50),
        p95: round2(s[idx(0.95)]),
        min: round2(s[0]),
        max: round2(s[n - 1]),
    })
}

#[derive(Clone, Debug)]
pub struct MetricsSummary {
    pub total: usize,
    pub ok: usize,
    pub failed: usize,
    pub cancelled: usize,
    pub ambiguous: usize,
    pub browser_all: Option<DistStats>,
    pub browser_warm: Option<DistStats>,
    pub browser_cold: Option<DistStats>,
    pub browser_stale: Option<DistStats>,
    pub browser_hidden: Option<DistStats>,
    pub browser_visible: Option<DistStats>,
    pub browser_first_injected: Option<DistStats>,
    pub desktop_reads: Option<DistStats>,
    pub desktop_reads_full: Option<DistStats>,
    pub desktop_reads_incremental: Option<DistStats>,
    pub desktop_background: Option<DistStats>,
    pub desktop_foreground: Option<DistStats>,
    pub desktop_dismissal: Option<DistStats>,
    pub desktop_first_injected: Option<DistStats>,
    pub cross_app: Option<DistStats>,
}

fn collect(
    recs: &[MetricRecord],
    pred: impl Fn(&MetricRecord) -> bool,
    val: impl Fn(&MetricRecord) -> Option<f64>,
) -> Option<DistStats> {
    let xs: Vec<f64> = recs.iter().filter(|r| pred(r)).filter_map(val).collect();
    calc_stats(&xs)
}

pub fn summarize(recs: &[MetricRecord]) -> MetricsSummary {
    let ok = recs.iter().filter(|r| r.outcome == "ok").count();
    let failed = recs.iter().filter(|r| r.outcome == "failed").count();
    let cancelled = recs.iter().filter(|r| r.outcome == "cancelled").count();
    let ambiguous = recs.iter().filter(|r| r.outcome == "ambiguous").count();
    let comp = |r: &MetricRecord| Some(r.completion_ms);

    MetricsSummary {
        total: recs.len(),
        ok,
        failed,
        cancelled,
        ambiguous,
        browser_all: collect(recs, |r| r.surface == "browser" && r.outcome == "ok", comp),
        browser_warm: collect(
            recs,
            |r| r.surface == "browser" && r.bridge_state == "warm" && r.outcome == "ok",
            comp,
        ),
        browser_cold: collect(
            recs,
            |r| r.surface == "browser" && r.bridge_state == "cold" && r.outcome == "ok",
            comp,
        ),
        browser_stale: collect(
            recs,
            |r| r.surface == "browser" && r.bridge_state == "stale_recovered" && r.outcome == "ok",
            comp,
        ),
        browser_hidden: collect(
            recs,
            |r| r.surface == "browser" && r.visibility == "hidden" && r.outcome == "ok",
            comp,
        ),
        browser_visible: collect(
            recs,
            |r| r.surface == "browser" && r.visibility == "visible" && r.outcome == "ok",
            comp,
        ),
        browser_first_injected: collect(
            recs,
            |r| r.surface == "browser" && r.outcome == "ok",
            |r| r.first_injected_ms,
        ),
        desktop_reads: collect(
            recs,
            |r| r.surface == "desktop" && r.mode == "read" && r.outcome == "ok",
            comp,
        ),
        desktop_reads_full: collect(
            recs,
            |r| {
                r.surface == "desktop"
                    && r.mode == "read"
                    && r.incremental == Some(false)
                    && r.outcome == "ok"
            },
            comp,
        ),
        desktop_reads_incremental: collect(
            recs,
            |r| {
                r.surface == "desktop"
                    && r.mode == "read"
                    && r.incremental == Some(true)
                    && r.outcome == "ok"
            },
            comp,
        ),
        desktop_background: collect(
            recs,
            |r| r.surface == "desktop" && r.mode == "background" && r.outcome == "ok",
            comp,
        ),
        desktop_foreground: collect(
            recs,
            |r| r.surface == "desktop" && r.mode == "foreground" && r.outcome == "ok",
            comp,
        ),
        desktop_dismissal: collect(recs, |r| r.surface == "desktop", |r| r.dismissal_ms),
        desktop_first_injected: collect(
            recs,
            |r| r.surface == "desktop" && r.outcome == "ok",
            |r| r.first_injected_ms,
        ),
        cross_app: collect(
            recs,
            |r| r.surface == "cross_app" && r.outcome == "ok",
            comp,
        ),
    }
}

pub fn summary_json(s: &MetricsSummary) -> Value {
    let fmt = |d: &Option<DistStats>| match d {
        Some(v) => {
            json!({"count": v.count, "p50_ms": v.p50, "p95_ms": v.p95, "min_ms": v.min, "max_ms": v.max})
        }
        None => Value::Null,
    };
    json!({
        "total": s.total,
        "outcomes": {"ok": s.ok, "failed": s.failed, "cancelled": s.cancelled, "ambiguous": s.ambiguous},
        "browser": {
            "all": fmt(&s.browser_all),
            "warm": fmt(&s.browser_warm),
            "cold": fmt(&s.browser_cold),
            "stale_recovered": fmt(&s.browser_stale),
            "hidden": fmt(&s.browser_hidden),
            "visible": fmt(&s.browser_visible),
            "first_injected_ms": fmt(&s.browser_first_injected),
        },
        "desktop": {
            "reads": fmt(&s.desktop_reads),
            "reads_full": fmt(&s.desktop_reads_full),
            "reads_incremental": fmt(&s.desktop_reads_incremental),
            "background": fmt(&s.desktop_background),
            "foreground": fmt(&s.desktop_foreground),
            "dismissal_ms": fmt(&s.desktop_dismissal),
            "first_injected_ms": fmt(&s.desktop_first_injected),
        },
        "cross_app": fmt(&s.cross_app),
    })
}

fn push_report_row(out: &mut String, label: &str, d: &Option<DistStats>) {
    if let Some(v) = d {
        out.push_str(&format!(
            "  {:<28} n={:<4} p50={:>7.1} ms   p95={:>7.1} ms   (min {:.1}, max {:.1})\n",
            label, v.count, v.p50, v.p95, v.min, v.max
        ));
    }
}

pub fn render_text_report(s: &MetricsSummary) -> String {
    let mut out = format!(
        "FastUse Performance Report ({} runs: {} ok, {} failed, {} cancelled, {} ambiguous)\n",
        s.total, s.ok, s.failed, s.cancelled, s.ambiguous
    );
    out += "\nBrowser:\n";
    push_report_row(&mut out, "all ok", &s.browser_all);
    push_report_row(&mut out, "warm bridge", &s.browser_warm);
    push_report_row(&mut out, "cold / auto-launched", &s.browser_cold);
    push_report_row(&mut out, "stale recovered", &s.browser_stale);
    push_report_row(&mut out, "hidden tab", &s.browser_hidden);
    push_report_row(&mut out, "visible tab", &s.browser_visible);
    push_report_row(&mut out, "first injected action", &s.browser_first_injected);

    out += "\nDesktop:\n";
    push_report_row(&mut out, "reads (all)", &s.desktop_reads);
    push_report_row(&mut out, "reads (full UIA)", &s.desktop_reads_full);
    push_report_row(
        &mut out,
        "reads (incremental UIA)",
        &s.desktop_reads_incremental,
    );
    push_report_row(&mut out, "background actions", &s.desktop_background);
    push_report_row(&mut out, "foreground actions", &s.desktop_foreground);
    push_report_row(&mut out, "frame dismissal", &s.desktop_dismissal);
    push_report_row(&mut out, "first injected action", &s.desktop_first_injected);

    if s.cross_app.is_some() {
        out += "\nCross-App Coordination:\n";
        push_report_row(&mut out, "coordinated workflows", &s.cross_app);
    }
    out
}

pub fn render_html_dashboard(s: &MetricsSummary, recent: &[MetricRecord]) -> String {
    let esc = crate::fsutil::html_escape;
    let stat_card = |title: &str, d: &Option<DistStats>, target_ms: Option<f64>| -> String {
        let title_esc = esc(title);
        match d {
            Some(v) => {
                let badge = match target_ms {
                    Some(t) if v.p95 <= t => format!("<span class='ok'>PASS &le; {t:.0}ms</span>"),
                    Some(t) => format!("<span class='warn'>p95 &gt; {t:.0}ms</span>"),
                    None => String::new(),
                };
                format!(
                    "<div class='card'><div class='lbl'>{title_esc} {badge}</div>\
                     <div class='val'>{:.1} <small>ms p50</small></div>\
                     <div class='sub'>p95: {:.1} ms &middot; n={} &middot; min {:.1} / max {:.1}</div></div>",
                    v.p50, v.p95, v.count, v.min, v.max
                )
            }
            None => format!(
                "<div class='card muted'><div class='lbl'>{title_esc}</div><div class='val'>&mdash;</div><div class='sub'>No samples yet</div></div>"
            ),
        }
    };

    let mut rows_html = String::new();
    for r in recent.iter().rev().take(40) {
        let fi = r
            .first_injected_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "—".into());
        let dm = r
            .dismissal_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "—".into());
        let inc = match r.incremental {
            Some(true) => "incr",
            Some(false) => "full",
            None => "—",
        };
        rows_html += &format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{:.1}ms</td><td>{}</td><td>{:.1}ms</td><td>{}</td><td>{inc}</td></tr>\n",
            esc(&r.surface),
            esc(&r.operation),
            esc(&r.mode),
            esc(&r.bridge_state),
            esc(&r.visibility),
            esc(&r.outcome),
            r.steps,
            r.bridge_ready_ms,
            esc(&fi),
            r.completion_ms,
            esc(&dm),
        );
    }

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>FastUse Performance Dashboard</title>
<style>
  :root {{ --bg:#0b1020; --card:#131b31; --fg:#e8ecf8; --muted:#95a2c4; --acc:#2f6bff; --ok:#22c55e; --warn:#f59e0b; --border:#233056; }}
  body {{ margin:0; padding:28px; font:14px/1.5 system-ui,-apple-system,sans-serif; background:var(--bg); color:var(--fg); }}
  h1 {{ margin:0 0 6px; font-size:22px; }}
  p.lead {{ margin:0 0 22px; color:var(--muted); }}
  .grid {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(230px,1fr)); gap:14px; margin-bottom:24px; }}
  .card {{ background:var(--card); border:1px solid var(--border); border-radius:12px; padding:16px; }}
  .card.muted {{ opacity:0.6; }}
  .lbl {{ font-size:12px; text-transform:uppercase; letter-spacing:.05em; color:var(--muted); display:flex; justify-content:space-between; align-items:center; }}
  .val {{ font-size:26px; font-weight:700; margin:6px 0 4px; color:#fff; }}
  .val small {{ font-size:13px; font-weight:500; color:var(--muted); }}
  .sub {{ font-size:12px; color:var(--muted); }}
  .ok {{ background:rgba(34,197,94,.16); color:var(--ok); padding:2px 7px; border-radius:999px; font-size:10px; }}
  .warn {{ background:rgba(245,158,11,.16); color:var(--warn); padding:2px 7px; border-radius:999px; font-size:10px; }}
  table {{ width:100%; border-collapse:collapse; background:var(--card); border:1px solid var(--border); border-radius:12px; overflow:hidden; font-size:12.5px; }}
  th, td {{ padding:9px 11px; text-align:left; border-bottom:1px solid var(--border); }}
  th {{ color:var(--muted); font-weight:600; background:#10172b; }}
</style>
</head>
<body>
  <h1>FastUse Combined Performance Dashboard</h1>
  <p class="lead">Privacy-safe local durations (no prompts, URLs, titles, or page contents stored) &middot; Total: {} | OK: {} | Failed: {} | Cancelled: {} | Ambiguous: {}</p>
  <div class="grid">
    {}
    {}
    {}
    {}
    {}
    {}
    {}
    {}
    {}
    {}
  </div>
  <h2>Recent Executions (newest first)</h2>
  <table>
    <thead><tr><th>Surface</th><th>Operation</th><th>Mode</th><th>Bridge</th><th>Visibility</th><th>Outcome</th><th>Steps</th><th>Bridge ms</th><th>First Inject</th><th>Total ms</th><th>Dismiss ms</th><th>UIA</th></tr></thead>
    <tbody>{}</tbody>
  </table>
</body>
</html>"#,
        s.total,
        s.ok,
        s.failed,
        s.cancelled,
        s.ambiguous,
        stat_card("Browser Hidden Tab", &s.browser_hidden, Some(150.0)),
        stat_card("Browser Warm Bridge", &s.browser_warm, None),
        stat_card("Browser Cold / Disconnected", &s.browser_cold, None),
        stat_card("Browser First Injected", &s.browser_first_injected, None),
        stat_card("Desktop Reads (All)", &s.desktop_reads, None),
        stat_card(
            "Desktop Incremental UIA",
            &s.desktop_reads_incremental,
            None
        ),
        stat_card("Desktop Background", &s.desktop_background, None),
        stat_card("Desktop Foreground", &s.desktop_foreground, None),
        stat_card("Desktop Frame Dismissal", &s.desktop_dismissal, Some(500.0)),
        stat_card("Cross-App Coordination", &s.cross_app, None),
        rows_html
    )
}

pub fn write_dashboard(
    out_path: Option<&Path>,
    limit: usize,
) -> Result<(PathBuf, MetricsSummary), String> {
    let recs = load_records(limit);
    let summary = summarize(&recs);
    let html = render_html_dashboard(&summary, &recs);
    let dest = out_path.map(PathBuf::from).unwrap_or_else(dashboard_path);
    crate::fsutil::atomic_write(&dest, html.as_bytes(), true)?;
    Ok((dest, summary))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn stats_and_privacy_safe_serialization() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_dis = std::env::var_os("FASTUSE_DISABLE_METRICS");
        std::env::remove_var("FASTUSE_DISABLE_METRICS");
        let vals = vec![10.0, 20.0, 30.0, 40.0, 100.0];
        let d = calc_stats(&vals).unwrap();
        assert_eq!(d.count, 5);
        assert_eq!(d.p50, 30.0);
        assert_eq!(d.p95, 100.0);

        let tmp = std::env::temp_dir().join(format!(
            "fastuse-metrics-test-{}-{}.jsonl",
            std::process::id(),
            crate::fsutil::random_hex(4).unwrap()
        ));
        let _ = std::fs::remove_file(&tmp);
        record_to(
            &tmp,
            DEFAULT_MAX_METRICS_BYTES,
            &MetricRecord {
                surface: "browser".into(),
                operation: "browser_act".into(),
                mode: "background".into(),
                bridge_state: "warm".into(),
                visibility: "hidden".into(),
                outcome: "ok".into(),
                steps: 4,
                completion_ms: 14.5,
                first_injected_ms: Some(3.2),
                ..Default::default()
            },
        );
        record_to(
            &tmp,
            DEFAULT_MAX_METRICS_BYTES,
            &MetricRecord {
                surface: "desktop".into(),
                operation: "act".into(),
                mode: "foreground".into(),
                outcome: "cancelled".into(),
                steps: 2,
                completion_ms: 55.0,
                dismissal_ms: Some(12.4),
                ..Default::default()
            },
        );
        let loaded = load_records_from(&tmp, 10);
        assert_eq!(loaded.len(), 2);
        let sum = summarize(&loaded);
        assert_eq!(sum.ok, 1);
        assert_eq!(sum.cancelled, 1);
        assert_eq!(sum.browser_warm.as_ref().unwrap().p50, 14.5);
        assert_eq!(sum.desktop_dismissal.as_ref().unwrap().p50, 12.4);
        let html = render_html_dashboard(&sum, &loaded);
        assert!(html.contains("FastUse Combined Performance Dashboard"));
        if let Some(v) = prev_dis {
            std::env::set_var("FASTUSE_DISABLE_METRICS", v);
        }
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn dashboard_escapes_xss_payloads() {
        let recs = vec![MetricRecord {
            surface: "<script>alert(1)</script>".into(),
            operation: "op\" onclick='x'".into(),
            mode: "<b>m</b>".into(),
            bridge_state: "warm`".into(),
            visibility: "hidden<img src=x onerror=alert(1)>".into(),
            outcome: "ok&done".into(),
            ..Default::default()
        }];
        let sum = summarize(&recs);
        let html = render_html_dashboard(&sum, &recs);
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(!html.contains("<img src=x"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&quot;"));
        assert!(html.contains("&#x27;"));
        assert!(html.contains("&#x60;"));
        assert!(html.contains("ok&amp;done"));
    }

    #[test]
    fn rotates_metrics_file_keeping_newest_valid_tail() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_dis = std::env::var_os("FASTUSE_DISABLE_METRICS");
        std::env::remove_var("FASTUSE_DISABLE_METRICS");
        let tmp = std::env::temp_dir().join(format!(
            "fastuse-metrics-rot-{}.jsonl",
            crate::fsutil::random_hex(4).unwrap()
        ));
        let _ = std::fs::remove_file(&tmp);

        for i in 1..=30u64 {
            record_to(
                &tmp,
                700,
                &MetricRecord {
                    ts_ms: i,
                    surface: "browser".into(),
                    operation: "act".into(),
                    steps: i as usize,
                    completion_ms: i as f64,
                    ..Default::default()
                },
            );
        }
        let len = std::fs::metadata(&tmp).unwrap().len();
        assert!(len <= 700, "expected rotated size <= 700, got {len}");
        let loaded = load_records_from(&tmp, 0);
        assert!(!loaded.is_empty());
        assert_eq!(loaded.last().unwrap().ts_ms, 30);
        // Every remaining line must parse cleanly as JSON.
        let raw = std::fs::read_to_string(&tmp).unwrap();
        assert_eq!(raw.lines().count(), loaded.len());

        if let Some(v) = prev_dis {
            std::env::set_var("FASTUSE_DISABLE_METRICS", v);
        }
        let _ = std::fs::remove_file(&tmp);
    }
}
