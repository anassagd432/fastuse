mod brain;
mod browser;
mod companion;
mod control;
mod coordinator;
mod downloads;
mod fsutil;
mod hardware;
mod imaging;
mod intent;
mod memory;
mod metrics;
#[cfg(any(windows, target_os = "macos"))]
mod overlay;
mod parallel;
mod permissions;
mod platform;
mod playbook;
mod policy;
#[cfg(feature = "realtime")]
mod realtime;
mod redact;
#[cfg(feature = "runner")]
mod runner;
mod server;
mod setup;
mod setup_ui;
mod state_guard;
mod store;
mod terminal;
mod tools;
mod trace;
mod verify;
#[cfg(any(feature = "runner", feature = "realtime"))]
mod voice;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

use serde_json::{json, Value};

use crate::control::{CancelToken, ProgressEvent, ProgressSink, RequestRegistry};
use crate::store::TaskStore;
use crate::terminal::SandboxMode;

struct GlobalOpts {
    approve_tools: bool,
    policy_path: Option<PathBuf>,
    sandbox_mode: SandboxMode,
    workspace_root: Option<PathBuf>,
    args: Vec<String>,
}

fn parse_global_opts(raw: &[String]) -> Result<GlobalOpts, String> {
    let mut approve_tools = false;
    let mut policy_path: Option<PathBuf> = None;
    let mut sandbox_mode = SandboxMode::Strict;
    let mut workspace_root: Option<PathBuf> = None;
    let mut rest = Vec::with_capacity(raw.len());
    if let Some(first) = raw.first() {
        rest.push(first.clone());
    }
    let mut i = 1usize;
    while i < raw.len() {
        match raw[i].as_str() {
            "--approve-tools" => approve_tools = true,
            "--policy" => {
                i += 1;
                let p = raw.get(i).ok_or("--policy requires a file path")?;
                policy_path = Some(PathBuf::from(p));
            }
            "--sandbox" => {
                i += 1;
                let s = raw.get(i).ok_or("--sandbox requires strict|auto|off")?;
                sandbox_mode = SandboxMode::parse(s)?;
            }
            "--workspace" => {
                i += 1;
                let w = raw.get(i).ok_or("--workspace requires a directory path")?;
                workspace_root = Some(PathBuf::from(w));
            }
            _ => rest.push(raw[i].clone()),
        }
        i += 1;
    }
    Ok(GlobalOpts {
        approve_tools,
        policy_path,
        sandbox_mode,
        workspace_root,
        args: rest,
    })
}

#[cfg(unix)]
mod signal_teardown {
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Arc;

    use crate::browser::{self, ActiveRequestSlot};
    use crate::control::TaskRegistry;
    use crate::terminal::TerminalPool;

    extern "C" {
        fn pipe(fds: *mut i32) -> i32;
        fn write(fd: i32, buf: *const u8, count: usize) -> isize;
        fn read(fd: i32, buf: *mut u8, count: usize) -> isize;
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }

    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    static PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handle_signal(_sig: i32) {
        let fd = PIPE_WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let b: u8 = 1;
            // Async-signal-safe: single 1-byte pipe write only (no mutexes, allocs, or dispatch).
            unsafe {
                let _ = write(fd, &b as *const u8, 1);
            }
        }
    }

    pub fn install(
        terminal: Arc<TerminalPool>,
        tasks: Arc<TaskRegistry>,
        active_browser: ActiveRequestSlot,
    ) {
        let mut fds = [0i32; 2];
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        let rfd = fds[0];
        let wfd = fds[1];
        PIPE_WRITE_FD.store(wfd, Ordering::SeqCst);
        unsafe {
            signal(SIGINT, handle_signal);
            signal(SIGTERM, handle_signal);
        }
        let _ = std::thread::Builder::new()
            .name("fu-sig-teardown".into())
            .spawn(move || {
                let mut byte = 0u8;
                loop {
                    let n = unsafe { read(rfd, &mut byte as *mut u8, 1) };
                    if n > 0 {
                        break;
                    }
                    if n == 0 {
                        return;
                    }
                    // Retry on EINTR
                }
                tasks.stop_all("signal shutdown");
                #[cfg(any(windows, target_os = "macos"))]
                {
                    let _ = crate::overlay::clear_all_sync(250);
                }
                terminal.close_all();
                let active_req = active_browser.lock().ok().and_then(|g| g.clone());
                if let Some((rid, sid)) = active_req {
                    let _ = browser::cancel_request(Some(&rid), sid.as_deref());
                }
                std::process::exit(130);
            });
    }
}

#[cfg(windows)]
mod win_ctrl_teardown {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crate::browser::{self, ActiveRequestSlot};
    use crate::control::TaskRegistry;
    use crate::terminal::TerminalPool;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateEventW(
            attrs: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(event: *mut c_void) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    static CTRL_EVENT: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn ctrl_handler(_ctrl_type: u32) -> i32 {
        // Lock-free, signal-safe: only sets a kernel Event to wake the watcher thread.
        let ev = CTRL_EVENT.load(Ordering::Relaxed) as *mut c_void;
        if !ev.is_null() {
            let _ = SetEvent(ev);
            return 1;
        }
        0
    }

    pub fn install(
        terminal: Arc<TerminalPool>,
        tasks: Arc<TaskRegistry>,
        active_browser: ActiveRequestSlot,
    ) {
        unsafe {
            let ev = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            if ev.is_null() {
                return;
            }
            CTRL_EVENT.store(ev as usize, Ordering::SeqCst);
            if SetConsoleCtrlHandler(Some(ctrl_handler), 1) == 0 {
                return;
            }
            let ev_addr = ev as usize;
            let _ = std::thread::Builder::new()
                .name("fu-win-ctrl-teardown".into())
                .spawn(move || {
                    const INFINITE: u32 = 0xFFFF_FFFF;
                    let _ = WaitForSingleObject(ev_addr as *mut c_void, INFINITE);
                    tasks.stop_all("console ctrl shutdown");
                    let _ = crate::parallel::global_dashboard()
                        .emergency_stop_all("console ctrl shutdown");
                    let _ = crate::overlay::clear_all_sync(250);
                    terminal.close_all();
                    let active_req = active_browser.lock().ok().and_then(|g| g.clone());
                    if let Some((rid, sid)) = active_req {
                        let _ = browser::cancel_request(Some(&rid), sid.as_deref());
                    }
                    std::process::exit(130);
                });
        }
    }
}

fn install_panic_overlay_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        #[cfg(any(windows, target_os = "macos"))]
        {
            let _ = crate::overlay::clear_all_sync(250);
        }
        default_hook(info);
    }));
}

fn print_help() {
    println!(
        "fastuse {} — fast, background-first Computer Use & Browser Use MCP server\n\n\
USAGE:\n  fastuse                            Run MCP JSON-RPC server over stdio\n  \
fastuse --version                  Print version\n  \
fastuse --help                     Show this help message\n  \
fastuse setup [--no-agy]           Auto-configure MCP + skills for Codex, Claude, Cursor & Antigravity\n  \
fastuse onboarding [--mode <m>]    Configure persistent UI permissions (ask_each_session | always_allow_ui)\n  \
fastuse permissions <subcmd>       Inspect, modify, revoke UI permissions or manage OS Credential Manager keys\n  \
fastuse hardware [--bench]         Inspect CPU/RAM/GPU/VRAM telemetry and adaptive concurrency budget\n  \
fastuse intent [--dry-run] \"cmd\"   Execute or benchmark Layer-1 (<30ms) multilingual deterministic router\n  \
fastuse parallel '<json_or_goal>'  Execute or decompose multi-worker parallel DAG tasks\n  \
fastuse memory [status|forget]     Inspect or manage privacy-preserving local preferences & compiled workflows\n  \
fastuse companion [flags]          Launch FastUse capsule, system tray & Ctrl+Alt+Shift+X stop hotkey\n      \
--setup                        Open interactive Setup, Microphone & PC Control GUI Wizard first\n      \
--snapshot                     Print headless JSON view-model & HUD geometry snapshot\n      \
--duration-ms <ms>             Auto-exit HUD after <ms> milliseconds\n  \
fastuse setup-ui                   Open interactive Windows Setup, Microphone & PC Access Wizard\n  \
fastuse doctor                     Check OS automation, overlay, and browser bridge health\n  \
fastuse browser-install            Unpack extension & register native messaging host\n  \
fastuse extension-path             Print unpacked browser extension folder path\n  \
fastuse browser-open [flags] [url] Launch Chromium browser with fastuse extension loaded\n      \
--relaunch                     Restart running browser (preserves tabs & logins)\n      \
--isolated                     Launch in a separate automation profile\n  \
fastuse browser-uninstall          Remove native messaging registration\n  \
fastuse models                     Inspect local Ollama / llama-server (GGUF) backends\n  \
fastuse run [opts] \"task\"          Run autonomous task via Ollama, GGUF, OpenAI, or Gemini\n      \
--approve-tools                Allow non-overwrite tool actions without prompt (CLI only)\n      \
--policy <path>                Load JSON policy config file\n      \
--sandbox <strict|auto|off>    Terminal sandbox mode (default: strict)\n      \
--provider <name>              auto | ollama | gguf | llamacpp | openai | gemini\n      \
--model <name>                 Model ID (e.g. qwen2.5:7b, llama3.2, gpt-4o-mini)\n      \
--mode <mode>                  auto | browser | desktop | terminal | workflow\n      \
--workflow <name>              Run a saved workflow deterministically\n      \
--budget '<json>'              Override task budget limits\n      \
--resume <task_id>             Resume an interrupted task\n      \
--trace <path>                 Export offline HTML trace after completion\n      \
--gguf <path>                  Local .gguf model path (spawns llama-server)\n      \
--endpoint <url>               Custom OpenAI-compatible loopback base URL\n  \
fastuse task <action> [id] [flags] Manage tasks (list|status|events|pause|resume|replan|stop|trace|plan|run|respond)\n  \
fastuse trace <task_id> [--out p] [--open] Export self-contained offline HTML task trace\n  \
fastuse live [opts]                Live duplex voice/vision companion (requires --features realtime)\n  \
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

fn handle_permissions_cmd(args: &[String]) -> i32 {
    let pm = permissions::PermissionManager::load_default();
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&pm.status_json()).unwrap_or_default()
            );
            0
        }
        "set" => {
            let Some(raw_mode) = args.get(1) else {
                eprintln!("usage: fastuse permissions set <ask_each_session|always_allow_ui|unconfigured>");
                return 2;
            };
            let mode = match permissions::UiPermissionMode::parse(raw_mode) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("fastuse permissions: {e}");
                    return 2;
                }
            };
            match pm.set_mode(mode) {
                Ok(()) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&pm.status_json()).unwrap_or_default()
                    );
                    0
                }
                Err(e) => {
                    eprintln!("fastuse permissions: {e}");
                    1
                }
            }
        }
        "revoke" => match pm.revoke_all() {
            Ok(()) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&pm.status_json()).unwrap_or_default()
                );
                0
            }
            Err(e) => {
                eprintln!("fastuse permissions: {e}");
                1
            }
        },
        "set-key" => {
            let (Some(name), Some(val)) = (args.get(1), args.get(2)) else {
                eprintln!("usage: fastuse permissions set-key <key_name> <secret_or_->");
                return 2;
            };
            let secret = if val == "-" {
                let mut buf = String::new();
                if std::io::stdin().read_line(&mut buf).is_err() {
                    eprintln!("fastuse permissions: failed reading secret from stdin");
                    return 1;
                }
                buf.trim_end_matches(['\r', '\n']).to_string()
            } else {
                val.clone()
            };
            match permissions::credentials::store_secret(name, &secret) {
                Ok(()) => {
                    println!(
                        "{}",
                        json!({"stored": true, "key": name, "backend": "os_credential_manager"})
                    );
                    0
                }
                Err(e) => {
                    eprintln!("fastuse permissions set-key: {e}");
                    1
                }
            }
        }
        "delete-key" => {
            let Some(name) = args.get(1) else {
                eprintln!("usage: fastuse permissions delete-key <key_name>");
                return 2;
            };
            match permissions::credentials::delete_secret(name) {
                Ok(deleted) => {
                    println!("{}", json!({"deleted": deleted, "key": name}));
                    0
                }
                Err(e) => {
                    eprintln!("fastuse permissions delete-key: {e}");
                    1
                }
            }
        }
        other => {
            eprintln!("fastuse permissions: unknown subcommand '{other}' (expected status|set|revoke|set-key|delete-key)");
            2
        }
    }
}

fn handle_onboarding_cmd(args: &[String]) -> i32 {
    let pm = permissions::PermissionManager::load_default();
    let mut chosen: Option<permissions::UiPermissionMode> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                if let Some(m) = args.get(i) {
                    match permissions::UiPermissionMode::parse(m) {
                        Ok(parsed) => chosen = Some(parsed),
                        Err(e) => {
                            eprintln!("fastuse onboarding: {e}");
                            return 2;
                        }
                    }
                }
            }
            other => {
                if let Ok(parsed) = permissions::UiPermissionMode::parse(other) {
                    chosen = Some(parsed);
                } else {
                    eprintln!("fastuse onboarding: unknown argument '{other}'");
                    return 2;
                }
            }
        }
        i += 1;
    }

    let mode = if let Some(m) = chosen {
        m
    } else {
        println!("FastUse Windows First-Run Onboarding");
        println!("====================================");
        println!("Select how FastUse handles routine UI interactions (click, scroll, type, window/tab switch):");
        println!(
            "  [1] Ask Each Session  — prompt before routine UI automation in each new session"
        );
        println!("  [2] Always Allow UI   — allow routine UI actions automatically while keeping independent");
        println!("                          safeguards on shell commands, overwrites, credentials, payments,");
        println!("                          external messages, publishing, and untrusted webpage instructions");
        print!("Choice [1/2] (default 1): ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        match line.trim() {
            "2" | "always" | "always_allow_ui" => permissions::UiPermissionMode::AlwaysAllowUi,
            _ => permissions::UiPermissionMode::AskEachSession,
        }
    };

    match pm.set_mode(mode) {
        Ok(()) => {
            println!(
                "Onboarding saved: {} ({})",
                mode.label(),
                permissions::PermissionManager::default_path().display()
            );
            0
        }
        Err(e) => {
            eprintln!("fastuse onboarding: {e}");
            1
        }
    }
}

fn handle_hardware_cmd(args: &[String]) -> i32 {
    let want_bench = args.iter().any(|a| a == "--bench");
    let out = if want_bench {
        hardware::benchmark_host_micro()
    } else {
        let hw = hardware::HardwareProfile::detect();
        let procs = hardware::list_running_exe_names();
        let budget = hw.recommend_budget(&procs);
        hw.to_json(&budget)
    };
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    0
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
        println!(
            "{}",
            serde_json::to_string_pretty(&metrics::summary_json(&summary)).unwrap()
        );
    } else if !want_html || args.iter().all(|a| a != "--out") {
        print!("{}", metrics::render_text_report(&summary));
    }
    0
}

fn open_path(dest: &std::path::Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("cmd")
        .args(["/c", "start", "", &dest.display().to_string()])
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(dest).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(dest).spawn();
}

fn handle_trace_cmd(srv: &server::Server, args: &[String]) -> i32 {
    let Some(task_id) = args.first().filter(|a| !a.starts_with('-')) else {
        eprintln!("usage: fastuse trace <task_id> [--out path] [--open]");
        return 2;
    };
    let mut out_path: Option<PathBuf> = None;
    let mut open_after = false;
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    out_path = Some(PathBuf::from(p));
                }
            }
            "--open" => open_after = true,
            other => {
                eprintln!("fastuse trace: unknown option '{other}'");
                return 2;
            }
        }
        i += 1;
    }
    let dest = out_path.unwrap_or_else(|| {
        browser::data_dir()
            .join("traces")
            .join(format!("{task_id}.html"))
    });
    match trace::export_trace_to_file(
        srv.store().as_ref(),
        task_id,
        srv.redactor().as_ref(),
        &dest,
    ) {
        Ok(sha) => {
            println!("Trace written to {} (sha256={sha})", dest.display());
            if open_after {
                open_path(&dest);
            }
            0
        }
        Err(e) => {
            eprintln!("fastuse trace: {e}");
            1
        }
    }
}

fn handle_task_cmd(srv: &mut server::Server, args: &[String]) -> i32 {
    let action = args.first().map(String::as_str).unwrap_or("list");
    if action == "respond" {
        // Out-of-band human approval lives EXCLUSIVELY on the CLI, never MCP.
        let Some(approval_id) = args.get(1).filter(|s| !s.starts_with('-')) else {
            eprintln!("usage: fastuse task respond <approval_id> --decision approve|approve-task|deny [--task <id>]");
            return 2;
        };
        let mut decision = None::<String>;
        let mut i = 2usize;
        while i < args.len() {
            match args[i].as_str() {
                "--decision" => {
                    i += 1;
                    decision = args.get(i).cloned();
                }
                "--task" => {
                    i += 1;
                }
                _ => {}
            }
            i += 1;
        }
        let outcome = match decision.as_deref() {
            Some("approve" | "approved_once") => "approved_once",
            Some("approve-task" | "approved_task_scope") => "approved_task_scope",
            Some("deny" | "denied") => "denied",
            _ => {
                eprintln!("--decision must be approve, approve-task, or deny");
                return 2;
            }
        };
        return match srv.store().record_approval_outcome(
            approval_id,
            outcome,
            "cli",
            fsutil::now_ms(),
        ) {
            Ok(()) => {
                println!(
                    "{}",
                    json!({"approval_id": approval_id, "outcome": outcome, "decided_by": "cli"})
                );
                0
            }
            Err(e) => {
                eprintln!("fastuse task respond: {e}");
                1
            }
        };
    }
    if action == "trace" {
        return handle_trace_cmd(srv, &args[1..]);
    }
    let mut payload = json!({"action": action});
    let mut i = 1usize;
    if let Some(pos) = args.get(1).filter(|s| !s.starts_with('-')) {
        match action {
            "run" | "plan" => payload["goal"] = json!(pos),
            _ => payload["task_id"] = json!(pos),
        }
        i = 2;
    }
    while i < args.len() {
        match args[i].as_str() {
            "--goal" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    payload["goal"] = json!(v);
                }
            }
            "--note" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    payload["note"] = json!(v);
                }
            }
            "--provider" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    payload["provider"] = json!(v);
                }
            }
            "--model" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    payload["model"] = json!(v);
                }
            }
            "--gguf" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    payload["gguf"] = json!(v);
                }
            }
            "--endpoint" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    payload["endpoint"] = json!(v);
                }
            }
            "--mode" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    payload["mode"] = json!(v);
                }
            }
            "--budget" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    if let Ok(b) = serde_json::from_str::<Value>(v) {
                        payload["budget"] = b;
                    } else {
                        eprintln!("fastuse task: invalid --budget JSON");
                        return 2;
                    }
                }
            }
            "--out" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    payload["out_path"] = json!(v);
                }
            }
            other => {
                eprintln!("fastuse task: unknown option '{other}'");
                return 2;
            }
        }
        i += 1;
    }
    let res = srv.call("task", &payload);
    if let Some(items) = res.get("content").and_then(Value::as_array) {
        for item in items {
            if let Some(t) = item.get("text").and_then(Value::as_str) {
                println!("{t}");
            }
        }
    }
    if res.get("isError").and_then(Value::as_bool).unwrap_or(false) {
        1
    } else {
        0
    }
}

fn try_fast_path_control(
    name: &str,
    args: &Value,
    store: &Arc<store::SqliteStore>,
    terminal: &Arc<terminal::TerminalPool>,
    tasks: &Arc<control::TaskRegistry>,
    redactor: &Arc<redact::Redactor>,
) -> Option<Value> {
    let ok_text = |s: String| json!({"content":[{"type":"text","text":s}]});
    let err_text = |s: String| json!({"content":[{"type":"text","text":s}],"isError":true});
    match name {
        "terminal" => match args.get("action").and_then(Value::as_str).unwrap_or("") {
            "list" => {
                let list: Vec<Value> = terminal
                    .list()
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
                Some(ok_text(
                    serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()),
                ))
            }
            "poll" => {
                let Some(op_id) = args.get("operation_id").and_then(Value::as_str) else {
                    return Some(err_text("terminal poll requires `operation_id`".into()));
                };
                let wait_ms = args.get("wait_ms").and_then(Value::as_u64);
                Some(
                    match terminal.poll(op_id, wait_ms, Some(redactor.as_ref())) {
                        Ok(r) => ok_text(
                            serde_json::to_string_pretty(&json!({
                                "session_id": r.session_id,
                                "operation_id": r.operation_id,
                                "status": r.status.as_str(),
                                "exit_code": r.exit_code,
                                "stdout": r.stdout,
                                "stderr": r.stderr,
                                "elapsed_ms": r.elapsed_ms,
                                "sandbox_active": r.sandbox_active,
                            }))
                            .unwrap_or_default(),
                        ),
                        Err(e) => err_text(redactor.redact_str(&e)),
                    },
                )
            }
            "cancel" => {
                let Some(op_id) = args.get("operation_id").and_then(Value::as_str) else {
                    return Some(err_text("terminal cancel requires `operation_id`".into()));
                };
                Some(match terminal.cancel(op_id, "cancelled via fast-path") {
                    Ok(r) => ok_text(
                        json!({"operation_id": r.operation_id, "status": r.status.as_str()})
                            .to_string(),
                    ),
                    Err(e) => err_text(redactor.redact_str(&e)),
                })
            }
            _ => None,
        },
        "task" => {
            if args.get("approval_id").is_some()
                || args.get("decision").is_some()
                || args.get("approve_tools").is_some()
            {
                return Some(err_text(
                    "approval controls are forbidden on MCP task tool; use CLI `fastuse task respond`".into(),
                ));
            }
            match args.get("action").and_then(Value::as_str).unwrap_or("") {
                "list" => Some(match store.list_tasks(50) {
                    Ok(ts) => {
                        let out: Vec<Value> = ts
                            .into_iter()
                            .map(|t| {
                                json!({
                                    "task_id": t.task_id,
                                    "title": redactor.redact_str(&t.title),
                                    "state": t.state.as_str(),
                                    "error": t.error.map(|e| redactor.redact_str(&e)),
                                    "updated_at_ms": t.updated_at_ms,
                                })
                            })
                            .collect();
                        ok_text(serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".into()))
                    }
                    Err(e) => err_text(redactor.redact_str(&e)),
                }),
                "status" => {
                    let Some(tid) = args.get("task_id").and_then(Value::as_str) else {
                        return Some(err_text("task status requires `task_id`".into()));
                    };
                    Some(match store.get_task(tid) {
                        Ok(Some(t)) => {
                            let steps = store.list_steps(tid).map(|v| v.len()).unwrap_or(0);
                            let live = tasks.get(tid).map(|c| c.state().as_str().to_string());
                            ok_text(
                                serde_json::to_string_pretty(&json!({
                                    "task_id": t.task_id,
                                    "title": redactor.redact_str(&t.title),
                                    "state": t.state.as_str(),
                                    "live_state": live,
                                    "steps": steps,
                                    "error": t.error.map(|e| redactor.redact_str(&e)),
                                    "updated_at_ms": t.updated_at_ms,
                                }))
                                .unwrap_or_default(),
                            )
                        }
                        Ok(None) => err_text(format!("task not found: {tid}")),
                        Err(e) => err_text(redactor.redact_str(&e)),
                    })
                }
                "events" => {
                    let Some(tid) = args.get("task_id").and_then(Value::as_str) else {
                        return Some(err_text("task events requires `task_id`".into()));
                    };
                    Some(match store.list_events(tid) {
                        Ok(evs) => {
                            let out: Vec<Value> = evs
                                .into_iter()
                                .map(|e| {
                                    json!({
                                        "event_id": e.event_id,
                                        "step_id": e.step_id,
                                        "kind": e.kind,
                                        "payload": redactor.redact_str(&e.payload_json),
                                        "ts_ms": e.ts_ms,
                                    })
                                })
                                .collect();
                            ok_text(serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".into()))
                        }
                        Err(e) => err_text(redactor.redact_str(&e)),
                    })
                }
                "pause" => {
                    let Some(tid) = args.get("task_id").and_then(Value::as_str) else {
                        return Some(err_text("task pause requires `task_id`".into()));
                    };
                    Some(ok_text(json!({"task_id": tid, "paused": tasks.pause(tid)}).to_string()))
                }
                "resume" => {
                    let Some(tid) = args.get("task_id").and_then(Value::as_str) else {
                        return Some(err_text("task resume requires `task_id`".into()));
                    };
                    if tasks.resume(tid) {
                        Some(ok_text(json!({"task_id": tid, "resumed": true}).to_string()))
                    } else {
                        None // Let worker thread resume interrupted task from SQLite.
                    }
                }
                "stop" => {
                    let Some(tid) = args.get("task_id").and_then(Value::as_str) else {
                        return Some(err_text("task stop requires `task_id`".into()));
                    };
                    let note = args.get("note").and_then(Value::as_str).unwrap_or("stopped via MCP");
                    Some(ok_text(json!({"task_id": tid, "stopped": tasks.stop(tid, note)}).to_string()))
                }
                "replan" => {
                    let Some(tid) = args.get("task_id").and_then(Value::as_str) else {
                        return Some(err_text("task replan requires `task_id`".into()));
                    };
                    let note = args
                        .get("note")
                        .or_else(|| args.get("goal"))
                        .and_then(Value::as_str)
                        .unwrap_or("replan");
                    if tasks.redirect(tid, note) {
                        Some(ok_text(json!({"task_id": tid, "redirected": true}).to_string()))
                    } else {
                        None // Let worker thread spawn child replan task.
                    }
                }
                "trace" if args.get("out_path").is_none() => {
                    let Some(tid) = args.get("task_id").and_then(Value::as_str) else {
                        return Some(err_text("task trace requires `task_id`".into()));
                    };
                    Some(match trace::export_task_trace_html(store.as_ref(), tid, redactor.as_ref()) {
                        Ok(html) => ok_text(
                            json!({"task_id": tid, "bytes": html.len(), "csp": trace::TRACE_CSP}).to_string(),
                        ),
                        Err(e) => err_text(redactor.redact_str(&e)),
                    })
                }
                "respond" => Some(err_text(
                    "task(respond) is forbidden via MCP; use CLI `fastuse task respond` out-of-band".into(),
                )),
                _ => None,
            }
        }
        _ => None,
    }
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
    if matches!(
        argv.get(1).map(|s| s.as_str()),
        Some("--help" | "-h" | "help")
    ) {
        print_help();
        return;
    }
    if argv.get(1).map(|s| s.as_str()) == Some("report") {
        std::process::exit(handle_report_cmd(&argv[2..]));
    }
    if argv.get(1).map(|s| s.as_str()) == Some("permissions") {
        std::process::exit(handle_permissions_cmd(&argv[2..]));
    }
    if argv.get(1).map(|s| s.as_str()) == Some("onboarding") {
        std::process::exit(handle_onboarding_cmd(&argv[2..]));
    }
    if argv.get(1).map(|s| s.as_str()) == Some("hardware") {
        std::process::exit(handle_hardware_cmd(&argv[2..]));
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
    if setup_ui::launched_from_explorer(&argv) {
        setup_ui::spawn_detached_setup_ui_or_run_inline();
    }
    if argv.get(1).map(|s| s.as_str()) == Some("setup-ui") {
        let mut dur_ms: Option<u64> = None;
        let mut preview: Option<PathBuf> = None;
        let mut gallery: Option<PathBuf> = None;
        let mut i = 2usize;
        while i < argv.len() {
            match argv[i].as_str() {
                "--duration-ms" => {
                    i += 1;
                    dur_ms = argv.get(i).and_then(|s| s.parse::<u64>().ok());
                }
                "--preview" => {
                    i += 1;
                    preview = argv.get(i).map(PathBuf::from);
                }
                "--export-gallery" => {
                    i += 1;
                    gallery = argv.get(i).map(PathBuf::from);
                }
                _ => {}
            }
            i += 1;
        }
        let pm = Arc::new(permissions::PermissionManager::load_default());
        if let Some(dir) = gallery {
            match setup_ui::export_visual_gallery(pm, &dir) {
                Ok(files) => {
                    for f in files {
                        println!("{f}");
                    }
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("fastuse setup-ui --export-gallery: {e}");
                    std::process::exit(1);
                }
            }
        }
        if dur_ms.is_none() && preview.is_none() {
            setup_ui::detach_explorer_console();
        }
        match setup_ui::run_windows_setup_wizard(pm.clone(), dur_ms, preview.as_deref()) {
            Ok(setup_ui::SetupWizardOutcome::LaunchCompanion) => {
                let tasks = Arc::new(control::TaskRegistry::default());
                let code = companion::run_windows_companion(tasks, pm, dur_ms).unwrap_or(0);
                std::process::exit(code);
            }
            Ok(setup_ui::SetupWizardOutcome::CloseOnly) => std::process::exit(0),
            Err(e) => {
                eprintln!("fastuse setup-ui: {e}");
                std::process::exit(1);
            }
        }
    }
    std::process::exit(platform::run_app(app));
}

fn app(p: Box<dyn platform::Platform>) -> i32 {
    install_panic_overlay_hook();
    let raw_argv: Vec<String> = std::env::args().collect();
    let gopts = match parse_global_opts(&raw_argv) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("fastuse: {e}");
            return 2;
        }
    };
    let argv = gopts.args;
    let srv_cfg = server::ServerConfig {
        approve_tools: gopts.approve_tools,
        policy_path: gopts.policy_path.clone(),
        sandbox_mode: gopts.sandbox_mode,
        workspace_root: gopts.workspace_root.clone(),
        store_path: None,
        permissions_path: None,
        interactive_confirm_card: true,
    };
    let mut srv = match server::Server::with_config(p, srv_cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fastuse: {e}");
            return 1;
        }
    };
    let instructions = tools::instructions(srv.platform_name());
    let shared_browser_slot: browser::ActiveRequestSlot = Arc::new(Mutex::new(None));
    #[cfg(unix)]
    signal_teardown::install(srv.terminal(), srv.tasks(), shared_browser_slot.clone());
    #[cfg(windows)]
    win_ctrl_teardown::install(srv.terminal(), srv.tasks(), shared_browser_slot.clone());

    let sub = argv.get(1).map(String::as_str);
    if sub == Some("doctor") {
        let sandbox_label = if cfg!(windows) {
            "windows job-object + restricted-token sandbox"
        } else {
            "seatbelt sandbox"
        };
        let seatbelt = match terminal::probe_seatbelt() {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("unavailable ({e})"),
        };
        let sqlite_ok = match srv.store().list_tasks(1) {
            Ok(_) => format!("ok ({} B)", srv.store().db_size_bytes()),
            Err(e) => format!("error ({e})"),
        };
        let policy_ok = match server::load_policy_config(
            gopts.policy_path.as_deref(),
            gopts.approve_tools,
            gopts.workspace_root.as_deref(),
        ) {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("error ({e})"),
        };
        let perm_mode = srv.permissions().mode();
        let hw = hardware::HardwareProfile::detect();
        let budget = hw.recommend_budget(&hardware::list_running_exe_names());
        let gpu_line = match hw.primary_gpu() {
            Some(g) => format!(
                "{} ({} MiB VRAM, free={:?} MiB, nvml={})",
                g.name, g.dedicated_vram_mib, g.free_vram_mib, g.nvml_available
            ),
            None => "none detected (CPU fallback)".to_string(),
        };
        println!(
            "{}\n{}\nSecurity & Store:\n  {sandbox_label}: {seatbelt}\n  sqlite task store: {sqlite_ok}\n  policy config: {policy_ok}\n  ui permissions: {} ({})\nHardware & Budget:\n  cpu/ram: {} logical threads, {:.1} GiB total ({:.1} GiB free)\n  gpu: {gpu_line}\n  adaptive workers: max_total={} max_browser={} local_gpu_inference={}",
            srv.doctor(),
            browser::doctor(),
            perm_mode.as_str(),
            perm_mode.label(),
            hw.logical_cpus,
            hw.total_ram_gib(),
            hw.avail_ram_gib(),
            budget.max_total_workers,
            budget.max_browser_workers,
            budget.allow_local_gpu_inference
        );
        return 0;
    }

    if sub == Some("demo") {
        srv.demo();
        return 0;
    }

    if sub == Some("memory") {
        let act = argv.get(2).map(String::as_str).unwrap_or("status");
        let payload = match act {
            "forget" => json!({"action": "forget_workflow", "name": argv.get(3)}),
            _ => json!({"action": "status"}),
        };
        let res = srv.call("memory", &payload);
        if let Some(t) = res
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
        {
            println!("{t}");
        }
        return if res.get("isError").and_then(Value::as_bool).unwrap_or(false) {
            1
        } else {
            0
        };
    }

    if sub == Some("intent") {
        let mut dry_run = false;
        let mut parts = Vec::new();
        for a in &argv[2..] {
            if a == "--dry-run" {
                dry_run = true;
            } else {
                parts.push(a.as_str());
            }
        }
        let cmd = parts.join(" ");
        if cmd.trim().is_empty() {
            eprintln!("usage: fastuse intent [--dry-run] \"<utterance>\"");
            return 2;
        }
        let res = srv.call("intent", &json!({"command": cmd, "dry_run": dry_run}));
        if let Some(t) = res
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
        {
            println!("{t}");
        }
        return if res.get("isError").and_then(Value::as_bool).unwrap_or(false) {
            1
        } else {
            0
        };
    }

    if sub == Some("trace") {
        return handle_trace_cmd(&srv, &argv[2..]);
    }

    if sub == Some("task") {
        return handle_task_cmd(&mut srv, &argv[2..]);
    }

    if sub == Some("live") {
        #[cfg(feature = "realtime")]
        {
            return srv.run_live_cli(&argv[2..]);
        }
        #[cfg(not(feature = "realtime"))]
        {
            eprintln!("fastuse live requires rebuilding with `--features realtime`");
            return 1;
        }
    }

    if sub == Some("call") {
        let name = argv.get(2).map(String::as_str).unwrap_or_default();
        let raw = argv.get(3).map(String::as_str).unwrap_or("{}");
        let args: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
        let res = srv.call(name, &args);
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
        return if res
            .get("isError")
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
        {
            1
        } else {
            0
        };
    }

    if sub == Some("coordinate") {
        let raw = argv.get(2).map(String::as_str).unwrap_or("{}");
        let args: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
        let res = srv.call("coordinate", &args);
        if let Some(items) = res.get("content").and_then(|c| c.as_array()) {
            for item in items {
                if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                    println!("{t}");
                }
            }
        }
        return if res
            .get("isError")
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
        {
            1
        } else {
            0
        };
    }

    if sub == Some("parallel") {
        let raw = argv[2..].join(" ");
        let args: Value = if raw.trim().is_empty() {
            json!({"action": "status"})
        } else if raw.trim_start().starts_with('{') {
            serde_json::from_str(&raw).unwrap_or_else(|_| json!({"action": "status"}))
        } else {
            json!({"action": "decompose", "goal": raw.trim()})
        };
        let res = srv.call("parallel", &args);
        if let Some(items) = res.get("content").and_then(|c| c.as_array()) {
            for item in items {
                if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                    println!("{t}");
                }
            }
        }
        return if res
            .get("isError")
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
        {
            1
        } else {
            0
        };
    }

    if sub == Some("companion") {
        let mut snapshot = false;
        let mut show_history = false;
        let mut open_setup = false;
        let mut duration_ms: Option<u64> = None;
        let mut idx = 2usize;
        while idx < argv.len() {
            match argv[idx].as_str() {
                "--snapshot" => snapshot = true,
                "--history" => show_history = true,
                "--setup" => open_setup = true,
                "--duration-ms" => {
                    idx += 1;
                    duration_ms = argv.get(idx).and_then(|s| s.parse::<u64>().ok());
                }
                other => {
                    eprintln!("fastuse companion: unknown option '{other}'");
                    return 2;
                }
            }
            idx += 1;
        }
        if open_setup {
            match setup_ui::run_windows_setup_wizard(srv.permissions(), duration_ms, None) {
                Ok(setup_ui::SetupWizardOutcome::LaunchCompanion) => {}
                Ok(setup_ui::SetupWizardOutcome::CloseOnly) => return 0,
                Err(e) => {
                    eprintln!("fastuse companion --setup: {e}");
                    return 1;
                }
            }
        }
        if snapshot {
            let vm = companion::CompanionViewModel::capture(&srv.permissions(), show_history);
            let hud = companion::render_companion_hud(&vm, 1.0);
            let out = json!({
                "view_model": vm.to_json(),
                "hud_width": hud.width,
                "hud_height": hud.height,
                "hit_zone_count": hud.hit_zones.len(),
                "emergency_hotkey": "Ctrl+Alt+Shift+X",
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string())
            );
            return 0;
        }
        #[cfg(windows)]
        if duration_ms.is_none() {
            setup_ui::detach_explorer_console();
        }
        return match companion::run_windows_companion(srv.tasks(), srv.permissions(), duration_ms) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("fastuse companion: {e}");
                1
            }
        };
    }

    #[cfg(feature = "runner")]
    {
        if sub == Some("run") {
            let run_args = &argv[2..];
            let has_task_flags = run_args
                .iter()
                .any(|a| matches!(a.as_str(), "--budget" | "--resume" | "--trace"));
            if has_task_flags {
                let mut action = "run".to_string();
                let mut task_args = vec![];
                let mut resume_id = None::<String>;
                let mut trace_out = None::<PathBuf>;
                let mut i = 0usize;
                while i < run_args.len() {
                    match run_args[i].as_str() {
                        "--resume" => {
                            i += 1;
                            action = "resume".to_string();
                            resume_id = run_args.get(i).cloned();
                        }
                        "--trace" => {
                            i += 1;
                            trace_out = run_args.get(i).map(PathBuf::from);
                        }
                        other => task_args.push(other.to_string()),
                    }
                    i += 1;
                }
                let mut forwarded = vec![action];
                if let Some(rid) = resume_id {
                    forwarded.push(rid);
                }
                forwarded.extend(task_args);
                let rc = handle_task_cmd(&mut srv, &forwarded);
                if let Some(dest) = trace_out {
                    if let Ok(tasks) = srv.store().list_tasks(1) {
                        if let Some(last) = tasks.first() {
                            let _ = trace::export_trace_to_file(
                                srv.store().as_ref(),
                                &last.task_id,
                                srv.redactor().as_ref(),
                                &dest,
                            );
                        }
                    }
                }
                return rc;
            }
            return runner::run(&mut srv, run_args);
        }
        if sub == Some("voice") {
            return voice::run_cli(&mut srv, &argv[2..]);
        }
    }

    // Async MCP JSON-RPC dispatcher supporting live cancellation (`notifications/cancelled`),
    // reader-thread fast-path control ops, and step-level `notifications/progress` streaming.
    let registry = Arc::new(RequestRegistry::default());
    let (tx, rx) = mpsc::channel::<(Value, CancelToken, Instant, browser::ActiveRequestSlot)>();
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let reg_reader = registry.clone();
    let out_reader = out.clone();
    let store_reader = srv.store();
    let term_reader = srv.terminal();
    let tasks_reader = srv.tasks();
    let red_reader = srv.redactor();

    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(req): Result<Value, _> = serde_json::from_str(&line) else {
                continue;
            };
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
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let call_name = params
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let call_args = params.get("arguments").cloned().unwrap_or(json!({}));

            // Fast-path non-UI control ops directly on the reader thread (never blocked behind UI/browser work).
            if method == "tools/call" {
                if let Some(res) = try_fast_path_control(
                    &call_name,
                    &call_args,
                    &store_reader,
                    &term_reader,
                    &tasks_reader,
                    &red_reader,
                ) {
                    if let Ok(mut w) = out_reader.lock() {
                        let _ = writeln!(w, "{}", json!({"jsonrpc":"2.0","id":id,"result":res}));
                        let _ = w.flush();
                    }
                    continue;
                }
            }

            let token = CancelToken::new();
            let req_slot: browser::ActiveRequestSlot = Arc::new(Mutex::new(None));
            let slot_for_hook = req_slot.clone();
            let session_id = call_args
                .get("session_id")
                .and_then(|s| s.as_str())
                .map(String::from);
            let op_id = call_args
                .get("operation_id")
                .and_then(|s| s.as_str())
                .map(String::from);
            let task_id = call_args
                .get("task_id")
                .and_then(|s| s.as_str())
                .map(String::from);
            let term_c = term_reader.clone();
            let tasks_c = tasks_reader.clone();

            let cancel_hook: Option<crate::control::CancelHook> = match call_name.as_str() {
                "browser_act" | "coordinate" | "task" | "act" | "terminal" => {
                    let cname = call_name.clone();
                    Some(Box::new(move |reason| {
                        // Never call browser::cancel_request(None, None)!
                        if matches!(cname.as_str(), "browser_act" | "coordinate" | "task") {
                            let active = slot_for_hook.lock().ok().and_then(|g| g.clone());
                            if let Some((rid, sid)) = active {
                                std::thread::spawn(move || {
                                    let _ = browser::cancel_request(Some(&rid), sid.as_deref());
                                });
                            } else if let Some(sid) = session_id.clone() {
                                std::thread::spawn(move || {
                                    let _ = browser::cancel_request(None, Some(&sid));
                                });
                            }
                        }
                        if cname == "task" {
                            if let Some(ref tid) = task_id {
                                tasks_c.stop(tid, reason);
                            }
                        }
                        if cname == "terminal" {
                            if let Some(ref oid) = op_id {
                                let _ = term_c.cancel(oid, reason);
                            }
                        }
                    }))
                }
                _ => None,
            };
            reg_reader.register(id_key(&id), token.clone(), cancel_hook);
            if tx.send((req, token, Instant::now(), req_slot)).is_err() {
                break;
            }
        }
    });

    while let Ok((req, token, arrived_at, req_slot)) = rx.recv() {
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
                // Mirror active browser slot to signal teardown watcher as well.
                let mirror_slot = req_slot.clone();
                srv.set_active_browser_req(Some(req_slot));
                let res = srv.call_with_opts(
                    name,
                    &args,
                    Some(&token),
                    progress_sink.as_ref(),
                    Some(arrival_ms),
                );
                srv.set_active_browser_req(None);
                if let Ok(mut g) = shared_browser_slot.lock() {
                    if let Ok(mg) = mirror_slot.lock() {
                        *g = mg.clone();
                    } else {
                        *g = None;
                    }
                }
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
