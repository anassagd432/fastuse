# FastUse Capability Matrix

This document compares FastUse's current baseline and target architecture against generic industry computer-use archetypes, separating verified capabilities (`[VERIFIED]`), architectural inferences (`[INFERRED]`), unknowns (`[UNKNOWN]`), and FastUse v0.2+ engineering deliverables.

## 1. Architectural Archetype Comparison

| Capability Dimension | Live-Video Co-Pilot Archetype | Cloud-Container Vision Archetype | Browser-Only DOM Framework | Legacy Local Screenshot Driver | FastUse v0.2 Baseline (`feat/v0.2`) | FastUse v0.2+ Target Architecture |
|---|---|---|---|---|---|---|
| **Time to First Action** | `[INFERRED]` 300–900 ms (video/audio stream + cloud turn) | `[INFERRED]` 2,000–6,000 ms (capture + upload + VLM CoT) | `[INFERRED]` 800–2,500 ms (CDP snapshot + LLM turn) | `[VERIFIED]` 400–1,500 ms driver overhead + VLM turn | `[VERIFIED]` 1–30 ms direct MCP; 1–3 s via LLM runner | **< 30 ms** Layer-1 intent; **< 150 ms** first useful local action |
| **Desktop Interaction Speed** | `[INFERRED]` Hundreds of ms per GUI action | `[VERIFIED]` N/A on user's local OS apps | `[VERIFIED]` N/A (browser-only) | `[VERIFIED]` ~150–440 ms per tree/type op | `[VERIFIED]` 0.9 ms list, 1.8 ms click, 3.6 ms type, <1 ms incr UIA | **< 50 ms** semantic UIA dispatch + pre/post state verification |
| **Browser Interaction Speed** | `[INFERRED]` Pixel-driven via OS pointer | `[INFERRED]` 1.5–4 s per remote browser step | `[INFERRED]` 0.8–2.5 s per CDP + LLM step | `[INFERRED]` 2–5 s per screenshot click | `[VERIFIED]` ~12.2 ms for 4-click hidden-tab batch | **< 100 ms** semantic DOM action with nested scroll & verified downloads |
| **Parallel Task Execution** | `[VERIFIED]` Single active cursor; sequential co-pilot | `[VERIFIED]` Single task per container | `[VERIFIED]` Multi-process headless browsers only | `[VERIFIED]` Single physical cursor | `[VERIFIED]` Concurrent named browser scopes; single desktop server loop | **4–8+ independent workers** (DAG orchestrator across browser, desktop, files, terminal, monitors) |
| **Background Execution & User Coexistence** | `[VERIFIED]` Shares physical OS pointer; pauses on user mouse move | `[VERIFIED]` Remote VM only (no local desktop access) | `[VERIFIED]` Separate headless/automated browser | `[VERIFIED]` Hijacks physical mouse & window focus | `[VERIFIED]` Background UIA/PostMessage + hidden browser tab group | **Per-worker virtual contexts + color-coded virtual cursors** + yield-on-touch foreground lock |
| **Voice Responsiveness & Multilingual** | `[VERIFIED]` Full-duplex streaming voice + mid-action steering | `[VERIFIED]` Text-only API | `[VERIFIED]` Text/code API | `[VERIFIED]` Text/CLI | `[VERIFIED]` PTT (`voice`) + macOS `live` duplex; Windows audio stubbed | **Full-duplex Windows audio (<15 ms barge-in)** + live task steering + **EN / FR / AR / Darija** |
| **Visual Understanding** | `[VERIFIED]` Continuous desktop video stream to cloud VLM | `[VERIFIED]` High-res screenshot VLM grounding | `[VERIFIED]` DOM + optional screenshot VLM | `[VERIFIED]` Full-screen screenshot VLM | `[VERIFIED]` Opt-in scoped JPEG capture (`<= 768 px`, luma MAE gate) | **4-Layer cascade**: Local Intent -> UIA/DOM -> Native Windows OCR -> Multimodal VLM |
| **Error Recovery & Verification** | `[VERIFIED]` Reactive visual retry | `[VERIFIED]` Visual CoT retry (~38–58% public suite completion) | `[VERIFIED]` DOM retry loop | `[INFERRED]` Unverified blind coordinate clicks | `[VERIFIED]` `Assessor` assertions + `StateGuard` + SHA-256 idempotency | **Mandatory expected-outcome diffing, modal recovery, download file verification, bounded self-heal** |
| **Long-Running Tasks & Crash Recovery** | `[VERIFIED]` Requires active user supervision | `[INFERRED]` Session timeout bounded by cloud container | `[INFERRED]` Script process lifetime | `[VERIFIED]` Stateless | `[VERIFIED]` SQLite 9-state task store + interrupted PID detection | **Resumable SQLite DAG checkpoints** with non-replay of ambiguous/irreversible steps |
| **User Interruption Handling** | `[VERIFIED]` Mid-speech redirect & mouse-move pause | `[VERIFIED]` Manual takeover in streamed view | `[INFERRED]` Process kill | `[INFERRED]` Emergency kill | `[VERIFIED]` `TurnEpoch` barge-in, `Escape` & focus takeover (`< 16 ms`) | **Per-worker pause/cancel/redirect** (`"stop only the second task"`) + `< 50 ms` global emergency stop |
| **Memory & Personalization** | `[VERIFIED]` Cloud account memory | `[VERIFIED]` Cloud session state | `[INFERRED]` App-specific developer code | `[VERIFIED]` None | `[VERIFIED]` Saved JSON macros + SQLite `skill_stats` | **Privacy-first local SQLite memory**: apps, folders, terminology, per-app strategies, compiled workflows |
| **Privacy & Security** | `[VERIFIED]` Streams live screen video + mic audio to cloud | `[VERIFIED]` Cloud hosts web session | `[INFERRED]` Sends DOM/screenshots to configured LLM | `[INFERRED]` Sends full desktop screenshots to cloud | `[VERIFIED]` Zero default screenshots, local redactor, sensitive-site blocklist | **0-byte cloud leakage on Layer 1/2/3**, Windows Job Object + Restricted Token, persistent scoped UI permissions |
| **Installation & Resource Footprint** | `[VERIFIED]` Bundled in heavy desktop app; burns quota while listening | `[VERIFIED]` Cloud subscription | `[VERIFIED]` Python + Node/Playwright + Chromium (~400+ MB) | `[VERIFIED]` Python/VM stack | `[VERIFIED]` Single ~5.5 MiB Rust binary, 1-line installer | **Single < 6.5 MiB binary, < 1% idle CPU, < 150 MB idle RAM**, adaptive GPU/creative load throttling |

---

## 2. FastUse Feature Status Ledger

| Subsystem | Baseline Status (`94ee686`) | Target Milestone |
|---|---|---|
| Core MCP stdio server, `StateGuard`, `Redactor`, `SqliteStore` | `AUTOMATED TESTED` | Phase 0 |
| Windows UIA incremental tree + background `PostMessage` | `IMPLEMENTED` / `COMPILED` | Phase 0–1 |
| Windows Job Object + `CreateRestrictedToken` sandbox (`terminal`) | `PLANNED` (stubbed on baseline) | Phase 1 |
| Windows Per-Monitor v2 Guide overlay + non-activating `ConfirmCard` | `PLANNED` (stubbed on baseline) | Phase 1 |
| Windows `BCryptGenRandom` CSPRNG & `SetConsoleCtrlHandler` teardown | `PLANNED` (stubbed on baseline) | Phase 1 |
| Persistent UI permissions (`Ask Each Session` / `Always Allow UI`) + denial latch | `PLANNED` | Phase 1 |
| Hardware & VRAM/GPU profiler + adaptive concurrency budget | `PLANNED` | Phase 1–3 |
| Layer-1 sub-30ms multilingual deterministic intent router (EN/FR/AR/Darija) | `PLANNED` | Phase 2 |
| Layer-2 Windows UIA `ScrollPattern` / `SelectionItemPattern` + spatial panels | `PLANNED` | Phase 2 |
| Layer-3 Native Windows WinRT OCR (`Windows.Media.Ocr`) visual fallback | `PLANNED` | Phase 2 |
| Multi-worker DAG scheduler + resource lock manager + virtual cursors | `PLANNED` | Phase 3 |
| Browser window/tab indexing, spatial scroll verification & verified downloads | `PLANNED` | Phase 4 |
| Local preference/terminology/strategy memory & workflow compiler | `PLANNED` | Phase 4 |
| Windows `winmm` full-duplex audio (`< 15 ms` barge-in) & SAPI TTS | `PLANNED` | Phase 4 |
| Native Windows floating companion HUD, system tray & global hotkeys | `PLANNED` | Phase 5 |
| 20-scenario real-world acceptance test suite & Windows 11 benchmarks | `PLANNED` | Phase 6 |
