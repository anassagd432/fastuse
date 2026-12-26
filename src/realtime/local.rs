//! Zero-key local fallback composing `Vad -> voice::encode_wav -> Transcriber -> runner -> LocalTts`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::redact::Redactor;
use crate::voice::{self, Transcriber};

use super::audio::{pcm_i16_to_le_bytes, LocalTts, Vad, VadEvent};
use super::provider::{ProviderEvent, RealtimeProvider};

pub const LOCAL_SAMPLE_RATE: u32 = 16_000;

pub type RunnerFn = Box<dyn FnMut(&str, &str) -> Result<String, String> + Send>;
pub type TtsSink = Box<dyn FnMut(&str) -> Result<(), String> + Send>;

pub struct LocalFallbackProvider {
    vad: Vad,
    transcriber: Arc<dyn Transcriber + Send + Sync>,
    runner: RunnerFn,
    tts: LocalTts,
    custom_tts: Option<TtsSink>,
    redactor: Redactor,
    utterance_pcm: Vec<i16>,
    last_context: String,
    events: VecDeque<ProviderEvent>,
}

impl LocalFallbackProvider {
    pub fn new(
        transcriber: Arc<dyn Transcriber + Send + Sync>,
        runner: RunnerFn,
        redactor: Redactor,
    ) -> Self {
        Self {
            vad: Vad::new(LOCAL_SAMPLE_RATE),
            transcriber,
            runner,
            tts: LocalTts::new(),
            custom_tts: None,
            redactor,
            utterance_pcm: Vec::new(),
            last_context: String::new(),
            events: VecDeque::new(),
        }
    }

    #[allow(dead_code)]
    pub fn with_custom_tts(mut self, tts: TtsSink) -> Self {
        self.custom_tts = Some(tts);
        self
    }

    fn flush_utterance(&mut self) -> Result<(), String> {
        let pcm = std::mem::take(&mut self.utterance_pcm);
        if pcm.is_empty() {
            return Ok(());
        }
        let wav = voice::encode_wav(&pcm_i16_to_le_bytes(&pcm), LOCAL_SAMPLE_RATE, 1, 16);
        let raw_text = self
            .transcriber
            .transcribe(&wav)
            .map_err(|e| self.redactor.redact_str(&e))?;
        let text = raw_text.trim().to_string();
        if text.is_empty() {
            return Ok(());
        }
        self.events.push_back(ProviderEvent::TranscriptUser {
            text: self.redactor.redact_str(&text),
            is_final: true,
        });

        let reply =
            (self.runner)(&text, &self.last_context).map_err(|e| self.redactor.redact_str(&e))?;
        let clean_reply = self.redactor.redact_str(reply.trim());
        self.events.push_back(ProviderEvent::TranscriptAssistant {
            text: clean_reply.clone(),
            is_final: true,
            item_id: None,
        });
        if !clean_reply.is_empty() {
            if let Some(ref mut sink) = self.custom_tts {
                let _ = sink(&clean_reply);
            } else {
                let _ = self.tts.speak(&clean_reply);
            }
        }
        Ok(())
    }
}

impl RealtimeProvider for LocalFallbackProvider {
    fn name(&self) -> &'static str {
        "local"
    }

    fn sample_rate(&self) -> u32 {
        LOCAL_SAMPLE_RATE
    }

    fn send_audio(&mut self, pcm: &[i16]) -> Result<(), String> {
        let playback_active = self.tts.is_speaking();
        let evs = self.vad.process_samples(pcm, playback_active);
        if self.vad.is_speaking() || evs.contains(&VadEvent::SpeechStart) {
            self.utterance_pcm.extend_from_slice(pcm);
        }
        for ev in evs {
            match ev {
                VadEvent::SpeechStart => {
                    self.tts.stop();
                    self.utterance_pcm.clear();
                    self.utterance_pcm.extend_from_slice(pcm);
                    self.events.push_back(ProviderEvent::SpeechStarted);
                }
                VadEvent::SpeechEnd => {
                    self.events.push_back(ProviderEvent::SpeechStopped);
                    if let Err(e) = self.flush_utterance() {
                        self.events.push_back(ProviderEvent::Error(e));
                    }
                }
            }
        }
        Ok(())
    }

    fn send_context_delta(&mut self, text: &str, _image_jpeg: Option<&[u8]>) -> Result<(), String> {
        self.last_context = self.redactor.redact_str(text);
        Ok(())
    }

    fn send_tool_result(
        &mut self,
        _call_id: &str,
        _name: &str,
        _result_json: &Value,
    ) -> Result<(), String> {
        // Local fallback executes tools inside its injected runner closure.
        Ok(())
    }

    fn cancel_response(
        &mut self,
        _item_id: Option<&str>,
        _audio_end_ms: u64,
    ) -> Result<(), String> {
        self.tts.stop();
        self.utterance_pcm.clear();
        self.vad.reset();
        Ok(())
    }

    fn poll_events(&mut self, _timeout: Duration) -> Result<Vec<ProviderEvent>, String> {
        Ok(self.events.drain(..).collect())
    }

    fn close(&mut self) -> Result<(), String> {
        self.tts.stop();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct StaticTranscriber(&'static str);
    impl Transcriber for StaticTranscriber {
        fn transcribe(&self, wav_bytes: &[u8]) -> Result<String, String> {
            assert!(wav_bytes.starts_with(b"RIFF"));
            Ok(self.0.into())
        }
    }

    #[test]
    fn local_fallback_runs_vad_stt_runner_and_tts() {
        let spoken = Arc::new(Mutex::new(Vec::<String>::new()));
        let spoken2 = spoken.clone();
        let mut p = LocalFallbackProvider::new(
            Arc::new(StaticTranscriber("check mail")),
            Box::new(|text, ctx| Ok(format!("done:{text}:{ctx}"))),
            Redactor::new(),
        )
        .with_custom_tts(Box::new(move |s| {
            spoken2.lock().unwrap().push(s.to_string());
            Ok(())
        }));

        p.send_context_delta("inbox", None).unwrap();
        let speech: Vec<i16> = (0..(16_000 * 140 / 1000))
            .map(|i| {
                (((i as f32 / 16_000.0) * 440.0 * std::f32::consts::TAU).sin() * 6000.0) as i16
            })
            .collect();
        let silence = vec![0i16; 16_000 * 600 / 1000];
        p.send_audio(&speech).unwrap();
        p.send_audio(&silence).unwrap();

        let evs = p.poll_events(Duration::from_millis(10)).unwrap();
        assert!(evs
            .iter()
            .any(|e| matches!(e, ProviderEvent::SpeechStarted)));
        assert!(evs.iter().any(|e| matches!(
            e,
            ProviderEvent::TranscriptUser { text, is_final: true } if text == "check mail"
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            ProviderEvent::TranscriptAssistant { text, is_final: true, .. } if text == "done:check mail:inbox"
        )));
        assert_eq!(
            spoken.lock().unwrap().as_slice(),
            &["done:check mail:inbox"]
        );
    }
}
