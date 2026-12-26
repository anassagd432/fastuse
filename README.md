<div align="center">

# ⚡ fastuse

**Ultra-fast, zero-focus-steal Computer Use & Browser Use MCP server for ChatGPT Codex, Claude Code, Cursor, Windsurf, Claude Desktop, Antigravity, Ollama, and local GGUF models.**

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%2011%20%7C%20macOS-informational.svg)]()
[![Rust](https://img.shields.io/badge/Language-Rust%202021-orange.svg)]()
[![MCP](https://img.shields.io/badge/Protocol-Model%20Context%20Protocol-8A2BE2.svg)]()
[![Zero Focus Steal](https://img.shields.io/badge/Input-Background--First%20(No%20Cursor%20Steal)-success.svg)]()

<br>

![fastuse Demo](assets/demo.gif)

</div>

---

## ⚡ Why fastuse?

Traditional computer-use tools hijack your real mouse cursor, steal window focus, spin up empty headless browsers without your logins, and burn 4–6 LLM screenshot round-trips per click.

`fastuse` fixes the architecture:

* **Zero Cursor Stealing:** Dispatches clicks, typing, and UI tree reads in the background via native OS APIs (`UI Automation` on Windows, `AXUIElement` + `CoreGraphics` on macOS). Keep working undisturbed while your agent operates windows behind the scenes.
* **Zero Screenshots — Instant Semantic DOM & UIA Map (`<15–40ms`):** Reads live web pages (prioritizing dialogs, inputs, `<main>`, and `<article>` posts/tweets/messages) and native OS windows directly into a compact semantic map. `screenshot` is excluded from default MCP tools so frontier models never waste 4–8 seconds and thousands of vision tokens analyzing images.
* **Think Once, Execute Like Muscle Memory (`steps` + `items` + Macros):** Every step in `browser_act` and `act` auto-polls the live DOM/UIA (`60ms` interval, up to `3.5s`) for modals, drawers, or inputs to mount — so the agent chains an entire multi-screen flow in **one call** without pausing to think between steps. For repetitive workflows (cold outreach DMs, multi-query search, lead scraping), pass `items: [...]` + `{{var}}` templates (or replay a saved macro via `macro_name`) to execute 10–50 items in a single turn with **zero LLM turns in between**.
* **Your Real Browser, Logged In:** Connects directly to **Brave, Chrome, or Edge** over a Chrome Native Messaging Host (`fastuse browser-open`), keeping your logins, cookies, and active tabs intact — with an embedded extension inside the single binary that hot-reloads automatically on `fastuse setup`.
* **Scoped activity indicators:** Browser batches show a toolbar badge in FastUse tabs. Background desktop actions can show an independent cursor. On macOS and Windows, the screen-edge banner appears only during foreground desktop input (`--approve-tools` is CLI-only).
* **Sandboxed Terminal & Autonomous Tasks (`terminal`, `task`):** Built-in `terminal` executes commands inside macOS Seatbelt strict isolation (deny-by-default SBPL, scrubbed env, paired per-command sentinels, process-group kill; Windows Job Object pending on Windows host). Built-in `task` provides a durable SQLite 9-state lifecycle, budgets, evidence-backed verification, crash-safe resume, and offline zero-script HTML trace replay (`fastuse trace`).
* **Fail-Closed Guardrails & Human Approvals:** Default MCP calls deny mutating actions without explicit CLI `--approve-tools` or out-of-band human approval (`fastuse task respond` or non-focus-stealing `ConfirmCard`). Overwrites and credential access never auto-approve; MCP `task` omits `respond`/`approve_tools` and accepts loopback-only `endpoint` overrides.
* **Live Duplex Voice Companion (`fastuse live`, `--features realtime`):** Optional pure-Rust WebSocket/TLS (`rustls` + `ring`, zero `tokio`) companion with Guide Mode (`halo`/`arrow`/`pin`/`path`/`pill` cues) and Takeover mode, `<150 ms` barge-in, adaptive AX/DOM delta streaming, and OpenAI/Gemini/local fallback.

---

## 📊 Measured Speed

Tested on Windows 11 (AMD Ryzen 9 / RTX 3070), medians over persistent MCP sessions, compared to [cua-driver](https://github.com/trycua/cua) 0.37.0 (reproducible via `bench/`):

| Operation | Standard Driver (`cua`) | `fastuse` | Speedup |
|---|---|---|---|
| **List windows** | 437 ms | **0.9 ms** | **~485x faster** |
| **Read window UI tree** | 160 ms | **29 ms** | **~5.5x faster** |
| **Click by element** | 16 ms | **1.8 ms** | **~9x faster** |
| **`set_value` (20 chars)** | 16 ms | **2.2 ms** | **~7x faster** |
| **Type 20 chars** | 153 ms | **3.6 ms** | **~42x faster** |
| **Batch flow (`set` + `click` + `observe`)** | *Multiple round-trips* | **~66 ms** | **Single turn** |

---

## 🚀 30-Second Quickstart

### Step 1 — Install `fastuse`

**Windows (PowerShell):**
```powershell
irm https://github.com/anassagd432/fastuse/releases/latest/download/install.ps1 | iex
```

**macOS / Linux (Terminal):** *(requires [Rust](https://rustup.rs) if compiling from source)*
```bash
curl -fsSL https://raw.githubusercontent.com/anassagd432/fastuse/main/install.sh | bash
```

Both installers unpack the binary, add `fastuse` to your `PATH`, extract the browser extension, register native messaging hosts for Chrome/Brave/Edge, and automatically run `fastuse setup` to configure **ChatGPT Codex CLI & Desktop app**, **Claude Code**, **Claude Desktop**, **Cursor**, **Windsurf**, and **Antigravity**.

---

### Step 2 — Or Ask Your AI Agent to Install & Connect It Directly

Paste this into **ChatGPT Codex**, **Claude Code**, **Cursor**, or **Antigravity**:

```markdown
Install and connect `fastuse` for desktop + browser automation:
1. Install via `irm https://github.com/anassagd432/fastuse/releases/latest/download/install.ps1 | iex` (Windows) or `curl -fsSL https://raw.githubusercontent.com/anassagd432/fastuse/main/install.sh | bash` (macOS/Linux) if not already installed.
2. Run `fastuse setup` and `fastuse doctor` so MCP, skills, and browser native messaging are registered for Codex, Claude, Cursor, and Antigravity.
3. For browser tasks: `browser_act` auto-connects a browser; if the user already has Brave/Chrome open with logged-in tabs and the extension isn't attached there yet, use desktop `act` directly on that browser window (UIA/mouse/keyboard) or load `fastuse extension-path` at `chrome://extensions` / `brave://extensions` (`Developer mode` -> `Load unpacked`).
```

Manual MCP setup (if you ever configure a custom client by hand):

<details>
<summary><b>ChatGPT Codex / Claude Code / Cursor / Claude Desktop</b></summary>

Running `fastuse setup` configures all installed clients automatically. For manual registration:

*Codex CLI / Desktop (`~/.codex/config.toml`):*
```toml
[mcp_servers.fastuse]
command = "fastuse"
args = []
```

*Claude Code (CLI):*
```powershell
claude mcp add fastuse -- "$env:LOCALAPPDATA\Programs\fastuse\fastuse.exe"
```

*Cursor / Claude Desktop / Windsurf (`mcpServers` JSON):*
```json
{
  "mcpServers": {
    "fastuse": {
      "command": "fastuse"
    }
  }
}
```
*(Or use the full path `%LOCALAPPDATA%\Programs\fastuse\fastuse.exe` on Windows or `~/.local/bin/fastuse` on macOS.)*

</details>

---

### Step 3 — Launch Your Browser Connected

No manual `chrome://extensions` Developer Mode clicks needed. Run:

```bash
fastuse browser-open
```

* **Browser closed:** Opens Brave/Chrome/Edge directly with the extension attached and all your logins/cookies preserved.
* **Browser already open:** Chromium ignores `--load-extension` on running processes, so `fastuse` launches an isolated automation window immediately — or run `fastuse browser-open --relaunch` to restart your main profile with `--restore-last-session` and keep all logins intact.

Verify everything at any time:
```bash
fastuse doctor
```

Example output:
```text
Windows: UI Automation OK, Per-Monitor v2 HiDPI aware, background input OK, overlay ready (14 visible windows).
Browser use:
  native host manifest: installed (C:\Users\you\AppData\Local\fastuse\com.fastuse.browser.json)
  connected: Brave (host pid file ...)
```

---

## 🛠️ Tool Catalog

### 1. Browser Automation & Zero-Think Playbooks (`browser_act`, `browser_state`)
Operates inside your Chromium browser via the embedded MV3 extension + native messaging bridge — **zero screenshots, zero LLM pauses between steps**:

| Tool | Description |
|---|---|
| `browser_act` | Execute complete web flows or multi-item playbooks in **one call** (`navigate`, `new_tab`, `switch_tab`, `close_tab`, `back`, `forward`, `reload`, `click`, `double_click`, `right_click`, `hover`, `fill`, `type`, `select`, `press`, `scroll`, `wait`, `extract`). Auto-waits up to 3.5s per step for modals/inputs to mount on the live DOM. Supports `items: [...]` + `{{var}}` batch templates, `macro_save` / `macro_name`, `optional: true` steps, `observe: false`, `diff: true`, and `filter`. |
| `browser_state` | Reads visible tabs as a compact semantic DOM map (<15ms, zero vision tokens; dialogs, inputs, and `<main>` prioritized automatically). |

**Single-Turn Blind Flow (Live-DOM Auto-Wait across pages & modals):**
```json
{
  "steps": [
    { "tool": "navigate", "url": "https://github.com/anassagd432/fastuse" },
    { "tool": "click", "target": "Issues" },
    { "tool": "fill", "target": "Search", "value": "is:open" },
    { "tool": "press", "key": "Enter" }
  ]
}
```

**Multi-Item Muscle-Memory Playbook (Think once upfront, execute 10 items with 0 LLM turns between items):**
```json
{
  "macro_save": "send_cold_dm",
  "items": [
    { "url": "https://x.com/lead1", "dm": "Hey! Saw your post on..." },
    { "url": "https://x.com/lead2", "dm": "Quick question about..." }
  ],
  "steps": [
    { "tool": "navigate", "url": "{{url}}" },
    { "tool": "click", "target": "Button:Message" },
    { "tool": "fill", "target": "Start a new message", "text": "{{dm}}" },
    { "tool": "press", "key": "Enter" }
  ],
  "observe": false
}
```

**Replay a Saved Macro on a New Batch (0 planning overhead):**
```json
{
  "macro_name": "send_cold_dm",
  "items": [
    { "url": "https://x.com/lead3", "dm": "Hey! Quick question..." },
    { "url": "https://x.com/lead4", "dm": "Loved your latest release..." }
  ],
  "observe": false
}
```

### 2. Desktop Automation (`act`, `get_window_state`, `list_windows`)
Operates any Win32, WPF, WinUI, Cocoa, AppKit, or Electron desktop application:

| Tool | Description |
|---|---|
| `act` | Execute an end-to-end desktop workflow or multi-item playbook in one turn (`click`, `double_click`, `right_click`, `set_value`, `type_text`, `press_key`, `hotkey`, `scroll`, `wait`). Auto-waits up to 2s for menus/dialogs to open. Supports `items: [...]` + `{{var}}`, `macro_save` / `macro_name`, `optional: true`, `annotations: true`, `observe: false`, `diff: true`, and `filter`. |
| `get_window_state` | Reads an app's UI hierarchy cleanly (`max_elements`, `filter`, `diff`, `details`) via event-driven incremental UIA (`< 20 ms` cold, sub-ms incremental) with zero vision tokens. |
| `list_windows` | Lists all visible top-level windows with title, PID, process name, and bounds in `< 1 ms`. |
| `coordinate` | Runs explicit `browser`, `desktop`, and `terminal` stages in sequence with shared `{{state}}` extraction and strict transition checks. |
| `terminal` | Sandboxed shell execution (`exec`, `poll`, `cancel`, `write_stdin`, `list`, `close`) with macOS Seatbelt strict mode (Windows Job Object pending), redacted stdout/stderr, and policy gates. |
| `task` | Durable autonomous task engine (`run`, `plan`, `status`, `list`, `events`, `pause`, `resume`, `replan`, `stop`, `trace`) with SQLite persistence, budgets, and evidence checks. Human approvals are strictly CLI/card-only (`fastuse task respond`). |
| `workflow` | Records verified workflows with stable fallback selectors (`record_start`/`record_stop`), redacted secrets, lists saved flows, and replays with exactly-once non-replay on ambiguous results. |

*(Note: Visual `screenshot` is hidden from default MCP tools so agents stay 100% on the fast semantic path; set `FASTUSE_SCREENSHOT=1` only if you need raw pixel capture for 3D canvas/games.)*

```json
{
  "window": "Notepad",
  "observe": false,
  "steps": [
    { "tool": "type_text", "text": "Written in the background with zero focus steal.\n" },
    { "tool": "hotkey", "keys": "ctrl+s" }
  ]
}
```

### 3. Local Models — Ollama & GGUF (`delegate`, `fastuse run`)
Stop burning expensive Claude Code, Cursor, or Codex quota on multi-step UI loops. Run UI automation 100% locally at zero token cost via **Ollama** or any local **`.gguf`** model (`llama-server`):

* **MCP Offload (`delegate` tool):** Frontier models call `delegate` once (`~80 tokens`); `fastuse` runs the full UI/browser loop on your local Ollama/GGUF model without sending repo context on every click, returning a single summary line.
* **Standalone CLI:**
```bash
# Inspect local Ollama & llama-server backends
fastuse models

# Auto-detect local Ollama, llama-server, or API key
fastuse run "Open Notepad and type a release checklist"

# Target a specific Ollama model, local .gguf file, explicit mode, or saved workflow
fastuse run --provider ollama --model qwen2.5:7b "Open github.com in Brave and check issues"
fastuse run --gguf ./models/qwen2.5-7b-instruct-q4_k_m.gguf "Open Calculator and compute 42 * 19"
fastuse run --workflow my_saved_flow

# Push-to-talk voice mode (explicit STT provider + transcript correction & confirmation)
fastuse voice --stt-provider openai

# Privacy-safe p50/p95 report, combined HTML dashboard, and offline HTML task trace replay
fastuse report
fastuse dashboard --open
fastuse trace <task_id> --open

# Autonomous task management & out-of-band CLI approval (never exposed on MCP)
fastuse task list
fastuse task respond <approval_id> --decision approve
fastuse --approve-tools --sandbox strict --policy policy.json

# Optional live duplex voice + Guide Mode companion (build with --features realtime)
fastuse live --provider auto
```

See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for current M1 macOS measurements & pending verification notes, and [docs/WINDOWS_HANDOFF.md](docs/WINDOWS_HANDOFF.md) for Windows runtime handoff items.

---

## 🔧 Architecture

```text
   ┌─────────────────────────────────────────────────────────────┐
   │        MCP CLIENT (Claude Code / Cursor / Antigravity)      │
   └───────────────┬─────────────────────────────┬───────────────┘
                   │ stdio JSON-RPC              │ stdio JSON-RPC
                   ▼                             ▼
   ┌───────────────────────────────┐ ┌───────────────────────────┐
   │     DESKTOP ENGINE (act)      │ │   BROWSER ENGINE (MV3)    │
   │   Windows: UIA + Win32 Msg    │ │   Brave · Chrome · Edge   │
   │   macOS:   AX + CoreGraphics  │ │   Native Messaging Host   │
   └───────────────┬───────────────┘ └─────────────┬─────────────┘
                   └──────────────┬────────────────┘
                                  ▼
      ┌───────────────────────────────────────────────────────┐
      │   VISUAL OVERLAY (Excluded from screen capture)       │
      │   Independent Brand-Blue Cursor + Edge Glow Aura      │
      └───────────────────────────────────────────────────────┘
```

---

## 🔒 Safety & Privacy

* **Background-First & Focus Isolation:** Operations never steal focus unless `delivery_mode: "foreground"` is requested.
* **Sensitive Site Blocklist:** Built-in refusal prevents automated reading or input on banking, payment, password manager, and credential domains (`paypal.com`, `stripe.com`, `accounts.google.com`, `1password.com`, `bitwarden.com`, etc.).
* **Visual Accountability:** Always shows a translucent edge glow and cursor badge while an agent is interacting with your screen.
* **Capture Privacy:** The overlay is excluded from screen captures (`WDA_EXCLUDEFROMCAPTURE` on Windows, `NSWindowSharingNone` on macOS) so screenshots captured for vision fallbacks stay clean.

---

## 📄 License

MIT License. See [LICENSE](LICENSE) for details.
