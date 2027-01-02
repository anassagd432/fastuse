//! Provider-agnostic realtime duplex voice/vision interface and events.

use std::time::Duration;

use serde_json::Value;

#[derive(Clone, Debug)]
pub struct RealtimeToolDecl {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProviderEvent {
    AudioOut {
        pcm: Vec<i16>,
        sample_rate: u32,
        item_id: Option<String>,
    },
    TranscriptUser {
        text: String,
        is_final: bool,
    },
    TranscriptAssistant {
        text: String,
        is_final: bool,
        item_id: Option<String>,
    },
    ToolCall {
        call_id: String,
        name: String,
        args: Value,
    },
    ToolCancel {
        call_ids: Vec<String>,
    },
    SpeechStarted,
    SpeechStopped,
    Error(String),
    Closed(String),
}

pub trait RealtimeProvider: Send {
    fn name(&self) -> &'static str;
    /// Expected input PCM16 mono sample rate (e.g., 24_000 for OpenAI, 16_000 for Gemini/Local).
    fn sample_rate(&self) -> u32;
    fn send_audio(&mut self, pcm: &[i16]) -> Result<(), String>;
    fn send_context_delta(&mut self, text: &str, image_jpeg: Option<&[u8]>) -> Result<(), String>;
    #[cfg(windows)]
    fn send_instruction(&mut self, _text: &str) -> Result<(), String> {
        Err("Typed instructions require OpenAI or Gemini".into())
    }
    fn send_tool_result(
        &mut self,
        call_id: &str,
        name: &str,
        result_json: &Value,
    ) -> Result<(), String>;
    fn cancel_response(&mut self, item_id: Option<&str>, audio_end_ms: u64) -> Result<(), String>;
    fn poll_events(&mut self, timeout: Duration) -> Result<Vec<ProviderEvent>, String>;
    fn close(&mut self) -> Result<(), String>;
}
