//! Tool logic, independent of the operating system. Talks to the OS only through `Platform`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

use crate::browser::{Browser, BrowserCallMeta};
use crate::control::{emit_progress, CancelToken, ProgressEvent, ProgressSink};
use crate::imaging::{self, Cache};
use crate::metrics::{self, MetricRecord};
use crate::platform::{CaptureTarget, ClickKind, Platform, TakeoverSnapshot, TreeRead, WindowInfo, WindowQuery};
use crate::playbook::{is_side_effect_tool, load_workflow_meta, save_verified_workflow, WorkflowLedger, WorkflowRecorder};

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
        Self { active: true, dismissal_ms: None }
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

pub struct Server {
    p: Box<dyn Platform>,
    shots: Cache,
    browser: Browser,
    /// Bumped on every tree read; element tokens are "s<snap>:<index>" and only the latest is valid.
    snap: u64,
    snap_window: Option<(i64, String)>,
    last_trees: HashMap<i64, (String, String)>, // window_id -> (last_title, tree_text)
    recorder: WorkflowRecorder,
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
    t.trim()
        .split_once(':')
        .map_or(false, |(sid, _)| sid.starts_with('s') && sid.len() > 1 && sid[1..].chars().all(|c| c.is_ascii_digit()))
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
    pub fn new(p: Box<dyn Platform>) -> Self {
        Self {
            p,
            shots: Cache::default(),
            browser: Browser::new(),
            snap: 0,
            snap_window: None,
            last_trees: HashMap::new(),
            recorder: WorkflowRecorder::default(),
        }
    }

    pub fn platform_name(&self) -> &'static str {
        self.p.name()
    }

    pub fn doctor(&self) -> String {
        self.p.doctor()
    }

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
        self.browser.act_with_ctrl(a, cancel, progress)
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

    /// Read the tree and start a new snapshot.
    fn read(&mut self, w: &WindowInfo, max_elements: usize, max_depth: usize) -> Result<(TreeRead, String), String> {
        if let Some((prev_id, prev_title)) = &self.snap_window {
            if *prev_id == w.id && *prev_title != w.title {
                self.p.invalidate_cache(w.id);
            }
        }
        let r = self.p.read_tree(w, max_elements, max_depth)?;
        self.snap += 1;
        self.snap_window = Some((w.id, w.title.clone()));
        Ok((r, format!("s{:08}", self.snap)))
    }

    /// "sNNNNNNNN:N" -> element index, only for the latest snapshot and unchanged window.
    fn tok_index(&mut self, tok: &str) -> Result<usize, String> {
        let (sid, idx) = tok.split_once(':').ok_or("bad element_token (expected sNNNNNNNN:N)")?;
        if sid != format!("s{:08}", self.snap) {
            return Err(format!("stale element_token {tok}: latest snapshot is s{:08}; call get_window_state again", self.snap));
        }
        if let Some((wid, ref title)) = self.snap_window {
            if let Some(cur) = self.p.find_window(&WindowQuery { id: Some(wid), ..Default::default() }) {
                if &cur.title != title {
                    self.p.invalidate_cache(wid);
                    return Err(format!(
                        "stale element_token {tok}: window navigated/changed title from '{}' to '{}'; call get_window_state again",
                        title, cur.title
                    ));
                }
            } else {
                return Err(format!("stale element_token {tok}: target window closed; call list_windows"));
            }
        }
        let i: usize = idx.parse().map_err(|_| "bad element index")?;
        if i >= self.p.element_count() {
            return Err(format!("no element [{i}] in snapshot"));
        }
        Ok(i)
    }

    fn state_text(&mut self, w: &WindowInfo, a: &Value, stats: &mut CallStats) -> Result<String, String> {
        let max_el = arg_i(a, "max_elements").unwrap_or(60) as usize;
        let max_depth = arg_i(a, "max_depth").unwrap_or(12) as usize;
        let details = a.get("details").and_then(|v| v.as_bool()).unwrap_or(false);
        let diff = a.get("diff").and_then(|v| v.as_bool()).unwrap_or(false);
        let filter = arg_s(a, "filter");
        let (r, sid) = self.read(w, max_el, max_depth)?;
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
                let cmp = if details { crate::platform::format_tree_compact(&r.text, false, filter) } else { compact.clone() };
                crate::platform::diff_tree(p, &cmp)
            }
            None => compact,
        };
        let out = if details {
            format!(
                "window_id={} pid={} elements={} snapshot_id={}{}\ntiming_ms: uia_build={:.1} walk={:.1} incremental={} reused={}\nelement_token for row [N] = {}:N\n\n{}",
                w.id,
                w.pid,
                r.count,
                sid,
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
                "window_id={} pid={} snapshot={} elements={}{} ({:.1}ms{})\n{}",
                w.id,
                w.pid,
                sid,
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
                let val = cand.get("value").and_then(|v| v.as_str()).unwrap_or("").trim();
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
        let fg = arg_s(a, "delivery_mode") == Some("foreground");
        let caps = self.p.capabilities();
        if (fg || name == "hotkey") && !caps.foreground_input {
            return Err(format!("foreground input is not available on {} in this session", self.p.name()));
        }
        if !fg && name != "hotkey" && name != "set_value" && name != "wait" && !caps.background_input {
            return Err("background input is not available here; retry with delivery_mode:\"foreground\"".into());
        }

        let has_selectors = a.get("selectors").and_then(|v| v.as_array()).map_or(false, |arr| !arr.is_empty());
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
                let tok = match tok {
                    Some(tok) => tok,
                    None => {
                        let i = match self.resolve_target_with_fallbacks(a) {
                            Ok(i) => i,
                            Err(_) => {
                                let is_opt = a.get("optional").and_then(|v| v.as_bool()).unwrap_or(false)
                                    || a.get("if_present").and_then(|v| v.as_bool()).unwrap_or(false);
                                let limit = arg_i(a, "timeout_ms")
                                    .or_else(|| arg_i(a, "timeout"))
                                    .unwrap_or(if is_opt { 600 } else { 2000 })
                                    .clamp(100, 10000) as u64;
                                let wait_t0 = Instant::now();
                                loop {
                                    if let Ok(w) = self.resolve(a) {
                                        let _ = self.read(&w, 250, 25);
                                    }
                                    if let Ok(found) = self.resolve_target_with_fallbacks(a) {
                                        break found;
                                    }
                                    if wait_t0.elapsed().as_millis() as u64 >= limit {
                                        break self.resolve_target_with_fallbacks(a)?;
                                    }
                                    let snap_ref = takeover.as_deref();
                                    self.desktop_sleep_checked(Duration::from_millis(80), cancel, snap_ref)?;
                                }
                            }
                        };
                        format!("s{:08}:{}", self.snap, i)
                    }
                };
                let mut v = a.clone();
                v["element_token"] = json!(tok);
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
        let _ann_guard = if show_ann { Some(AnnotationGuard) } else { None };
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
                        self.p.annotate_target(self.p.element_rect(i), Some(name.into()));
                    }
                    let center = self.p.element_center(i);
                    if let Some((cx, cy)) = center {
                        self.p.move_cursor(cx, cy, true);
                    }
                    if fg || kind != ClickKind::Single {
                        if let (Some((cx, cy)), Ok(w)) = (center, self.resolve(a)) {
                            if cx > -30000 && cy > -30000 {
                                mark_injected(stats);
                                let how = self.with_input(fg && manage_fg_frame, &mut stats.dismissal_ms, |p| {
                                    p.click_point(&w, cx - w.rect.left, cy - w.rect.top, kind, fg)
                                })?;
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
                self.p.move_cursor(w.rect.left + x as i32, w.rect.top + y as i32, true);
                mark_injected(stats);
                let how = self.with_input(fg && manage_fg_frame, &mut stats.dismissal_ms, |p| p.click_point(&w, x as i32, y as i32, kind, fg))?;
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
                    self.p.annotate_target(self.p.element_rect(i), Some("set_value".into()));
                }
                if let Some((cx, cy)) = self.p.element_center(i) {
                    self.p.move_cursor(cx, cy, false);
                }
                mark_injected(stats);
                self.p.set_value(i, v)?;
                Ok((format!("set_value {tok} ({} chars)", v.chars().count()), true))
            }
            "type_text" => {
                let t = arg_s(a, "text").ok_or("type_text needs text")?;
                let el = match arg_s(a, "element_token") {
                    Some(tok) => {
                        let i = self.tok_index(tok)?;
                        if show_ann {
                            self.p.annotate_target(self.p.element_rect(i), Some("type_text".into()));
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
                let out = self.with_input(fg && manage_fg_frame, &mut stats.dismissal_ms, |p| p.type_text(w.as_ref(), el, t, fg))?;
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
                let out = self.with_input(manage_fg_frame, &mut stats.dismissal_ms, |p| p.hotkey(&w, k))?;
                if let Some(ref mut s) = takeover {
                    self.p.mark_self_input(s);
                }
                Ok((out, true))
            }
            "scroll" => {
                let dir = arg_s(a, "direction").unwrap_or("down");
                let amt = arg_i(a, "amount").unwrap_or(3) as i32;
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
                    self.show_agent(&w);
                }
                mark_injected(stats);
                Ok((self.p.scroll(&w, el, dir, amt)?, true))
            }
            "wait" => {
                if let Some(want) = arg_s(a, "text") {
                    let w = self.resolve(a)?;
                    let limit = arg_i(a, "timeout_ms").or_else(|| arg_i(a, "timeout")).unwrap_or(5000).clamp(100, 15000) as u64;
                    let t0 = Instant::now();
                    let want_lc = want.to_lowercase();
                    loop {
                        let (r, _) = self.read(&w, 250, 25)?;
                        if r.text.to_lowercase().contains(&want_lc) {
                            return Ok((format!("waited for text \"{want}\" ({:.0} ms)", t0.elapsed().as_secs_f64() * 1000.0), false));
                        }
                        if t0.elapsed().as_millis() as u64 >= limit {
                            return Err(format!("text \"{want}\" did not appear within {limit} ms"));
                        }
                        self.desktop_sleep_checked(Duration::from_millis(80), cancel, takeover.as_deref())?;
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
        let (r, _) = self.read(w, 250, 25)?;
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
            if let Ok(idx) = self.p.resolve_target(t) {
                if let Some(val) = self.p.element_value(idx) {
                    let _ = val;
                }
                sels.push(json!({"type": "role_name", "value": t}));
            } else {
                sels.push(json!({"type": "name", "value": t}));
            }
        }
        self.recorder.push_verified(step.clone(), &sels);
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
        self.show_agent(&tw);
        let batch_annotations = a.get("annotations").and_then(|v| v.as_bool()).unwrap_or(false);
        let _batch_ann_guard = if batch_annotations {
            Some(AnnotationGuard)
        } else {
            None
        };

        let has_fg_steps = pb.batches.iter().flat_map(|b| b.iter()).any(|s| {
            arg_s(s, "delivery_mode") == Some("foreground") || arg_s(s, "tool") == Some("hotkey")
        });
        stats.mode = if has_fg_steps { "foreground" } else { "background" }.into();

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

        if pb
            .batches
            .iter()
            .flat_map(|b| b.iter())
            .any(|s| arg_s(s, "target").map_or(false, |t| !is_token_str(t)) || s.get("selectors").is_some())
        {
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
                    || s.get("if_present").and_then(|v| v.as_bool()).unwrap_or(false);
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
                args["window_id"] = json!(tw.id);

                let indent = if is_multi { "  " } else { "" };
                match self.act_inner(tool, &args, cancel, takeover.as_mut(), false, stats, call_t0) {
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
                                log += &format!("{indent}{}. AMBIGUOUS {tool}: {ve} (never replayed)\n", i + 1);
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
                break;
            }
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
        if !stats.cancelled && !stats.ambiguous && !matches!(a.get("observe"), Some(Value::Bool(false))) {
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
            .unwrap_or(crate::platform::Rect { left: 100, top: 100, right: 1100, bottom: 700 });
        let at = |fx: f32, fy: f32| (r.left + (r.w() as f32 * fx) as i32, r.top + (r.h() as f32 * fy) as i32);
        self.p.ping_overlay(true);
        for (fx, fy, click) in [(0.5, 0.5, false), (0.2, 0.25, false), (0.8, 0.3, true), (0.7, 0.75, false), (0.3, 0.7, true), (0.5, 0.5, false)] {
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
            self.p.move_cursor((w.rect.left + w.rect.right) / 2, (w.rect.top + w.rect.bottom) / 2, false);
        }
    }

    fn capture(&mut self, target: CaptureTarget, a: &Value) -> Result<imaging::Out, String> {
        let caps = self.p.capabilities();
        match target {
            CaptureTarget::Desktop if !caps.desktop_capture => {
                return Err(format!("desktop capture is not available on {} in this session", self.p.name()))
            }
            CaptureTarget::Window(_) if !caps.window_capture => {
                return Err(format!("window capture is not available on {} in this session", self.p.name()))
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
        self.shots.capture(id, &opts, &mut || p.grab(target, screen))
    }

    fn handle_workflow(&mut self, a: &Value, cancel: Option<&CancelToken>, progress: Option<&ProgressSink>) -> Result<String, String> {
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
                            lines.push(format!("- {} (v{}, surface={}, verified={}, {} steps)", m.name, m.version, m.surface, m.verified, m.steps.len()));
                        } else {
                            lines.push(format!("- {n}"));
                        }
                    }
                    Ok(format!("Saved workflows:\n{}", lines.join("\n")))
                }
            }
            "status" => Ok(format!(
                "workflow recorder: active={} name='{}' surface='{}' steps={}",
                self.recorder.active, self.recorder.name, self.recorder.surface, self.recorder.steps.len()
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
                Ok(format!("started verified workflow recording '{name}' (surface={surface})"))
            }
            "record_stop" => {
                let sid = self.recorder.session_id.clone().or_else(|| arg_s(a, "session_id").map(String::from));
                if let Ok(res) = crate::browser::control_recording("stop", sid.as_deref()) {
                    if let Some(arr) = res.get("steps").and_then(|v| v.as_array()) {
                        for st in arr {
                            let sels = st.get("selectors").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                            self.recorder.push_verified(st.clone(), &sels);
                        }
                    }
                }
                let (name, path, count) = self.recorder.stop_and_save(arg_s(a, "name"))?;
                Ok(format!("saved verified workflow '{name}' ({count} step(s)) -> {}", path.display()))
            }
            "save" => {
                let name = arg_s(a, "name").ok_or("workflow save requires `name`")?;
                let surface = arg_s(a, "surface").unwrap_or("auto");
                let steps = a.get("steps").and_then(|v| v.as_array()).ok_or("workflow save requires `steps`")?;
                let path = save_verified_workflow(name, surface, steps, true)?;
                Ok(format!("saved verified workflow '{name}' ({} step(s)) -> {}", steps.len(), path.display()))
            }
            "replay" => {
                let name = arg_s(a, "name").ok_or("workflow replay requires `name`")?;
                let meta = load_workflow_meta(name)?;
                let mut replay_args = a.clone();
                replay_args["macro_name"] = json!(meta.name);
                match meta.surface.as_str() {
                    "browser" => self.browser.act_with_ctrl(&replay_args, cancel, progress).map(|(s, _)| s),
                    "cross_app" => {
                        replay_args["stages"] = Value::Array(meta.steps);
                        crate::coordinator::execute(self, &replay_args, cancel, progress)
                    }
                    "desktop" => {
                        let mut st = CallStats::default();
                        self.run_steps(&replay_args, cancel, progress, &mut st, Instant::now())
                    }
                    _ => {
                        if a.get("window").is_some() || a.get("window_id").is_some() || a.get("pid").is_some() {
                            let mut st = CallStats::default();
                            self.run_steps(&replay_args, cancel, progress, &mut st, Instant::now())
                        } else {
                            self.browser.act_with_ctrl(&replay_args, cancel, progress).map(|(s, _)| s)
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
        self.call_with_ctrl(name, a, None, None)
    }

    pub fn call_with_ctrl(
        &mut self,
        name: &str,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Value {
        let started = Instant::now();
        let mut stats = CallStats::default();
        let mut result = self.dispatch(name, a, cancel, progress, &mut stats, started);
        let completion_ms = started.elapsed().as_secs_f64() * 1000.0;
        let is_err = result.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);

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
                mode: if stats.mode.is_empty() { "background".into() } else { stats.mode.clone() },
                bridge_state: if stats.bridge_state.is_empty() { "na".into() } else { stats.bridge_state.clone() },
                visibility: if stats.visibility.is_empty() { "na".into() } else { stats.visibility.clone() },
                outcome: outcome.into(),
                steps: stats.steps,
                arrival_ms: 0.0,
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

    fn dispatch(
        &mut self,
        name: &str,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
        stats: &mut CallStats,
        call_t0: Instant,
    ) -> Value {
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
                    s += &format!("Not available on {} here: {}\n", self.p.name(), missing.join(", "));
                }
                for w in ws {
                    let exe = if with_exe { format!("{} ", self.p.exe_name(w.pid)) } else { String::new() };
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
                let w = match self.resolve(a) {
                    Ok(w) => w,
                    Err(e) => return err(e),
                };
                let t = match self.state_text(&w, a, stats) {
                    Ok(t) => t,
                    Err(e) => return err(e),
                };
                let mut content = vec![json!({"type":"text","text": t})];
                if a.get("screenshot").and_then(|v| v.as_bool()).unwrap_or(false) {
                    match self.capture(CaptureTarget::Window(w.id), a) {
                        Ok(o) => content.push(image(&o)),
                        Err(e) => content.push(json!({"type":"text","text":format!("screenshot error: {e}")})),
                    }
                }
                json!({"content": content})
            }
            "screenshot" => {
                if !crate::tools::screenshot_enabled() {
                    return err("screenshot is opt-in (set FASTUSE_SCREENSHOT=1 to enable visual fallback)".into());
                }
                if (a.get("tab").is_some() || a.get("session_id").is_some() || a.get("selector").is_some())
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
                    || (a.get("window").is_none() && a.get("window_id").is_none() && a.get("pid").is_none());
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
                match self.browser.act_with_ctrl(a, cancel, progress) {
                    Ok((s, bm)) => {
                        stats.bridge_ready_ms = bm.bridge_ready_ms;
                        stats.bridge_state = bm.bridge_state;
                        stats.first_injected_ms = bm.first_injected_ms;
                        stats.visibility = bm.visibility;
                        stats.steps = bm.steps;
                        stats.ambiguous = bm.ambiguous;
                        stats.cancelled = bm.cancelled;
                        if self.recorder.active {
                            for rep in &bm.step_reports {
                                if rep["ok"].as_bool() == Some(true) {
                                    let idx = rep["index"].as_u64().unwrap_or(0) as usize;
                                    if let Some(step_val) = a.get("steps").and_then(|v| v.as_array()).and_then(|arr| arr.get(idx)) {
                                        let sels = rep.get("selectors").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                                        self.recorder.push_verified(step_val.clone(), &sels);
                                    }
                                }
                            }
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
                        err(e)
                    }
                }
            }
            "coordinate" => match crate::coordinator::execute(self, a, cancel, progress) {
                Ok(s) => text(s),
                Err(e) => err(e),
            },
            "workflow" => match self.handle_workflow(a, cancel, progress) {
                Ok(s) => text(s),
                Err(e) => err(e),
            },
            "act" | "run_steps" => {
                stats.surface = Some("desktop".into());
                match self.run_steps(a, cancel, progress, stats, call_t0) {
                    Ok(s) => text(s),
                    Err(e) => err(e),
                }
            }
            #[cfg(feature = "runner")]
            "delegate" => match crate::runner::delegate(self, a) {
                Ok(s) => text(s),
                Err(e) => err(e),
            },
            other => {
                stats.surface = Some("desktop".into());
                stats.mode = if arg_s(a, "delivery_mode") == Some("foreground") || other == "hotkey" {
                    "foreground"
                } else {
                    "background"
                }
                .into();
                match self.act_inner(other, a, cancel, None, true, stats, call_t0) {
                    Ok((s, _)) => text(s),
                    Err(e) => {
                        if e.contains("cancelled") {
                            stats.cancelled = true;
                        }
                        err(e)
                    }
                }
            }
        }
    }
}

fn fg_step(args: &Value, tool: &str) -> bool {
    arg_s(args, "delivery_mode") == Some("foreground") || tool == "hotkey"
}
