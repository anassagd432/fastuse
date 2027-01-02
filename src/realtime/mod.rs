//! Live duplex voice + adaptive vision/semantic streaming companion (`realtime` feature).
//!
//! Reuses Wave 1 contracts directly:
//! - `crate::policy::{ApprovalBroker, ApprovalOutcome, ApprovalRequest, Decision, PolicyEngine, RiskClass}`
//! - `crate::redact::Redactor`
//! - `crate::control::{CancelToken, RequestRegistry, TaskControl}`
//! - `crate::overlay::{ConfirmCardDecision, ConfirmCardSpec, GuideCue, ...}`
//! - `crate::store::TaskStore`

pub mod audio;
pub mod dsp;
pub mod gemini;
pub mod local;
pub mod openai;
pub mod provider;
pub mod stream;
pub mod turn;
#[cfg(windows)]
mod windows;
pub mod ws;
#[cfg(windows)]
use crate::platform::win::capsule::voice;

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::control::{CancelToken, RequestRegistry, TaskControl};
use crate::fsutil;
use crate::overlay::{self, ConfirmCardDecision, ConfirmCardSpec, GuideCue};
use crate::policy::{
    ApprovalBroker, ApprovalOutcome, ApprovalRequest, Decision, PolicyEngine, RiskClass,
};
use crate::redact::Redactor;
use crate::store::{ApprovalRecord, TaskRecord, TaskState, TaskStore};
use crate::voice::{ProviderTranscriber, SttProvider};

use audio::{AudioDuplex, MockAudioDuplex, Vad, VadEvent};
use gemini::{GeminiLiveConfig, GeminiLiveProvider, DEFAULT_GEMINI_LIVE_MODEL};
use local::LocalFallbackProvider;
use openai::{OpenAiRealtimeConfig, OpenAiRealtimeProvider, DEFAULT_OPENAI_REALTIME_MODEL};
use provider::{ProviderEvent, RealtimeProvider, RealtimeToolDecl};
use stream::HybridStreamer;
use turn::{BargeInHooks, TurnEpoch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionMode {
    Guide,
    Takeover,
    Paused,
}

impl SessionMode {
    pub fn label(&self) -> &'static str {
        match self {
            SessionMode::Guide => "GUIDE",
            SessionMode::Takeover => "TAKEOVER",
            SessionMode::Paused => "PAUSED",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            SessionMode::Guide => SessionMode::Takeover,
            SessionMode::Takeover | SessionMode::Paused => SessionMode::Guide,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LiveConfig {
    pub provider: String, // auto | openai | gemini | local
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub mode: SessionMode,
    pub voice: Option<String>,
    pub stt_provider: Option<String>,
    pub stt_model: Option<String>,
    pub stt_endpoint: Option<String>,
    pub stt_cmd: Option<String>,
    pub system_instructions: Option<String>,
    pub ptt_mode: bool,
    pub visual_fallback: bool,
    pub mock_audio: bool,
    pub max_duration: Option<Duration>,
}

impl Default for LiveConfig {
    fn default() -> Self {
        Self {
            provider: "auto".into(),
            model: None,
            endpoint: None,
            mode: SessionMode::Guide,
            voice: None,
            stt_provider: None,
            stt_model: None,
            stt_endpoint: None,
            stt_cmd: None,
            system_instructions: None,
            ptt_mode: false,
            visual_fallback: true,
            mock_audio: false,
            max_duration: None,
        }
    }
}

/// Shared Wave 1 dependency bundle injected into live sessions.
#[derive(Clone)]
pub struct LiveDeps {
    pub store: Arc<dyn TaskStore>,
    pub policy: Arc<PolicyEngine>,
    pub broker: Arc<dyn ApprovalBroker>,
    pub redactor: Arc<Redactor>,
    pub task_ctrl: Arc<TaskControl>,
    pub req_reg: Arc<RequestRegistry>,
}

pub type TreeReaderFn = Box<dyn FnMut() -> Result<String, String> + Send>;
pub type FrameCaptureFn =
    Box<dyn FnMut() -> Result<Option<(Vec<u8>, usize, usize)>, String> + Send>;
pub type ToolDispatchFn =
    Box<dyn FnMut(&str, &Value, SessionMode, u64, &CancelToken) -> Result<Value, String> + Send>;

/// Host callbacks decoupling `realtime` from `server::Server`.
pub struct LiveHostHooks {
    pub read_tree: TreeReaderFn,
    pub capture_frame: FrameCaptureFn,
    pub dispatch_tool: ToolDispatchFn,
    pub tool_decls: Vec<RealtimeToolDecl>,
    pub show_guide: Box<dyn FnMut(Vec<GuideCue>) + Send>,
    pub clear_guide: Box<dyn FnMut() + Send>,
}

impl LiveHostHooks {
    #[allow(dead_code)]
    pub fn noop() -> Self {
        Self {
            read_tree: Box::new(|| Ok(String::new())),
            capture_frame: Box::new(|| Ok(None)),
            dispatch_tool: Box::new(|name, _, _, _, _| {
                Err(format!("no live host attached to dispatch tool '{name}'"))
            }),
            tool_decls: Vec::new(),
            show_guide: Box::new(overlay::set_guide),
            clear_guide: Box::new(|| overlay::set_guide(Vec::new())),
        }
    }
}

/// Format a compact single-line ANSI companion status bar with redacted transcript preview.
pub fn format_status_bar(
    mode: SessionMode,
    provider_name: &str,
    state_label: &str,
    transcript: &str,
    redactor: &Redactor,
) -> String {
    let clean = redactor
        .redact_str(transcript)
        .replace(['\r', '\n', '\t'], " ");
    let preview: String = clean.chars().take(60).collect();
    format!(
        "\r\x1b[2K[{}] {} | {} | [t] toggle  [Esc/Ctrl-C] stop | {}",
        mode.label(),
        provider_name,
        state_label,
        preview
    )
}

fn render_status_bar(
    mode: SessionMode,
    provider_name: &str,
    state_label: &str,
    transcript: &str,
    redactor: &Redactor,
) {
    let line = format_status_bar(mode, provider_name, state_label, transcript, redactor);
    let mut err = std::io::stderr();
    let _ = write!(err, "{line}");
    let _ = err.flush();
}

/// Build the `ConfirmCardSpec` from an `ApprovalRequest`, visibly flagging `tainted_hint`.
pub fn build_confirm_card_spec(req: &ApprovalRequest, redactor: &Redactor) -> ConfirmCardSpec {
    let mut summary = redactor.redact_str(&req.summary);
    if req.tainted_hint {
        summary = format!("[UNTRUSTED CONTENT WARNING] {summary}");
    }
    let title = if req.is_overwrite {
        format!("Overwrite confirmation ({})", req.tool)
    } else if req.tainted_hint {
        format!("Warning: Untrusted context ({})", req.tool)
    } else {
        format!("Approve action ({})", req.tool)
    };
    ConfirmCardSpec {
        id: req.approval_id.clone(),
        title,
        action_summary: summary,
        risk: req.risk.as_str().to_string(),
        is_overwrite: req.is_overwrite,
        tainted_hint: req.tainted_hint,
        expires_ms: req.expires_at_ms,
    }
}

fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "list_windows"
            | "get_window_state"
            | "browser_list_tabs"
            | "browser_tabs"
            | "browser_state"
            | "browser_read"
            | "guide_show"
            | "guide_clear"
            | "models"
            | "doctor"
    )
}

fn resolve_provider(
    cfg: &LiveConfig,
    deps: &LiveDeps,
    tools: Vec<RealtimeToolDecl>,
) -> Result<Box<dyn RealtimeProvider>, String> {
    let instructions = cfg.system_instructions.clone().unwrap_or_else(|| {
        "You are FastUse live voice companion. Be concise and interruptible. \
             In Guide mode explain and highlight without clicking or typing."
            .into()
    });
    #[cfg(windows)]
    let instructions=format!("{instructions} Speak once, briefly. Never narrate a pending action. Prefix only requested written notes, steps, code and references with [note]. Use one fresh owned ID for close_tab. If ambiguous clarify once. Personal tabs require Review tabs in FastUse. Never switch, navigate or use keyboard shortcuts to close.");
    let choice = cfg.provider.trim().to_ascii_lowercase();
    match choice.as_str() {
        "openai" => {
            let key = std::env::var("OPENAI_API_KEY")
                .or_else(|_| std::env::var("FASTUSE_API_KEY"))
                .map_err(|_| "set OPENAI_API_KEY for --provider openai".to_string())?;
            let model = cfg
                .model
                .clone()
                .unwrap_or_else(|| DEFAULT_OPENAI_REALTIME_MODEL.into());
            let p = OpenAiRealtimeProvider::connect(OpenAiRealtimeConfig {
                api_key: key,
                model,
                base_url: cfg.endpoint.clone(),
                voice: cfg.voice.clone(),
                instructions,
                tools,
                redactor: (*deps.redactor).clone(),
            })?;
            Ok(Box::new(p))
        }
        "gemini" => {
            let key = std::env::var("GEMINI_API_KEY")
                .or_else(|_| std::env::var("GOOGLE_API_KEY"))
                .map_err(|_| {
                    "set GEMINI_API_KEY or GOOGLE_API_KEY for --provider gemini".to_string()
                })?;
            let model = cfg
                .model
                .clone()
                .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_MODEL.into());
            let p = GeminiLiveProvider::connect(GeminiLiveConfig {
                api_key: key,
                model,
                url: cfg.endpoint.clone(),
                instructions,
                tools,
                redactor: (*deps.redactor).clone(),
            })?;
            Ok(Box::new(p))
        }
        "local" => {
            let stt_name = cfg.stt_provider.as_deref().unwrap_or("whisper-cpp");
            let stt = SttProvider::parse(stt_name, cfg.stt_cmd.as_deref(), None)?;
            let tr = Arc::new(ProviderTranscriber {
                provider: stt,
                model: cfg.stt_model.clone(),
                endpoint: cfg.stt_endpoint.clone(),
            });
            let redactor = (*deps.redactor).clone();
            let p = LocalFallbackProvider::new(
                tr,
                Box::new(|text, ctx| {
                    if ctx.is_empty() {
                        Ok(format!("Heard: {text}"))
                    } else {
                        Ok(format!("Heard: {text} (context noted)"))
                    }
                }),
                redactor,
            );
            Ok(Box::new(p))
        }
        "auto" | "" => {
            if std::env::var("OPENAI_API_KEY")
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                let mut c = cfg.clone();
                c.provider = "openai".into();
                resolve_provider(&c, deps, tools)
            } else if std::env::var("GEMINI_API_KEY")
                .or_else(|_| std::env::var("GOOGLE_API_KEY"))
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                let mut c = cfg.clone();
                c.provider = "gemini".into();
                resolve_provider(&c, deps, tools)
            } else {
                let mut c = cfg.clone();
                c.provider = "local".into();
                resolve_provider(&c, deps, tools)
            }
        }
        other => Err(format!(
            "unknown live provider '{other}' (expected auto | openai | gemini | local)"
        )),
    }
}

fn default_audio(sample_rate: u32, mock_audio: bool) -> Result<Box<dyn AudioDuplex>, String> {
    if mock_audio {
        return Ok(Box::new(MockAudioDuplex::new(sample_rate)));
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(audio::mac_audio::MacAudioQueueDuplex::new(
            sample_rate,
        )))
    }
    #[cfg(windows)]
    {
        Ok(Box::new(audio::win_audio::WinWaveAudioDuplex::new(
            sample_rate,
        )))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = sample_rate;
        Err("no native duplex audio backend on this OS; pass --mock-audio".into())
    }
}

fn record_transcript_event(deps: &LiveDeps, task_id: &str, role: &str, text: &str, is_final: bool) {
    let clean = deps.redactor.redact_str(text);
    let payload = json!({
        "role": role,
        "text": clean,
        "final": is_final
    })
    .to_string();
    let _ = deps
        .store
        .append_event(task_id, None, "live_transcript", &payload, fsutil::now_ms());
}

fn authorize_tool_call(
    deps: &LiveDeps,
    turn: &TurnEpoch,
    task_id: &str,
    call_id: &str,
    name: &str,
    args: &Value,
    tainted_hint: bool,
) -> Result<(), String> {
    match deps.policy.evaluate(name, args, tainted_hint) {
        Decision::Allow => Ok(()),
        Decision::Deny(reason) => Err(deps.redactor.redact_str(&reason)),
        Decision::RequireApproval(risk) => {
            let summary = format!("{}({})", name, deps.redactor.redact_json(args));
            let is_overwrite = risk == RiskClass::Overwrite
                || args
                    .get("overwrite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                || args
                    .get("is_overwrite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            let req = deps.policy.build_approval_request(
                task_id,
                call_id,
                risk,
                name,
                &summary,
                args,
                is_overwrite,
                tainted_hint,
            );
            let _ = deps.store.insert_approval(&ApprovalRecord {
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

            // Show non-focus-stealing confirmation card (preserved across passive barge-in!).
            turn.set_pending_confirm_card(Some(req.approval_id.clone()));
            let spec = build_confirm_card_spec(&req, &deps.redactor);
            overlay::show_confirm_card(Some(spec));

            let outcome = if overlay::enabled() {
                wait_for_card_reply(&req.approval_id, req.expires_at_ms, &{
                    #[cfg(windows)]
                    {
                        turn.current_token()
                    }
                    #[cfg(not(windows))]
                    {
                        deps.task_ctrl.token()
                    }
                })
            } else {
                // Headless fallback: delegate to broker; broker must enforce overwrite rejection.
                let o = deps.broker.request_approval(&req);
                // Double-enforce invariant: overwrite is strictly card-click-only.
                if req.is_overwrite
                    && !matches!(
                        o,
                        ApprovalOutcome::Denied(_)
                            | ApprovalOutcome::TimedOut
                            | ApprovalOutcome::Cancelled
                    )
                {
                    ApprovalOutcome::Denied(
                        "overwrite requires interactive card-click approval".into(),
                    )
                } else {
                    o
                }
            };

            overlay::show_confirm_card(None);
            turn.set_pending_confirm_card(None);
            let decided_by = if overlay::enabled() {
                "confirm_card"
            } else {
                "broker"
            };
            let _ = deps.store.record_approval_outcome(
                &req.approval_id,
                outcome.as_str(),
                decided_by,
                fsutil::now_ms(),
            );
            PolicyEngine::enforce_outcome(&req, &outcome)
        }
    }
}

fn wait_for_card_reply(card_id: &str, expires_at_ms: u64, cancel: &CancelToken) -> ApprovalOutcome {
    loop {
        if cancel.is_cancelled() {
            return ApprovalOutcome::Cancelled;
        }
        if fsutil::now_ms() >= expires_at_ms {
            return ApprovalOutcome::TimedOut;
        }
        if let Some(reply) = overlay::poll_card_reply() {
            if reply.id == card_id {
                return match reply.decision {
                    ConfirmCardDecision::Approve => ApprovalOutcome::ApprovedOnce,
                    ConfirmCardDecision::Deny => {
                        ApprovalOutcome::Denied("denied via confirmation card".into())
                    }
                    ConfirmCardDecision::Expired => ApprovalOutcome::TimedOut,
                };
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Optional terminal raw-key listener (`t` toggles Guide/Takeover, `Esc`/`Ctrl-C` stops).
enum KeyCmd {
    ToggleMode,
    Stop,
}

#[cfg(unix)]
struct TermiosGuard {
    fd: i32,
    saved: [u8; 128],
    active: bool,
}

#[cfg(unix)]
impl TermiosGuard {
    fn enable() -> Option<Self> {
        extern "C" {
            fn isatty(fd: i32) -> i32;
            fn tcgetattr(fd: i32, termios_p: *mut u8) -> i32;
            fn tcsetattr(fd: i32, optional_actions: i32, termios_p: *const u8) -> i32;
        }
        unsafe {
            if isatty(0) != 1 {
                return None;
            }
            let mut saved = [0u8; 128];
            if tcgetattr(0, saved.as_mut_ptr()) != 0 {
                return None;
            }
            // Use `stty` or leave canonical off via minimal portable fallback.
            let mut raw = saved;
            // Clear ICANON/ECHO on macOS/Linux safely only via `stty -icanon -echo min 0 time 1`?
            // Better: keep TermiosGuard restoring `saved` on drop without assuming struct offsets!
            let _ = &mut raw;
            let status = std::process::Command::new("/bin/stty")
                .args(["-icanon", "-echo", "min", "0", "time", "1"])
                .stdin(std::process::Stdio::inherit())
                .status()
                .ok()?;
            if !status.success() {
                return None;
            }
            let _ = tcsetattr;
            Some(Self {
                fd: 0,
                saved,
                active: true,
            })
        }
    }
}

#[cfg(unix)]
impl Drop for TermiosGuard {
    fn drop(&mut self) {
        if self.active {
            extern "C" {
                fn tcsetattr(fd: i32, optional_actions: i32, termios_p: *const u8) -> i32;
            }
            unsafe {
                let _ = tcsetattr(self.fd, 0, self.saved.as_ptr());
            }
        }
    }
}

fn spawn_key_listener(stop_flag: Arc<AtomicBool>) -> std::sync::mpsc::Receiver<KeyCmd> {
    let (tx, rx) = std::sync::mpsc::channel();
    #[cfg(unix)]
    std::thread::spawn(move || {
        use std::io::Read;
        let Some(_guard) = TermiosGuard::enable() else {
            return;
        };
        let mut stdin = std::io::stdin();
        let mut byte = [0u8; 1];
        while !stop_flag.load(Ordering::Acquire) {
            match stdin.read(&mut byte) {
                Ok(1) => match byte[0] {
                    b't' | b'T' => {
                        let _ = tx.send(KeyCmd::ToggleMode);
                    }
                    0x1b | 0x03 => {
                        let _ = tx.send(KeyCmd::Stop);
                        break;
                    }
                    _ => {}
                },
                Ok(_) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
    });
    #[cfg(windows)]
    std::thread::spawn(move || {
        extern "C" {
            fn _kbhit() -> i32;
            fn _getch() -> i32;
        }
        while !stop_flag.load(Ordering::Acquire) {
            let hit = unsafe { _kbhit() != 0 };
            if hit {
                let ch = unsafe { _getch() };
                match ch {
                    0x74 | 0x54 => {
                        let _ = tx.send(KeyCmd::ToggleMode);
                    }
                    0x1b | 0x03 => {
                        let _ = tx.send(KeyCmd::Stop);
                        break;
                    }
                    _ => {}
                }
            } else {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    });
    #[cfg(not(any(unix, windows)))]
    let _ = stop_flag;
    rx
}

/// Run a full-duplex live session until stopped, closed, or `max_duration` elapses.
pub fn run_live_session(
    cfg: &LiveConfig,
    deps: &LiveDeps,
    mut hooks: LiveHostHooks,
    mut audio: Box<dyn AudioDuplex>,
    mut provider: Box<dyn RealtimeProvider>,
) -> Result<(), String> {
    let task_id = deps.task_ctrl.task_id().to_string();
    let now = fsutil::now_ms();
    let _ = deps.store.create_task(&TaskRecord {
        task_id: task_id.clone(),
        title: format!("live session ({})", provider.name()),
        state: TaskState::Running,
        pid: Some(std::process::id()),
        workspace_root: None,
        budget_json: None,
        error: None,
        created_at_ms: now,
        updated_at_ms: now,
    });

    let turn = TurnEpoch::new(deps.task_ctrl.clone(), deps.req_reg.clone());
    let mut streamer = HybridStreamer::new();
    let mut vad = Vad::new(audio.sample_rate());
    let mut mode = cfg.mode;
    let mut last_transcript = String::new();
    let mut last_context_poll = Instant::now() - Duration::from_secs(10);
    let started_at = Instant::now();
    let stop_keys = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    let key_rx = if voice::running() {
        std::sync::mpsc::channel().1
    } else {
        spawn_key_listener(stop_keys.clone())
    };
    #[cfg(not(windows))]
    let key_rx = spawn_key_listener(stop_keys.clone());
    let mut mic_buf = vec![0i16; (audio.sample_rate() as usize / 50).max(160)];

    #[cfg(windows)]
    if voice::cancelled() {
        return Ok(());
    }
    audio.start()?;
    #[cfg(windows)]
    let turn = Arc::new(turn);
    #[cfg(windows)]
    let (work, replies) = windows::worker(
        std::mem::replace(&mut hooks, LiveHostHooks::noop()),
        deps.clone(),
        turn.clone(),
    );
    #[cfg(windows)]
    let mut guard = windows::Guard::default();
    #[cfg(windows)]
    voice::ready();
    render_status_bar(mode, provider.name(), "listening", "", &deps.redactor);

    let session_res: Result<(), String> = (|| {
        loop {
            if deps.task_ctrl.token().is_cancelled() {
                break;
            }
            if let Some(max_d) = cfg.max_duration {
                if started_at.elapsed() >= max_d {
                    break;
                }
            }
            while let Ok(cmd) = key_rx.try_recv() {
                match cmd {
                    KeyCmd::ToggleMode => {
                        mode = mode.toggle();
                        render_status_bar(
                            mode,
                            provider.name(),
                            "mode toggled",
                            &last_transcript,
                            &deps.redactor,
                        );
                    }
                    KeyCmd::Stop => {
                        deps.task_ctrl.request_stop("user pressed Esc/Ctrl-C");
                    }
                }
            }
            if deps.task_ctrl.token().is_cancelled() {
                break;
            }

            #[cfg(windows)]
            {
                if voice::cancelled() {
                    deps.task_ctrl.request_stop("Stopped from FastUse");
                    break;
                }
                if voice::text_only() != guard.muted {
                    guard.muted = voice::text_only();
                    audio.flush_playback_immediate()?;
                }
                if let Some(text) = voice::typed() {
                    turn.current_token().cancel("New typed instruction");
                    turn.begin_turn();
                    audio.flush_playback_immediate()?;
                    guard.fresh();
                    provider.send_instruction(&text)?;
                }
                while let Ok(reply) = replies.try_recv() {
                    match reply {
                        windows::Reply::Context(tree, frame) => {
                            guard.context = false;
                            if guard.blocked || mode == SessionMode::Paused {
                                continue;
                            }
                            let frame = frame.as_ref().map(|(b, w, h)| (b.as_slice(), *w, *h));
                            if let Some(d) = streamer.next_delta(
                                &tree,
                                frame,
                                frame.is_some(),
                                Instant::now(),
                            )? {
                                let txt = d
                                    .tree_delta
                                    .as_deref()
                                    .map(|s| deps.redactor.redact_str(s))
                                    .unwrap_or_default();
                                provider.send_context_delta(&txt, d.image_jpeg.as_deref())?;
                            }
                        }
                        windows::Reply::Tool(epoch, id, name, result) => {
                            if !turn.should_dispatch_tool(epoch) || guard.blocked {
                                continue;
                            }
                            guard.busy = false;
                            let value = match result {
                                Ok(v) => deps.redactor.redact_json(&v),
                                Err(e) => json!({"error":deps.redactor.redact_str(&e)}),
                            };
                            if value.get("error").is_some()
                                || value["isError"] == true
                                || value["failed"] == true
                                || value["content"][0]["text"].as_str().is_some_and(|t| {
                                    t.contains("FAILED") || t.contains("Ambiguous close")
                                })
                            {
                                guard.blocked = true;
                                turn.current_token().cancel("Failed action");
                                audio.flush_playback_immediate()?;
                                voice::show(if name == "browser_act" {
                                    "Action stopped. Check tabs or dialogs, then give a new instruction."
                                } else {
                                    "Action stopped. Check permissions, then give a new instruction."
                                });
                                let _ = provider.cancel_response(
                                    turn.active_item_id().as_deref(),
                                    audio.played_ms(),
                                );
                                continue;
                            }
                            provider.send_tool_result(&id, &name, &value)?;
                        }
                    }
                }
            }

            // 1. Read mic audio -> local VAD barge-in -> send to provider (unless Paused).
            let n = audio.read_chunk(&mut mic_buf);
            if n > 0 && mode != SessionMode::Paused {
                let pcm = &mic_buf[..n];
                let sum_sq: f64 = pcm.iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum();
                let rms = (sum_sq / (pcm.len() as f64)).sqrt() as f32;
                crate::companion::set_voice_activity_level((rms * 4.5).clamp(0.0, 1.0));
                let playing = audio.is_playing();
                let v_evs = vad.process_samples(pcm, playing);
                #[cfg(windows)]
                let playing = playing || guard.busy || guard.blocked || guard.muted;
                if v_evs.contains(&VadEvent::SpeechStart) && playing {
                    let mut b_hooks = BargeInHooks {
                        stop_audio: &mut || {
                            let _ = audio.flush_playback_immediate();
                            audio.played_ms()
                        },
                        clear_guide: &mut || (hooks.clear_guide)(),
                        cancel_provider: &mut |item_id, played_ms| {
                            let _ = provider.cancel_response(item_id, played_ms);
                        },
                    };
                    #[cfg(windows)]
                    {
                        guard.speaking = true;
                        guard.busy = false;
                        crate::overlay::set_guide(Vec::new());
                    }
                    let report = turn.barge_in("local VAD barge-in", &mut b_hooks);
                    render_status_bar(
                        mode,
                        provider.name(),
                        &format!("barge-in {:.0}ms", report.total_ms),
                        &last_transcript,
                        &deps.redactor,
                    );
                }
                provider.send_audio(pcm)?;
            }

            // 2. Adaptive context delta stream (every ~500 ms; 0 tokens when AX/DOM tree unchanged).
            if mode != SessionMode::Paused
                && last_context_poll.elapsed() >= Duration::from_millis(500)
            {
                last_context_poll = Instant::now();
                #[cfg(windows)]
                if !guard.context && !guard.blocked && !guard.busy {
                    guard.context = work
                        .try_send(windows::Work::Context(cfg.visual_fallback))
                        .is_ok();
                }
                #[cfg(not(windows))]
                {
                    let tree = (hooks.read_tree)().unwrap_or_default();
                    let frame = if cfg.visual_fallback {
                        (hooks.capture_frame)().ok().flatten()
                    } else {
                        None
                    };
                    let frame_ref = frame.as_ref().map(|(b, w, h)| (b.as_slice(), *w, *h));
                    if let Some(delta) = streamer.next_delta(
                        &tree,
                        frame_ref,
                        cfg.visual_fallback && frame_ref.is_some(),
                        Instant::now(),
                    )? {
                        let clean_delta = delta
                            .tree_delta
                            .as_deref()
                            .map(|t| deps.redactor.redact_str(t))
                            .unwrap_or_default();
                        provider.send_context_delta(&clean_delta, delta.image_jpeg.as_deref())?;
                    }
                }
            }
            // 3. Poll provider events (short <=20 ms read timeout inside WsClient).
            let events = provider.poll_events(Duration::from_millis(20))?;
            for ev in events {
                match ev {
                    ProviderEvent::AudioOut { pcm, item_id, .. } => {
                        if let Some(id) = item_id {
                            turn.set_active_item_id(Some(id));
                        }
                        #[cfg(windows)]
                        if guard.quiet() {
                            continue;
                        }
                        audio.push_playback(&pcm);
                    }
                    ProviderEvent::TranscriptUser { text, is_final } => {
                        #[cfg(windows)]
                        if is_final
                            && !text.trim().is_empty()
                            && (guard.speaking || !guard.blocked && !guard.busy)
                        {
                            if guard.speaking {
                                turn.begin_turn();
                            }
                            guard.fresh();
                        }
                        let clean = deps.redactor.redact_str(&text);
                        last_transcript = clean.clone();
                        record_transcript_event(deps, &task_id, "user", &clean, is_final);
                        render_status_bar(mode, provider.name(), "user", &clean, &deps.redactor);
                    }
                    ProviderEvent::TranscriptAssistant {
                        text,
                        is_final,
                        item_id,
                    } => {
                        if let Some(id) = item_id {
                            turn.set_active_item_id(Some(id));
                        }
                        let clean = deps.redactor.redact_str(&text);
                        last_transcript = clean.clone();
                        #[cfg(windows)]
                        {
                            if let Some(msg) = guard.caption(&clean, is_final, voice::text_only()) {
                                voice::show(&msg)
                            }
                            if guard.quiet() {
                                let _ = audio.flush_playback_immediate();
                            }
                        }
                        record_transcript_event(deps, &task_id, "assistant", &clean, is_final);
                        render_status_bar(
                            mode,
                            provider.name(),
                            "assistant",
                            &clean,
                            &deps.redactor,
                        );
                    }
                    ProviderEvent::SpeechStarted => {
                        #[cfg(windows)]
                        {
                            guard.speaking = true;
                            guard.busy = false;
                            crate::overlay::set_guide(Vec::new());
                        }
                        let mut b_hooks = BargeInHooks {
                            stop_audio: &mut || {
                                let _ = audio.flush_playback_immediate();
                                audio.played_ms()
                            },
                            clear_guide: &mut || (hooks.clear_guide)(),
                            cancel_provider: &mut |item_id, played_ms| {
                                let _ = provider.cancel_response(item_id, played_ms);
                            },
                        };
                        let _ = turn.barge_in("provider speech_started", &mut b_hooks);
                    }
                    ProviderEvent::SpeechStopped => {}
                    ProviderEvent::ToolCancel { call_ids } => {
                        for cid in call_ids {
                            deps.req_reg
                                .cancel_by_id(&cid, "provider toolCallCancellation");
                            turn.mark_ambiguous_if_dispatched(&cid);
                        }
                    }
                    ProviderEvent::ToolCall {
                        call_id,
                        name,
                        args,
                    } => {
                        #[cfg(windows)]
                        if guard.blocked || guard.speaking || mode == SessionMode::Paused {
                            continue;
                        }
                        let epoch = turn.current_epoch();
                        if !turn.should_dispatch_tool(epoch) {
                            let _ = provider.send_tool_result(
                                &call_id,
                                &name,
                                &json!({"error": "dropped stale-epoch tool call"}),
                            );
                            continue;
                        }
                        let read_only = is_read_only_tool(&name);
                        if (mode == SessionMode::Guide
                            || cfg!(windows) && mode == SessionMode::Paused)
                            && !read_only
                        {
                            let _ = provider.send_tool_result(
                                &call_id,
                                &name,
                                &json!({"error": "Guide mode blocks mutating tools; press 't' to switch to Takeover"}),
                            );
                            continue;
                        }
                        #[cfg(windows)]
                        {
                            if !guard.accept(&name, &args) {
                                if !guard.blocked && !guard.busy && !guard.speaking {
                                    guard.blocked = true;
                                    audio.flush_playback_immediate()?;
                                    voice::show("Stopped a repeated or unsafe action. Check the target first.");
                                    let _ = provider.cancel_response(
                                        turn.active_item_id().as_deref(),
                                        audio.played_ms(),
                                    );
                                }
                                continue;
                            }
                            work.try_send(windows::Work::Call {
                                epoch,
                                id: call_id,
                                name,
                                args,
                                mode,
                            })
                            .map_err(|_| "Live worker unavailable".to_string())?;
                        }
                        #[cfg(not(windows))]
                        {
                            let tainted_hint = args
                                .get("tainted_hint")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if let Err(reason) = authorize_tool_call(
                                deps,
                                &turn,
                                &task_id,
                                &call_id,
                                &name,
                                &args,
                                tainted_hint,
                            ) {
                                let _ = provider.send_tool_result(
                                    &call_id,
                                    &name,
                                    &json!({"error": deps.redactor.redact_str(&reason)}),
                                );
                                continue;
                            }
                            let tok = turn.current_token();
                            if !turn.register_tool_request(
                                epoch,
                                call_id.clone(),
                                tok.clone(),
                                None,
                            ) {
                                continue;
                            }
                            turn.mark_dispatched(&call_id, epoch, &name, !read_only);
                            let res = if name == "guide_clear" {
                                (hooks.clear_guide)();
                                Ok(json!({"ok": true}))
                            } else if name == "guide_show" {
                                let cues = parse_guide_cues(&args, &deps.redactor);
                                (hooks.show_guide)(cues);
                                Ok(json!({"ok": true}))
                            } else {
                                (hooks.dispatch_tool)(&name, &args, mode, epoch, &tok)
                            };
                            turn.unregister_tool_request(&call_id);
                            let out_val = match res {
                                Ok(v) => {
                                    turn.mark_completed(&call_id);
                                    deps.redactor.redact_json(&v)
                                }
                                Err(e) => {
                                    if !read_only && tok.is_cancelled() {
                                        turn.mark_ambiguous_if_dispatched(&call_id);
                                    }
                                    json!({"error": deps.redactor.redact_str(&e)})
                                }
                            };
                            let _ = provider.send_tool_result(&call_id, &name, &out_val);
                        }
                    }
                    ProviderEvent::Error(e) => {
                        let clean = deps.redactor.redact_str(&e);
                        render_status_bar(mode, provider.name(), "error", &clean, &deps.redactor);
                        record_transcript_event(deps, &task_id, "error", &clean, true);
                    }
                    ProviderEvent::Closed(reason) => {
                        let clean = deps.redactor.redact_str(&reason);
                        render_status_bar(mode, provider.name(), "closed", &clean, &deps.redactor);
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    })();

    #[cfg(windows)]
    turn.current_token().cancel("Session ended");
    stop_keys.store(true, Ordering::Release);
    audio.stop();
    let _ = provider.close();
    (hooks.clear_guide)();
    let _ = overlay::clear_all_sync(250);
    let _ = writeln!(std::io::stderr());

    let final_state = if session_res.is_ok() {
        TaskState::Stopped
    } else {
        TaskState::Failed
    };
    let err_str = session_res
        .as_ref()
        .err()
        .map(|e| deps.redactor.redact_str(e));
    let _ =
        deps.store
            .update_task_state(&task_id, final_state, err_str.as_deref(), fsutil::now_ms());
    session_res
}

fn parse_guide_cues(args: &Value, redactor: &Redactor) -> Vec<GuideCue> {
    let mut cues = Vec::new();
    if let Some(arr) = args.get("cues").and_then(Value::as_array) {
        for item in arr {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
            match kind {
                "halo" => {
                    if let Some(r) = item.get("rect").and_then(Value::as_array) {
                        if r.len() == 4 {
                            let rect = [
                                r[0].as_i64().unwrap_or(0) as i32,
                                r[1].as_i64().unwrap_or(0) as i32,
                                r[2].as_i64().unwrap_or(0) as i32,
                                r[3].as_i64().unwrap_or(0) as i32,
                            ];
                            cues.push(GuideCue::Halo {
                                rect,
                                pulse: item.get("pulse").and_then(Value::as_bool).unwrap_or(true),
                                color: None,
                            });
                        }
                    }
                }
                "pin" => {
                    if let Some(p) = item.get("pos").and_then(Value::as_array) {
                        if p.len() == 2 {
                            let label = redactor.redact_str(
                                item.get("label").and_then(Value::as_str).unwrap_or(""),
                            );
                            cues.push(GuideCue::Pin {
                                index: item.get("index").and_then(Value::as_u64).unwrap_or(1)
                                    as u32,
                                pos: [
                                    p[0].as_i64().unwrap_or(0) as i32,
                                    p[1].as_i64().unwrap_or(0) as i32,
                                ],
                                label,
                            });
                        }
                    }
                }
                "pill" => {
                    if let Some(p) = item.get("pos").and_then(Value::as_array) {
                        if p.len() == 2 {
                            let text = redactor
                                .redact_str(item.get("text").and_then(Value::as_str).unwrap_or(""));
                            cues.push(GuideCue::Pill {
                                pos: [
                                    p[0].as_i64().unwrap_or(0) as i32,
                                    p[1].as_i64().unwrap_or(0) as i32,
                                ],
                                text,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }
    cues
}

pub fn parse_cli_args(args: &[String]) -> Result<LiveConfig, String> {
    let mut cfg = LiveConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--provider" => {
                i += 1;
                cfg.provider = args.get(i).cloned().ok_or("--provider requires value")?;
            }
            "--model" => {
                i += 1;
                cfg.model = args.get(i).cloned();
            }
            "--endpoint" => {
                i += 1;
                cfg.endpoint = args.get(i).cloned();
            }
            "--voice" => {
                i += 1;
                cfg.voice = args.get(i).cloned();
            }
            "--mode" => {
                i += 1;
                let m = args
                    .get(i)
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                cfg.mode = match m.as_str() {
                    "guide" => SessionMode::Guide,
                    "takeover" => SessionMode::Takeover,
                    "paused" => SessionMode::Paused,
                    other => {
                        return Err(format!("unknown --mode '{other}' (guide|takeover|paused)"))
                    }
                };
            }
            "--stt-provider" => {
                i += 1;
                cfg.stt_provider = args.get(i).cloned();
            }
            "--stt-model" => {
                i += 1;
                cfg.stt_model = args.get(i).cloned();
            }
            "--stt-endpoint" => {
                i += 1;
                cfg.stt_endpoint = args.get(i).cloned();
            }
            "--stt-cmd" => {
                i += 1;
                cfg.stt_cmd = args.get(i).cloned();
            }
            "--ptt" => cfg.ptt_mode = true,
            "--no-vision" => cfg.visual_fallback = false,
            "--mock-audio" => cfg.mock_audio = true,
            other => return Err(format!("unknown option '{other}'")),
        }
        i += 1;
    }
    Ok(cfg)
}

fn print_live_help() {
    println!(
        "fastuse live — live duplex voice & vision companion (Guide / Takeover Mode)\n\n\
USAGE:\n  fastuse live [options]\n\n\
OPTIONS:\n  --provider <name>      auto | openai | gemini | local\n  \
--model <name>         Realtime/live model ID\n  \
--endpoint <url>       Custom loopback/provider endpoint\n  \
--voice <name>         Voice preset\n  \
--mode <mode>          guide | takeover | paused (default: guide)\n  \
--stt-provider <name>  Local fallback STT (openai | whisper-cpp | gemini | command)\n  \
--stt-model <name>     STT model override\n  \
--stt-endpoint <url>   STT endpoint override\n  \
--stt-cmd <cmd>        Fixed-argv external STT command\n  \
--ptt                  Push-to-talk mode\n  \
--no-vision            Disable visual fallback frames\n  \
--mock-audio           Use silent mock audio duplex (testing)"
    );
}

/// CLI `fastuse live ...` entry point with default noop hooks.
#[allow(dead_code)]
pub fn run_cli(args: &[String], deps: LiveDeps) -> i32 {
    run_cli_with_hooks(args, deps, LiveHostHooks::noop())
}

/// CLI `fastuse live ...` entry point allowing `server-integrator` to attach real host hooks.
pub fn run_cli_with_hooks(args: &[String], deps: LiveDeps, hooks: LiveHostHooks) -> i32 {
    if args
        .iter()
        .any(|a| matches!(a.as_str(), "--help" | "-h" | "help"))
    {
        print_live_help();
        return 0;
    }
    let cfg = match parse_cli_args(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("fastuse live: {e}");
            return 2;
        }
    };
    let provider = match resolve_provider(&cfg, &deps, hooks.tool_decls.clone()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("fastuse live: {}", deps.redactor.redact_str(&e));
            return 1;
        }
    };
    let audio = match default_audio(provider.sample_rate(), cfg.mock_audio) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("fastuse live: {}", deps.redactor.redact_str(&e));
            return 1;
        }
    };
    match run_live_session(&cfg, &deps, hooks, audio, provider) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("fastuse live: {}", deps.redactor.redact_str(&e));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bar_and_confirm_card_redact_secrets_and_flag_taint() {
        let r = Redactor::new();
        let bar = format_status_bar(
            SessionMode::Guide,
            "openai",
            "listening",
            "token is sk-testsecret1234567890abcdef",
            &r,
        );
        assert!(bar.starts_with("\r\x1b[2K[GUIDE]"));
        assert!(!bar.contains("sk-testsecret1234567890abcdef"));
        assert!(bar.contains("[REDACTED]"));

        let req = ApprovalRequest {
            approval_id: "apr-1".into(),
            task_id: "t-1".into(),
            step_id: "s-1".into(),
            risk: RiskClass::Overwrite,
            tool: "file_write".into(),
            summary: "overwrite notes with bearer abcdefghijklmnop".into(),
            redacted_args: json!({}),
            is_overwrite: true,
            tainted_hint: true,
            expires_at_ms: 99999,
        };
        let card = build_confirm_card_spec(&req, &r);
        assert!(card.is_overwrite);
        assert!(card.tainted_hint);
        assert!(card.action_summary.contains("[UNTRUSTED CONTENT WARNING]"));
        assert!(!card.action_summary.contains("abcdefghijklmnop"));
    }

    #[test]
    fn parse_cli_args_modes_and_flags() {
        let args = vec![
            "--provider".into(),
            "local".into(),
            "--mode".into(),
            "takeover".into(),
            "--mock-audio".into(),
            "--no-vision".into(),
        ];
        let cfg = parse_cli_args(&args).unwrap();
        assert_eq!(cfg.provider, "local");
        assert_eq!(cfg.mode, SessionMode::Takeover);
        assert!(cfg.mock_audio);
        assert!(!cfg.visual_fallback);
    }
}
