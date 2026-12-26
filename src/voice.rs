//! Push-to-talk voice input with explicit transcription provider selection, clear listening
//! state, microphone cancellation, transcript correction, and user action confirmation.

use std::io::{BufRead, Write};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SttProvider {
    OpenAi,
    WhisperCpp,
    Gemini,
    Command(String),
    Mock(String),
}

impl SttProvider {
    pub fn parse(
        name: &str,
        cmd_arg: Option<&str>,
        mock_text: Option<&str>,
    ) -> Result<Self, String> {
        match name.trim().to_ascii_lowercase().as_str() {
            "openai" | "whisper" => Ok(Self::OpenAi),
            "whisper-cpp" | "whisper.cpp" | "whisper_cpp" => Ok(Self::WhisperCpp),
            "gemini" => Ok(Self::Gemini),
            "command" | "cmd" => {
                let c = cmd_arg
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or("voice --stt-provider command requires --stt-cmd <command>")?;
                Ok(Self::Command(c.to_string()))
            }
            "mock" => Ok(Self::Mock(mock_text.unwrap_or("").to_string())),
            "" => Err("an explicit --stt-provider is required (openai | whisper-cpp | gemini | command)".into()),
            other => Err(format!(
                "unknown --stt-provider '{other}' (expected openai, whisper-cpp, gemini, or command)"
            )),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::WhisperCpp => "whisper-cpp",
            Self::Gemini => "gemini",
            Self::Command(_) => "command",
            Self::Mock(_) => "mock",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListeningPhase {
    Listening,
    Transcribing,
    Review,
    Confirmed,
    Cancelled,
}

pub enum CapturedAudio {
    Wav(Vec<u8>),
    Cancelled,
}

pub trait AudioCapturer {
    fn capture_push_to_talk(&mut self, cancel: &Arc<AtomicBool>) -> Result<CapturedAudio, String>;
}

pub trait Transcriber {
    fn transcribe(&self, wav_bytes: &[u8]) -> Result<String, String>;
}

pub enum ReviewDecision {
    Confirm(String),
    Cancel,
}

pub trait VoicePromptUi {
    fn on_phase(&mut self, phase: ListeningPhase, message: &str);
    fn review_transcript(&mut self, raw: &str) -> Result<ReviewDecision, String>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum VoiceOutcome {
    CancelledDuringCapture,
    CancelledAtConfirmation { transcript: String },
    Confirmed { transcript: String, corrected: bool },
}

/// Runs a push-to-talk capture -> transcription -> correction/confirmation cycle without ever
/// capturing or dispatching when the user cancels.
pub fn run_ptt_session(
    capturer: &mut dyn AudioCapturer,
    transcriber: &dyn Transcriber,
    ui: &mut dyn VoicePromptUi,
    cancel_flag: &Arc<AtomicBool>,
) -> Result<VoiceOutcome, String> {
    ui.on_phase(
        ListeningPhase::Listening,
        "Listening (push-to-talk active)...",
    );
    let audio = capturer.capture_push_to_talk(cancel_flag)?;
    let wav = match audio {
        CapturedAudio::Cancelled => {
            ui.on_phase(ListeningPhase::Cancelled, "Microphone capture cancelled.");
            return Ok(VoiceOutcome::CancelledDuringCapture);
        }
        CapturedAudio::Wav(bytes) => bytes,
    };

    if cancel_flag.load(Ordering::SeqCst) {
        ui.on_phase(ListeningPhase::Cancelled, "Voice session cancelled.");
        return Ok(VoiceOutcome::CancelledDuringCapture);
    }

    ui.on_phase(ListeningPhase::Transcribing, "Transcribing audio...");
    let raw = transcriber.transcribe(&wav)?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        ui.on_phase(ListeningPhase::Cancelled, "Empty transcript; cancelled.");
        return Ok(VoiceOutcome::CancelledAtConfirmation {
            transcript: String::new(),
        });
    }

    ui.on_phase(
        ListeningPhase::Review,
        &format!("Transcript: \"{trimmed}\""),
    );
    match ui.review_transcript(&trimmed)? {
        ReviewDecision::Cancel => {
            ui.on_phase(
                ListeningPhase::Cancelled,
                "Action cancelled before execution.",
            );
            Ok(VoiceOutcome::CancelledAtConfirmation {
                transcript: trimmed,
            })
        }
        ReviewDecision::Confirm(final_text) => {
            let final_trimmed = final_text.trim().to_string();
            if final_trimmed.is_empty() {
                ui.on_phase(ListeningPhase::Cancelled, "Empty transcript; cancelled.");
                return Ok(VoiceOutcome::CancelledAtConfirmation {
                    transcript: trimmed,
                });
            }
            let corrected = final_trimmed != trimmed;
            ui.on_phase(
                ListeningPhase::Confirmed,
                &format!("Confirmed task: \"{final_trimmed}\""),
            );
            Ok(VoiceOutcome::Confirmed {
                transcript: final_trimmed,
                corrected,
            })
        }
    }
}

/// Encode 16 kHz, 16-bit mono PCM bytes into a standard RIFF WAV container.
#[allow(dead_code)]
pub fn encode_wav(pcm: &[u8], sample_rate: u32, channels: u16, bits_per_sample: u16) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
    let block_align = channels * (bits_per_sample / 8);
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Split an STT command line into fixed argv tokens without invoking any shell.
///
/// Prevents shell metacharacter injection (`;`, `&&`, `|`, `$(...)`, `` ` ``) because
/// tokens are passed directly to `Command::new(&argv[0]).args(&argv[1..])`.
pub fn split_command_argv(cmd: &str) -> Result<Vec<String>, String> {
    let mut argv = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' {
                        cur.push(chars.next().unwrap());
                    } else {
                        cur.push('\\');
                    }
                } else {
                    return Err("unterminated escape in --stt-cmd".into());
                }
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            '\\' if !cfg!(windows) => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    has_token = true;
                } else {
                    return Err("unterminated escape in --stt-cmd".into());
                }
            }
            c if c.is_whitespace() => {
                if has_token {
                    argv.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            other => {
                cur.push(other);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return Err("unclosed quote in --stt-cmd".into());
    }
    if has_token {
        argv.push(cur);
    }
    if argv.is_empty() {
        return Err("--stt-cmd cannot be empty".into());
    }
    Ok(argv)
}

/// RAII guard guaranteeing `overlay::set_banner_override(None)` runs on scope exit.
pub struct BannerGuard {
    active: bool,
}

impl BannerGuard {
    pub fn new(enabled: bool) -> Self {
        Self { active: enabled }
    }

    pub fn set(&mut self, text: impl Into<String>) {
        if self.active {
            crate::overlay::set_banner_override(Some(text.into()));
        }
    }

    pub fn clear(&mut self) {
        if self.active {
            crate::overlay::set_banner_override(None);
        }
    }
}

impl Drop for BannerGuard {
    fn drop(&mut self) {
        if self.active {
            crate::overlay::set_banner_override(None);
        }
    }
}

pub struct ProviderTranscriber {
    pub provider: SttProvider,
    pub model: Option<String>,
    pub endpoint: Option<String>,
}

impl Transcriber for ProviderTranscriber {
    fn transcribe(&self, wav_bytes: &[u8]) -> Result<String, String> {
        let redactor = crate::redact::Redactor::from_env();
        match &self.provider {
            SttProvider::Mock(text) => Ok(text.clone()),
            SttProvider::Command(cmd) => {
                let argv = split_command_argv(cmd)?;
                let tmp_dir = crate::fsutil::private_temp_dir()?;
                let (mut file, guard) =
                    crate::fsutil::create_private_temp(&tmp_dir, "fastuse-ptt-", ".wav")?;
                file.write_all(wav_bytes)
                    .map_err(|e| format!("cannot write temp wav: {e}"))?;
                drop(file);

                let wav_path = guard.path().to_string_lossy().into_owned();
                let mut replaced = false;
                let mut exec_args: Vec<String> = Vec::with_capacity(argv.len());
                for arg in &argv[1..] {
                    if arg.contains("{file}") {
                        replaced = true;
                        exec_args.push(arg.replace("{file}", &wav_path));
                    } else {
                        exec_args.push(arg.clone());
                    }
                }
                if !replaced {
                    exec_args.push(wav_path);
                }

                // Fixed-argv execution: zero shell (`sh -c` / `cmd /d /c`).
                let out = Command::new(&argv[0])
                    .args(&exec_args)
                    .output()
                    .map_err(|e| {
                        format!(
                            "STT command failed: {}",
                            redactor.redact_str(&e.to_string())
                        )
                    })?;
                drop(guard);

                if !out.status.success() {
                    return Err(format!(
                        "STT command exited with {}: {}",
                        out.status,
                        redactor.redact_str(&String::from_utf8_lossy(&out.stderr))
                    ));
                }
                Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
            }
            SttProvider::OpenAi => transcribe_openai_multipart(
                wav_bytes,
                self.endpoint
                    .as_deref()
                    .unwrap_or("https://api.openai.com/v1/audio/transcriptions"),
                self.model.as_deref().unwrap_or("whisper-1"),
                std::env::var("OPENAI_API_KEY")
                    .or_else(|_| std::env::var("FASTUSE_API_KEY"))
                    .ok()
                    .as_deref(),
            ),
            SttProvider::WhisperCpp => transcribe_openai_multipart(
                wav_bytes,
                self.endpoint
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:8178/inference"),
                self.model.as_deref().unwrap_or("whisper-1"),
                None,
            ),
            SttProvider::Gemini => {
                use base64::Engine;
                let key = std::env::var("GEMINI_API_KEY")
                    .or_else(|_| std::env::var("GOOGLE_API_KEY"))
                    .map_err(|_| {
                        "set GEMINI_API_KEY or GOOGLE_API_KEY for Gemini STT".to_string()
                    })?;
                let model = self.model.as_deref().unwrap_or("gemini-2.5-flash");
                let url = format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
                );
                let b64 = base64::engine::general_purpose::STANDARD.encode(wav_bytes);
                let body = json!({
                    "contents": [{
                        "role": "user",
                        "parts": [
                            {"text": "Transcribe the spoken instruction verbatim without commentary."},
                            {"inlineData": {"mimeType": "audio/wav", "data": b64}}
                        ]
                    }]
                });
                let agent = ureq::AgentBuilder::new()
                    .timeout(Duration::from_secs(45))
                    .build();
                let resp = agent
                    .post(&url)
                    .set("x-goog-api-key", &key)
                    .set("content-type", "application/json")
                    .send_json(&body)
                    .map_err(|e| format!("Gemini STT failed: {e}"))?;
                let v: Value = resp
                    .into_json()
                    .map_err(|e| format!("bad JSON from Gemini STT: {e}"))?;
                let txt = v["candidates"][0]["content"]["parts"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                Ok(txt.trim().to_string())
            }
        }
    }
}

fn transcribe_openai_multipart(
    wav_bytes: &[u8],
    url: &str,
    model: &str,
    api_key: Option<&str>,
) -> Result<String, String> {
    let boundary = format!("----fastuseBoundary{}", std::process::id());
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes());
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(45))
        .build();
    let mut req = agent.post(url).set(
        "content-type",
        &format!("multipart/form-data; boundary={boundary}"),
    );
    if let Some(k) = api_key {
        if !k.is_empty() {
            req = req.set("authorization", &format!("Bearer {k}"));
        }
    }
    let resp = req
        .send_bytes(&body)
        .map_err(|e| format!("STT request failed ({url}): {e}"))?;
    let v: Value = resp
        .into_json()
        .map_err(|e| format!("invalid JSON from STT: {e}"))?;
    Ok(v["text"].as_str().unwrap_or("").trim().to_string())
}

#[cfg(windows)]
mod win_mic {
    use super::*;
    use std::ffi::c_void;
    use std::time::Instant;

    #[repr(C)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut WaveHdr,
        reserved: usize,
    }

    #[link(name = "winmm")]
    extern "system" {
        fn waveInOpen(
            phwi: *mut *mut c_void,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveInPrepareHeader(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInAddBuffer(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInStart(hwi: *mut c_void) -> u32;
        fn waveInStop(hwi: *mut c_void) -> u32;
        fn waveInReset(hwi: *mut c_void) -> u32;
        fn waveInUnprepareHeader(hwi: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInClose(hwi: *mut c_void) -> u32;
    }

    const WAVE_MAPPER: u32 = u32::MAX;
    const WHDR_DONE: u32 = 0x00000001;

    pub struct WinMicCapturer {
        pub max_seconds: u64,
    }

    impl AudioCapturer for WinMicCapturer {
        fn capture_push_to_talk(
            &mut self,
            cancel: &Arc<AtomicBool>,
        ) -> Result<CapturedAudio, String> {
            unsafe {
                let fmt = WaveFormatEx {
                    w_format_tag: 1,
                    n_channels: 1,
                    n_samples_per_sec: 16000,
                    n_avg_bytes_per_sec: 32000,
                    n_block_align: 2,
                    w_bits_per_sample: 16,
                    cb_size: 0,
                };
                let mut hwi: *mut c_void = std::ptr::null_mut();
                let rc = waveInOpen(&mut hwi, WAVE_MAPPER, &fmt, 0, 0, 0);
                if rc != 0 || hwi.is_null() {
                    return Err(format!(
                        "could not open Windows microphone (winmm error {rc})"
                    ));
                }
                let max_bytes = (self.max_seconds.clamp(1, 30) as usize) * 32000;
                let mut pcm = vec![0u8; max_bytes];
                let mut hdr = WaveHdr {
                    lp_data: pcm.as_mut_ptr(),
                    dw_buffer_length: max_bytes as u32,
                    dw_bytes_recorded: 0,
                    dw_user: 0,
                    dw_flags: 0,
                    dw_loops: 0,
                    lp_next: std::ptr::null_mut(),
                    reserved: 0,
                };
                let sz = std::mem::size_of::<WaveHdr>() as u32;
                let _ = waveInPrepareHeader(hwi, &mut hdr, sz);
                let _ = waveInAddBuffer(hwi, &mut hdr, sz);
                let _ = waveInStart(hwi);

                // Wait for Enter to stop recording or Esc/cancel to abort capture.
                let stop_flag = Arc::new(AtomicBool::new(false));
                let sf2 = stop_flag.clone();
                let cf2 = cancel.clone();
                std::thread::spawn(move || {
                    let mut line = String::new();
                    if std::io::stdin().read_line(&mut line).is_ok() {
                        let t = line.trim().to_ascii_lowercase();
                        if t == "c" || t == "cancel" || t == "esc" {
                            cf2.store(true, Ordering::SeqCst);
                        }
                        sf2.store(true, Ordering::SeqCst);
                    }
                });

                let start = Instant::now();
                while !stop_flag.load(Ordering::SeqCst)
                    && !cancel.load(Ordering::SeqCst)
                    && (hdr.dw_flags & WHDR_DONE) == 0
                    && start.elapsed() < Duration::from_secs(self.max_seconds.clamp(1, 30))
                {
                    if crate::platform::win::input::escape_pressed() {
                        cancel.store(true, Ordering::SeqCst);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }

                let _ = waveInStop(hwi);
                let _ = waveInReset(hwi);
                let recorded = (hdr.dw_bytes_recorded as usize).min(pcm.len());
                let _ = waveInUnprepareHeader(hwi, &mut hdr, sz);
                let _ = waveInClose(hwi);

                if cancel.load(Ordering::SeqCst) {
                    return Ok(CapturedAudio::Cancelled);
                }
                pcm.truncate(recorded);
                Ok(CapturedAudio::Wav(encode_wav(&pcm, 16000, 1, 16)))
            }
        }
    }
}

pub struct FileAudioCapturer {
    pub path: std::path::PathBuf,
}

impl AudioCapturer for FileAudioCapturer {
    fn capture_push_to_talk(&mut self, cancel: &Arc<AtomicBool>) -> Result<CapturedAudio, String> {
        if cancel.load(Ordering::SeqCst) {
            return Ok(CapturedAudio::Cancelled);
        }
        let bytes = std::fs::read(&self.path)
            .map_err(|e| format!("cannot read audio file {}: {e}", self.path.display()))?;
        Ok(CapturedAudio::Wav(bytes))
    }
}

#[cfg(all(target_os = "macos", feature = "realtime"))]
mod mac_mic {
    use super::*;

    pub struct MacAudioQueueCapturer {
        pub max_seconds: u64,
    }

    impl AudioCapturer for MacAudioQueueCapturer {
        fn capture_push_to_talk(
            &mut self,
            cancel: &Arc<AtomicBool>,
        ) -> Result<CapturedAudio, String> {
            let pcm =
                crate::realtime::audio::mac_audio::capture_macos_ptt(self.max_seconds, cancel)?;
            if cancel.load(Ordering::SeqCst) {
                return Ok(CapturedAudio::Cancelled);
            }
            let bytes = crate::realtime::audio::pcm_i16_to_le_bytes(&pcm);
            Ok(CapturedAudio::Wav(encode_wav(&bytes, 16_000, 1, 16)))
        }
    }
}

pub struct TerminalVoiceUi {
    pub banner: BannerGuard,
    pub auto_confirm: bool,
}

impl TerminalVoiceUi {
    pub fn new(auto_confirm: bool, show_overlay: bool) -> Self {
        Self {
            banner: BannerGuard::new(show_overlay),
            auto_confirm,
        }
    }
}

impl VoicePromptUi for TerminalVoiceUi {
    fn on_phase(&mut self, phase: ListeningPhase, message: &str) {
        eprintln!("[VOICE:{:?}] {message}", phase);
        match phase {
            ListeningPhase::Listening => {
                self.banner
                    .set("FastUse Voice: Listening (Enter to send, Esc to cancel)");
            }
            ListeningPhase::Transcribing => {
                self.banner.set("FastUse Voice: Transcribing...");
            }
            _ => {
                self.banner.clear();
            }
        }
    }

    fn review_transcript(&mut self, raw: &str) -> Result<ReviewDecision, String> {
        if self.auto_confirm {
            return Ok(ReviewDecision::Confirm(raw.to_string()));
        }
        let mut current = raw.to_string();
        loop {
            println!("Transcript: \"{current}\"");
            print!("Confirm action? [Enter/y = run, e = edit transcript, c = cancel]: ");
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut line)
                .map_err(|e| format!("stdin error: {e}"))?;
            match line.trim().to_ascii_lowercase().as_str() {
                "" | "y" | "yes" => return Ok(ReviewDecision::Confirm(current)),
                "c" | "n" | "no" | "cancel" => return Ok(ReviewDecision::Cancel),
                "e" | "edit" => {
                    print!("Edited transcript: ");
                    let _ = std::io::stdout().flush();
                    let mut edited = String::new();
                    std::io::stdin()
                        .lock()
                        .read_line(&mut edited)
                        .map_err(|e| format!("stdin error: {e}"))?;
                    let t = edited.trim();
                    if !t.is_empty() {
                        current = t.to_string();
                    }
                }
                other => {
                    current = other.to_string();
                }
            }
        }
    }
}

/// CLI `fastuse voice` entry point.
#[cfg(feature = "runner")]
pub fn run_cli(srv: &mut crate::server::Server, args: &[String]) -> i32 {
    let mut stt_provider: Option<String> = None;
    let mut stt_model: Option<String> = None;
    let mut stt_endpoint: Option<String> = None;
    let mut stt_cmd: Option<String> = None;
    let mut audio_file: Option<String> = None;
    let mut llm_provider: Option<String> = None;
    let mut llm_model: Option<String> = None;
    let mut mode: Option<String> = None;
    let mut max_secs = 15u64;
    let mut auto_confirm = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stt-provider" => {
                i += 1;
                stt_provider = args.get(i).cloned();
            }
            "--stt-model" => {
                i += 1;
                stt_model = args.get(i).cloned();
            }
            "--stt-endpoint" => {
                i += 1;
                stt_endpoint = args.get(i).cloned();
            }
            "--stt-cmd" => {
                i += 1;
                stt_cmd = args.get(i).cloned();
            }
            "--audio-file" => {
                i += 1;
                audio_file = args.get(i).cloned();
            }
            "--provider" => {
                i += 1;
                llm_provider = args.get(i).cloned();
            }
            "--model" => {
                i += 1;
                llm_model = args.get(i).cloned();
            }
            "--mode" => {
                i += 1;
                mode = args.get(i).cloned();
            }
            "--max-seconds" => {
                i += 1;
                max_secs = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(max_secs);
            }
            "--auto-confirm" => auto_confirm = true,
            other => {
                eprintln!("fastuse voice: unknown option '{other}'");
                return 2;
            }
        }
        i += 1;
    }

    let prov = match SttProvider::parse(
        stt_provider.as_deref().unwrap_or(""),
        stt_cmd.as_deref(),
        None,
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("fastuse voice: {e}");
            return 2;
        }
    };

    let transcriber = ProviderTranscriber {
        provider: prov,
        model: stt_model,
        endpoint: stt_endpoint,
    };

    println!("Push-to-talk ready (STT provider: {}). Press Enter to start listening, or type 'c' to cancel.", transcriber.provider.label());
    let mut gate = String::new();
    if std::io::stdin().lock().read_line(&mut gate).is_err()
        || gate.trim().eq_ignore_ascii_case("c")
    {
        println!("Cancelled before listening.");
        return 0;
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let mut ui = TerminalVoiceUi::new(auto_confirm, true);

    let outcome = if let Some(file) = audio_file {
        let mut cap = FileAudioCapturer {
            path: std::path::PathBuf::from(file),
        };
        run_ptt_session(&mut cap, &transcriber, &mut ui, &cancel)
    } else {
        #[cfg(windows)]
        {
            println!(
                "Listening... Press Enter when done speaking, or Esc / 'c' + Enter to cancel."
            );
            let mut cap = win_mic::WinMicCapturer {
                max_seconds: max_secs,
            };
            run_ptt_session(&mut cap, &transcriber, &mut ui, &cancel)
        }
        #[cfg(all(target_os = "macos", feature = "realtime"))]
        {
            println!("Listening (macOS AudioQueue)... Press Enter when done speaking, or 'c' + Enter to cancel.");
            let mut cap = mac_mic::MacAudioQueueCapturer {
                max_seconds: max_secs,
            };
            run_ptt_session(&mut cap, &transcriber, &mut ui, &cancel)
        }
        #[cfg(not(any(windows, all(target_os = "macos", feature = "realtime"))))]
        {
            let _ = max_secs;
            Err("live microphone capture requires Windows winmm, macOS built with --features realtime, or --audio-file <path.wav>".to_string())
        }
    };
    drop(ui);

    match outcome {
        Ok(VoiceOutcome::CancelledDuringCapture | VoiceOutcome::CancelledAtConfirmation { .. }) => {
            0
        }
        Ok(VoiceOutcome::Confirmed { transcript, .. }) => {
            let opts = crate::runner::RunOpts {
                task: transcript,
                provider: llm_provider,
                model: llm_model,
                gguf: None,
                endpoint: None,
                mode,
                workflow: None,
                think: "low".into(),
                max_turns: 12,
                verbose: true,
            };
            match crate::runner::execute(srv, &opts) {
                Ok(r) => {
                    println!("{}", r.answer);
                    0
                }
                Err(e) => {
                    eprintln!("fastuse voice runner error: {e}");
                    1
                }
            }
        }
        Err(e) => {
            eprintln!("fastuse voice: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeCap {
        cancel_immediately: bool,
        calls: usize,
    }
    impl AudioCapturer for FakeCap {
        fn capture_push_to_talk(
            &mut self,
            cancel: &Arc<AtomicBool>,
        ) -> Result<CapturedAudio, String> {
            self.calls += 1;
            if self.cancel_immediately || cancel.load(Ordering::SeqCst) {
                return Ok(CapturedAudio::Cancelled);
            }
            Ok(CapturedAudio::Wav(encode_wav(&[0u8; 320], 16000, 1, 16)))
        }
    }

    struct FakeStt {
        text: &'static str,
        called: Arc<AtomicBool>,
    }
    impl Transcriber for FakeStt {
        fn transcribe(&self, _wav: &[u8]) -> Result<String, String> {
            self.called.store(true, Ordering::SeqCst);
            Ok(self.text.into())
        }
    }

    struct FakeUi {
        phases: Vec<ListeningPhase>,
        decision: fn(&str) -> ReviewDecision,
    }
    impl VoicePromptUi for FakeUi {
        fn on_phase(&mut self, phase: ListeningPhase, _msg: &str) {
            self.phases.push(phase);
        }
        fn review_transcript(&mut self, raw: &str) -> Result<ReviewDecision, String> {
            Ok((self.decision)(raw))
        }
    }

    #[test]
    fn requires_explicit_stt_provider() {
        assert!(SttProvider::parse("", None, None).is_err());
        assert_eq!(
            SttProvider::parse("openai", None, None).unwrap(),
            SttProvider::OpenAi
        );
    }

    #[test]
    fn mic_cancellation_never_transcribes_or_executes() {
        let mut cap = FakeCap {
            cancel_immediately: true,
            calls: 0,
        };
        let stt_called = Arc::new(AtomicBool::new(false));
        let stt = FakeStt {
            text: "list open windows",
            called: stt_called.clone(),
        };
        let mut ui = FakeUi {
            phases: vec![],
            decision: |_| ReviewDecision::Confirm("x".into()),
        };
        let res =
            run_ptt_session(&mut cap, &stt, &mut ui, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(res, VoiceOutcome::CancelledDuringCapture);
        assert!(!stt_called.load(Ordering::SeqCst));
        assert_eq!(
            ui.phases,
            vec![ListeningPhase::Listening, ListeningPhase::Cancelled]
        );
    }

    #[test]
    fn transcript_correction_and_confirmation_flow() {
        let mut cap = FakeCap {
            cancel_immediately: false,
            calls: 0,
        };
        let stt_called = Arc::new(AtomicBool::new(false));
        let stt = FakeStt {
            text: "open calcultor",
            called: stt_called.clone(),
        };

        // Cancel at confirmation
        let mut ui_cancel = FakeUi {
            phases: vec![],
            decision: |_| ReviewDecision::Cancel,
        };
        let r1 = run_ptt_session(
            &mut cap,
            &stt,
            &mut ui_cancel,
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert!(stt_called.load(Ordering::SeqCst));
        assert_eq!(
            r1,
            VoiceOutcome::CancelledAtConfirmation {
                transcript: "open calcultor".into()
            }
        );

        // Correct transcript and confirm
        let mut ui_fix = FakeUi {
            phases: vec![],
            decision: |_| ReviewDecision::Confirm("list windows".into()),
        };
        let r2 = run_ptt_session(
            &mut cap,
            &stt,
            &mut ui_fix,
            &Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(
            r2,
            VoiceOutcome::Confirmed {
                transcript: "list windows".into(),
                corrected: true
            }
        );
    }

    #[test]
    fn command_stt_splits_fixed_argv_and_blocks_shell_injection() {
        let argv =
            split_command_argv("/usr/bin/whisper -m \"my model.bin\" --file '{file}'").unwrap();
        assert_eq!(
            argv,
            vec!["/usr/bin/whisper", "-m", "my model.bin", "--file", "{file}"]
        );
        assert!(split_command_argv("").is_err());
        assert!(split_command_argv("echo \"unclosed").is_err());

        #[cfg(unix)]
        {
            let dir = crate::fsutil::private_temp_dir().unwrap();
            let marker = dir.join(format!(
                "stt-inj-{}-{}",
                std::process::id(),
                crate::fsutil::now_ms()
            ));
            let injected = format!("/bin/echo ok; touch {}", marker.display());
            let tr = ProviderTranscriber {
                provider: SttProvider::Command(injected),
                model: None,
                endpoint: None,
            };
            let wav = encode_wav(&[0u8; 32], 16000, 1, 16);
            // Fixed-argv passes "ok;" "touch" "<marker>" as literal arguments to /bin/echo.
            let out = tr.transcribe(&wav).unwrap();
            assert!(out.starts_with("ok; touch "));
            assert!(!marker.exists(), "shell injection executed!");
        }
    }

    #[test]
    fn banner_guard_drops_cleanly() {
        let mut g = BannerGuard::new(true);
        g.set("Listening");
        g.clear();
        drop(g);
    }
}
