# FastUse v0.2+ Engineering Roadmap

Primary development and release platform: **Windows 11** (`x86_64`)
Secondary supported platform: **macOS 14+** (`arm64` / `x86_64` compatibility preserved)

Status labels used across all engineering documentation:
- `IMPLEMENTED` — source code written in module
- `COMPILED` — builds cleanly under zero-warning compiler/clippy gates
- `AUTOMATED TESTED` — covered by deterministic unit or synthetic integration tests
- `LIVE TESTED` — verified against real OS windows, Chromium browsers, or audio/hardware devices
- `BENCHMARKED` — p50 / p95 / p99 and resource consumption measured without benchmark manipulation
- `USER VERIFIED` — interactively confirmed by the operator on the target workstation
- `PLANNED` — scheduled for upcoming milestone

---

## Phase 0 — Baseline, Hardware Verification & Architecture Audit

- Verify repository state on `feat/v0.2`, toolchain versions, and Windows 11 workstation hardware (CPU, RAM, GPU, VRAM, NVMe/SATA storage).
- Fix cross-platform compilation/lint divergences on Windows (`src/browser/mod.rs`, `src/terminal.rs`, `src/setup.rs`, `src/metrics.rs`).
- Run existing Rust unit test suites (`--no-default-features`, default, `--all-features`), release size gates, `fake_browser.py`, desktop UIA regression, and background Chromium regression.
- Record unmanipulated Windows 11 baseline timings and binary sizes in `docs/PERFORMANCE_BASELINE.md`.

## Phase 1 — Windows-Native Foundation & Persistent Permissions

- **Windows Sandboxed Terminal (`src/terminal.rs`)**: Win32 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, `512 MiB` memory cap, active process cap, UI restrictions) + `CreateRestrictedToken` (`DISABLE_MAX_PRIVILEGE`, stripped administrator SIDs), scrubbed environment, 128-bit nonce stdout/stderr sentinels, and full grandchild process termination.
- **Per-Monitor v2 Multi-Monitor Overlay, Guide Layer & `ConfirmCard` (`src/platform/win/cursor.rs`)**: Per-monitor `GetDpiForMonitor` scaling, cached banner HWND, multi-cue Guide rendering (`Halo`, `Arrow`, `Pin`, `Path`, `Pill`), clickable `WS_EX_NOACTIVATE` `ConfirmCard` with `OVERWRITE` and `TAINTED` badges, and `SetConsoleCtrlHandler` atomic teardown.
- **Hardware & Adaptive Resource Profiler (`src/hardware.rs`)**: Win32 `GlobalMemoryStatusEx`, DXGI adapter VRAM enumeration, dynamic NVML live GPU/VRAM/thermal telemetry with graceful CPU fallback, power status awareness, and Windows Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`).
- **Persistent Scoped UI Permissions (`src/permissions.rs` + `src/policy.rs`)**: First-launch onboarding (`Ask Each Session` vs `Always Allow UI`), durable per-user state surviving restarts/updates, tray/CLI review & revocation, preserved gates for shell/overwrites/credentials/payments/external comms/tainted pages, and **instruction-scoped denial non-bypass guard** preventing denied actions from retrying via alternate tools.

## Phase 2 — Sub-30ms 4-Layer Execution Engine

- **Layer 1 — Deterministic Local Intent Router (`src/intent.rs`)**: Sub-30ms zero-LLM execution for app launching, app/window switching (`"no, the other window"`), browser tab indexing (`"go to the first tab"`), spatial container scrolling (`"scroll down the list on the left"`), back/forward/reload, media controls, search focus, safe keyboard shortcuts, live worker steering, and compiled workflows.
- **Layer 2 — Semantic Execution (`src/platform/win/uia.rs`, `extension/`)**: UIA `InvokePattern`, `ValuePattern`, `TogglePattern`, `SelectionItemPattern`, `ScrollPattern` (with scroll-percent delta verification), `ExpandCollapsePattern`, and live DOM semantic execution.
- **Layer 3 — Local Visual & Native Windows OCR (`src/platform/win/ocr.rs`)**: OS-native WinRT `Windows.Media.Ocr` over captured window/region frames (`< 35 ms`, zero cloud round-trip, zero extra binary weight) + normalized coordinate dispatch.
- **Layer 4 — Intelligent Multimodal Routing & Predictive Prefetch**: Complexity-aware routing between fast local/small models and frontier multimodal models, plus read-only state prefetching.

## Phase 3 — True Parallel Multitasking & Multiple Virtual Cursors

- **Multi-Worker DAG Scheduler (`src/parallel.rs`)**: Central orchestrator, dependency graph (`depends_on`), typed independent workers (`BrowserWorker`, `DesktopWorker`, `FileWorker`, `ResearchWorker`, `DownloadMonitorWorker`, `VerificationWorker`, `TerminalWorker`), shared structured state bus, per-worker `CancelToken` & pause/resume, retry budgets, and adaptive concurrency scaling under heavy GPU/creative load.
- **Target Ownership & Exclusive Foreground Lock**: Fine-grained resource locks (`BrowserScope`, `BrowserTab`, `DesktopWindow`, `FilePath`, `ExclusiveForegroundInput`) guaranteeing zero unintended input collisions and immediate `< 50 ms` yield on physical user mouse/keyboard movement.
- **Color-Coded Virtual Cursors (`src/overlay.rs`, `src/platform/win/cursor.rs`)**: Independent per-worker virtual cursor overlays with worker badges reflecting real background UIA/window activity.

## Phase 4 — Intelligent Browser Automation, Memory, Verification & Multilingual Voice

- **Browser Reliability & Verified Downloads (`extension/`, `src/downloads.rs`)**: Accurate window & tab ordering, spatial scrollable container targeting with `scrollTop` delta verification, Shadow DOM & dynamic lazy-load stability checks, unexpected modal recovery, and filesystem-verified downloads (`.crdownload`/`.part` completion, size stability, SHA-256, deduplication).
- **Privacy-Preserving Local Memory (`src/memory.rs`)**: Short-term conversational context, long-term app/browser/folder preferences, user terminology aliases, per-app interaction strategy learning, and versioned compiled workflows (`"remember how you did that"`, `"do the same thing as yesterday"`, `"forget that workflow"`).
- **Self-Healing & Resumable Checkpoints (`src/verify.rs`)**: Pre/post state comparison, bounded recovery ladder, zero duplicate irreversible actions, and crash-resumable SQLite task checkpoints.
- **Realtime Duplex Voice & Multilingual Steering (`src/realtime/audio.rs`, `src/intent.rs`)**: Triple-buffered Windows `winmm` duplex audio (`<= 256 KB` rings), `< 15 ms` `waveOutReset` barge-in, killable zero-injection Windows SAPI TTS fallback, mid-workflow parameter corrections (`"actually download the last three"`, `"stop only the second task"`), and first-class English, French, Arabic, and Moroccan Darija support.

## Phase 5 — Windows Companion UI & Professional Installer

- **Native Windows Companion & System Tray (`src/companion.rs`)**: Lightweight non-activating floating HUD + tray menu (`Shell_NotifyIconW`) + global emergency stop hotkey (`RegisterHotKey`), live parallel worker list, voice activity indicator, individual pause/resume/cancel, `[Pause All]` / `[Stop All]`, expandable history, permission switcher, and CPU/RAM/VRAM badges.
- **Professional Installer (`install.ps1`, `fastuse setup/doctor/repair/uninstall/rollback`)**: Dependency & architecture checks, companion registration, Brave/Chrome/Edge native host setup, onboarding, upgrade/repair/rollback, zero admin privileges required.

## Phase 6 — Real-World Acceptance Suite & Performance Benchmarking

- Automated reproducible suite covering all 20 required real-world acceptance scenarios using disposable browser profiles, local Win32/HTTP fixtures, and synthetic workloads.
- Full p50 / p95 / p99 latency, cold/warm start, idle CPU/RAM, 4-to-8+ parallel worker speedup, and GPU-load coexistence benchmarks recorded in `docs/PERFORMANCE_RESULTS.md` and `docs/TEST_REPORT.md`.
