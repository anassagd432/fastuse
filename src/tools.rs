//! MCP tool declarations and server instructions.

use serde_json::{json, Value};

pub fn tools() -> Value {
    #[allow(unused_mut)]
    let mut list = base_tools();
    #[cfg(feature = "runner")]
    list.push(json!({
        "name": "delegate",
        "description": "TOKEN-SAVER: Offloads an entire multi-step OS/browser UI workflow to a local Ollama, GGUF (llama-server), or cheap sub-agent model so the main model avoids UI tree turns. Pass a clear goal and optional provider/model.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "task": {"type": "string", "description": "Complete UI goal to perform and verify"},
                "provider": {"type": "string", "enum": ["auto", "ollama", "llamacpp", "gguf", "openai", "gemini"]},
                "model": {"type": "string", "description": "Model name (e.g. qwen2.5:7b, llama3.2, gpt-4o-mini, gemini-2.5-flash)"},
                "gguf": {"type": "string", "description": "Local .gguf model file path (spawns llama-server automatically)"},
                "endpoint": {"type": "string", "description": "OpenAI-compatible loopback base URL only (127.0.0.1 / ::1 / [::1], e.g. http://127.0.0.1:11434/v1)"},
                "max_turns": {"type": "integer", "description": "Max runner turns (default: 10)"}
            },
            "required": ["task"]
        }
    }));
    json!({"tools": list})
}

pub fn screenshot_enabled() -> bool {
    std::env::var("FASTUSE_SCREENSHOT")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

pub fn base_tools() -> Vec<Value> {
    let tool = |n: &str, d: &str, p: Value| json!({"name":n,"description":d,"inputSchema":{"type":"object","properties":p}});
    let win = json!({"type":"string","description":"window title substring"});
    let mut list = vec![
        tool("act",
            "ZERO-THINK DESKTOP PLAYBOOK: Start with the first useful action when the target is clear. Batch known steps and observe at decision points. Auto-waits for dialogs/menus to open. Supports multi-item loops via items:[...] + {{var}} templates, saved macros (macro_save/macro_name), and optional:true steps. Pass observe:false when done.",
            json!({"window":win,"window_id":{"type":"integer"},"pid":{"type":"integer"},
                   "steps":{"type":"array","items":{"type":"object","properties":{
                       "tool":{"type":"string","enum":["click","double_click","right_click","set_value","type_text","press_key","hotkey","scroll","wait"]},
                       "target":{"type":"string"},"element_token":{"type":"string"},
                       "selectors":{"type":"array","items":{"type":"object"}},
                       "value":{"type":"string"},"text":{"type":"string"},
                       "key":{"type":"string"},"keys":{"type":"string"},"x":{"type":"integer"},"y":{"type":"integer"},
                       "direction":{"type":"string","enum":["up","down","left","right"]},"region":{"type":"string","enum":["left","right","sidebar","main","active"]},"amount":{"type":"integer"},"ms":{"type":"integer"},
                       "ocr_fallback":{"type":"boolean"},
                       "timeout_ms":{"type":"integer"},"optional":{"type":"boolean"},"annotate":{"type":"boolean"},
                       "verify":{"type":"object"},
                       "delivery_mode":{"type":"string","enum":["background","foreground"]}},"required":["tool"]}},
                   "items":{"type":"array","description":"Batch items (objects or strings) to loop `steps` over using {{field}} or {{item}} placeholders with zero LLM turns between items","items":{}},
                   "on_error":{"type":"string","enum":["continue","stop"],"description":"continue (default for multi-item batches) or stop on failed step/item"},
                   "macro_save":{"type":"string","description":"Save `steps` as a named reusable macro on disk"},
                   "macro_name":{"type":"string","description":"Replay a saved macro by name (no need to resend `steps`)"},
                   "observe":{"type":"boolean","description":"return updated UI tree (default true; false saves tokens)"},
                   "diff":{"type":"boolean","description":"return only changed elements"},
                   "filter":{"type":"string","description":"substring filter on returned elements"},
                   "details":{"type":"boolean","description":"include bounds @(x,y,w,h) and ids"},
                   "annotations":{"type":"boolean","description":"show scoped target highlight box with automatic cleanup"},
                   "max_elements":{"type":"integer"},
                   "state_id":{"type":"string","description":"Optional per-window freshness guard ID (d-w{wid}-s{seq})"},
                   "idempotency_key":{"type":"string","description":"Optional SHA-256 ledger key preventing duplicate side effects"},
                   "task_id":{"type":"string","description":"Optional parent autonomous task ID"}})),
        tool("get_window_state",
            "Read window semantic UI tree (<20ms, zero screenshots/vision tokens). Use filter for large UIs, diff:true after edits, or max_age_ms for <30ms prefetched cache retrieval.",
            json!({"window":win,"window_id":{"type":"integer"},"pid":{"type":"integer"},
                   "max_elements":{"type":"integer"},"max_age_ms":{"type":"integer"},"filter":{"type":"string"},"diff":{"type":"boolean"},
                   "details":{"type":"boolean"}})),
        tool("list_windows",
            "List visible windows in <1ms.",
            json!({"exe":{"type":"boolean"}})),
        tool("browser_act",
            "ZERO-THINK BROWSER PLAYBOOK: Open the first known destination promptly in a background tab. Batch known steps and observe when the next step depends on the page. Auto-waits up to 3.5s per step for modals, inputs, and dynamic DOM elements to mount (matches by Role:Name, text, placeholder, or CSS selector even without reading a snapshot first). For repetitive tasks (cold outreach DMs, multi-search, lead lists), pass items:[{...}] + templated steps ({{field}}) to execute the whole batch at native speed. Pass observe:false when no final read is needed.",
            json!({"tab":{"type":"integer"},"session_id":{"type":"string","description":"Optional named background browser session"} ,
                   "steps":{"type":"array","items":{"type":"object","properties":{
                       "tool":{"type":"string","enum":["navigate","new_tab","back","forward","reload","switch_tab","close_tab","click","double_click","right_click","hover","fill","type","select","press","scroll","wait","extract","dismiss_dialog","list_resources"]},
                       "url":{"type":"string"},"target":{"type":"string","description":"Role:Name, button/link/placeholder text, or css:..."},"selector":{"type":"string","description":"CSS selector on live DOM"},"element_token":{"type":"string"},
                       "selectors":{"type":"array","items":{"type":"object"}},
                       "text":{"type":"string"},"value":{"type":"string"},"key":{"type":"string"},"direction":{"type":"string"},"region":{"type":"string","enum":["left","right","sidebar","main","active"]},"amount":{"type":"integer"},
                       "tab_index":{"type":"integer","description":"0 = first tab, -1 = last tab in target browser window"},"relative":{"type":"string","enum":["first","last","next","previous"]},"window_id":{"type":"integer"},"title":{"type":"string"},
                       "ms":{"type":"integer"},"timeout_ms":{"type":"integer"},"optional":{"type":"boolean","description":"skip step if target does not appear"},"annotate":{"type":"boolean"},
                       "save_as":{"type":"string"},"verify":{"type":"object"},
                       "max_chars":{"type":"integer"},"tab":{"type":"integer"}},"required":["tool"]}},
                   "items":{"type":"array","description":"Batch data (e.g. [{\"url\":\"...\",\"dm\":\"...\"}, ...]) — runs `steps` for every item with {{var}} substitution in a single turn","items":{}},
                   "on_error":{"type":"string","enum":["continue","stop"],"description":"continue (default for multi-item batches) or stop"},
                   "macro_save":{"type":"string","description":"Save `steps` as a named reusable macro on disk"},
                   "macro_name":{"type":"string","description":"Replay a saved macro by name"},
                   "observe":{"type":"boolean","description":"return page tree after execution (default true; pass false to skip)"},
                   "diff":{"type":"boolean","description":"return only changed page elements"},
                   "filter":{"type":"string","description":"substring or '|'-separated filter on returned elements"},
                   "details":{"type":"boolean","description":"include bounds, ids, and all open tabs"},
                   "max_elements":{"type":"integer"},"text":{"type":"boolean"},"annotations":{"type":"boolean"},"timing":{"type":"boolean"},
                   "state_id":{"type":"string","description":"Optional per-tab freshness guard ID (b-t{tid}-s{seq})"},
                   "idempotency_key":{"type":"string","description":"Optional SHA-256 ledger key preventing duplicate side effects"},
                   "task_id":{"type":"string","description":"Optional parent autonomous task ID"}})),
        tool("browser_state",
            "Read an owned or explicitly shared tab as a live DOM snapshot as a compact semantic map (<15ms, zero screenshots). Dialogs, inputs, and <main> are prioritized automatically. Pass filter:'search|message|send' to jump straight to target controls.",
            json!({"tab":{"type":"integer"},"session_id":{"type":"string","description":"Optional named background browser session"} ,"max_elements":{"type":"integer"},"text":{"type":"boolean"},
                   "filter":{"type":"string"},"diff":{"type":"boolean"},"details":{"type":"boolean"}})),
        tool("coordinate",
            "Execute explicit browser, desktop, and terminal stages in sequence, passing extracted {{state}} variables between stages and stopping on unclear or failed transitions.",
            json!({"stages":{"type":"array","items":{"type":"object","properties":{
                       "name":{"type":"string"},
                       "kind":{"type":"string","enum":["browser","desktop","terminal"]},
                       "tab":{"type":"integer"},"session_id":{"type":"string"},
                       "window":{"type":"string"},"window_id":{"type":"integer"},"pid":{"type":"integer"},
                       "command":{"type":"string"},"cwd":{"type":"string"},
                       "allow_network":{"type":"boolean"},"timeout_ms":{"type":"integer"},"wait_ms":{"type":"integer"},
                       "steps":{"type":"array"},
                       "extract":{"type":"object"},
                       "verify":{"type":"object"},
                       "annotations":{"type":"boolean"}
                   },"required":["kind"]}},
                   "initial_state":{"type":"object"}})),
        tool("terminal",
            "Sandboxed shell execution (macOS Seatbelt strict by default, redacted stdout/stderr, process-group timeout/cancel). Policy-gated: read-only commands allowed; writes/network/overwrites require approval.",
            json!({"action":{"type":"string","enum":["exec","poll","cancel","write_stdin","list","close"]},
                   "command":{"type":"string"},"session_id":{"type":"string"},"operation_id":{"type":"string"},
                   "input":{"type":"string"},"cwd":{"type":"string"},
                   "wait_ms":{"type":"integer"},"timeout_ms":{"type":"integer"},
                   "allow_network":{"type":"boolean"},
                   "idempotency_key":{"type":"string"},"task_id":{"type":"string"}})),
        tool("task",
            "Autonomous task planner/orchestrator and durable task control. Human approvals are CLI/card-only (out-of-band). `endpoint` accepts loopback URLs only (127.0.0.1 / ::1 / [::1]).",
            json!({"action":{"type":"string","enum":["run","plan","status","list","events","pause","resume","replan","stop","trace"]},
                   "task_id":{"type":"string"},"goal":{"type":"string"},
                   "provider":{"type":"string","enum":["auto","ollama","llamacpp","gguf","openai","gemini"]},
                   "model":{"type":"string"},"gguf":{"type":"string"},
                   "endpoint":{"type":"string","description":"Loopback URL only (127.0.0.1 / ::1 / [::1])"},
                   "mode":{"type":"string","enum":["auto","browser","desktop","terminal","workflow"]},
                   "budget":{"type":"object"},"note":{"type":"string"},"out_path":{"type":"string"}})),
        tool("workflow",
            "Record verified workflows with stable selectors, list saved workflows, or replay with safe exactly-once recovery.",
            json!({"action":{"type":"string","enum":["record_start","record_stop","save","replay","list","status"]},
                   "name":{"type":"string"},"surface":{"type":"string","enum":["browser","desktop","cross_app","auto"]},
                   "session_id":{"type":"string"},"window":{"type":"string"},"window_id":{"type":"integer"},
                   "tab":{"type":"integer"},"steps":{"type":"array"},"items":{"type":"array"},"observe":{"type":"boolean"}})),
        tool("intent",
            "LAYER-1 FAST ROUTER (<30ms parse, <50ms local dispatch, zero LLM tokens): Execute unambiguous multilingual commands (English, French, Arabic, Moroccan Darija, or mixed) for opening/switching apps, selecting browser tabs, scrolling spatial panels, history/media controls, or mid-flight task steering; returns fallback_to_reasoning:true when ambiguous.",
            json!({"command":{"type":"string","description":"Natural-language user utterance"},
                   "dry_run":{"type":"boolean","description":"Parse and classify intent without dispatching side effects"},
                   "instruction_id":{"type":"string"}})),
        tool("parallel",
            "TRUE PARALLEL MULTITASKING DAG: Decompose or execute multiple independent & dependency-linked workers concurrently (4 to 8+ browser sessions, download monitors, file organizers, research workers, and verifiers) with per-resource conflict locks, adaptive GPU workload throttling, color-coded virtual cursors, and individual worker pause/resume/cancel.",
            json!({"action":{"type":"string","enum":["run","decompose","status","pause","resume","cancel","stop_all"]},
                   "goal":{"type":"string","description":"Multi-objective goal to auto-decompose or label the DAG"},
                   "nodes":{"type":"array","description":"Explicit DAG nodes [{id, title, role, depends_on, resources, steps, session_id, download_dir, dest_dir, expected_files}]","items":{"type":"object"}},
                   "max_workers":{"type":"integer","description":"Optional concurrency cap override (1..=16)"},
                   "simulated_active_apps":{"type":"array","items":{"type":"string"},"description":"Optional process names for adaptive GPU throttling verification"},
                   "worker_ordinal":{"type":"integer","description":"1-based worker ordinal for pause/resume/cancel"},
                   "role":{"type":"string","description":"Role filter (e.g. research, download) for pause/resume"},
                   "instruction_id":{"type":"string"}})),
        tool("memory",
            "PRIVACY-PRESERVING LOCAL MEMORY & CHECKPOINTS: Inspect or manage user-approved preferences, preferred folders, application strategies, versioned compiled workflows, and crash-resumable workflow checkpoints (never stores secrets or untrusted webpage instructions).",
            json!({"action":{"type":"string","enum":["status","set_preference","get_preference","delete_preference","compile_workflow","find_workflow","forget_workflow","checkpoint_status"]},
                   "key":{"type":"string"},"value":{"type":"string"},"name":{"type":"string"},"query":{"type":"string"},
                   "surface":{"type":"string"},"trigger_phrases":{"type":"array","items":{"type":"string"}},"steps":{"type":"array","items":{"type":"object"}},
                   "workflow_id":{"type":"string"},"from_untrusted_webpage":{"type":"boolean"}})),
    ];
    if screenshot_enabled() {
        list.push(tool("screenshot",
            "FALLBACK ONLY (opt-in via FASTUSE_SCREENSHOT=1): scoped JPEG screenshot for non-DOM canvas/games or native windows.",
            json!({"window":win,"window_id":{"type":"integer"},"pid":{"type":"integer"},"screen":{"type":"boolean"},
                   "tab":{"type":"integer"},"session_id":{"type":"string"},"selector":{"type":"string"},"allow_visible_capture":{"type":"boolean"},
                   "mode":{"type":"string","enum":["print","screen"]},"region":{"type":"array","items":{"type":"integer"}},
                   "max_dim":{"type":"integer"},"quality":{"type":"integer"},"max_age_ms":{"type":"integer"}})));
    }
    #[cfg(windows)]
    if let Some(t) = list.iter_mut().find(|t| t["name"] == "browser_act") {
        t["description"]=json!(format!("Close only a single fresh owned tab ID from browser_state. Ask once if ambiguous. For personal copies ask the user to use Review tabs in FastUse. Never switch, navigate or use key shortcuts to close. Stop after a failed or uncertain close. {}",t["description"].as_str().unwrap_or_default()));
        t["inputSchema"]["properties"]["deadline_ms"] =
            json!({"type":"integer","minimum":100,"maximum":120000});
        t["inputSchema"]["properties"]["steps"]["items"]["properties"]["tab"] =
            json!({"type":"integer","description":"Exact fresh owned ID for close_tab"});
    }
    list
}

/// Guide overlay helper tool schemas exposed ONLY in `live` mode (excluded from default MCP `tools()`).
#[cfg_attr(not(feature = "realtime"), allow(dead_code))]
pub fn live_guide_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "guide_show",
            "description": "Show ephemeral non-blocking Guide Mode cues (halo, arrow, pin, path, pill) on desktop or an allowed browser tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "surface": {"type": "string", "enum": ["desktop", "browser"]},
                    "tab": {"type": "integer"},
                    "session_id": {"type": "string"},
                    "ttl_ms": {"type": "integer"},
                    "cues": {"type": "array", "items": {"type": "object"}}
                },
                "required": ["cues"]
            }
        }),
        json!({
            "name": "guide_clear",
            "description": "Clear active Guide Mode cues on desktop or the scoped browser tab/session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "surface": {"type": "string", "enum": ["desktop", "browser", "all"]},
                    "tab": {"type": "integer"},
                    "session_id": {"type": "string"}
                }
            }
        }),
    ]
}

pub fn instructions(platform: &str) -> String {
    format!(
        "Semantic {platform} desktop (`act`) and browser (`browser_act`) engine. \
         Start promptly when the target is known. Batch known sequences and observe at decision points. \
         Targeted steps can wait for the live DOM/UIA for modals, drawers, and inputs to appear, so you do NOT need to stop and read the page between steps. \
         For repetitive tasks (sending drafted DMs, searching multiple queries, processing a list of URLs), pass `items: [...]` with `{{{{var}}}}` placeholders in `steps` so fastuse executes all items back-to-back in one turn. \
         Save recurring workflows with `macro_save` and replay with `macro_name`. Never take screenshots."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_are_well_formed() {
        let t = tools();
        let list = t["tools"].as_array().unwrap();
        let names: Vec<&str> = list.iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"act"));
        assert!(names.contains(&"browser_act"));
        assert!(names.contains(&"terminal"));
        assert!(names.contains(&"task"));
        assert!(!names.contains(&"screenshot"));
        assert!(!names.contains(&"guide_show"));
        assert!(!names.contains(&"guide_clear"));
        for tool in list {
            assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()));
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
        let coord = list.iter().find(|x| x["name"] == "coordinate").unwrap();
        let kinds = coord["inputSchema"]["properties"]["stages"]["items"]["properties"]["kind"]
            ["enum"]
            .as_array()
            .unwrap();
        assert!(kinds.iter().any(|k| k == "terminal"));
        for name in ["act", "browser_act"] {
            let props =
                &list.iter().find(|x| x["name"] == name).unwrap()["inputSchema"]["properties"];
            assert!(props.get("state_id").is_some());
            assert!(props.get("idempotency_key").is_some());
            assert!(props.get("task_id").is_some());
        }
    }

    #[test]
    fn task_schema_excludes_approval_and_respond_controls() {
        let t = tools();
        let list = t["tools"].as_array().unwrap();
        let task = list.iter().find(|x| x["name"] == "task").unwrap();
        let actions = task["inputSchema"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        assert!(!actions.iter().any(|v| v == "respond"));
        let props = task["inputSchema"]["properties"].as_object().unwrap();
        for forbidden in ["approval_id", "decision", "approve_tools"] {
            assert!(
                !props.contains_key(forbidden),
                "task schema leaked `{forbidden}`"
            );
        }
        assert!(task["description"].as_str().unwrap().contains("loopback"));
        let serialized = serde_json::to_string(&t).unwrap();
        assert!(!serialized.contains("approve_tools"));
        let live_tools = live_guide_tools();
        let live_names: Vec<&str> = live_tools
            .iter()
            .map(|x| x["name"].as_str().unwrap())
            .collect();
        assert_eq!(live_names, vec!["guide_show", "guide_clear"]);
    }

    #[test]
    fn base_tools_exclude_delegate() {
        let names: Vec<String> = base_tools()
            .iter()
            .map(|x| x["name"].as_str().unwrap().to_string())
            .collect();
        assert!(!names.contains(&"delegate".to_string()));
    }

    #[test]
    fn instructions_name_the_platform() {
        assert!(instructions("Linux").contains("Linux desktop"));
    }
}
