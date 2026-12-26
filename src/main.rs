mod browser;
mod control;
mod coordinator;
#[allow(dead_code)]
mod fsutil;
mod imaging;
mod metrics;
#[cfg(any(windows, target_os = "macos"))]
mod overlay;
mod platform;
mod playbook;
#[allow(dead_code)]
mod policy;
#[allow(dead_code)]
mod redact;
#[cfg(feature = "runner")]
mod runner;
mod server;
mod setup;
#[allow(dead_code)]
mod state_guard;
#[allow(dead_code)]
mod store;
mod tools;
#[allow(dead_code)]
mod trace;
#[cfg(feature = "runner")]
mod voice;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

use serde_json::{json, Value};

use crate::control::{CancelToken, ProgressEvent, ProgressSink, RequestRegistry};

fn print_help() {
    println!(
        "fastuse {} — fast, background-first Computer Use & Browser Use MCP server\n\n\
USAGE:\n  fastuse                            Run MCP JSON-RPC server over stdio\n  \
fastuse --version                  Print version\n  \
fastuse --help                     Show this help message\n  \
fastuse setup [--no-agy]           Auto-configure MCP + skills for Codex, Claude, Cursor & Antigravity\n  \
fastuse doctor                     Check OS automation, overlay, and browser bridge health\n  \
fastuse browser-install            Unpack extension & register native messaging host\n  \
fastuse extension-path             Print unpacked browser extension folder path\n  \
fastuse browser-open [flags] [url] Launch Chromium browser with fastuse extension loaded\n      \
--relaunch                     Restart running browser (preserves tabs & logins)\n      \
--isolated                     Launch in a separate automation profile\n  \
fastuse browser-uninstall          Remove native messaging registration\n  \
fastuse models                     Inspect local Ollama / llama-server (GGUF) backends\n  \
fastuse run [opts] \"task\"          Run autonomous task via Ollama, GGUF, OpenAI, or Gemini\n      \
--provider <name>              auto | ollama | gguf | llamacpp | openai | gemini\n      \
--model <name>                 Model ID (e.g. qwen2.5:7b, llama3.2, gpt-4o-mini)\n      \
--mode <mode>                  auto | browser | desktop | workflow\n      \
--workflow <name>              Run a saved workflow deterministically\n      \
--gguf <path>                  Local .gguf model path (spawns llama-server)\n      \
--endpoint <url>               Custom OpenAI-compatible base URL\n  \
fastuse voice --stt-provider <p>   Push-to-talk voice session (openai | whisper-cpp | gemini | command)\n  \
fastuse report [--json] [--html]   Show combined browser + desktop p50/p95 metrics report\n  \
fastuse dashboard [--out path]     Generate combined HTML performance dashboard\n  \
fastuse coordinate '<json>'        Run explicit browser + desktop stage coordination\n  \
fastuse demo                       Run a quick local cursor/overlay demo\n  \
fastuse call <tool> '<json>'       Invoke a single MCP tool directly from CLI",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_browser_open(args: &[String]) -> Result<String, String> {
    let mut relaunch = false;
    let mut isolated = false;
    let mut url: Option<&str> = None;
    for a in args {
        match a.as_str() {
            "--relaunch" => relaunch = true,
            "--isolated" => isolated = true,
            s if !s.starts_with('-') && url.is_none() => url = Some(s),
            other => return Err(format!("unknown option for browser-open: {other}")),
        }
    }
    browser::open_browser(url, relaunch, isolated)
}

fn handle_report_cmd(args: &[String]) -> i32 {
    let mut want_json = false;
    let mut want_html = false;
    let mut html_path: Option<PathBuf> = None;
    let mut open_html = false;
    let mut limit = 1000usize;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => want_json = true,
            "--html" => {
                want_html = true;
                if let Some(next) = args.get(i + 1) {
                    if !next.starts_with('-') {
                        html_path = Some(PathBuf::from(next));
                        i += 1;
                    }
                }
            }
            "--out" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    want_html = true;
                    html_path = Some(PathBuf::from(p));
                }
            }
            "--open" => {
                want_html = true;
                open_html = true;
            }
            "--limit" => {
                i += 1;
                limit = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(limit);
            }
            other => {
                eprintln!("fastuse report: unknown option '{other}'");
                return 2;
            }
        }
        i += 1;
    }

    let recs = metrics::load_records(limit);
    let summary = metrics::summarize(&recs);
    if want_html {
        match metrics::write_dashboard(html_path.as_deref(), limit) {
            Ok((dest, _)) => {
                if want_json {
                    eprintln!("Dashboard written to {}", dest.display());
                } else {
                    println!("Dashboard written to {}", dest.display());
                }
                if open_html {
                    #[cfg(windows)]
                    let _ = std::process::Command::new("cmd")
                        .args(["/c", "start", "", &dest.display().to_string()])
                        .spawn();
                    #[cfg(target_os = "macos")]
                    let _ = std::process::Command::new("open").arg(&dest).spawn();
                    #[cfg(all(unix, not(target_os = "macos")))]
                    let _ = std::process::Command::new("xdg-open").arg(&dest).spawn();
                }
            }
            Err(e) => {
                eprintln!("fastuse dashboard: {e}");
                return 1;
            }
        }
    }
    if want_json {
        println!("{}", serde_json::to_string_pretty(&metrics::summary_json(&summary)).unwrap());
    } else if !want_html || args.iter().all(|a| a != "--out") {
        print!("{}", metrics::render_text_report(&summary));
    }
    0
}

fn id_key(v: &Value) -> String {
    match v {
        Value::String(s) => format!("s:{s}"),
        other => other.to_string(),
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    if matches!(argv.get(1).map(|s| s.as_str()), Some("--version" | "-V")) {
        println!("fastuse {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if matches!(argv.get(1).map(|s| s.as_str()), Some("--help" | "-h" | "help")) {
        print_help();
        return;
    }
    if argv.get(1).map(|s| s.as_str()) == Some("report") {
        std::process::exit(handle_report_cmd(&argv[2..]));
    }
    if argv.get(1).map(|s| s.as_str()) == Some("dashboard") {
        let mut dash_args = vec!["--html".to_string()];
        dash_args.extend_from_slice(&argv[2..]);
        std::process::exit(handle_report_cmd(&dash_args));
    }
    #[cfg(feature = "runner")]
    if argv.get(1).map(|s| s.as_str()) == Some("models") {
        print!("{}", runner::list_models());
        return;
    }
    // the browser starts us as its native host; no desktop backend and nothing else on stdout
    if browser::is_host_invocation(&argv) {
        std::process::exit(browser::host_main());
    }
    if argv.get(1).map(|s| s.as_str()) == Some("extension-path") {
        let _ = browser::unpack_extension();
        println!("{}", browser::extension_dir().display());
        return;
    }
    let setup = match argv.get(1).map(|s| s.as_str()) {
        Some("setup") => Some(setup::run(argv[2..].iter().any(|a| a == "--no-agy"))),
        Some("browser-install") => Some(browser::install()),
        Some("browser-uninstall") => Some(browser::uninstall()),
        Some("browser-open") => Some(parse_browser_open(&argv[2..])),
        _ => None,
    };
    if let Some(r) = setup {
        match r {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("fastuse: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    std::process::exit(platform::run_app(app));
}

fn app(p: Box<dyn platform::Platform>) -> i32 {
    let mut srv = server::Server::new(p);
    let instructions = tools::instructions(srv.platform_name());

    if std::env::args().nth(1).as_deref() == Some("doctor") {
        println!("{}\n{}", srv.doctor(), browser::doctor());
        return 0;
    }

    if std::env::args().nth(1).as_deref() == Some("demo") {
        srv.demo();
        return 0;
    }

    if std::env::args().nth(1).as_deref() == Some("call") {
        let name = std::env::args().nth(2).unwrap_or_default();
        let raw = std::env::args().nth(3).unwrap_or_else(|| "{}".into());
        let args: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        let res = srv.call(&name, &args);
        if let Some(items) = res.get("content").and_then(|c| c.as_array()) {
            for item in items {
                if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                    println!("{t}");
                } else {
                    println!("{item}");
                }
            }
        } else {
            println!("{res}");
        }
        return if res.get("isError").and_then(|b| b.as_bool()).unwrap_or(false) { 1 } else { 0 };
    }

    if std::env::args().nth(1).as_deref() == Some("coordinate") {
        let raw = std::env::args().nth(2).unwrap_or_else(|| "{}".into());
        let args: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
        let res = srv.call("coordinate", &args);
        if let Some(items) = res.get("content").and_then(|c| c.as_array()) {
            for item in items {
                if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                    println!("{t}");
                }
            }
        }
        return if res.get("isError").and_then(|b| b.as_bool()).unwrap_or(false) { 1 } else { 0 };
    }

    #[cfg(feature = "runner")]
    {
        let argv: Vec<String> = std::env::args().collect();
        if argv.get(1).map(|s| s.as_str()) == Some("run") {
            return runner::run(&mut srv, &argv[2..]);
        }
        if argv.get(1).map(|s| s.as_str()) == Some("voice") {
            return voice::run_cli(&mut srv, &argv[2..]);
        }
    }

    // Async MCP JSON-RPC dispatcher supporting live cancellation (`notifications/cancelled`)
    // and step-level `notifications/progress` streaming.
    let registry = Arc::new(RequestRegistry::default());
    let (tx, rx) = mpsc::channel::<(Value, CancelToken, Instant)>();
    let reg_reader = registry.clone();

    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(req): Result<Value, _> = serde_json::from_str(&line) else { continue };
            let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
            if req.get("id").is_none() {
                if method == "notifications/cancelled" {
                    let params = req.get("params").cloned().unwrap_or(Value::Null);
                    let reason = params
                        .get("reason")
                        .and_then(|r| r.as_str())
                        .unwrap_or("cancelled by client");
                    if let Some(rid) = params.get("requestId") {
                        reg_reader.cancel_by_id(&id_key(rid), reason);
                    } else {
                        reg_reader.cancel_all(reason);
                    }
                }
                continue;
            }
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let token = CancelToken::new();
            let call_name = req
                .get("params")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let session_id = req
                .get("params")
                .and_then(|p| p.get("arguments"))
                .and_then(|a| a.get("session_id"))
                .and_then(|s| s.as_str())
                .map(String::from);
            let cancel_hook: Option<Box<dyn Fn(&str) + Send>> = if matches!(call_name.as_str(), "browser_act" | "coordinate") {
                Some(Box::new(move |_| {
                    let sid = session_id.clone();
                    std::thread::spawn(move || {
                        let _ = browser::cancel_request(None, sid.as_deref());
                    });
                }))
            } else {
                None
            };
            reg_reader.register(id_key(&id), token.clone(), cancel_hook);
            if tx.send((req, token, Instant::now())).is_err() {
                break;
            }
        }
    });

    let out = Arc::new(Mutex::new(std::io::stdout()));
    while let Ok((req, token, arrived_at)) = rx.recv() {
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let key = id_key(&id);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => json!({
                "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-03-26")),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fastuse", "version": env!("CARGO_PKG_VERSION")},
                "instructions": instructions
            }),
            "tools/list" => tools::tools(),
            "tools/call" => {
                let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let progress_sink: Option<ProgressSink> = params
                    .get("_meta")
                    .and_then(|m| m.get("progressToken"))
                    .cloned()
                    .map(|pt| {
                        let out_c = out.clone();
                        Arc::new(move |ev: ProgressEvent| {
                            let msg = if ev.detail.is_empty() {
                                format!("[{}:{}] {}", ev.surface, ev.phase, ev.tool)
                            } else {
                                format!("[{}:{}] {} {}", ev.surface, ev.phase, ev.tool, ev.detail)
                            };
                            let notif = json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/progress",
                                "params": {
                                    "progressToken": pt,
                                    "progress": ev.step,
                                    "total": ev.total,
                                    "message": msg
                                }
                            });
                            if let Ok(mut w) = out_c.lock() {
                                let _ = writeln!(w, "{notif}");
                                let _ = w.flush();
                            }
                        }) as ProgressSink
                    });
                let arrival_ms = arrived_at.elapsed().as_secs_f64() * 1000.0;
                let mut res = srv.call_with_ctrl(name, &args, Some(&token), progress_sink.as_ref());
                res["_meta"]["fastuse"]["arrival_ms"] = json!(arrival_ms);
                res
            }
            "ping" => json!({}),
            _ => {
                registry.unregister(&key);
                let e = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not found"}});
                if let Ok(mut w) = out.lock() {
                    let _ = writeln!(w, "{e}");
                    let _ = w.flush();
                }
                continue;
            }
        };
        registry.unregister(&key);
        if let Ok(mut w) = out.lock() {
            let _ = writeln!(w, "{}", json!({"jsonrpc":"2.0","id":id,"result":result}));
            let _ = w.flush();
        }
    }
    0
}
