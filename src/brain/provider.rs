//! Model provider abstraction wrapping Ollama, llama.cpp, OpenAI-compatible,
//! and Gemini backends with 30s timeouts, cancellation checks, RAM-scaled context
//! size, and redacted diagnostics.

use serde_json::Value;

use crate::control::CancelToken;
#[cfg(feature = "runner")]
use crate::redact::Redactor;

#[cfg_attr(not(feature = "runner"), allow(dead_code))]
pub const REQUEST_TIMEOUT_SECS: u64 = 30;
#[cfg_attr(not(feature = "runner"), allow(dead_code))]
pub const LOW_RAM_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Determine host physical RAM in bytes (used for llama-server `-c` scaling).
#[cfg(target_os = "macos")]
#[cfg_attr(not(feature = "runner"), allow(dead_code))]
pub fn total_ram_bytes() -> Option<u64> {
    use std::ffi::c_void;
    extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> i32;
    }
    let name = b"hw.memsize\0";
    let mut mem: u64 = 0;
    let mut size: usize = std::mem::size_of::<u64>();
    let rc = unsafe {
        sysctlbyname(
            name.as_ptr() as *const std::ffi::c_char,
            &mut mem as *mut u64 as *mut c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && mem > 0 {
        Some(mem)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub fn total_ram_bytes() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/meminfo").ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

#[cfg(windows)]
pub fn total_ram_bytes() -> Option<u64> {
    let (total, _) = crate::hardware::query_memory_bytes();
    if total > 0 {
        Some(total)
    } else {
        None
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn total_ram_bytes() -> Option<u64> {
    None
}

/// RAM-scaled llama.cpp context window: `4096` on <=8 GiB RAM, `8192` on >8 GiB.
#[cfg_attr(not(feature = "runner"), allow(dead_code))]
pub fn recommended_context_size() -> u32 {
    context_size_for_ram(total_ram_bytes())
}

#[cfg_attr(not(feature = "runner"), allow(dead_code))]
pub fn context_size_for_ram(ram_bytes: Option<u64>) -> u32 {
    match ram_bytes {
        Some(b) if b <= LOW_RAM_THRESHOLD_BYTES => 4096,
        _ => 8192,
    }
}

/// Layer 4 adaptive execution & model routing tier.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutingTier {
    /// Layer 1 zero-LLM deterministic local execution (`< 30 ms`).
    Layer1Deterministic,
    /// Layer 2/3 fast local model (Ollama / GGUF) or low-latency flash/mini model.
    FastCompactModel,
    /// Layer 4 frontier multimodal reasoning for ambiguous layouts or multi-step recovery.
    FrontierMultimodal,
}

impl RoutingTier {
    #[allow(dead_code)]
    pub fn as_str(&self) -> &'static str {
        match self {
            RoutingTier::Layer1Deterministic => "layer1_deterministic",
            RoutingTier::FastCompactModel => "fast_compact_model",
            RoutingTier::FrontierMultimodal => "frontier_multimodal",
        }
    }
}

/// Select the fastest reliable execution tier automatically based on intent determinism,
/// retry depth, visual ambiguity, and live GPU/VRAM headroom.
#[allow(dead_code)]
pub fn recommend_routing_tier(
    goal: &str,
    retry_attempt: usize,
    visual_ambiguity: bool,
) -> (RoutingTier, bool) {
    if retry_attempt == 0
        && !visual_ambiguity
        && matches!(
            crate::intent::classify_intent(goal),
            crate::intent::IntentResolution::Matched { .. }
        )
    {
        return (RoutingTier::Layer1Deterministic, false);
    }
    let hw = crate::hardware::HardwareProfile::detect();
    let budget = hw.recommend_budget(&crate::hardware::list_running_exe_names());
    if retry_attempt >= 1 || visual_ambiguity || goal.chars().count() > 260 {
        (
            RoutingTier::FrontierMultimodal,
            budget.allow_local_gpu_inference,
        )
    } else {
        (
            RoutingTier::FastCompactModel,
            budget.allow_local_gpu_inference,
        )
    }
}

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[cfg_attr(not(feature = "runner"), allow(dead_code))]
#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: String, // "user" | "assistant" | "tool"
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
}

#[cfg_attr(not(feature = "runner"), allow(dead_code))]
#[derive(Clone, Debug)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<ChatMessage>,
    /// OpenAI-style function tool schemas (`{"type":"function","function":{...}}`).
    pub tools: Vec<Value>,
    pub temperature: f32,
    pub max_tokens: Option<u32>,
    pub think: Option<String>,
    pub verbose: bool,
}

#[derive(Clone, Debug)]
pub struct ChatResponse {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[allow(dead_code)]
    pub finish_reason: String,
    #[allow(dead_code)]
    pub latency_ms: f64,
}

#[allow(dead_code)]
pub trait ModelProvider: Send + Sync {
    fn provider_id(&self) -> &str;
    fn model(&self) -> &str;
    fn chat(&self, req: &ChatRequest, cancel: Option<&CancelToken>)
        -> Result<ChatResponse, String>;
}

#[cfg(feature = "runner")]
mod http_impl {
    use super::*;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use crate::runner::{parse_fallback_tool_calls, resolve_target, Provider, RunOpts};

    pub struct RunnerModelProvider {
        provider: Provider,
        endpoint: String,
        model: String,
        api_key: Option<String>,
        redactor: Redactor,
        timeout: Duration,
        // Keeps an auto-spawned llama-server alive when built from `--gguf`.
        _resolved_guard: Option<std::sync::Mutex<crate::runner::ResolvedTarget>>,
    }

    impl RunnerModelProvider {
        pub fn from_opts(opts: &RunOpts, redactor: Redactor) -> Result<Self, String> {
            let resolved = resolve_target(opts)?;
            let provider = resolved.provider.clone();
            let endpoint = resolved.endpoint.clone();
            let model = resolved.model.clone();
            let api_key = resolved.api_key.clone();
            Ok(Self {
                provider,
                endpoint,
                model,
                api_key,
                redactor,
                timeout: Duration::from_secs(REQUEST_TIMEOUT_SECS),
                _resolved_guard: Some(std::sync::Mutex::new(resolved)),
            })
        }

        #[allow(dead_code)]
        pub fn new_explicit(
            provider: Provider,
            endpoint: impl Into<String>,
            model: impl Into<String>,
            api_key: Option<String>,
            redactor: Redactor,
        ) -> Self {
            Self {
                provider,
                endpoint: endpoint.into(),
                model: model.into(),
                api_key,
                redactor,
                timeout: Duration::from_secs(REQUEST_TIMEOUT_SECS),
                _resolved_guard: None,
            }
        }

        fn chat_openai_compat(
            &self,
            req: &ChatRequest,
            cancel: Option<&CancelToken>,
        ) -> Result<ChatResponse, String> {
            if let Some(c) = cancel {
                c.check()?;
            }
            let agent = ureq::AgentBuilder::new().timeout(self.timeout).build();
            let url = format!("{}/chat/completions", self.endpoint.trim_end_matches('/'));
            let mut messages = vec![json!({"role": "system", "content": req.system})];
            for m in &req.messages {
                if !m.tool_calls.is_empty() {
                    let tcs: Vec<Value> = m
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {"name": tc.name, "arguments": tc.arguments.to_string()}
                            })
                        })
                        .collect();
                    messages.push(json!({"role": m.role, "content": m.content, "tool_calls": tcs}));
                } else if let Some(ref tid) = m.tool_call_id {
                    messages
                        .push(json!({"role": "tool", "tool_call_id": tid, "content": m.content}));
                } else {
                    messages.push(json!({"role": m.role, "content": m.content}));
                }
            }
            let mut body = json!({
                "model": self.model,
                "messages": messages,
                "temperature": req.temperature,
            });
            if !req.tools.is_empty() {
                body["tools"] = Value::Array(req.tools.clone());
                body["tool_choice"] = json!("auto");
            }
            if let Some(mt) = req.max_tokens {
                body["max_tokens"] = json!(mt);
            }

            let t0 = Instant::now();
            let mut http = agent.post(&url).set("content-type", "application/json");
            if let Some(ref k) = self.api_key {
                if !k.is_empty() {
                    http = http.set("authorization", &format!("Bearer {k}"));
                }
            }
            let v: Value = match http.send_json(&body) {
                Ok(r) => r
                    .into_json()
                    .map_err(|e| format!("bad JSON from {}: {e}", self.endpoint))?,
                Err(ureq::Error::Status(code, r)) => {
                    let b = self
                        .redactor
                        .redact_str(&r.into_string().unwrap_or_default());
                    return Err(format!(
                        "HTTP {code} from {}: {}",
                        self.endpoint,
                        b.chars().take(400).collect::<String>()
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "request to {} failed: {}",
                        self.endpoint,
                        self.redactor.redact_str(&e.to_string())
                    ));
                }
            };
            if let Some(c) = cancel {
                c.check()?;
            }
            let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let msg = &v["choices"][0]["message"];
            let text = msg["content"].as_str().unwrap_or("").trim().to_string();
            let mut tool_calls = Vec::new();
            if let Some(tcs) = msg["tool_calls"].as_array() {
                for (i, tc) in tcs.iter().enumerate() {
                    let id = tc["id"]
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| format!("call_{i}"));
                    let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                    let arguments = match &tc["function"]["arguments"] {
                        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                        obj @ Value::Object(_) => obj.clone(),
                        _ => json!({}),
                    };
                    if !name.is_empty() {
                        tool_calls.push(ToolCall {
                            id,
                            name,
                            arguments,
                        });
                    }
                }
            }
            if tool_calls.is_empty() && !text.is_empty() {
                for (id, name, arguments) in parse_fallback_tool_calls(&text) {
                    tool_calls.push(ToolCall {
                        id,
                        name,
                        arguments,
                    });
                }
            }
            if req.verbose {
                eprintln!(
                    "[provider] {}/{} ({latency_ms:.0}ms) calls={}",
                    self.provider.as_str(),
                    self.redactor.redact_str(&self.model),
                    tool_calls.len()
                );
            }
            Ok(ChatResponse {
                text,
                tool_calls,
                input_tokens: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
                output_tokens: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
                finish_reason: v["choices"][0]["finish_reason"]
                    .as_str()
                    .unwrap_or("stop")
                    .to_string(),
                latency_ms,
            })
        }

        fn chat_gemini(
            &self,
            req: &ChatRequest,
            cancel: Option<&CancelToken>,
        ) -> Result<ChatResponse, String> {
            if let Some(c) = cancel {
                c.check()?;
            }
            let key = self.api_key.as_deref().ok_or("missing Gemini API key")?;
            let agent = ureq::AgentBuilder::new().timeout(self.timeout).build();
            let url = format!(
                "{}/v1beta/models/{}:generateContent",
                self.endpoint.trim_end_matches('/'),
                self.model
            );
            let decls: Vec<Value> = req
                .tools
                .iter()
                .filter_map(|t| {
                    let f = t.get("function")?;
                    let name = f.get("name")?.as_str()?;
                    let mut d = json!({
                        "name": name,
                        "description": f.get("description").and_then(Value::as_str).unwrap_or(""),
                    });
                    if let Some(params) = f.get("parameters") {
                        if params["properties"]
                            .as_object()
                            .is_some_and(|m| !m.is_empty())
                        {
                            d["parameters"] = params.clone();
                        }
                    }
                    Some(d)
                })
                .collect();
            let contents: Vec<Value> = req
                .messages
                .iter()
                .map(|m| {
                    if m.role == "tool" {
                        json!({"role": "user", "parts": [{"functionResponse": {"name": m.tool_call_id.as_deref().unwrap_or("tool"), "response": {"result": m.content}}}]})
                    } else if !m.tool_calls.is_empty() {
                        let parts: Vec<Value> = m
                            .tool_calls
                            .iter()
                            .map(|tc| json!({"functionCall": {"name": tc.name, "args": tc.arguments}}))
                            .collect();
                        json!({"role": "model", "parts": parts})
                    } else {
                        let role = if m.role == "assistant" { "model" } else { "user" };
                        json!({"role": role, "parts": [{"text": m.content}]})
                    }
                })
                .collect();
            let mut body = json!({
                "systemInstruction": {"parts": [{"text": req.system}]},
                "contents": contents,
            });
            if !decls.is_empty() {
                body["tools"] = json!([{"functionDeclarations": decls}]);
            }
            if let Some(ref think) = req.think {
                body["generationConfig"] = json!({"thinkingConfig": {"thinkingLevel": think}});
            }

            let t0 = Instant::now();
            let resp = agent
                .post(&url)
                .set("x-goog-api-key", key)
                .set("content-type", "application/json")
                .send_json(&body);
            let v: Value = match resp {
                Ok(r) => r.into_json().unwrap_or(Value::Null),
                Err(ureq::Error::Status(code, r)) => {
                    let b = self
                        .redactor
                        .redact_str(&r.into_string().unwrap_or_default());
                    return Err(format!(
                        "HTTP {code} from Gemini: {}",
                        b.chars().take(400).collect::<String>()
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "Gemini request failed: {}",
                        self.redactor.redact_str(&e.to_string())
                    ));
                }
            };
            if let Some(c) = cancel {
                c.check()?;
            }
            let latency_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let cand = &v["candidates"][0];
            let parts = cand["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();
            for (i, p) in parts.iter().enumerate() {
                if let Some(t) = p["text"].as_str() {
                    text_parts.push(t);
                }
                if let Some(fc) = p.get("functionCall") {
                    if let Some(name) = fc["name"].as_str() {
                        tool_calls.push(ToolCall {
                            id: fc["id"]
                                .as_str()
                                .map(String::from)
                                .unwrap_or_else(|| format!("call_{i}")),
                            name: name.to_string(),
                            arguments: fc.get("args").cloned().unwrap_or_else(|| json!({})),
                        });
                    }
                }
            }
            if req.verbose {
                eprintln!(
                    "[provider] gemini/{} ({latency_ms:.0}ms) calls={}",
                    self.redactor.redact_str(&self.model),
                    tool_calls.len()
                );
            }
            Ok(ChatResponse {
                text: text_parts.join(""),
                tool_calls,
                input_tokens: v["usageMetadata"]["promptTokenCount"].as_u64().unwrap_or(0),
                output_tokens: v["usageMetadata"]["candidatesTokenCount"]
                    .as_u64()
                    .unwrap_or(0)
                    + v["usageMetadata"]["thoughtsTokenCount"]
                        .as_u64()
                        .unwrap_or(0),
                finish_reason: cand["finishReason"].as_str().unwrap_or("STOP").to_string(),
                latency_ms,
            })
        }
    }

    impl ModelProvider for RunnerModelProvider {
        fn provider_id(&self) -> &str {
            self.provider.as_str()
        }

        fn model(&self) -> &str {
            &self.model
        }

        fn chat(
            &self,
            req: &ChatRequest,
            cancel: Option<&CancelToken>,
        ) -> Result<ChatResponse, String> {
            match self.provider {
                Provider::Gemini => self.chat_gemini(req, cancel),
                Provider::Ollama | Provider::LlamaCpp | Provider::OpenAiCompat => {
                    self.chat_openai_compat(req, cancel)
                }
            }
        }
    }
}

#[cfg(feature = "runner")]
#[allow(unused_imports)]
pub use http_impl::RunnerModelProvider;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_context_window_by_ram() {
        assert_eq!(context_size_for_ram(Some(4 * 1024 * 1024 * 1024)), 4096);
        assert_eq!(context_size_for_ram(Some(8 * 1024 * 1024 * 1024)), 4096);
        assert_eq!(context_size_for_ram(Some(16 * 1024 * 1024 * 1024)), 8192);
        assert_eq!(context_size_for_ram(None), 8192);
    }
}
