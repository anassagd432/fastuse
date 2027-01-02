//! OpenAI Realtime API WebSocket client (PCM16 24 kHz duplex audio + function calls + truncate).

use std::collections::HashMap;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};

use crate::redact::Redactor;

use super::audio::{pcm_i16_to_le_bytes, pcm_le_bytes_to_i16};
use super::provider::{ProviderEvent, RealtimeProvider, RealtimeToolDecl};
use super::ws::{parse_ws_url, redact_ws_url, WsClient, WsFrame};

pub const DEFAULT_OPENAI_REALTIME_URL: &str = "wss://api.openai.com/v1/realtime";
pub const DEFAULT_OPENAI_REALTIME_MODEL: &str = "gpt-4o-realtime-preview";
pub const OPENAI_SAMPLE_RATE: u32 = 24_000;

pub struct OpenAiRealtimeConfig {
    pub api_key: String,
    pub model: String,
    pub base_url: Option<String>,
    pub voice: Option<String>,
    pub instructions: String,
    pub tools: Vec<RealtimeToolDecl>,
    pub redactor: Redactor,
}

pub struct OpenAiRealtimeProvider {
    ws: WsClient,
    redactor: Redactor,
    pending_args: HashMap<String, String>,
    call_names: HashMap<String, String>,
}

impl OpenAiRealtimeProvider {
    pub fn connect(cfg: OpenAiRealtimeConfig) -> Result<Self, String> {
        let key = cfg.api_key.trim();
        if key.is_empty() {
            return Err("set OPENAI_API_KEY for OpenAI Realtime".into());
        }
        if key.contains('\r') || key.contains('\n') {
            return Err("OPENAI_API_KEY contains invalid control characters".into());
        }
        cfg.redactor.register_secret(key);

        let model = if cfg.model.trim().is_empty() {
            DEFAULT_OPENAI_REALTIME_MODEL
        } else {
            cfg.model.trim()
        };
        let url = match cfg
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(custom) => {
                if custom.contains('?') {
                    custom.to_string()
                } else {
                    format!("{custom}?model={}", percent_encode_param(model))
                }
            }
            None => format!(
                "{DEFAULT_OPENAI_REALTIME_URL}?model={}",
                percent_encode_param(model)
            ),
        };
        let parsed = parse_ws_url(&url)?;
        if !parsed.tls && !parsed.is_loopback() {
            return Err(format!(
                "refusing insecure ws:// connection to non-loopback host ({})",
                redact_ws_url(&url)
            ));
        }

        let auth = format!("Bearer {key}");
        let mut ws = WsClient::connect(
            &url,
            &[("Authorization", &auth), ("OpenAI-Beta", "realtime=v1")],
        )
        .map_err(|e| cfg.redactor.redact_str(&e))?;

        let tools_json: Vec<Value> = cfg
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters
                })
            })
            .collect();

        let mut session = json!({
            "modalities": ["audio", "text"],
            "instructions": cfg.instructions,
            "input_audio_format": "pcm16",
            "output_audio_format": "pcm16",
            "input_audio_transcription": { "model": "whisper-1" },
            "turn_detection": {
                "type": "server_vad",
                "create_response": true,
                "interrupt_response": false
            },
            "tools": tools_json,
            "tool_choice": "auto"
        });
        if let Some(voice) = cfg.voice.as_deref().filter(|s| !s.trim().is_empty()) {
            session["voice"] = json!(voice.trim());
        }

        let update = json!({
            "type": "session.update",
            "session": session
        });
        ws.send_text(&update.to_string())
            .map_err(|e| cfg.redactor.redact_str(&e))?;

        Ok(Self {
            ws,
            redactor: cfg.redactor,
            pending_args: HashMap::new(),
            call_names: HashMap::new(),
        })
    }

    fn handle_json(&mut self, v: &Value, out: &mut Vec<ProviderEvent>) {
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "response.audio.delta" => {
                if let Some(b64) = v.get("delta").and_then(Value::as_str) {
                    if let Ok(bytes) = B64.decode(b64) {
                        let item_id = v.get("item_id").and_then(Value::as_str).map(String::from);
                        out.push(ProviderEvent::AudioOut {
                            pcm: pcm_le_bytes_to_i16(&bytes),
                            sample_rate: OPENAI_SAMPLE_RATE,
                            item_id,
                        });
                    }
                }
            }
            "response.audio_transcript.delta" => {
                if let Some(text) = v.get("delta").and_then(Value::as_str) {
                    let item_id = v.get("item_id").and_then(Value::as_str).map(String::from);
                    out.push(ProviderEvent::TranscriptAssistant {
                        text: text.to_string(),
                        is_final: false,
                        item_id,
                    });
                }
            }
            "response.audio_transcript.done" => {
                if let Some(text) = v.get("transcript").and_then(Value::as_str) {
                    let item_id = v.get("item_id").and_then(Value::as_str).map(String::from);
                    out.push(ProviderEvent::TranscriptAssistant {
                        text: text.to_string(),
                        is_final: true,
                        item_id,
                    });
                }
            }
            "conversation.item.input_audio_transcription.completed" => {
                if let Some(text) = v.get("transcript").and_then(Value::as_str) {
                    out.push(ProviderEvent::TranscriptUser {
                        text: text.to_string(),
                        is_final: true,
                    });
                }
            }
            "response.output_item.added" => {
                if let Some(item) = v.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        if let (Some(cid), Some(name)) = (
                            item.get("call_id").and_then(Value::as_str),
                            item.get("name").and_then(Value::as_str),
                        ) {
                            self.call_names.insert(cid.to_string(), name.to_string());
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let cid = v
                    .get("call_id")
                    .or_else(|| v.get("item_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let delta = v.get("delta").and_then(Value::as_str).unwrap_or("");
                if !cid.is_empty() && !delta.is_empty() {
                    self.pending_args
                        .entry(cid.to_string())
                        .or_default()
                        .push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                let cid = v
                    .get("call_id")
                    .or_else(|| v.get("item_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = v
                    .get("name")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| self.call_names.remove(&cid))
                    .unwrap_or_default();
                let raw_args = v
                    .get("arguments")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| self.pending_args.remove(&cid))
                    .unwrap_or_else(|| "{}".into());
                self.pending_args.remove(&cid);
                let args: Value = serde_json::from_str(&raw_args).unwrap_or_else(|_| json!({}));
                if !cid.is_empty() && !name.is_empty() {
                    out.push(ProviderEvent::ToolCall {
                        call_id: cid,
                        name,
                        args,
                    });
                }
            }
            "input_audio_buffer.speech_started" => {
                out.push(ProviderEvent::SpeechStarted);
            }
            "input_audio_buffer.speech_stopped" => {
                out.push(ProviderEvent::SpeechStopped);
            }
            "error" => {
                let msg = v
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("OpenAI Realtime error");
                out.push(ProviderEvent::Error(self.redactor.redact_str(msg)));
            }
            _ => {}
        }
    }
}

impl RealtimeProvider for OpenAiRealtimeProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    fn sample_rate(&self) -> u32 {
        OPENAI_SAMPLE_RATE
    }

    fn send_audio(&mut self, pcm: &[i16]) -> Result<(), String> {
        if pcm.is_empty() {
            return Ok(());
        }
        let b64 = B64.encode(pcm_i16_to_le_bytes(pcm));
        let msg = json!({
            "type": "input_audio_buffer.append",
            "audio": b64
        });
        self.ws
            .send_text(&msg.to_string())
            .map_err(|e| self.redactor.redact_str(&e))
    }

    fn send_context_delta(&mut self, text: &str, image_jpeg: Option<&[u8]>) -> Result<(), String> {
        let mut content = Vec::new();
        if !text.trim().is_empty() {
            content.push(json!({
                "type": "input_text",
                "text": text
            }));
        }
        if let Some(jpeg) = image_jpeg {
            if !jpeg.is_empty() {
                content.push(json!({
                    "type": "input_image",
                    "image_url": format!("data:image/jpeg;base64,{}", B64.encode(jpeg))
                }));
            }
        }
        if content.is_empty() {
            return Ok(());
        }
        let msg = json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": content
            }
        });
        self.ws
            .send_text(&msg.to_string())
            .map_err(|e| self.redactor.redact_str(&e))
    }

    #[cfg(windows)]
    fn send_instruction(&mut self, text: &str) -> Result<(), String> {
        self.send_context_delta(text, None)?;
        self.ws
            .send_text(&json!({"type":"response.create"}).to_string())
            .map_err(|e| self.redactor.redact_str(&e))
    }
    fn send_tool_result(
        &mut self,
        call_id: &str,
        _name: &str,
        result_json: &Value,
    ) -> Result<(), String> {
        let create = json!({
            "type": "conversation.item.create",
            "item": {
                "type": "function_call_output",
                "call_id": call_id,
                "output": result_json.to_string()
            }
        });
        self.ws
            .send_text(&create.to_string())
            .map_err(|e| self.redactor.redact_str(&e))?;
        self.ws
            .send_text(&json!({ "type": "response.create" }).to_string())
            .map_err(|e| self.redactor.redact_str(&e))
    }

    fn cancel_response(&mut self, item_id: Option<&str>, audio_end_ms: u64) -> Result<(), String> {
        self.ws
            .send_text(&json!({ "type": "response.cancel" }).to_string())
            .map_err(|e| self.redactor.redact_str(&e))?;
        if let Some(id) = item_id.filter(|s| !s.is_empty()) {
            let trunc = json!({
                "type": "conversation.item.truncate",
                "item_id": id,
                "content_index": 0,
                "audio_end_ms": audio_end_ms
            });
            self.ws
                .send_text(&trunc.to_string())
                .map_err(|e| self.redactor.redact_str(&e))?;
        }
        Ok(())
    }

    fn poll_events(&mut self, timeout: Duration) -> Result<Vec<ProviderEvent>, String> {
        let mut out = Vec::new();
        match self
            .ws
            .poll_frame(timeout)
            .map_err(|e| self.redactor.redact_str(&e))?
        {
            None => {}
            Some(WsFrame::Text(txt)) => {
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    self.handle_json(&v, &mut out);
                }
            }
            Some(WsFrame::Binary(bytes)) => {
                if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                    self.handle_json(&v, &mut out);
                }
            }
            Some(WsFrame::Close(code, reason)) => {
                out.push(ProviderEvent::Closed(format!(
                    "close({}): {}",
                    code.unwrap_or(1000),
                    self.redactor.redact_str(&reason)
                )));
            }
            Some(WsFrame::Pong(_)) => {}
        }
        Ok(out)
    }

    fn close(&mut self) -> Result<(), String> {
        self.ws.close().map_err(|e| self.redactor.redact_str(&e))
    }
}

fn percent_encode_param(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realtime::ws::test_util::{
        read_client_frame, spawn_mock_ws_server, write_server_frame,
    };

    #[test]
    fn openai_handshake_audio_tool_assembly_and_truncate() {
        let (url, jh) = spawn_mock_ws_server(|mut sock, headers, req_line| {
            assert!(req_line.contains("model=gpt-4o-realtime-preview"));
            assert!(headers
                .iter()
                .any(|(k, v)| k == "authorization" && v == "Bearer sk-test-openai-key-12345"));
            assert!(headers
                .iter()
                .any(|(k, v)| k == "openai-beta" && v == "realtime=v1"));

            // session.update
            let (_, _, b1) = read_client_frame(&mut sock);
            let s: Value = serde_json::from_slice(&b1).unwrap();
            assert_eq!(s["type"], "session.update");
            assert_eq!(s["session"]["input_audio_format"], "pcm16");

            // input_audio_buffer.append
            let (_, _, b2) = read_client_frame(&mut sock);
            let a: Value = serde_json::from_slice(&b2).unwrap();
            assert_eq!(a["type"], "input_audio_buffer.append");

            // response.cancel + conversation.item.truncate
            let (_, _, b3) = read_client_frame(&mut sock);
            let c: Value = serde_json::from_slice(&b3).unwrap();
            assert_eq!(c["type"], "response.cancel");
            let (_, _, b4) = read_client_frame(&mut sock);
            let tr: Value = serde_json::from_slice(&b4).unwrap();
            assert_eq!(tr["type"], "conversation.item.truncate");
            assert_eq!(tr["item_id"], "item-77");
            assert_eq!(tr["content_index"], 0);
            assert_eq!(tr["audio_end_ms"], 420);

            // Stream fragmented function call arguments
            write_server_frame(
                &mut sock,
                true,
                0x1,
                json!({
                    "type": "response.output_item.added",
                    "item": { "type": "function_call", "call_id": "c1", "name": "list_windows" }
                })
                .to_string()
                .as_bytes(),
            );
            write_server_frame(
                &mut sock,
                true,
                0x1,
                json!({
                    "type": "response.function_call_arguments.delta",
                    "call_id": "c1",
                    "delta": "{\"fil"
                })
                .to_string()
                .as_bytes(),
            );
            write_server_frame(
                &mut sock,
                true,
                0x1,
                json!({
                    "type": "response.function_call_arguments.done",
                    "call_id": "c1",
                    "arguments": "{\"filter\":\"mail\"}"
                })
                .to_string()
                .as_bytes(),
            );
        });

        let redactor = Redactor::new();
        let mut p = OpenAiRealtimeProvider::connect(OpenAiRealtimeConfig {
            api_key: "sk-test-openai-key-12345".into(),
            model: DEFAULT_OPENAI_REALTIME_MODEL.into(),
            base_url: Some(url),
            voice: Some("alloy".into()),
            instructions: "be helpful".into(),
            tools: vec![RealtimeToolDecl {
                name: "list_windows".into(),
                description: "List windows".into(),
                parameters: json!({"type": "object"}),
            }],
            redactor,
        })
        .unwrap();

        p.send_audio(&[100, -100, 200]).unwrap();
        p.cancel_response(Some("item-77"), 420).unwrap();

        let mut got_tool = None;
        for _ in 0..6 {
            for ev in p.poll_events(Duration::from_millis(200)).unwrap() {
                if let ProviderEvent::ToolCall {
                    call_id,
                    name,
                    args,
                } = ev
                {
                    got_tool = Some((call_id, name, args));
                }
            }
            if got_tool.is_some() {
                break;
            }
        }
        let (cid, name, args) = got_tool.unwrap();
        assert_eq!(cid, "c1");
        assert_eq!(name, "list_windows");
        assert_eq!(args["filter"], "mail");
        let _ = p.close();
        jh.join().unwrap();
    }

    #[test]
    fn openai_rejects_non_loopback_plaintext_ws() {
        let res = OpenAiRealtimeProvider::connect(OpenAiRealtimeConfig {
            api_key: "sk-test-key-99999".into(),
            model: DEFAULT_OPENAI_REALTIME_MODEL.into(),
            base_url: Some("ws://api.openai.com/v1/realtime".into()),
            voice: None,
            instructions: "".into(),
            tools: vec![],
            redactor: Redactor::new(),
        });
        assert!(res.is_err());
    }
}
