# FastUse System Architecture (`v0.2+`)

FastUse is a native single-binary Rust computer-use, browser-automation, sandboxed-terminal, and realtime-voice assistant designed around three engineering invariants:

1. **Immediate Local & Semantic Execution Before Vision**: Routine intents resolve deterministically in `< 30 ms` without LLM calls (Layer 1), or via native Windows UI Automation / macOS Accessibility / Chromium MV3 DOM trees in `< 15–50 ms` (Layer 2). Local OS-native OCR (Layer 3) and frontier multimodal reasoning (Layer 4) run only when semantic resolution is insufficient.
2. **Background-First True Parallelism**: Workers operate in parallel across scoped background browser tabs, UIA automation patterns, Win32 posted messages, isolated terminal Job Objects, and filesystem watchers while the operator continues using their physical mouse and keyboard undisturbed.
3. **Fail-Closed Security & Evidence-Backed Verification**: Every mutating operation passes through `PolicyEngine`, `Redactor`, `PermissionStore`, and `InstructionDenialGuard` both at ingress and after template/macro expansion. Side-effecting actions record SHA-256 idempotency entries and verify post-action state deltas before reporting completion.

---

## 1. Layered Execution Pipeline

```text
User Command (Voice / CLI / Companion / MCP)
 │
 ▼
[Layer 1: Deterministic Local Intent Router — target < 30 ms, 0 LLM tokens]
 │  ├── App Launch / Switch / "other window" MRU disambiguation
 │  ├── Browser Tab Indexing ("first tab", "last tab", tab N, back/forward/reload)
 │  ├── Spatial Container Scroll ("scroll left sidebar down")
 │  ├── Media / Safe Shortcuts / Search Focus / Live Task Steering
 │  └── Compiled Versioned Workflows & Multilingual Aliases (EN / FR / AR / Darija)
 │  (falls through if intent is compound, unfamiliar, or low-confidence)
 ▼
[Layer 2: Semantic Execution — target < 50 ms desktop / < 100 ms browser]
 │  ├── Windows UI Automation (Invoke, Value, Toggle, SelectionItem, Scroll, ExpandCollapse)
 │  ├── macOS Accessibility (AXPress, AXValue, batched AX attribute reads, CGEventPostToPid)
 │  └── Chromium MV3 Native Messaging Bridge (Shadow DOM, iframes, MutationObserver auto-wait)
 │  (falls through on custom canvas / DirectX / owner-drawn controls lacking UIA/DOM)
 ▼
[Layer 3: Scoped Visual & Local Native OCR — < 35 ms local OCR, 0 cloud calls]
 │  ├── PrintWindow / GDI / Scoped <canvas> capture (overlay excluded via WDA_EXCLUDEFROMCAPTURE)
 │  ├── Windows WinRT `Windows.Media.Ocr` bounding-box word/line extraction
 │  └── Luma 16x16 MAE visual change verification & normalized coordinate targeting
 │  (falls through on complex visual ambiguity or multi-step unfamiliar recovery)
 ▼
[Layer 4: Intelligent Multimodal Reasoning]
    ├── Fast local Ollama / llama.cpp GGUF models (CUDA-accelerated on RTX GPUs, RAM/VRAM-scaled)
    └── Frontier OpenAI-compatible / Gemini multimodal models for complex planning & recovery
```

---

## 2. Module Map

| Module | Responsibility | Platform Scope |
|---|---|---|
| `src/main.rs` | CLI entrypoint, async MCP JSON-RPC stdio reader/dispatcher, fast-path task/terminal control, signal & `SetConsoleCtrlHandler` teardown | Cross-platform |
| `src/server.rs` | MCP tool router, policy & permission enforcement, `StateGuard` validation, idempotency integration, metrics emission | Cross-platform |
| `src/intent.rs` | Layer-1 deterministic multilingual intent parser & executor (EN, FR, AR, Moroccan Darija), contextual validator, live worker steering | Cross-platform |
| `src/parallel.rs` | Multi-worker DAG scheduler, dependency resolver, resource lock manager, exclusive foreground lock, worker health & adaptive throttling | Cross-platform |
| `src/permissions.rs` | Persistent per-user UI permission preferences (`Ask Each Session`, `Always Allow UI`), session grants, onboarding, instruction denial latch, Windows Credential Manager | Cross-platform + Win32 CredMan |
| `src/memory.rs` | Privacy-preserving SQLite memory: short-term turn context, preferred apps/browser/folders, terminology aliases, app interaction strategies, workflow compiler | Cross-platform |
| `src/verify.rs` | Pre/post state diffing, bounded self-healing recovery ladder, modal recovery, non-replay guard for irreversible/ambiguous actions | Cross-platform |
| `src/downloads.rs` | Filesystem & browser download monitor: `.crdownload`/`.part` completion tracking, byte-size stability, SHA-256 verification, duplicate detection | Cross-platform |
| `src/hardware.rs` | CPU/RAM/Disk/Power profiler, DXGI VRAM discovery, dynamic NVML live GPU/VRAM/thermal telemetry, creative-workload concurrency scaling | Windows primary + macOS/Linux fallbacks |
| `src/companion.rs` | Lightweight Win32 floating HUD (`WS_EX_NOACTIVATE`), system tray (`Shell_NotifyIconW`), global emergency stop hotkeys, live worker dashboard | Windows native (CLI/status parity on macOS) |
| `src/policy.rs` | Fail-closed risk classifier, shell AST/token scanner, symlink-safe workspace jail, prompt-injection taint detector, approval contract | Cross-platform |
| `src/redact.rs` | Zeroized `SecretVault` + ReDoS-free structural secret redactor (API keys, JWTs, PEMs, headers, query params, URL/base64/ANSI-encoded secrets) | Cross-platform |
| `src/store.rs` | WAL-mode SQLite persistence (`tasks`, `task_steps`, `task_events`, `approvals`, `idempotency_ledger`, `workflow_ledgers`, `checkpoints`, `memory_*`) | Cross-platform |
| `src/terminal.rs` | Pooled persistent sandboxed shells: Windows Job Object + `CreateRestrictedToken`, macOS Seatbelt (`sandbox-exec`), 128-bit nonce sentinels | Windows & Unix |
| `src/overlay.rs` | Pure-Rust premultiplied `0xAARRGGBB` renderer for multi-worker color-coded virtual cursors, edge glow, Guide cues, and `ConfirmCard` lifecycle | Cross-platform |
| `src/platform/win/` | Win32 window enumeration, incremental event-driven UIA, UIA patterns, background `PostMessage` / foreground `SendInput`, Per-Monitor v2 overlay, WinRT OCR | Windows |
| `src/platform/mac/` | `CGWindowList`, batched `AXUIElement`, `CGEventPostToPid`, `screencapture`, main-thread `NSWindow`/`NSPanel` overlay & `ConfirmCard` | macOS |
| `src/browser/` & `extension/` | Chrome/Brave/Edge MV3 service worker, content-script semantic DOM reader, spatial scroll & action runner, native messaging host, named-pipe/Unix-socket IPC | Cross-platform |
| `src/realtime/` & `src/voice.rs` | Full-duplex PCM ring buffers (`<= 256 KB`), local energy+ZCR VAD, `< 15 ms` barge-in (`TurnEpoch`), Windows `winmm` + SAPI TTS, macOS `AudioQueue`, cloud WS | Windows & macOS |

---

## 3. Data Flow & Concurrency Safety

- **No Global UI Bottleneck**: Browser scopes execute over independent named-pipe/socket streams into isolated MV3 tab scopes (`scopeQueues` keyed by `session_id`). Background UIA workers instantiate thread-local/MTA COM `IUIAutomation` instances (`COINIT_MULTITHREADED`) protected by per-window `ResourceLock::DesktopWindow(hwnd)` rather than a single global lock when operating distinct windows.
- **Physical Input Isolation**: Windows provides one physical cursor and one foreground focus HWND per interactive desktop. FastUse keeps routine execution on semantic UIA patterns, Win32 `PostMessageW`, and background Chromium DOM scripting. Any operation requiring `SendInput` must acquire `ResourceLock::ExclusiveForegroundInput`, verify `GetForegroundWindow()`, and abort within `< 50 ms` if physical user input (`GetLastInputInfo` / `VK_ESCAPE`) occurs.
- **Zero-Script Offline Auditability**: All task steps, redactions, approvals, and verification verdicts persist to `tasks.db` and export via `fastuse trace` to a standalone CSP-locked (`script-src 'none'`) HTML report.
