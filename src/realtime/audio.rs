//! Full-duplex PCM audio ring, macOS AudioQueue backend, mock backend, killable local TTS, and VAD.

use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Hard ceiling for any single `PcmRing` allocation (256 KB).
pub const MAX_RING_BYTES: usize = 256 * 1024;
/// Default ring capacity: 65,536 i16 samples = 128 KB (capture + playback together = 256 KB total).
pub const DEFAULT_RING_SAMPLES: usize = 65_536;

/// Lock-free fixed-capacity SPSC ring buffer for PCM16 samples (`Send + Sync`, zero `unsafe`).
pub struct PcmRing {
    buf: Box<[AtomicI16]>,
    cap: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    flush_pending: AtomicBool,
    dropped: AtomicU64,
}

#[allow(dead_code)]
impl PcmRing {
    /// Create a ring buffer capped strictly at `MAX_RING_BYTES` (256 KB).
    /// Rounds down to the nearest power of two >= 2 if not already a power of two.
    pub fn new(capacity_samples: usize) -> Self {
        let max_samples = MAX_RING_BYTES / std::mem::size_of::<i16>();
        let clamped = capacity_samples.clamp(2, max_samples);
        let cap = if clamped.is_power_of_two() {
            clamped
        } else {
            (clamped / 2).next_power_of_two().max(2)
        };
        let buf = (0..cap)
            .map(|_| AtomicI16::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            buf,
            cap,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            flush_pending: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
        }
    }

    pub fn capacity_samples(&self) -> usize {
        self.cap
    }

    pub fn byte_size(&self) -> usize {
        self.cap * std::mem::size_of::<i16>()
    }

    pub fn len(&self) -> usize {
        let h = self.head.load(Ordering::Acquire);
        let t = self.tail.load(Ordering::Acquire);
        h.wrapping_sub(t).min(self.cap)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped_samples(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Producer side: write as many samples as fit, counting any dropped overflow.
    pub fn push(&self, samples: &[i16]) -> usize {
        let h = self.head.load(Ordering::Relaxed);
        let t = self.tail.load(Ordering::Acquire);
        let used = h.wrapping_sub(t);
        let free = self.cap.saturating_sub(used);
        let take = samples.len().min(free);
        let mask = self.cap - 1;
        for (i, &s) in samples[..take].iter().enumerate() {
            self.buf[h.wrapping_add(i) & mask].store(s, Ordering::Relaxed);
        }
        self.head.store(h.wrapping_add(take), Ordering::Release);
        if take < samples.len() {
            self.dropped
                .fetch_add((samples.len() - take) as u64, Ordering::Relaxed);
        }
        take
    }

    /// Consumer side: read up to `out.len()` samples.
    pub fn pop(&self, out: &mut [i16]) -> usize {
        if self.flush_pending.swap(false, Ordering::AcqRel) {
            let h = self.head.load(Ordering::Acquire);
            self.tail.store(h, Ordering::Release);
            return 0;
        }
        let t = self.tail.load(Ordering::Relaxed);
        let h = self.head.load(Ordering::Acquire);
        let avail = h.wrapping_sub(t).min(self.cap);
        let take = out.len().min(avail);
        let mask = self.cap - 1;
        for (i, slot) in out[..take].iter_mut().enumerate() {
            *slot = self.buf[t.wrapping_add(i) & mask].load(Ordering::Relaxed);
        }
        self.tail.store(t.wrapping_add(take), Ordering::Release);
        take
    }

    /// Signal the consumer to discard all queued samples on next `pop`.
    pub fn request_flush(&self) {
        self.flush_pending.store(true, Ordering::Release);
    }

    /// Clear immediately (safe when the consumer thread is stopped or single-threaded).
    pub fn clear_stopped(&self) {
        self.flush_pending.store(false, Ordering::Release);
        let h = self.head.load(Ordering::Acquire);
        self.tail.store(h, Ordering::Release);
    }
}

/// Abstract full-duplex PCM16 mono audio device.
pub trait AudioDuplex: Send {
    fn sample_rate(&self) -> u32;
    fn start(&mut self) -> Result<(), String>;
    fn read_chunk(&mut self, out: &mut [i16]) -> usize;
    fn push_playback(&mut self, pcm: &[i16]) -> usize;
    fn flush_playback_immediate(&mut self) -> Result<Duration, String>;
    fn played_ms(&self) -> u64;
    fn is_playing(&self) -> bool;
    fn stop(&mut self);
}

/// Deterministic mock audio duplex backend for tests and headless verification.
pub struct MockAudioDuplex {
    sample_rate: u32,
    started: bool,
    input_ring: PcmRing,
    playback_ring: PcmRing,
    played_samples: u64,
    #[allow(dead_code)]
    pub captured_playback: Vec<i16>,
    pub flush_count: usize,
    pub simulated_flush_delay: Duration,
}

#[allow(dead_code)]
impl MockAudioDuplex {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: sample_rate.max(8000),
            started: false,
            input_ring: PcmRing::new(DEFAULT_RING_SAMPLES),
            playback_ring: PcmRing::new(DEFAULT_RING_SAMPLES),
            played_samples: 0,
            captured_playback: Vec::new(),
            flush_count: 0,
            simulated_flush_delay: Duration::ZERO,
        }
    }

    pub fn inject_mic(&self, pcm: &[i16]) -> usize {
        self.input_ring.push(pcm)
    }

    pub fn advance_playback_ms(&mut self, ms: u64) {
        let samples = ((self.sample_rate as u64 * ms) / 1000) as usize;
        let mut tmp = vec![0i16; samples.min(4096)];
        let mut remaining = samples;
        while remaining > 0 {
            let chunk = remaining.min(tmp.len());
            let n = self.playback_ring.pop(&mut tmp[..chunk]);
            if n == 0 {
                break;
            }
            self.captured_playback.extend_from_slice(&tmp[..n]);
            self.played_samples = self.played_samples.saturating_add(n as u64);
            remaining -= n;
        }
    }
}

impl AudioDuplex for MockAudioDuplex {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn start(&mut self) -> Result<(), String> {
        self.started = true;
        Ok(())
    }

    fn read_chunk(&mut self, out: &mut [i16]) -> usize {
        if !self.started {
            return 0;
        }
        self.input_ring.pop(out)
    }

    fn push_playback(&mut self, pcm: &[i16]) -> usize {
        if !self.started {
            return 0;
        }
        self.playback_ring.push(pcm)
    }

    fn flush_playback_immediate(&mut self) -> Result<Duration, String> {
        let t0 = Instant::now();
        if !self.simulated_flush_delay.is_zero() {
            std::thread::sleep(self.simulated_flush_delay);
        }
        self.playback_ring.clear_stopped();
        self.flush_count += 1;
        Ok(t0.elapsed())
    }

    fn played_ms(&self) -> u64 {
        (self.played_samples.saturating_mul(1000)) / self.sample_rate as u64
    }

    fn is_playing(&self) -> bool {
        !self.playback_ring.is_empty()
    }

    fn stop(&mut self) {
        self.started = false;
        self.playback_ring.clear_stopped();
    }
}

/// Pure-Rust energy + ZCR Voice Activity Detector (20 ms frames, adaptive noise floor,
/// 120 ms onset, 500 ms hangover, playback-active ducking offset).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VadEvent {
    SpeechStart,
    SpeechEnd,
}

pub struct Vad {
    frame_samples: usize,
    pending: Vec<i16>,
    noise_floor_rms: f32,
    speech_frames: usize,
    silence_frames: usize,
    in_speech: bool,
    onset_frames: usize,
    hangover_frames: usize,
    playback_duck_offset: f32,
}

impl Vad {
    pub fn new(sample_rate: u32) -> Self {
        let frame_samples = ((sample_rate.max(8000)) / 50) as usize; // 20 ms
        Self {
            frame_samples,
            pending: Vec::with_capacity(frame_samples * 2),
            noise_floor_rms: 0.008,
            speech_frames: 0,
            silence_frames: 0,
            in_speech: false,
            onset_frames: 6,     // 6 * 20 ms = 120 ms
            hangover_frames: 25, // 25 * 20 ms = 500 ms
            playback_duck_offset: 0.045,
        }
    }

    pub fn is_speaking(&self) -> bool {
        self.in_speech
    }

    #[allow(dead_code)]
    pub fn frame_samples(&self) -> usize {
        self.frame_samples
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.speech_frames = 0;
        self.silence_frames = 0;
        self.in_speech = false;
    }

    pub fn process_samples(&mut self, pcm: &[i16], playback_active: bool) -> Vec<VadEvent> {
        self.pending.extend_from_slice(pcm);
        let mut events = Vec::new();
        while self.pending.len() >= self.frame_samples {
            let frame: Vec<i16> = self.pending.drain(0..self.frame_samples).collect();
            if let Some(ev) = self.process_frame(&frame, playback_active) {
                events.push(ev);
            }
        }
        events
    }

    fn process_frame(&mut self, frame: &[i16], playback_active: bool) -> Option<VadEvent> {
        if frame.is_empty() {
            return None;
        }
        let mut sum_sq = 0.0f64;
        let mut zc = 0usize;
        let mut prev = frame[0];
        for &s in frame {
            let v = s as f64 / 32768.0;
            sum_sq += v * v;
            if (s >= 0 && prev < 0) || (s < 0 && prev >= 0) {
                zc += 1;
            }
            prev = s;
        }
        let rms = (sum_sq / frame.len() as f64).sqrt() as f32;
        let zcr = zc as f32 / frame.len() as f32;

        // Speech-band heuristic: voiced speech has moderate ZCR (avoids pure DC hum and static hiss).
        let zcr_ok = (0.005..=0.45).contains(&zcr);
        let duck = if playback_active {
            self.playback_duck_offset
        } else {
            0.0
        };
        let threshold = (self.noise_floor_rms * 3.0).max(0.022) + duck;
        let voiced = rms >= threshold && zcr_ok;

        if !self.in_speech {
            if voiced {
                self.speech_frames += 1;
                if self.speech_frames >= self.onset_frames {
                    self.in_speech = true;
                    self.silence_frames = 0;
                    return Some(VadEvent::SpeechStart);
                }
            } else {
                self.speech_frames = 0;
                // Adaptive noise floor update only on non-speech frames.
                let alpha = if rms < self.noise_floor_rms {
                    0.12
                } else {
                    0.02
                };
                self.noise_floor_rms =
                    (self.noise_floor_rms * (1.0 - alpha) + rms * alpha).clamp(0.002, 0.08);
            }
            None
        } else if voiced {
            self.silence_frames = 0;
            None
        } else {
            self.silence_frames += 1;
            if self.silence_frames >= self.hangover_frames {
                self.in_speech = false;
                self.speech_frames = 0;
                self.silence_frames = 0;
                return Some(VadEvent::SpeechEnd);
            }
            None
        }
    }
}

/// Killable local TTS wrapper (`say` on macOS using stdin so text cannot inject CLI flags).
pub struct LocalTts {
    child: Option<std::process::Child>,
    _temp: Option<crate::fsutil::TempFileGuard>,
}

impl Default for LocalTts {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalTts {
    pub fn new() -> Self {
        Self {
            child: None,
            _temp: None,
        }
    }

    pub fn speak(&mut self, text: &str) -> Result<(), String> {
        self.stop();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            use std::io::Write;
            use std::process::{Command, Stdio};
            let dir = crate::fsutil::private_temp_dir()?;
            let (mut f, guard) = crate::fsutil::create_private_temp(&dir, "tts-", ".txt")?;
            f.write_all(trimmed.as_bytes())
                .map_err(|e| format!("write tts temp: {e}"))?;
            drop(f);
            let child = Command::new("/usr/bin/say")
                .arg("-f")
                .arg(guard.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("spawn /usr/bin/say: {e}"))?;
            self.child = Some(child);
            self._temp = Some(guard);
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::io::Write;
            use std::os::windows::process::CommandExt;
            use std::process::{Command, Stdio};
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;

            let dir = crate::fsutil::private_temp_dir()?;
            let (mut f, guard) = crate::fsutil::create_private_temp(&dir, "tts-", ".txt")?;
            f.write_all(trimmed.as_bytes())
                .map_err(|e| format!("write tts temp: {e}"))?;
            drop(f);

            // Fixed static script reading path strictly from env var `FASTUSE_TTS_FILE` (zero string interpolation!).
            let ps_script = "Add-Type -AssemblyName System.Speech; \
                $p = $env:FASTUSE_TTS_FILE; \
                if ($p -and (Test-Path -LiteralPath $p)) { \
                    $txt = [System.IO.File]::ReadAllText($p, [System.Text.Encoding]::UTF8); \
                    $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
                    $s.Rate = 1; \
                    $s.Speak($txt) \
                }";
            let child = Command::new("powershell.exe")
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    ps_script,
                ])
                .env("FASTUSE_TTS_FILE", guard.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| format!("spawn Windows SAPI TTS: {e}"))?;
            self.child = Some(child);
            self._temp = Some(guard);
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = trimmed;
            Err("local TTS unavailable on this platform".into())
        }
    }

    pub fn is_speaking(&mut self) -> bool {
        if let Some(ref mut c) = self.child {
            match c.try_wait() {
                Ok(None) => return true,
                Ok(Some(_)) | Err(_) => {
                    self.child = None;
                    self._temp = None;
                }
            }
        }
        false
    }

    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self._temp = None;
    }
}

impl Drop for LocalTts {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Triple-buffered Windows `winmm` (`waveIn` + `waveOut`) full-duplex PCM16 audio engine
/// with `<= 256 KB` lock-free rings and `< 15 ms` immediate `waveOutReset` barge-in stop.
#[cfg(windows)]
pub mod win_audio {
    use super::*;
    use std::ffi::c_void;

    const NUM_BUFFERS: usize = 3;
    const WAVE_MAPPER: u32 = u32::MAX;
    const CALLBACK_FUNCTION: u32 = 0x0003_0000;
    const WIM_DATA: u32 = 0x03C0;
    const WOM_DONE: u32 = 0x03BD;

    #[repr(C)]
    #[derive(Clone, Copy)]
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
    #[derive(Clone, Copy)]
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

    impl Default for WaveHdr {
        fn default() -> Self {
            Self {
                lp_data: std::ptr::null_mut(),
                dw_buffer_length: 0,
                dw_bytes_recorded: 0,
                dw_user: 0,
                dw_flags: 0,
                dw_loops: 0,
                lp_next: std::ptr::null_mut(),
                reserved: 0,
            }
        }
    }

    type WaveInProc = unsafe extern "system" fn(
        hwi: *mut c_void,
        u_msg: u32,
        dw_instance: usize,
        dw_param1: usize,
        dw_param2: usize,
    );
    type WaveOutProc = unsafe extern "system" fn(
        hwo: *mut c_void,
        u_msg: u32,
        dw_instance: usize,
        dw_param1: usize,
        dw_param2: usize,
    );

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

        fn waveOutOpen(
            phwo: *mut *mut c_void,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveOutPrepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutWrite(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutReset(hwo: *mut c_void) -> u32;
        fn waveOutUnprepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutClose(hwo: *mut c_void) -> u32;
    }

    struct WinSharedCtx {
        input_ring: PcmRing,
        playback_ring: PcmRing,
        played_samples: AtomicU64,
        stopping: AtomicBool,
        flushing: AtomicBool,
        buffer_samples: usize,
    }

    unsafe extern "system" fn wave_in_cb(
        hwi: *mut c_void,
        u_msg: u32,
        dw_instance: usize,
        dw_param1: usize,
        _dw_param2: usize,
    ) {
        if u_msg != WIM_DATA || dw_instance == 0 || dw_param1 == 0 {
            return;
        }
        let ctx = &*(dw_instance as *const WinSharedCtx);
        if ctx.stopping.load(Ordering::Acquire) {
            return;
        }
        let hdr = &mut *(dw_param1 as *mut WaveHdr);
        let nsamples = (hdr.dw_bytes_recorded as usize) / 2;
        if nsamples > 0 && !hdr.lp_data.is_null() {
            let slice = std::slice::from_raw_parts(hdr.lp_data as *const i16, nsamples);
            ctx.input_ring.push(slice);
        }
        if !ctx.stopping.load(Ordering::Acquire) {
            hdr.dw_bytes_recorded = 0;
            let _ = waveInAddBuffer(hwi, hdr, std::mem::size_of::<WaveHdr>() as u32);
        }
    }

    unsafe extern "system" fn wave_out_cb(
        hwo: *mut c_void,
        u_msg: u32,
        dw_instance: usize,
        dw_param1: usize,
        _dw_param2: usize,
    ) {
        if u_msg != WOM_DONE || dw_instance == 0 || dw_param1 == 0 {
            return;
        }
        let ctx = &*(dw_instance as *const WinSharedCtx);
        let hdr = &mut *(dw_param1 as *mut WaveHdr);
        let prev_real = hdr.dw_user;
        hdr.dw_user = 0;
        if prev_real > 0 && !ctx.flushing.load(Ordering::Acquire) {
            ctx.played_samples
                .fetch_add(prev_real as u64, Ordering::Relaxed);
        }
        if ctx.stopping.load(Ordering::Acquire) || ctx.flushing.load(Ordering::Acquire) {
            return;
        }
        let n = ctx.buffer_samples;
        let dst = std::slice::from_raw_parts_mut(hdr.lp_data as *mut i16, n);
        let got = ctx.playback_ring.pop(dst);
        if got == 0 {
            return;
        }
        if got < n {
            dst[got..].fill(0);
        }
        hdr.dw_buffer_length = (n * 2) as u32;
        hdr.dw_user = got;
        let _ = waveOutWrite(hwo, hdr, std::mem::size_of::<WaveHdr>() as u32);
    }

    pub struct WinWaveAudioDuplex {
        sample_rate: u32,
        hwi: *mut c_void,
        hwo: *mut c_void,
        in_pcm: [Vec<i16>; NUM_BUFFERS],
        out_pcm: [Vec<i16>; NUM_BUFFERS],
        in_hdrs: Box<[WaveHdr; NUM_BUFFERS]>,
        out_hdrs: Box<[WaveHdr; NUM_BUFFERS]>,
        ctx_ptr: *mut WinSharedCtx,
        dsp: crate::realtime::dsp::DuplexVoiceDsp,
        started: bool,
    }

    unsafe impl Send for WinWaveAudioDuplex {}

    impl WinWaveAudioDuplex {
        pub fn new(sample_rate: u32) -> Self {
            let sr = sample_rate.max(8000);
            let buffer_samples = (sr as usize) / 50; // 20 ms
            let ctx = Box::new(WinSharedCtx {
                input_ring: PcmRing::new(DEFAULT_RING_SAMPLES),
                playback_ring: PcmRing::new(DEFAULT_RING_SAMPLES),
                played_samples: AtomicU64::new(0),
                stopping: AtomicBool::new(false),
                flushing: AtomicBool::new(false),
                buffer_samples,
            });
            Self {
                sample_rate: sr,
                hwi: std::ptr::null_mut(),
                hwo: std::ptr::null_mut(),
                in_pcm: [
                    vec![0i16; buffer_samples],
                    vec![0i16; buffer_samples],
                    vec![0i16; buffer_samples],
                ],
                out_pcm: [
                    vec![0i16; buffer_samples],
                    vec![0i16; buffer_samples],
                    vec![0i16; buffer_samples],
                ],
                in_hdrs: Box::new([WaveHdr::default(); NUM_BUFFERS]),
                out_hdrs: Box::new([WaveHdr::default(); NUM_BUFFERS]),
                ctx_ptr: Box::into_raw(ctx),
                dsp: crate::realtime::dsp::DuplexVoiceDsp::new(sr),
                started: false,
            }
        }

        fn pump_idle_output_buffers(&mut self) {
            if self.hwo.is_null() {
                return;
            }
            const WHDR_INQUEUE: u32 = 0x0000_0010;
            let sz = std::mem::size_of::<WaveHdr>() as u32;
            unsafe {
                let ctx = &*self.ctx_ptr;
                if ctx.playback_ring.is_empty() || ctx.flushing.load(Ordering::Acquire) {
                    return;
                }
                let n = ctx.buffer_samples;
                for i in 0..NUM_BUFFERS {
                    if (self.out_hdrs[i].dw_flags & WHDR_INQUEUE) != 0 {
                        continue;
                    }
                    let dst = &mut self.out_pcm[i][..n];
                    let got = ctx.playback_ring.pop(dst);
                    if got == 0 {
                        break;
                    }
                    if got < n {
                        dst[got..].fill(0);
                    }
                    self.out_hdrs[i].dw_buffer_length = (n * 2) as u32;
                    self.out_hdrs[i].dw_user = got;
                    let _ = waveOutWrite(self.hwo, &mut self.out_hdrs[i], sz);
                }
            }
        }

        fn stop_locked(&mut self) {
            let sz = std::mem::size_of::<WaveHdr>() as u32;
            unsafe {
                let ctx = &*self.ctx_ptr;
                ctx.stopping.store(true, Ordering::SeqCst);
                if !self.hwi.is_null() {
                    let _ = waveInStop(self.hwi);
                    let _ = waveInReset(self.hwi);
                    for i in 0..NUM_BUFFERS {
                        let _ = waveInUnprepareHeader(self.hwi, &mut self.in_hdrs[i], sz);
                    }
                    let _ = waveInClose(self.hwi);
                    self.hwi = std::ptr::null_mut();
                }
                if !self.hwo.is_null() {
                    let _ = waveOutReset(self.hwo);
                    for i in 0..NUM_BUFFERS {
                        let _ = waveOutUnprepareHeader(self.hwo, &mut self.out_hdrs[i], sz);
                    }
                    let _ = waveOutClose(self.hwo);
                    self.hwo = std::ptr::null_mut();
                }
                ctx.playback_ring.clear_stopped();
                self.started = false;
            }
        }
    }

    impl AudioDuplex for WinWaveAudioDuplex {
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        fn start(&mut self) -> Result<(), String> {
            if self.started {
                return Ok(());
            }
            let fmt = WaveFormatEx {
                w_format_tag: 1, // WAVE_FORMAT_PCM
                n_channels: 1,
                n_samples_per_sec: self.sample_rate,
                n_avg_bytes_per_sec: self.sample_rate * 2,
                n_block_align: 2,
                w_bits_per_sample: 16,
                cb_size: 0,
            };
            let sz = std::mem::size_of::<WaveHdr>() as u32;
            unsafe {
                let ctx = &*self.ctx_ptr;
                ctx.stopping.store(false, Ordering::Release);
                ctx.flushing.store(false, Ordering::Release);
                let byte_len = (ctx.buffer_samples * 2) as u32;

                if crate::platform::win::capsule::voice::mic() {
                    let irc = waveInOpen(
                        &mut self.hwi,
                        WAVE_MAPPER,
                        &fmt,
                        wave_in_cb as WaveInProc as usize,
                        self.ctx_ptr as usize,
                        CALLBACK_FUNCTION,
                    );
                    if irc != 0 || self.hwi.is_null() {
                        return Err(format!("waveInOpen failed (MMRESULT {irc})"));
                    }
                    for i in 0..NUM_BUFFERS {
                        self.in_hdrs[i] = WaveHdr {
                            lp_data: self.in_pcm[i].as_mut_ptr() as *mut u8,
                            dw_buffer_length: byte_len,
                            ..Default::default()
                        };
                        if waveInPrepareHeader(self.hwi, &mut self.in_hdrs[i], sz) != 0
                            || waveInAddBuffer(self.hwi, &mut self.in_hdrs[i], sz) != 0
                        {
                            self.stop_locked();
                            return Err("waveInPrepareHeader/AddBuffer failed".into());
                        }
                    }
                    if waveInStart(self.hwi) != 0 {
                        self.stop_locked();
                        return Err("waveInStart failed".into());
                    }
                }
                let orc = waveOutOpen(
                    &mut self.hwo,
                    WAVE_MAPPER,
                    &fmt,
                    wave_out_cb as WaveOutProc as usize,
                    self.ctx_ptr as usize,
                    CALLBACK_FUNCTION,
                );
                if orc != 0 || self.hwo.is_null() {
                    // Graceful output degradation on headless/speakerless servers: keep mic active.
                    self.hwo = std::ptr::null_mut();
                } else {
                    for i in 0..NUM_BUFFERS {
                        self.out_hdrs[i] = WaveHdr {
                            lp_data: self.out_pcm[i].as_mut_ptr() as *mut u8,
                            dw_buffer_length: byte_len,
                            ..Default::default()
                        };
                        if waveOutPrepareHeader(self.hwo, &mut self.out_hdrs[i], sz) != 0 {
                            let _ = waveOutClose(self.hwo);
                            self.hwo = std::ptr::null_mut();
                            break;
                        }
                    }
                }
            }
            self.started = true;
            Ok(())
        }

        fn read_chunk(&mut self, out: &mut [i16]) -> usize {
            let n = unsafe { (*self.ctx_ptr).input_ring.pop(out) };
            if n > 0 {
                self.dsp.process_capture_in_place(&mut out[..n]);
            }
            n
        }

        fn push_playback(&mut self, pcm: &[i16]) -> usize {
            if !self.started || pcm.is_empty() {
                return 0;
            }
            self.dsp.push_far_reference(pcm);
            let wrote = unsafe { (*self.ctx_ptr).playback_ring.push(pcm) };
            self.pump_idle_output_buffers();
            wrote
        }

        fn flush_playback_immediate(&mut self) -> Result<Duration, String> {
            let t0 = Instant::now();
            self.dsp.clear_far_reference();
            unsafe {
                let ctx = &*self.ctx_ptr;
                ctx.flushing.store(true, Ordering::SeqCst);
                ctx.playback_ring.request_flush();
                if !self.hwo.is_null() {
                    let _ = waveOutReset(self.hwo);
                }
                ctx.playback_ring.clear_stopped();
                ctx.flushing.store(false, Ordering::SeqCst);
            }
            Ok(t0.elapsed())
        }

        fn played_ms(&self) -> u64 {
            let samples = unsafe { (*self.ctx_ptr).played_samples.load(Ordering::Relaxed) };
            (samples.saturating_mul(1000)) / self.sample_rate as u64
        }

        fn is_playing(&self) -> bool {
            const WHDR_INQUEUE: u32 = 0x0000_0010;
            let ring_active = unsafe { !(*self.ctx_ptr).playback_ring.is_empty() };
            ring_active
                || self
                    .out_hdrs
                    .iter()
                    .any(|h| (h.dw_flags & WHDR_INQUEUE) != 0)
        }

        fn stop(&mut self) {
            self.stop_locked();
        }
    }

    impl Drop for WinWaveAudioDuplex {
        fn drop(&mut self) {
            self.stop_locked();
            unsafe {
                if !self.ctx_ptr.is_null() {
                    drop(Box::from_raw(self.ctx_ptr));
                    self.ctx_ptr = std::ptr::null_mut();
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub mod mac_audio {
    use super::*;
    use std::ffi::c_void;
    use std::sync::Arc;

    const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
    const K_LINEAR_PCM_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;
    const K_LINEAR_PCM_FLAG_IS_PACKED: u32 = 1 << 3;
    const NUM_BUFFERS: usize = 3;

    type OSStatus = i32;
    type AudioQueueRef = *mut c_void;
    type CFRunLoopRef = *const c_void;
    type CFStringRef = *const c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamBasicDescription {
        m_sample_rate: f64,
        m_format_id: u32,
        m_format_flags: u32,
        m_bytes_per_packet: u32,
        m_frames_per_packet: u32,
        m_bytes_per_frame: u32,
        m_channels_per_frame: u32,
        m_bits_per_channel: u32,
        m_reserved: u32,
    }

    #[repr(C)]
    struct AudioQueueBuffer {
        m_audio_data_bytes_capacity: u32,
        m_audio_data: *mut c_void,
        m_audio_data_byte_size: u32,
        m_user_data: *mut c_void,
        m_packet_description_capacity: u32,
        m_packet_descriptions: *mut c_void,
        m_packet_description_count: u32,
    }

    type AudioQueueInputCallback = extern "C" fn(
        in_user_data: *mut c_void,
        in_aq: AudioQueueRef,
        in_buffer: *mut AudioQueueBuffer,
        in_start_time: *const c_void,
        in_num_packet_descs: u32,
        in_packet_descs: *const c_void,
    );

    type AudioQueueOutputCallback = extern "C" fn(
        in_user_data: *mut c_void,
        in_aq: AudioQueueRef,
        in_buffer: *mut AudioQueueBuffer,
    );

    #[link(name = "AudioToolbox", kind = "framework")]
    extern "C" {
        fn AudioQueueNewInput(
            in_format: *const AudioStreamBasicDescription,
            in_callback_proc: AudioQueueInputCallback,
            in_user_data: *mut c_void,
            in_callback_run_loop: CFRunLoopRef,
            in_callback_run_loop_mode: CFStringRef,
            in_flags: u32,
            out_aq: *mut AudioQueueRef,
        ) -> OSStatus;
        fn AudioQueueNewOutput(
            in_format: *const AudioStreamBasicDescription,
            in_callback_proc: AudioQueueOutputCallback,
            in_user_data: *mut c_void,
            in_callback_run_loop: CFRunLoopRef,
            in_callback_run_loop_mode: CFStringRef,
            in_flags: u32,
            out_aq: *mut AudioQueueRef,
        ) -> OSStatus;
        fn AudioQueueAllocateBuffer(
            in_aq: AudioQueueRef,
            in_buffer_byte_size: u32,
            out_buffer: *mut *mut AudioQueueBuffer,
        ) -> OSStatus;
        fn AudioQueueEnqueueBuffer(
            in_aq: AudioQueueRef,
            in_buffer: *mut AudioQueueBuffer,
            in_num_packet_descs: u32,
            in_packet_descs: *const c_void,
        ) -> OSStatus;
        fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;
        fn AudioQueueStop(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
        fn AudioQueueReset(in_aq: AudioQueueRef) -> OSStatus;
        fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
    }

    fn pcm16_asbd(sample_rate: u32) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription {
            m_sample_rate: sample_rate as f64,
            m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            m_format_flags: K_LINEAR_PCM_FLAG_IS_SIGNED_INTEGER | K_LINEAR_PCM_FLAG_IS_PACKED,
            m_bytes_per_packet: 2,
            m_frames_per_packet: 1,
            m_bytes_per_frame: 2,
            m_channels_per_frame: 1,
            m_bits_per_channel: 16,
            m_reserved: 0,
        }
    }

    struct SharedCtx {
        input_ring: PcmRing,
        playback_ring: PcmRing,
        played_samples: AtomicU64,
        stopping: AtomicBool,
        flushing: AtomicBool,
        buffer_samples: usize,
    }

    extern "C" fn input_cb(
        user_data: *mut c_void,
        aq: AudioQueueRef,
        buf: *mut AudioQueueBuffer,
        _start_time: *const c_void,
        _num_descs: u32,
        _descs: *const c_void,
    ) {
        if user_data.is_null() || buf.is_null() {
            return;
        }
        unsafe {
            let ctx = &*(user_data as *const SharedCtx);
            if ctx.stopping.load(Ordering::Acquire) {
                return;
            }
            let bytes = (*buf).m_audio_data_byte_size as usize;
            let nsamples = bytes / 2;
            if nsamples > 0 && !(*buf).m_audio_data.is_null() {
                let slice = std::slice::from_raw_parts((*buf).m_audio_data as *const i16, nsamples);
                ctx.input_ring.push(slice);
            }
            if !ctx.stopping.load(Ordering::Acquire) {
                let _ = AudioQueueEnqueueBuffer(aq, buf, 0, std::ptr::null());
            }
        }
    }

    extern "C" fn output_cb(user_data: *mut c_void, aq: AudioQueueRef, buf: *mut AudioQueueBuffer) {
        if user_data.is_null() || buf.is_null() {
            return;
        }
        unsafe {
            let ctx = &*(user_data as *const SharedCtx);
            let prev_real = (*buf).m_user_data as usize;
            if prev_real > 0 && !ctx.flushing.load(Ordering::Acquire) {
                ctx.played_samples
                    .fetch_add(prev_real as u64, Ordering::Relaxed);
            }
            (*buf).m_user_data = std::ptr::null_mut();

            if ctx.stopping.load(Ordering::Acquire) || ctx.flushing.load(Ordering::Acquire) {
                return;
            }
            let cap_samples = ((*buf).m_audio_data_bytes_capacity as usize) / 2;
            let n = cap_samples.min(ctx.buffer_samples);
            let dst = std::slice::from_raw_parts_mut((*buf).m_audio_data as *mut i16, n);
            let got = ctx.playback_ring.pop(dst);
            if got < n {
                dst[got..].fill(0);
            }
            (*buf).m_audio_data_byte_size = (n * 2) as u32;
            (*buf).m_user_data = got as *mut c_void;
            if !ctx.stopping.load(Ordering::Acquire) && !ctx.flushing.load(Ordering::Acquire) {
                let _ = AudioQueueEnqueueBuffer(aq, buf, 0, std::ptr::null());
            }
        }
    }

    pub struct MacAudioQueueDuplex {
        sample_rate: u32,
        in_q: AudioQueueRef,
        out_q: AudioQueueRef,
        in_bufs: [*mut AudioQueueBuffer; NUM_BUFFERS],
        out_bufs: [*mut AudioQueueBuffer; NUM_BUFFERS],
        ctx_ptr: *mut SharedCtx,
        started: bool,
        out_running: bool,
    }

    // AudioQueueRef and SharedCtx pointer are owned exclusively by MacAudioQueueDuplex
    // and only disposed synchronously after AudioQueueDispose(..., true).
    unsafe impl Send for MacAudioQueueDuplex {}

    impl MacAudioQueueDuplex {
        pub fn new(sample_rate: u32) -> Self {
            let sr = sample_rate.max(8000);
            let buffer_samples = (sr as usize) / 50; // 20 ms buffers
            let ctx = Box::new(SharedCtx {
                input_ring: PcmRing::new(DEFAULT_RING_SAMPLES),
                playback_ring: PcmRing::new(DEFAULT_RING_SAMPLES),
                played_samples: AtomicU64::new(0),
                stopping: AtomicBool::new(false),
                flushing: AtomicBool::new(false),
                buffer_samples,
            });
            Self {
                sample_rate: sr,
                in_q: std::ptr::null_mut(),
                out_q: std::ptr::null_mut(),
                in_bufs: [std::ptr::null_mut(); NUM_BUFFERS],
                out_bufs: [std::ptr::null_mut(); NUM_BUFFERS],
                ctx_ptr: Box::into_raw(ctx),
                started: false,
                out_running: false,
            }
        }

        fn ensure_output_started(&mut self) -> Result<(), String> {
            if self.out_running || self.out_q.is_null() {
                return Ok(());
            }
            unsafe {
                let ctx = &*self.ctx_ptr;
                let n = ctx.buffer_samples;
                for &buf in &self.out_bufs {
                    if buf.is_null() {
                        continue;
                    }
                    let dst = std::slice::from_raw_parts_mut((*buf).m_audio_data as *mut i16, n);
                    let got = ctx.playback_ring.pop(dst);
                    if got < n {
                        dst[got..].fill(0);
                    }
                    (*buf).m_audio_data_byte_size = (n * 2) as u32;
                    (*buf).m_user_data = got as *mut c_void;
                    let rc = AudioQueueEnqueueBuffer(self.out_q, buf, 0, std::ptr::null());
                    if rc != 0 {
                        return Err(format!("AudioQueueEnqueueBuffer(out) failed: {rc}"));
                    }
                }
                let rc = AudioQueueStart(self.out_q, std::ptr::null());
                if rc != 0 {
                    return Err(format!("AudioQueueStart(out) failed: {rc}"));
                }
                self.out_running = true;
            }
            Ok(())
        }
    }

    impl AudioDuplex for MacAudioQueueDuplex {
        fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        fn start(&mut self) -> Result<(), String> {
            if self.started {
                return Ok(());
            }
            let asbd = pcm16_asbd(self.sample_rate);
            unsafe {
                let ctx = &*self.ctx_ptr;
                ctx.stopping.store(false, Ordering::Release);
                ctx.flushing.store(false, Ordering::Release);
                let byte_size = (ctx.buffer_samples * 2) as u32;

                let rc = AudioQueueNewInput(
                    &asbd,
                    input_cb,
                    self.ctx_ptr as *mut c_void,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    &mut self.in_q,
                );
                if rc != 0 || self.in_q.is_null() {
                    return Err(format!("AudioQueueNewInput failed (OSStatus {rc})"));
                }
                for slot in &mut self.in_bufs {
                    let brc = AudioQueueAllocateBuffer(self.in_q, byte_size, slot);
                    if brc != 0 || slot.is_null() {
                        self.stop_locked();
                        return Err(format!("AudioQueueAllocateBuffer(in) failed: {brc}"));
                    }
                    let erc = AudioQueueEnqueueBuffer(self.in_q, *slot, 0, std::ptr::null());
                    if erc != 0 {
                        self.stop_locked();
                        return Err(format!("AudioQueueEnqueueBuffer(in) failed: {erc}"));
                    }
                }
                let src = AudioQueueStart(self.in_q, std::ptr::null());
                if src != 0 {
                    self.stop_locked();
                    return Err(format!("AudioQueueStart(in) failed: {src}"));
                }

                let orc = AudioQueueNewOutput(
                    &asbd,
                    output_cb,
                    self.ctx_ptr as *mut c_void,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    &mut self.out_q,
                );
                if orc != 0 || self.out_q.is_null() {
                    self.stop_locked();
                    return Err(format!("AudioQueueNewOutput failed (OSStatus {orc})"));
                }
                for slot in &mut self.out_bufs {
                    let brc = AudioQueueAllocateBuffer(self.out_q, byte_size, slot);
                    if brc != 0 || slot.is_null() {
                        self.stop_locked();
                        return Err(format!("AudioQueueAllocateBuffer(out) failed: {brc}"));
                    }
                }
            }
            self.started = true;
            Ok(())
        }

        fn read_chunk(&mut self, out: &mut [i16]) -> usize {
            unsafe { (*self.ctx_ptr).input_ring.pop(out) }
        }

        fn push_playback(&mut self, pcm: &[i16]) -> usize {
            if pcm.is_empty() {
                return 0;
            }
            if !self.started {
                return 0;
            }
            let wrote = unsafe { (*self.ctx_ptr).playback_ring.push(pcm) };
            let _ = self.ensure_output_started();
            wrote
        }

        fn flush_playback_immediate(&mut self) -> Result<Duration, String> {
            let t0 = Instant::now();
            unsafe {
                let ctx = &*self.ctx_ptr;
                ctx.flushing.store(true, Ordering::SeqCst);
                ctx.playback_ring.request_flush();
                if !self.out_q.is_null() {
                    let _ = AudioQueueStop(self.out_q, 1);
                    let _ = AudioQueueReset(self.out_q);
                }
                ctx.playback_ring.clear_stopped();
                self.out_running = false;
                ctx.flushing.store(false, Ordering::SeqCst);
            }
            Ok(t0.elapsed())
        }

        fn played_ms(&self) -> u64 {
            let samples = unsafe { (*self.ctx_ptr).played_samples.load(Ordering::Relaxed) };
            (samples.saturating_mul(1000)) / self.sample_rate as u64
        }

        fn is_playing(&self) -> bool {
            unsafe { !(*self.ctx_ptr).playback_ring.is_empty() }
        }

        fn stop(&mut self) {
            self.stop_locked();
        }
    }

    impl MacAudioQueueDuplex {
        fn stop_locked(&mut self) {
            unsafe {
                let ctx = &*self.ctx_ptr;
                ctx.stopping.store(true, Ordering::SeqCst);
                if !self.in_q.is_null() {
                    let _ = AudioQueueStop(self.in_q, 1);
                    let _ = AudioQueueDispose(self.in_q, 1);
                    self.in_q = std::ptr::null_mut();
                }
                if !self.out_q.is_null() {
                    let _ = AudioQueueStop(self.out_q, 1);
                    let _ = AudioQueueDispose(self.out_q, 1);
                    self.out_q = std::ptr::null_mut();
                }
                self.in_bufs = [std::ptr::null_mut(); NUM_BUFFERS];
                self.out_bufs = [std::ptr::null_mut(); NUM_BUFFERS];
                ctx.playback_ring.clear_stopped();
                self.started = false;
                self.out_running = false;
            }
        }
    }

    impl Drop for MacAudioQueueDuplex {
        fn drop(&mut self) {
            self.stop();
            unsafe {
                if !self.ctx_ptr.is_null() {
                    drop(Box::from_raw(self.ctx_ptr));
                    self.ctx_ptr = std::ptr::null_mut();
                }
            }
        }
    }

    /// Push-to-talk 16 kHz mono PCM16 capture via macOS AudioQueue (used by `src/voice.rs`).
    pub fn capture_macos_ptt(
        max_seconds: u64,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Vec<i16>, String> {
        use std::io::BufRead;
        let max_s = max_seconds.clamp(1, 30);
        let mut dev = MacAudioQueueDuplex::new(16_000);
        dev.start()?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let sf2 = stop_flag.clone();
        let cf2 = cancel.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            if std::io::stdin().lock().read_line(&mut line).is_ok() {
                let t = line.trim().to_ascii_lowercase();
                if t == "c" || t == "cancel" || t == "esc" {
                    cf2.store(true, Ordering::SeqCst);
                }
                sf2.store(true, Ordering::SeqCst);
            }
        });

        let mut pcm = Vec::with_capacity((max_s as usize) * 16_000);
        let mut chunk = [0i16; 640];
        let deadline = Instant::now() + Duration::from_secs(max_s);
        while !stop_flag.load(Ordering::SeqCst)
            && !cancel.load(Ordering::SeqCst)
            && Instant::now() < deadline
        {
            let n = dev.read_chunk(&mut chunk);
            if n > 0 {
                pcm.extend_from_slice(&chunk[..n]);
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        dev.stop();
        Ok(pcm)
    }
}

/// Convert little-endian PCM16 bytes to `i16` samples.
pub fn pcm_le_bytes_to_i16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(i16::from_le_bytes)
        .collect()
}

/// Convert `i16` samples to little-endian PCM16 bytes.
pub fn pcm_i16_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_tone(sample_rate: u32, freq_hz: f32, amp: i16, ms: usize) -> Vec<i16> {
        let n = (sample_rate as usize * ms) / 1000;
        (0..n)
            .map(|i| {
                let t = i as f32 / sample_rate as f32;
                ((t * freq_hz * std::f32::consts::TAU).sin() * amp as f32) as i16
            })
            .collect()
    }

    #[test]
    fn pcm_ring_bounds_and_flush() {
        let r = PcmRing::new(1024);
        assert!(r.byte_size() <= MAX_RING_BYTES);
        let big = PcmRing::new(1_000_000);
        assert!(big.byte_size() <= MAX_RING_BYTES);

        let src: Vec<i16> = (0..1024).collect();
        assert_eq!(r.push(&src), 1024);
        assert_eq!(r.push(&[7, 8]), 0);
        assert_eq!(r.dropped_samples(), 2);

        let mut dst = [0i16; 256];
        assert_eq!(r.pop(&mut dst), 256);
        assert_eq!(dst[0], 0);
        assert_eq!(dst[255], 255);

        r.request_flush();
        assert_eq!(r.pop(&mut dst), 0);
        assert!(r.is_empty());
    }

    #[test]
    fn vad_onset_hangover_and_playback_ducking() {
        let sr = 16_000;
        let mut vad = Vad::new(sr);
        let silence = vec![0i16; (sr as usize * 100) / 1000];
        assert!(vad.process_samples(&silence, false).is_empty());

        // 120 ms speech triggers SpeechStart.
        let speech = synth_tone(sr, 440.0, 6000, 140);
        let evs = vad.process_samples(&speech, false);
        assert_eq!(evs, vec![VadEvent::SpeechStart]);
        assert!(vad.is_speaking());

        // Short 200 ms pause stays in speech (hangover is 500 ms).
        let short_gap = vec![0i16; (sr as usize * 200) / 1000];
        assert!(vad.process_samples(&short_gap, false).is_empty());

        // Remaining 360 ms silence ends utterance.
        let rest_gap = vec![0i16; (sr as usize * 360) / 1000];
        assert_eq!(
            vad.process_samples(&rest_gap, false),
            vec![VadEvent::SpeechEnd]
        );
        assert!(!vad.is_speaking());

        // Quiet speaker echo (~0.03 RMS) is ducked while playback is active.
        let echo = synth_tone(sr, 440.0, 1400, 200);
        assert!(vad.process_samples(&echo, true).is_empty());
    }

    #[test]
    fn mock_audio_tracks_played_ms_and_flush() {
        let mut dev = MockAudioDuplex::new(24_000);
        dev.start().unwrap();
        let tone = synth_tone(24_000, 300.0, 1000, 200);
        assert_eq!(dev.push_playback(&tone), tone.len());
        dev.advance_playback_ms(80);
        assert_eq!(dev.played_ms(), 80);
        assert!(dev.is_playing());
        let dt = dev.flush_playback_immediate().unwrap();
        assert!(dt < Duration::from_millis(15));
        assert!(!dev.is_playing());
        assert_eq!(dev.flush_count, 1);
    }
}
