//! Gemini Live (`BidiGenerateContent`) WebSocket client.
//!
//! Security invariant: API key is sent STRICTLY in the `x-goog-api-key` HTTP header —
//! NEVER in the URL query string (`?key=...`).

use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};

use crate::redact::Redactor;

use super::audio::{pcm_i16_to_le_bytes, pcm_le_bytes_to_i16};
use super::provider::{ProviderEvent, RealtimeProvider, RealtimeToolDecl};
use super::ws::{parse_ws_url, redact_ws_url, WsClient, WsFrame};

pub const DEFAULT_GEMINI_LIVE_URL: &str =
    "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "gemini-2.0-flash-live-001";
pub const GEMINI_INPUT_SAMPLE_RATE: u32 = 16_000;
pub const GEMINI_DEFAULT_OUTPUT_SAMPLE_RATE: u32 = 24_000;

pub struct GeminiLiveConfig {
    pub api_key: String,
    pub model: String,
    pub url: Option<String>,
    pub instructions: String,
    pub tools: Vec<RealtimeToolDecl>,
    pub redactor: Redactor,
}

pub struct GeminiLiveProvider {
    ws: WsClient,
    redactor: Redactor,
    suppress_audio_until_turn_complete: bool,
}

impl GeminiLiveProvider {
    pub fn connect(cfg: GeminiLiveConfig) -> Result<Self, String> {
        let key = cfg.api_key.trim();
        if key.is_empty() {
            return Err("set GEMINI_API_KEY or GOOGLE_API_KEY for Gemini Live".into());
        }
        if key.contains('\r') || key.contains('\n') {
            return Err("GEMINI_API_KEY contains invalid control characters".into());
        }
        cfg.redactor.register_secret(key);

        let url = cfg
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_GEMINI_LIVE_URL);

        // Enforce header-only auth: reject any URL containing `?key=` or `&key=`.
        let lower_url = url.to_ascii_lowercase();
        if lower_url.contains("?key=") || lower_url.contains("&key=") || url.contains(key) {
            return Err(
                "Gemini Live API key must be passed in x-goog-api-key header, never in URL".into(),
            );
        }
        let parsed = parse_ws_url(url)?;
        if !parsed.tls && !parsed.is_loopback() {
            return Err(format!(
                "refusing insecure ws:// connection to non-loopback host ({})",
                redact_ws_url(url)
            ));
        }

        let mut ws = WsClient::connect(url, &[("x-goog-api-key", key)])
            .map_err(|e| cfg.redactor.redact_str(&e))?;

        let raw_model = if cfg.model.trim().is_empty() {
            DEFAULT_GEMINI_LIVE_MODEL
        } else {
            cfg.model.trim()
        };
        let model_name = if raw_model.starts_with("models/") {
            raw_model.to_string()
        } else {
            format!("models/{raw_model}")
        };

        let decls: Vec<Value> = cfg
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters
                })
            })
            .collect();

        let mut setup = json!({
            "model": model_name,
            "generationConfig": {
                "responseModalities": ["AUDIO"]
            },
            "systemInstruction": {
                "parts": [{ "text": cfg.instructions }]
            }
        });
        #[cfg(windows)]
        {
            setup["inputAudioTranscription"] = json!({});
            setup["outputAudioTranscription"] = json!({});
        }
        if !decls.is_empty() {
            setup["tools"] = json!([{ "functionDeclarations": decls }]);
        }

        ws.send_text(&json!({ "setup": setup }).to_string())
            .map_err(|e| cfg.redactor.redact_str(&e))?;

        Ok(Self {
            ws,
            redactor: cfg.redactor,
            suppress_audio_until_turn_complete: false,
        })
    }

    fn parse_pcm_rate(mime: &str) -> u32 {
        let lower = mime.to_ascii_lowercase();
        if let Some(idx) = lower.find("rate=") {
            let digits: String = lower[idx + 5..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Ok(r) = digits.parse::<u32>() {
                if (8_000..=48_000).contains(&r) {
                    return r;
                }
            }
        }
        GEMINI_DEFAULT_OUTPUT_SAMPLE_RATE
    }

    fn handle_json(&mut self, v: &Value, out: &mut Vec<ProviderEvent>) {
        if let Some(sc) = v.get("serverContent") {
            if sc.get("interrupted").and_then(Value::as_bool) == Some(true) {
                self.suppress_audio_until_turn_complete = true;
                out.push(ProviderEvent::SpeechStarted);
            }
            if let Some(txt) = sc
                .get("inputTranscription")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
            {
                if !txt.is_empty() {
                    out.push(ProviderEvent::TranscriptUser {
                        text: txt.to_string(),
                        is_final: true,
                    });
                }
            }
            if let Some(txt) = sc
                .get("outputTranscription")
                .and_then(|t| t.get("text"))
                .and_then(Value::as_str)
            {
                if !txt.is_empty() {
                    out.push(ProviderEvent::TranscriptAssistant {
                        text: txt.to_string(),
                        is_final: false,
                        item_id: None,
                    });
                }
            }
            if !self.suppress_audio_until_turn_complete {
                if let Some(parts) = sc
                    .get("modelTurn")
                    .and_then(|m| m.get("parts"))
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        if let Some(inline) = part.get("inlineData") {
                            let mime = inline.get("mimeType").and_then(Value::as_str).unwrap_or("");
                            if mime.to_ascii_lowercase().starts_with("audio/pcm") {
                                if let Some(b64) = inline.get("data").and_then(Value::as_str) {
                                    if let Ok(bytes) = B64.decode(b64) {
                                        out.push(ProviderEvent::AudioOut {
                                            pcm: pcm_le_bytes_to_i16(&bytes),
                                            sample_rate: Self::parse_pcm_rate(mime),
                                            item_id: None,
                                        });
                                    }
                                }
                            }
                        } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                out.push(ProviderEvent::TranscriptAssistant {
                                    text: text.to_string(),
                                    is_final: false,
                                    item_id: None,
                                });
                            }
                        }
                    }
                }
            }
            if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
                #[cfg(windows)]
                out.push(ProviderEvent::TranscriptAssistant {
                    text: String::new(),
                    is_final: true,
                    item_id: None,
                });
                self.suppress_audio_until_turn_complete = false;
            }
        }

        if let Some(calls) = v
            .get("toolCall")
            .and_then(|tc| tc.get("functionCalls"))
            .and_then(Value::as_array)
        {
            for fc in calls {
                let call_id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = fc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                if !name.is_empty() {
                    let cid = if call_id.is_empty() {
                        format!("g-{}", name)
                    } else {
                        call_id
                    };
                    out.push(ProviderEvent::ToolCall {
                        call_id: cid,
                        name,
                        args,
                    });
                }
            }
        }

        if let Some(ids) = v
            .get("toolCallCancellation")
            .and_then(|c| c.get("ids"))
            .and_then(Value::as_array)
        {
            let call_ids: Vec<String> = ids
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            if !call_ids.is_empty() {
                out.push(ProviderEvent::ToolCancel { call_ids });
            }
        }

        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Gemini Live error");
            out.push(ProviderEvent::Error(self.redactor.redact_str(msg)));
        }
    }
}

impl RealtimeProvider for GeminiLiveProvider {
    fn name(&self) -> &'static str {
        "gemini"
    }

    fn sample_rate(&self) -> u32 {
        GEMINI_INPUT_SAMPLE_RATE
    }

    fn send_audio(&mut self, pcm: &[i16]) -> Result<(), String> {
        if pcm.is_empty() {
            return Ok(());
        }
        let b64 = B64.encode(pcm_i16_to_le_bytes(pcm));
        let msg = json!({
            "realtimeInput": {
                "mediaChunks": [{
                    "mimeType": format!("audio/pcm;rate={GEMINI_INPUT_SAMPLE_RATE}"),
                    "data": b64
                }]
            }
        });
        self.ws
            .send_text(&msg.to_string())
            .map_err(|e| self.redactor.redact_str(&e))
    }

    fn send_context_delta(&mut self, text: &str, image_jpeg: Option<&[u8]>) -> Result<(), String> {
        let mut parts = Vec::new();
        if !text.trim().is_empty() {
            parts.push(json!({ "text": text }));
        }
        if let Some(jpeg) = image_jpeg {
            if !jpeg.is_empty() {
                parts.push(json!({
                    "inlineData": {
                        "mimeType": "image/jpeg",
                        "data": B64.encode(jpeg)
                    }
                }));
            }
        }
        if parts.is_empty() {
            return Ok(());
        }
        let msg = json!({
            "clientContent": {
                "turns": [{
                    "role": "user",
                    "parts": parts
                }],
                "turnComplete": false
            }
        });
        self.ws
            .send_text(&msg.to_string())
            .map_err(|e| self.redactor.redact_str(&e))
    }

    #[cfg(windows)]
    fn send_instruction(&mut self, text: &str) -> Result<(), String> {
        self.ws.send_text(&json!({"clientContent":{"turns":[{"role":"user","parts":[{"text":text}]}],"turnComplete":true}}).to_string()).map_err(|e| self.redactor.redact_str(&e))
    }
    fn send_tool_result(
        &mut self,
        call_id: &str,
        name: &str,
        result_json: &Value,
    ) -> Result<(), String> {
        let msg = json!({
            "toolResponse": {
                "functionResponses": [{
                    "id": call_id,
                    "name": name,
                    "response": { "result": result_json }
                }]
            }
        });
        self.ws
            .send_text(&msg.to_string())
            .map_err(|e| self.redactor.redact_str(&e))
    }

    fn cancel_response(
        &mut self,
        _item_id: Option<&str>,
        _audio_end_ms: u64,
    ) -> Result<(), String> {
        // BidiGenerateContent relies on server-side interruption; suppress any residual
        // audio frames from the interrupted turn until `turnComplete`.
        self.suppress_audio_until_turn_complete = true;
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
                // Gemini Live frequently wraps JSON payloads in binary WebSocket frames.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realtime::ws::test_util::{
        read_client_frame, spawn_mock_ws_server, write_server_frame,
    };

    #[test]
    fn gemini_uses_header_auth_never_url_key_and_handles_binary_json() {
        let (url, jh) = spawn_mock_ws_server(|mut sock, headers, req_line| {
            assert!(!req_line.to_ascii_lowercase().contains("key="));
            assert!(headers
                .iter()
                .any(|(k, v)| k == "x-goog-api-key" && v == "AIzaTestHeaderOnlyKey123456"));

            // setup frame
            let (_, _, b1) = read_client_frame(&mut sock);
            let setup: Value = serde_json::from_slice(&b1).unwrap();
            assert_eq!(setup["setup"]["model"], "models/gemini-2.0-flash-live-001");

            // realtimeInput.mediaChunks
            let (_, _, b2) = read_client_frame(&mut sock);
            let media: Value = serde_json::from_slice(&b2).unwrap();
            assert!(media["realtimeInput"]["mediaChunks"][0]["mimeType"]
                .as_str()
                .unwrap()
                .starts_with("audio/pcm"));

            // clientContent
            let (_, _, b3) = read_client_frame(&mut sock);
            let cc: Value = serde_json::from_slice(&b3).unwrap();
            assert_eq!(cc["clientContent"]["turnComplete"], false);

            // toolResponse
            let (_, _, b4) = read_client_frame(&mut sock);
            let tr: Value = serde_json::from_slice(&b4).unwrap();
            assert_eq!(tr["toolResponse"]["functionResponses"][0]["id"], "tc-1");

            // Send server binary JSON frames for toolCall, toolCallCancellation, interrupted.
            let tc_msg = json!({
                "toolCall": {
                    "functionCalls": [{ "id": "tc-1", "name": "browser_state", "args": {} }]
                }
            });
            write_server_frame(&mut sock, true, 0x2, tc_msg.to_string().as_bytes());
            let cancel_msg = json!({ "toolCallCancellation": { "ids": ["tc-1"] } });
            write_server_frame(&mut sock, true, 0x2, cancel_msg.to_string().as_bytes());
            let int_msg = json!({ "serverContent": { "interrupted": true } });
            write_server_frame(&mut sock, true, 0x2, int_msg.to_string().as_bytes());
        });

        let mut p = GeminiLiveProvider::connect(GeminiLiveConfig {
            api_key: "AIzaTestHeaderOnlyKey123456".into(),
            model: DEFAULT_GEMINI_LIVE_MODEL.into(),
            url: Some(url),
            instructions: "guide the user".into(),
            tools: vec![],
            redactor: Redactor::new(),
        })
        .unwrap();

        p.send_audio(&[10, 20, 30]).unwrap();
        p.send_context_delta("+ Button: Submit", None).unwrap();
        p.send_tool_result("tc-1", "browser_state", &json!({"ok": true}))
            .unwrap();

        let mut saw_tc = false;
        let mut saw_cancel = false;
        let mut saw_int = false;
        for _ in 0..8 {
            for ev in p.poll_events(Duration::from_millis(200)).unwrap() {
                match ev {
                    ProviderEvent::ToolCall { call_id, name, .. } => {
                        assert_eq!(call_id, "tc-1");
                        assert_eq!(name, "browser_state");
                        saw_tc = true;
                    }
                    ProviderEvent::ToolCancel { call_ids } => {
                        assert_eq!(call_ids, vec!["tc-1"]);
                        saw_cancel = true;
                    }
                    ProviderEvent::SpeechStarted => {
                        saw_int = true;
                    }
                    _ => {}
                }
            }
            if saw_tc && saw_cancel && saw_int {
                break;
            }
        }
        assert!(saw_tc && saw_cancel && saw_int);
        let _ = p.close();
        jh.join().unwrap();
    }

    #[test]
    fn gemini_rejects_url_query_key_leak() {
        let res = GeminiLiveProvider::connect(GeminiLiveConfig {
            api_key: "AIzaSecretLeakAttempt123456".into(),
            model: DEFAULT_GEMINI_LIVE_MODEL.into(),
            url: Some(
                "wss://generativelanguage.googleapis.com/ws?key=AIzaSecretLeakAttempt123456".into(),
            ),
            instructions: "".into(),
            tools: vec![],
            redactor: Redactor::new(),
        });
        assert!(res.is_err());
    }
}
