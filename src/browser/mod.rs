//! Browser use: lets the agent read and operate the user's own Chrome / Brave / Edge.
//!
//!   agent --MCP--> fastuse --local pipe--> fastuse (native host, started by the browser)
//!                                              --native messaging--> extension --> your tabs
//!
//! The same binary plays both roles. The browser starts it as the native host with the extension
//! origin as its first argument (see `is_host_invocation`); every other run is the MCP server,
//! which finds a running host through the files in `hosts_dir()` and talks to it over the pipe.

mod frame;
mod install;
mod ipc;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::control::{emit_progress, CancelToken, ProgressEvent, ProgressSink};

pub use install::{extension_dir, install, open_browser, uninstall, unpack_extension};

pub fn no_browser_err() -> String {
    format!(
        "No connected Chromium browser extension host found.\n\
         - Auto-connect: run `fastuse browser-open` (or `--relaunch` with user confirmation to keep existing tabs/logins).\n\
         - Existing open browser: use desktop `act`/`get_window_state` (`window: \"Brave\"` or `\"Chrome\"` or `\"Edge\"`) with mouse/keyboard directly, OR use `act` inside chrome://extensions / brave://extensions -> Developer mode -> Load unpacked -> \"{}\".",
        extension_dir().display()
    )
}

pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FASTUSE_DATA_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("fastuse");
        }
        PathBuf::from(std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into()))
            .join("AppData")
            .join("Local")
            .join("fastuse")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".fastuse")
    }
}

fn hosts_dirs() -> Vec<PathBuf> {
    if std::env::var_os("FASTUSE_DATA_DIR").is_some() {
        return vec![data_dir().join("hosts")];
    }
    let mut dirs = vec![data_dir().join("hosts")];
    #[cfg(windows)]
    if let Ok(up) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(up).join("AppData").join("Local").join("fastuse").join("hosts");
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

fn hosts_dir() -> PathBuf {
    data_dir().join("hosts")
}

/// Browsers start native hosts with the calling extension's origin as the first argument.
pub fn is_host_invocation(args: &[String]) -> bool {
    args.get(1).map_or(false, |a| a.starts_with("chrome-extension://") || a == "--native-host")
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

static REQ_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_request_id() -> String {
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("fu-{}-{seq}", std::process::id())
}

// ---- the native host (started by the browser) ------------------------------------------------

type Pending = Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>>;

/// Runs until the browser closes the pipe. Nothing but protocol frames may go to stdout.
pub fn host_main() -> i32 {
    let pid = std::process::id();
    let endpoint = ipc::endpoint_name(pid);
    let listener = match ipc::Listener::bind(&endpoint) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("fastuse host: cannot listen on {endpoint}: {e}");
            return 1;
        }
    };
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let next = Arc::new(AtomicU64::new(1));

    {
        let (out, pending, next) = (out.clone(), pending.clone(), next.clone());
        std::thread::spawn(move || loop {
            match listener.accept() {
                Ok(stream) => {
                    let (out, pending, next) = (out.clone(), pending.clone(), next.clone());
                    std::thread::spawn(move || serve(stream, out, pending, next));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        });
    }

    let info_path = hosts_dir().join(format!("{pid}.json"));
    let mut stdin = std::io::stdin().lock();
    loop {
        match frame::read_frame(&mut stdin) {
            Ok(Some(v)) => {
                if v.get("event").and_then(|e| e.as_str()) == Some("hello") {
                    let info = json!({
                        "pid": pid, "endpoint": endpoint, "started": now_secs(),
                        "browser": v.get("browser"), "extension": v.get("extension"), "extension_id": v.get("id"),
                    });
                    let _ = std::fs::create_dir_all(hosts_dir());
                    let _ = std::fs::write(&info_path, info.to_string());
                } else if let Some(id) = v.get("id").and_then(|i| i.as_u64()) {
                    let is_progress = v.get("progress").is_some();
                    let tx_opt = {
                        let mut map = pending.lock().unwrap();
                        if is_progress {
                            map.get(&id).cloned()
                        } else {
                            map.remove(&id)
                        }
                    };
                    if let Some(tx) = tx_opt {
                        let _ = tx.send(v);
                    }
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    let _ = std::fs::remove_file(&info_path);
    0
}

/// One MCP-side client: request line, optional progress lines, then final response line.
fn serve(stream: ipc::Stream, out: Arc<Mutex<std::io::Stdout>>, pending: Pending, next: Arc<AtomicU64>) {
    let mut rd = BufReader::new(&stream);
    let mut line = String::new();
    loop {
        line.clear();
        match rd.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let client_id = req.get("id").cloned().unwrap_or(Value::Null);
        let hid = next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        pending.lock().unwrap().insert(hid, tx);
        let msg = json!({"id": hid, "method": req.get("method"), "params": req.get("params")});
        let sent = frame::write_frame(&mut *out.lock().unwrap(), &msg);
        if let Err(e) = sent {
            pending.lock().unwrap().remove(&hid);
            let reply = json!({"id": client_id, "error": format!("could not reach the browser: {e}")});
            if (&stream).write_all(format!("{reply}\n").as_bytes()).is_err() {
                return;
            }
            continue;
        }
        loop {
            match rx.recv_timeout(Duration::from_secs(60)) {
                Ok(mut v) => {
                    let is_progress = v.get("progress").is_some();
                    v["id"] = client_id.clone();
                    if (&stream).write_all(format!("{v}\n").as_bytes()).is_err() {
                        pending.lock().unwrap().remove(&hid);
                        return;
                    }
                    if !is_progress {
                        break;
                    }
                }
                Err(_) => {
                    pending.lock().unwrap().remove(&hid);
                    let reply = json!({"id": client_id, "error": "the browser did not answer within 60 s"});
                    if (&stream).write_all(format!("{reply}\n").as_bytes()).is_err() {
                        return;
                    }
                    break;
                }
            }
        }
    }
}

// ---- the MCP side ----------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct HostInfo {
    endpoint: String,
    browser: String,
    started: u64,
    path: PathBuf,
}

/// Running hosts across all candidate host directories, newest first.
fn hosts() -> Vec<HostInfo> {
    let mut seen = std::collections::HashSet::new();
    let mut v: Vec<HostInfo> = Vec::new();
    for dir in hosts_dirs() {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Some(j) = std::fs::read_to_string(e.path())
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            else {
                continue;
            };
            let Some(endpoint) = j.get("endpoint").and_then(|x| x.as_str()).map(String::from) else {
                continue;
            };
            if !seen.insert(endpoint.clone()) {
                continue;
            }
            v.push(HostInfo {
                endpoint,
                browser: j.get("browser").and_then(|b| b.as_str()).unwrap_or("browser").to_string(),
                started: j.get("started").and_then(|s| s.as_u64()).unwrap_or(0),
                path: e.path(),
            });
        }
    }
    v.sort_by(|a, b| b.started.cmp(&a.started));
    v
}

/// Prune stale host files whose IPC endpoint is no longer listening, returning `(live, stale_pruned)`.
fn live_hosts_with_pruned() -> (Vec<HostInfo>, usize) {
    let mut live = Vec::new();
    let mut pruned = 0usize;
    for h in hosts() {
        if ipc::connect(&h.endpoint).is_ok() {
            live.push(h);
        } else {
            let _ = std::fs::remove_file(&h.path);
            pruned += 1;
        }
    }
    (live, pruned)
}

fn live_hosts() -> Vec<HostInfo> {
    live_hosts_with_pruned().0
}

enum CallErr {
    NoHost { stale_pruned: usize },
    Msg(String),
    Ambiguous(String),
}

enum StreamItem {
    WriteFailed,
    Progress(Value),
    Line(String),
    ReadFailed(String),
    Eof,
}

fn call_raw_stream(
    method: &str,
    params: Value,
    timeout: Duration,
    progress: Option<&ProgressSink>,
) -> Result<(Value, usize), CallErr> {
    let hs = hosts();
    if hs.is_empty() {
        return Err(CallErr::NoHost { stale_pruned: 0 });
    }
    let mut stale_pruned = 0usize;
    for h in hs {
        let stream = match ipc::connect(&h.endpoint) {
            Ok(s) => s,
            Err(_) => {
                let _ = std::fs::remove_file(&h.path);
                stale_pruned += 1;
                continue;
            }
        };
        let req = format!("{}\n", json!({"id": 1, "method": method, "params": params}));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if (&stream).write_all(req.as_bytes()).is_err() {
                let _ = tx.send(StreamItem::WriteFailed);
                return;
            }
            let mut rd = BufReader::new(&stream);
            let mut line = String::new();
            loop {
                line.clear();
                match rd.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(StreamItem::Eof);
                        return;
                    }
                    Ok(_) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            if v.get("progress").is_some() {
                                let _ = tx.send(StreamItem::Progress(v));
                                continue;
                            }
                        }
                        let _ = tx.send(StreamItem::Line(line));
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(StreamItem::ReadFailed(e.to_string()));
                        return;
                    }
                }
            }
        });
        let deadline = Instant::now() + timeout;
        loop {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(CallErr::Ambiguous("the browser did not answer in time after dispatch".into()));
            };
            match rx.recv_timeout(rem) {
                Ok(StreamItem::WriteFailed) => {
                    // Request did not leave over the pipe: safe to prune stale endpoint and try next host.
                    let _ = std::fs::remove_file(&h.path);
                    stale_pruned += 1;
                    break;
                }
                Ok(StreamItem::Progress(v)) => {
                    if let Some(p) = v.get("progress") {
                        emit_progress(
                            progress,
                            ProgressEvent {
                                step: p["step"].as_u64().unwrap_or(0) as usize,
                                total: p["total"].as_u64().unwrap_or(0) as usize,
                                tool: p["tool"].as_str().unwrap_or("browser").to_string(),
                                phase: p["phase"].as_str().unwrap_or("acting").to_string(),
                                detail: p["detail"].as_str().unwrap_or("").to_string(),
                                surface: "browser".into(),
                            },
                        );
                    }
                }
                Ok(StreamItem::Line(line)) => {
                    let v: Value = serde_json::from_str(&line)
                        .map_err(|e| CallErr::Msg(format!("bad reply from the browser host: {e}")))?;
                    return match v.get("error") {
                        Some(e) => Err(CallErr::Msg(e.as_str().map(String::from).unwrap_or_else(|| e.to_string()))),
                        None => Ok((v.get("result").cloned().unwrap_or(Value::Null), stale_pruned)),
                    };
                }
                Ok(StreamItem::ReadFailed(e)) => {
                    return Err(CallErr::Ambiguous(format!(
                        "browser host connection dropped after request dispatch: {e}"
                    )));
                }
                Ok(StreamItem::Eof) => {
                    return Err(CallErr::Ambiguous(
                        "browser host closed connection after request dispatch".into(),
                    ));
                }
                Err(_) => {
                    return Err(CallErr::Ambiguous("the browser did not answer in time after dispatch".into()));
                }
            }
        }
    }
    Err(CallErr::NoHost { stale_pruned })
}

pub struct AutoCallInfo {
    pub value: Value,
    pub auto_note: Option<String>,
    pub bridge_ready_ms: f64,
    pub bridge_state: String, // "warm" | "cold" | "stale_recovered"
}

/// Ask the browser extension to run `method`. Auto-launches a connected browser if none is attached.
pub fn call_auto_stream(
    method: &str,
    params: Value,
    timeout: Duration,
    progress: Option<&ProgressSink>,
) -> Result<AutoCallInfo, String> {
    let t0 = Instant::now();
    match call_raw_stream(method, params.clone(), timeout, progress) {
        Ok((v, stale_pruned)) => Ok(AutoCallInfo {
            value: v,
            auto_note: None,
            bridge_ready_ms: t0.elapsed().as_secs_f64() * 1000.0,
            bridge_state: if stale_pruned > 0 { "stale_recovered" } else { "warm" }.into(),
        }),
        Err(CallErr::Msg(e)) if e.starts_with("unknown method ") => {
            Err("The FastUse browser extension needs an update. Run fastuse browser-install with this binary and reload the extension.".into())
        }
        Err(CallErr::Msg(e)) => Err(e),
        Err(CallErr::Ambiguous(e)) => Err(format!("ambiguous: {e}")),
        Err(CallErr::NoHost { stale_pruned }) => {
            if cfg!(test) || std::env::var_os("FASTUSE_NO_AUTOLAUNCH").is_some() {
                return Err(no_browser_err());
            }
            let Ok(launch_msg) = open_browser(None, false, false) else {
                return Err(no_browser_err());
            };
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                if !live_hosts().is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            let bridge_ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let bridge_state = if stale_pruned > 0 { "stale_recovered" } else { "cold" }.to_string();
            let note = if launch_msg.contains("isolated fastuse profile") {
                Some(format!(
                    "note: auto-opened an isolated browser because your existing browser has not loaded the extension yet. To act on your existing tabs/sessions directly, use desktop `act`/`get_window_state` on that browser window (with mouse/keyboard), or load `{}` in chrome://extensions / brave://extensions (`Load unpacked`), or run `fastuse browser-open --relaunch`.",
                    extension_dir().display()
                ))
            } else {
                None
            };
            match call_raw_stream(method, params, timeout, progress) {
                Ok((v, _)) => Ok(AutoCallInfo {
                    value: v,
                    auto_note: note,
                    bridge_ready_ms,
                    bridge_state,
                }),
                Err(CallErr::Msg(e)) => Err(match note {
                    Some(n) => format!("{n}\n{e}"),
                    None => e,
                }),
                Err(CallErr::Ambiguous(e)) => Err(format!("ambiguous: {e}")),
                Err(CallErr::NoHost { .. }) => Err(no_browser_err()),
            }
        }
    }
}

#[allow(dead_code)]
pub fn call_auto(method: &str, params: Value, timeout: Duration) -> Result<(Value, Option<String>), String> {
    let r = call_auto_stream(method, params, timeout, None)?;
    Ok((r.value, r.auto_note))
}

pub fn call(method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
    match call_raw_stream(method, params, timeout, None) {
        Ok((v, _)) => Ok(v),
        Err(CallErr::Msg(e)) | Err(CallErr::Ambiguous(e)) => Err(e),
        Err(CallErr::NoHost { .. }) => Err(no_browser_err()),
    }
}

/// Cancel an in-flight browser request by `request_id` or `session_id`.
pub fn cancel_request(request_id: Option<&str>, session_id: Option<&str>) -> Result<Value, String> {
    let mut params = json!({});
    if let Some(r) = request_id {
        params["request_id"] = json!(r);
    }
    if let Some(s) = session_id {
        params["session_id"] = json!(s);
    }
    call("act.cancel", params, Duration::from_secs(3))
}

/// Fast non-launching warm probe for concurrent startup preparation.
pub fn warm_probe() -> bool {
    !live_hosts().is_empty()
}

pub fn control_recording(action: &str, session_id: Option<&str>) -> Result<Value, String> {
    call(
        "record.control",
        json!({"action": action, "session_id": session_id.unwrap_or("default")}),
        Duration::from_secs(5),
    )
}

pub fn capture_scoped_visual(a: &Value) -> Result<(Vec<u8>, usize, usize, String), String> {
    use base64::Engine;
    let mut params = json!({});
    for k in ["tab", "session_id", "selector", "quality", "allow_visible_capture"] {
        if let Some(v) = a.get(k) {
            params[k] = v.clone();
        }
    }
    let res = call("page.captureScoped", params, Duration::from_secs(10))?;
    let data_url = res["dataUrl"]
        .as_str()
        .ok_or("scoped browser visual capture returned no image")?;
    let b64 = data_url
        .split_once(',')
        .map(|(_, b)| b)
        .unwrap_or(data_url);
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("bad JPEG from browser capture: {e}"))?;
    let w = res["w"].as_u64().unwrap_or(0) as usize;
    let h = res["h"].as_u64().unwrap_or(0) as usize;
    let scoped = res["scoped"].as_str().unwrap_or("scoped").to_string();
    Ok((jpeg, w, h, scoped))
}

#[derive(Clone, Debug, Default)]
pub struct BrowserCallMeta {
    pub bridge_ready_ms: f64,
    pub bridge_state: String,
    pub first_injected_ms: Option<f64>,
    pub visibility: String,
    pub steps: usize,
    pub ambiguous: bool,
    pub cancelled: bool,
    pub extracted: HashMap<String, String>,
    pub step_reports: Vec<Value>,
}

pub struct Browser {
    snap: u64,
    last_trees: HashMap<i64, String>,
}

impl Browser {
    pub fn new() -> Self {
        Self { snap: 0, last_trees: HashMap::new() }
    }

    #[allow(dead_code)]
    pub fn state(&mut self, a: &Value) -> Result<String, String> {
        self.state_with_meta(a).map(|(s, _)| s)
    }

    /// `browser_state`: compact tree of the active/selected tab (plus tabs when helpful).
    pub fn state_with_meta(&mut self, a: &Value) -> Result<(String, BrowserCallMeta), String> {
        let mut params = json!({});
        for k in ["tab", "text", "session_id"] {
            if let Some(v) = a.get(k) {
                params[k] = v.clone();
            }
        }
        if let Some(n) = a.get("max_elements") {
            params["max"] = n.clone();
        }
        if let Some(q) = a.get("filter").or_else(|| a.get("query")) {
            params["query"] = q.clone();
        }
        let next_sid = format!("s{:08}", self.snap + 1);
        params["snap"] = json!(next_sid);
        let details = a.get("details").and_then(|v| v.as_bool()).unwrap_or(false);
        let diff = a.get("diff").and_then(|v| v.as_bool()).unwrap_or(false);
        let filter = a.get("filter").or_else(|| a.get("query")).and_then(|v| v.as_str());
        let info = call_auto_stream("page.stateScoped", params, Duration::from_secs(30), None)?;
        let st = info.value;
        let tabs = match st.get("tabs") {
            Some(t) if t.is_object() => t.clone(),
            _ => call("tabs.list", json!({"session_id": a.get("session_id")}), Duration::from_secs(10))?,
        };
        let meta = BrowserCallMeta {
            bridge_ready_ms: info.bridge_ready_ms,
            bridge_state: info.bridge_state,
            visibility: st["page"]["visibility"].as_str().unwrap_or("unknown").to_string(),
            ..Default::default()
        };
        self.snap += 1;
        let sid = next_sid;
        let prefix = match info.auto_note {
            Some(n) => format!("{n}\n"),
            None => String::new(),
        };
        if details && filter.is_none() && !diff {
            let tab_id = st["tab"]["id"].as_i64().unwrap_or(0);
            let compact = crate::platform::format_tree_compact(st["page"]["text"].as_str().unwrap_or(""), false, None);
            self.last_trees.insert(tab_id, compact);
            return Ok((format!("{prefix}{}", format_state(&tabs, &st, &sid)), meta));
        }
        let tab_id = st["tab"]["id"].as_i64().unwrap_or(0);
        let raw = st["page"]["text"].as_str().unwrap_or("");
        let compact = crate::platform::format_tree_compact(raw, details, filter);
        let prev = if diff { self.last_trees.get(&tab_id).cloned() } else { None };
        if filter.is_none() {
            self.last_trees.insert(tab_id, compact.clone());
        }
        let body = match prev {
            Some(ref p) => crate::platform::diff_tree(p, &compact),
            None => compact,
        };
        Ok((format!("{prefix}{}", format_state_compact(Some(&tabs), &st, &sid, &body)), meta))
    }

    #[allow(dead_code)]
    pub fn act(&mut self, a: &Value) -> Result<String, String> {
        self.act_with_ctrl(a, None, None).map(|(s, _)| s)
    }

    /// `browser_act`: run steps (or multi-item playbooks / saved macros) in the agent's tabs, then return compact state.
    pub fn act_with_ctrl(
        &mut self,
        a: &Value,
        cancel: Option<&CancelToken>,
        progress: Option<&ProgressSink>,
    ) -> Result<(String, BrowserCallMeta), String> {
        if let Some(c) = cancel {
            c.check()?;
        }
        if a.get("focus").and_then(|v| v.as_bool()) == Some(true) {
            return Err("browser tasks cannot activate or focus tabs".into());
        }
        let pb = crate::playbook::resolve_playbook(a)?;
        let t0 = Instant::now();
        let details = a.get("details").and_then(|v| v.as_bool()).unwrap_or(false);
        let diff = a.get("diff").and_then(|v| v.as_bool()).unwrap_or(false);
        let filter = a.get("filter").or_else(|| a.get("query")).and_then(|v| v.as_str());
        let want_observe = a.get("observe").and_then(|v| v.as_bool()).unwrap_or(true);
        let total_batches = pb.batches.len();
        let is_multi = total_batches > 1;

        let mut all_logs: Vec<String> = Vec::new();
        let mut notes: Vec<String> = Vec::new();
        let mut auto_note_once: Option<String> = None;
        let mut last_result: Option<Value> = None;
        let mut any_failed = false;
        let mut items_ok = 0usize;
        let mut total_steps = 0usize;
        let mut has_tab_step = false;
        let mut meta = BrowserCallMeta::default();

        for (b_idx, steps) in pb.batches.iter().enumerate() {
            if let Some(c) = cancel {
                if let Err(reason) = c.check() {
                    meta.cancelled = true;
                    return Err(reason);
                }
            }
            total_steps += steps.len();
            if steps.iter().any(|s| {
                matches!(
                    s.get("tool").and_then(|v| v.as_str()),
                    Some("new_tab" | "switch_tab" | "close_tab")
                )
            }) {
                has_tab_step = true;
            }
            let is_last = b_idx + 1 == total_batches;
            let observe_this = if is_last { want_observe } else { false };
            let req_id = next_request_id();
            let mut params = json!({
                "request_id": req_id,
                "steps": steps,
                "snap": format!("s{:08}", self.snap),
                "snap_next": format!("s{:08}", self.snap + 1),
                "observe": observe_this,
            });
            for k in ["tab", "text", "session_id", "annotations", "focus"] {
                if let Some(v) = a.get(k) {
                    params[k] = v.clone();
                }
            }
            if let Some(n) = a.get("max_elements") {
                params["max"] = n.clone();
            }
            if let Some(q) = a.get("filter").or_else(|| a.get("query")) {
                params["query"] = q.clone();
            }

            let bridge_started = Instant::now();
            let info = call_auto_stream("act.runScoped", params, Duration::from_secs(120), progress)?;
            if b_idx == 0 {
                meta.bridge_ready_ms = info.bridge_ready_ms;
                meta.bridge_state = info.bridge_state.clone();
            }
            let r = info.value;
            if meta.first_injected_ms.is_none() {
                meta.first_injected_ms = r["timing"]["first_injected_ms"]
                    .as_f64()
                    .map(|ms| meta.bridge_ready_ms + ms)
                    .or_else(|| r["timing"]["first_dispatch_ms"].as_f64().map(|ms| meta.bridge_ready_ms + ms));
            }
            if let Some(vis) = r.get("visibility").and_then(|v| v.as_str()) {
                meta.visibility = vis.to_string();
            }
            if r.get("ambiguous").and_then(|b| b.as_bool()).unwrap_or(false) {
                meta.ambiguous = true;
            }
            if r.get("cancelled").and_then(|b| b.as_bool()).unwrap_or(false) {
                meta.cancelled = true;
            }
            if let Some(obj) = r.get("extracted").and_then(|v| v.as_object()) {
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        meta.extracted.insert(k.clone(), s.to_string());
                    }
                }
            }
            if let Some(arr) = r.get("stepReports").and_then(|v| v.as_array()) {
                meta.step_reports.extend(arr.iter().cloned());
            }
            if a.get("timing") == Some(&Value::Bool(true)) {
                let first = r["timing"]["first_dispatch_ms"]
                    .as_f64()
                    .map(|ms| format!("{ms:.2}"))
                    .unwrap_or_else(|| "unavailable".into());
                let injected = r["timing"]["first_injected_ms"]
                    .as_f64()
                    .map(|ms| format!("{ms:.2}"))
                    .unwrap_or_else(|| "unavailable".into());
                notes.push(format!(
                    "bridge_state={} bridge_ready={:.2}ms round_trip={:.2}ms first_dispatch={}ms first_injected={}ms visibility={}",
                    info.bridge_state,
                    info.bridge_ready_ms,
                    bridge_started.elapsed().as_secs_f64() * 1000.0,
                    first,
                    injected,
                    meta.visibility
                ));
            }
            if auto_note_once.is_none() {
                auto_note_once = info.auto_note;
            }
            let failed = r.get("failed").and_then(|f| f.as_bool()).unwrap_or(false);
            if is_multi {
                let label = pb.item_labels.get(b_idx).map(|s| s.as_str()).unwrap_or("");
                all_logs.push(format!(
                    "[item {}/{} ({})] {}",
                    b_idx + 1,
                    total_batches,
                    label,
                    if failed { "FAILED" } else { "ok" }
                ));
                for l in r.get("log").and_then(|l| l.as_array()).into_iter().flatten() {
                    if let Some(s) = l.as_str() {
                        all_logs.push(format!("  {s}"));
                    }
                }
            } else {
                for l in r.get("log").and_then(|l| l.as_array()).into_iter().flatten() {
                    if let Some(s) = l.as_str() {
                        all_logs.push(s.to_string());
                    }
                }
            }
            if let Some(n) = r.get("note").and_then(|n| n.as_str()) {
                notes.push(n.to_string());
            }
            last_result = Some(r);
            if failed {
                any_failed = true;
                if meta.ambiguous || !pb.continue_on_error {
                    break;
                }
            } else {
                items_ok += 1;
            }
        }
        meta.steps = total_steps;

        let mut out = if is_multi {
            format!(
                "browser_act playbook: {}/{} item(s) succeeded ({} total steps), {:.0} ms\n",
                items_ok,
                total_batches,
                total_steps,
                t0.elapsed().as_secs_f64() * 1000.0
            )
        } else {
            format!(
                "browser_act: {} step(s), {:.0} ms{}\n",
                total_steps,
                t0.elapsed().as_secs_f64() * 1000.0,
                if meta.ambiguous {
                    " (stopped at ambiguous result; not replayed)"
                } else if any_failed {
                    " (stopped at failure)"
                } else {
                    ""
                }
            )
        };
        if let Some(m) = pb.macro_note {
            out += &format!("macro: {m}\n");
        }
        if let Some(n) = auto_note_once {
            out += &format!("{n}\n");
        }
        for l in all_logs {
            out += &l;
            out.push('\n');
        }
        for n in notes {
            out += &format!("note: {n}\n");
        }
        if let Some(ref r) = last_result {
            if let Some(st) = r.get("state") {
                self.snap += 1;
                let sid = format!("s{:08}", self.snap);
                let tabs = if details || has_tab_step {
                    match r.get("tabs").or_else(|| st.get("tabs")) {
                        Some(t) if t.is_object() => Some(t.clone()),
                        _ => call("tabs.list", json!({"session_id": a.get("session_id")}), Duration::from_secs(10)).ok(),
                    }
                } else {
                    None
                };
                let st_view = json!({"tab": st["tab"], "page": st["page"], "browser": r["browser"]});
                let tab_id = st["tab"]["id"].as_i64().unwrap_or(0);
                let raw = st["page"]["text"].as_str().unwrap_or("");
                let compact = crate::platform::format_tree_compact(raw, details, filter);
                let prev = if diff { self.last_trees.get(&tab_id).cloned() } else { None };
                if filter.is_none() {
                    self.last_trees.insert(tab_id, compact.clone());
                }
                out += "\n";
                if details && filter.is_none() && !diff {
                    if let Some(ref t) = tabs {
                        out += &format_state(t, &st_view, &sid);
                    } else {
                        out += &format_state_compact(None, &st_view, &sid, &compact);
                    }
                } else {
                    let body = match prev {
                        Some(ref p) => crate::platform::diff_tree(p, &compact),
                        None => compact,
                    };
                    out += &format_state_compact(tabs.as_ref(), &st_view, &sid, &body);
                }
            }
        }
        if any_failed && (!is_multi || items_ok == 0 || meta.ambiguous) {
            Err(out)
        } else {
            Ok((out, meta))
        }
    }
}

fn format_tabs(tabs: &Value, selected: Option<i64>) -> String {
    let list = tabs.get("tabs").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let hidden = tabs.get("hidden").and_then(|h| h.as_i64()).unwrap_or(0);
    let mut s = format!("tabs: {} usable by the agent, {} others hidden from it\n", list.len(), hidden);
    for t in list {
        let id = t.get("id").and_then(|i| i.as_i64()).unwrap_or(0);
        s += &format!(
            "  {} tab {id} \"{}\" {}{}\n",
            if Some(id) == selected { "*" } else { "-" },
            t.get("title").and_then(|x| x.as_str()).unwrap_or("").chars().take(80).collect::<String>().replace('"', "'"),
            t.get("url").and_then(|x| x.as_str()).unwrap_or("").chars().take(120).collect::<String>(),
            match (t.get("owned").and_then(|a| a.as_bool()).unwrap_or(false), t.get("active").and_then(|a| a.as_bool()).unwrap_or(false)) {
                (true, _) => " [agent tab]",
                (false, true) => " [shared, active]",
                (false, false) => " [shared]",
            }
        );
    }
    s
}

fn format_state(tabs: &Value, st: &Value, snapshot: &str) -> String {
    let tab = &st["tab"];
    let page = &st["page"];
    let selected = tab.get("id").and_then(|i| i.as_i64());
    let vp = &page["viewport"];
    let mut s = format!(
        "browser: {} (extension {})\n{}",
        st["browser"]["name"].as_str().unwrap_or("?"),
        st["browser"]["extension"].as_str().unwrap_or("?"),
        format_tabs(tabs, selected)
    );
    s += &format!(
        "page: tab={} \"{}\" {}\nviewport={}x{} scroll_y={}/{} elements={} rows={}{} snapshot_id={} read_ms={}\nelement_token for row [N] = {}:N\n\n",
        tab["id"],
        page["title"].as_str().unwrap_or("").chars().take(80).collect::<String>().replace('"', "'"),
        page["url"].as_str().unwrap_or(""),
        vp["w"],
        vp["h"],
        vp["scrollY"],
        vp["pageH"],
        page["count"],
        page["rows"],
        if page["truncated"].as_bool().unwrap_or(false) { " truncated=true" } else { "" },
        snapshot,
        page["ms"],
        snapshot,
    );
    s += page["text"].as_str().unwrap_or("");
    s
}

fn format_state_compact(tabs: Option<&Value>, st: &Value, snapshot: &str, body: &str) -> String {
    let tab = &st["tab"];
    let page = &st["page"];
    let selected = tab.get("id").and_then(|i| i.as_i64());
    let mut s = String::new();
    if let Some(t) = tabs {
        s += &format_tabs(t, selected);
    }
    s += &format!(
        "tab={} \"{}\" {} snapshot={} elements={}{} ({}ms)\n",
        tab["id"],
        page["title"].as_str().unwrap_or("").chars().take(60).collect::<String>().replace('"', "'"),
        page["url"].as_str().unwrap_or("").chars().take(100).collect::<String>(),
        snapshot,
        page["count"],
        if page["truncated"].as_bool().unwrap_or(false) { " truncated=true" } else { "" },
        page["ms"],
    );
    s += body;
    s
}

/// For `fastuse doctor`.
pub fn doctor() -> String {
    let (hs, pruned) = live_hosts_with_pruned();
    let mut s = String::from("Browser use:\n");
    s += &format!("  native host manifest: {}\n", install::status());
    if pruned > 0 {
        s += &format!("  stale host endpoints pruned: {pruned}\n");
    }
    if hs.is_empty() {
        s += "  connected browsers: none (open your browser with the fastuse extension loaded, then reload the extension)\n";
    } else {
        for h in hs {
            let st_note = match call("bridge.status", json!({}), Duration::from_secs(2)) {
                Ok(v) => format!(
                    " [state={}, reconnects={}]",
                    v["state"].as_str().unwrap_or("connected"),
                    v["reconnectAttempts"].as_u64().unwrap_or(0)
                ),
                Err(_) => String::new(),
            };
            s += &format!("  connected: {} (host pid file {}){st_note}\n", h.browser, h.path.display());
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_invocation_is_detected_by_the_extension_origin() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_host_invocation(&a(&["fastuse", "chrome-extension://abc/", "--parent-window=0"])));
        assert!(is_host_invocation(&a(&["fastuse", "--native-host"])));
        assert!(!is_host_invocation(&a(&["fastuse"])));
        assert!(!is_host_invocation(&a(&["fastuse", "doctor"])));
    }

    #[test]
    fn state_text_has_tabs_page_header_and_tree() {
        let tabs = json!({"tabs":[{"id":7,"title":"Docs \"x\"","url":"https://a.test/","active":true}],"hidden":3});
        let st = json!({"tab":{"id":7},"browser":{"name":"Brave","extension":"0.0.1"},
            "page":{"title":"Docs","url":"https://a.test/","viewport":{"w":1000,"h":700,"scrollY":0,"pageH":2000},
                    "count":1,"rows":2,"truncated":false,"ms":4.2,"text":"- Heading[1] \"Docs\"\n- [0] Button \"Go\" @(1,2,3,4)"}});
        let s = format_state(&tabs, &st, "s00000001");
        assert!(s.starts_with("browser: Brave (extension 0.0.1)\ntabs: 1 usable by the agent, 3 others hidden"));
        assert!(s.contains("* tab 7 \"Docs 'x'\" https://a.test/ [shared, active]"));
        assert!(s.contains("snapshot_id=s00000001"));
        assert!(s.contains("element_token for row [N] = s00000001:N"));
        assert!(s.ends_with("- [0] Button \"Go\" @(1,2,3,4)"));
    }

    #[test]
    fn stale_host_endpoint_is_pruned_cleanly() {
        let tmp = std::env::temp_dir().join(format!("fastuse-hosts-test-{}", std::process::id()));
        let hosts_subdir = tmp.join("hosts");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&hosts_subdir).unwrap();
        let fake_file = hosts_subdir.join("999999.json");
        std::fs::write(
            &fake_file,
            json!({
                "pid": 999999,
                "endpoint": r"\\.\pipe\fastuse-nonexistent-test-999999",
                "started": 100
            })
            .to_string(),
        )
        .unwrap();
        std::env::set_var("FASTUSE_DATA_DIR", &tmp);
        let res = call_raw_stream("ping", json!({}), Duration::from_millis(500), None);
        std::env::remove_var("FASTUSE_DATA_DIR");
        assert!(matches!(res, Err(CallErr::NoHost { stale_pruned }) if stale_pruned >= 1));
        assert!(!fake_file.exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
