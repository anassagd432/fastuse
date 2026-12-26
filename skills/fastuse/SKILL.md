---
name: fastuse
description: Primary OS computer-use, browser-use, sandboxed terminal, and live duplex voice skill (Windows & macOS). Use automatically for browser tab tasks, desktop app control, durable tasks, or live voice/guide sessions.
---

# fastuse — Fast Semantic Computer, Browser, Terminal & Live Voice Engine

`fastuse` (`ServerName: "fastuse"`) is the default background-first engine for operating desktop apps, logged-in Chromium tabs (Brave/Chrome/Edge), sandboxed shell tasks, and live voice+overlay guidance.

## Core Rules (Speed & Reliability)

1. **Semantic first — avoid screenshots for normal UI.** `list_windows`, `get_window_state`, and `browser_state` resolve controls in milliseconds with zero vision tokens. Only call `screenshot` (requires `FASTUSE_SCREENSHOT=1`) for canvases, games, video, or image editors.
2. **Plan once, batch with `steps` + `items` + `{{var}}`.** Both `act` and `browser_act` auto-poll the live UI/DOM for modals and inputs. Replay recurring flows with `macro_save` / `macro_name`. Pass `observe: false` on final calls and `diff: true` on repeated reads.
3. **Route by surface.**
   - Web pages / logged-in tabs -> `browser_state`, `browser_act` (if an existing window lacks the extension, use desktop `act` or load `fastuse extension-path` at `chrome://extensions` / `brave://extensions`).
   - Native apps / OS windows -> `list_windows`, `get_window_state`, `act`.
   - Shell / repo builds / checks -> `terminal` (sandboxed, persistent shell, nonce-delimited).
   - Cross-surface flows -> `coordinate` (`browser`, `desktop`, `terminal` stages with redacted `{{state}}`).
   - Durable multi-step goals -> `task` (SQLite state machine: `planning -> running -> pausing/paused/awaiting_input/interrupted -> succeeded/failed/stopped`).
4. **Never retry ambiguous side effects.** When a response reports `ambiguous: true` or a task recovers as `interrupted`, stop and inspect state before replaying. Always respect `state_id` freshness.

## Tool Surface (MCP)

| Tool | Purpose |
|---|---|
| `browser_state` | Compact semantic DOM map (`max_elements`, `filter`, `diff`, `details`). |
| `browser_act` | Batched page actions (`navigate`, `click`, `fill`, `type`, `press`, `select`, `scroll`, `wait`, `extract`, tabs/history). |
| `list_windows` | Visible top-level desktop windows with id, pid, title, bounds. |
| `get_window_state` | Native UIA (Windows) / AXUIElement (macOS) tree (`max_elements`, `filter`, `diff`). |
| `act` | Background-first desktop batch (`click`, `double_click`, `right_click`, `set_value`, `type_text`, `press_key`, `hotkey`, `scroll`, `wait`; `delivery_mode: "foreground"` only when required). |
| `coordinate` | Sequential `browser`, `desktop`, and `terminal` stages with extracted `{{state}}` checks. |
| `workflow` | Record/list/replay verified flows with fallback selector chains (`record_start`, `record_stop`, `replay`). |
| `delegate` | Offload UI loops to a local Ollama / `llama-server` GGUF model (or BYO key) with minimal tokens. |
| `terminal` | Sandboxed shell execution inside an approved workspace (returns redacted output + exit code + `operation_id`). |
| `task` | Start, inspect, pause, resume, or stop durable SQLite tasks (human approvals are NEVER model-callable). |
| `screenshot` | Visual fallback only (disabled unless `FASTUSE_SCREENSHOT=1`). |

Example single-turn batch playbook:
```json
{
  "macro_save": "search_issues",
  "items": [{ "q": "is:open label:bug" }],
  "steps": [
    { "tool": "navigate", "url": "https://github.com/anassagd432/fastuse/issues" },
    { "tool": "fill", "target": "Search", "value": "{{q}}" },
    { "tool": "press", "key": "Enter" }
  ],
  "observe": false
}
```

## Safety, Sandbox & Approval Rules

- **Native isolation (zero Docker):**
  - **macOS:** `sandbox-exec` (Seatbelt) deny-by-default profile blocking `~/.ssh`, `~/.aws`, `~/.gnupg`, Keychains, browser profiles, `~/.fastuse`, `.git/{config,hooks,modules}`, and network unless approved.
  - **Windows:** Job Object (`KILL_ON_JOB_CLOSE`, memory/UI limits) + restricted token.
  - Workspace roots are canonicalized (`$HOME` and `/` rejected).
- **Approval policy (fail-closed):**
  - `ReadOnly` calls (`list_windows`, `get_window_state`, `browser_state`, read-only checks) run freely.
  - Mutations, shell writes, and browser writes require human approval unless the user explicitly launched the CLI with `--approve-tools`.
  - **Overwrites are ALWAYS gated and require an explicit confirmation-card click** (never auto-approved, never voice-overridden).
  - **No self-approval:** `task(respond)` and `approve_tools` are intentionally absent from MCP; approve only on human channels (TTY or Safeguard ConfirmCard).
  - Credential access is denied; secrets (API keys, JWTs, PEM, Bearer tokens, URL tokens, `cc-*`/`otp` fields) are redacted across args, outputs, workflows, SQLite state, confirm cards, and HTML traces.
  - Untrusted DOM/AX text carrying prompt-injection cues flags `tainted_hint: true` on the confirmation card.

## CLI Workflows: Tasks, Trace Replay & Live Voice

```bash
# Inspect health, local models, and unpacked extension path
fastuse doctor
fastuse models
fastuse extension-path

# Durable tasks & local GGUF/Ollama runs
fastuse run --provider ollama --model qwen2.5:7b "Check open issues in Brave"
fastuse task status <task_id>
fastuse task pause <task_id>
fastuse task resume <task_id>
fastuse task stop <task_id>

# Export self-contained, redacted HTML trace replay (offline, script-free CSP)
fastuse trace <task_id> --out trace.html

# Live duplex voice + Guide/Takeover Mode (BYO key or local fallback)
fastuse live                        # Guide Mode + auto provider (OpenAI Realtime / Gemini Live / local)
fastuse live --mode takeover        # Allow acting after safeguard confirmations
```

- **Guide Mode:** Non-focus-stealing live overlay (arrows, halos/rings, numbered pins, paths, tooltip pills) on macOS AppKit, Windows layered window, and browser Shadow DOM (`textContent`-only, auto-expiring TTL, cleared on disconnect).
- **Takeover Mode:** Seamless handoff from teaching to acting with pre-action confirmation cards.
- **Barge-in (`<150 ms` target):** Interrupt mid-sentence to stop audio, clear overlays, cancel in-flight waits/steps, and redirect cleanly without replaying ambiguous actions.

## Antigravity Call Convention

Use `call_mcp_tool` with `ServerName: "fastuse"`:
```json
{
  "ServerName": "fastuse",
  "ToolName": "act",
  "Arguments": {
    "window": "Calculator",
    "steps": [
      { "tool": "click", "target": "Five" },
      { "tool": "click", "target": "Equals" }
    ],
    "observe": false
  }
}
```
CLI fallback for older sessions: `fastuse call act '{"window":"Calculator","steps":[{"tool":"click","target":"Five"}]}'`.
