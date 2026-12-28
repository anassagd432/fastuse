# FastUse v0.2 — Live Development Status & Resumable Engineering Blueprint

Branch: `feat/v0.2` (baseline `origin/feat/v0.2` @ `94ee686`)
Primary Platform: Windows 11 (`x86_64`, Per-Monitor v2 HiDPI)
Compatibility Target: macOS (`aarch64-apple-darwin`)

## Verification Legend

- `IMPLEMENTED` — code written in repository
- `COMPILED` — verified cleanly via `cargo check` / `cargo build` + `clippy -D warnings`
- `AUTOMATED TESTED` — covered by passing Rust unit/integration or Python fixture tests
- `LIVE TESTED` — verified live against real Windows OS subsystems / browser fixtures
- `BENCHMARKED` — latency/throughput/memory measured with p50/p95/p99
- `USER VERIFIED` — interactively signed off by operator
- `PLANNED` — scheduled in remaining phases with exact module specifications below

---

## 1. Completed & Verified Milestones

### Phase 0 — Baseline Audit & Hardware Discovery (`BENCHMARKED` / `LIVE TESTED`)
- Full codebase audit across all Rust modules, Chromium MV3 extension (`extension/*.js`), realtime voice engine, approval policy engine, installer scripts, and regression fixtures.
- Verified host hardware:
  - Windows 11 (`10.0.26300`), AMD Ryzen 7 5700G (8C/16T, 3.80 GHz), 32 GB RAM, NVIDIA GeForce RTX 3070 (8192 MiB VRAM, NVML active), 1 TB NVMe SSD.
- Baseline metrics recorded in `docs/PERFORMANCE_BASELINE.md` (`fake_browser.py`: warm `browser_state` `p50 = 2.1 ms`, `browser_act` `1.5 ms`, fail-closed default verified).
- Architecture & specification docs authored:
  - `docs/ARCHITECTURE.md`
  - `docs/CAPABILITY_MATRIX.md`
  - `docs/PERFORMANCE_BASELINE.md`
  - `docs/PARALLEL_EXECUTION.md`
  - `docs/WINDOWS_NATIVE.md`
  - `docs/VOICE_ARCHITECTURE.md`
  - `docs/PERMISSIONS.md`
  - `docs/ROADMAP.md`

### Phase 1 — Windows Native Foundation, Sandbox, Overlay, Duplex Audio & Persistent Permissions (`COMPILED` / `AUTOMATED TESTED` / `LIVE TESTED`)
- **Win32 CSPRNG & Process Liveness**:
  - `src/fsutil.rs`: Native `BCryptGenRandom` (`BCRYPT_USE_SYSTEM_PREFERRED_RNG` via `bcrypt.dll`).
  - `src/store.rs`: Native `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetExitCodeProcess` (`STILL_ACTIVE`).
- **Windows Sandboxed Terminal Pool (`src/terminal.rs`)**:
  - Win32 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_JOB_MEMORY (512 MiB) | JOB_OBJECT_LIMIT_ACTIVE_PROCESS (32)` + `JOBOBJECT_BASIC_UI_RESTRICTIONS`).
  - `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE)` stripping `WinBuiltinAdministratorsSid`.
  - Scrubbed environment (`env_clear()`), persistent PowerShell worker with 128-bit nonce stdout/stderr sentinels, Windows-aware `validate_workspace_root`, and `probe_windows_sandbox()`.
- **Hardware Discovery & Adaptive Concurrency Throttling (`src/hardware.rs`, `src/brain/provider.rs`)**:
  - Live `GlobalMemoryStatusEx`, `GetSystemPowerStatus`, dynamic NVML (`nvml.dll`) RTX GPU/VRAM/utilization/temperature telemetry with DXGI (`IDXGIFactory1`) fallback, `K32GetProcessMemoryInfo` RSS, creative/GPU-heavy process detection, `AdaptiveBudget` worker throttling, and `fastuse hardware [--bench]`.
- **Per-Monitor DPI Overlay, Guide Mode, Non-Activating `ConfirmCard` & Parallel Worker Cursors (`src/overlay.rs`, `src/platform/win/cursor.rs`, `src/main.rs`)**:
  - Dynamic `shcore.dll!GetDpiForMonitor` (`MDT_EFFECTIVE_DPI`) per-monitor DPI scaling.
  - Guide Mode SDF cue layer (`set_guide`, zero allocation when empty, `<= 20 MB` cap).
  - Clickable non-focus-stealing Safeguard `ConfirmCard` (`FastuseConfirmCard` window class returning `MA_NOACTIVATE` on `WM_MOUSEACTIVATE`, `OVERWRITE` crimson badge, `TAINTED` amber warning, `Approve` / `Deny` hit-testing, `OverlayConfirmBroker`).
  - Color-coded independent virtual worker cursors (`WorkerCursorSpec`, `render_worker_cursor_sprite`, `set_worker_cursors`).
  - Lock-free `SetConsoleCtrlHandler` + kernel Event teardown thread (`win_ctrl_teardown`) guaranteeing synchronous overlay cleanup, task stop, Job Object close, and scoped browser request cancellation on `Ctrl+C` / console close.
- **Persistent UI Permissions & Non-Bypass Denial Latch (`src/permissions.rs`, `src/server.rs`, `src/main.rs`)**:
  - `AskEachSession` and `AlwaysAllowUi` persisted atomically in `permissions.json` across restarts.
  - Sensitive actions (`ShellWrite`, `FileWrite`, `Overwrite`, `CredentialAccess`, payments, external communications, publishing, and `tainted_hint` pages) remain independently gated even under `AlwaysAllowUi`.
  - Instruction-scoped denial latch (`check_instruction_not_denied` / `record_instruction_denial`): once an approval is denied or expires, retries for the same `instruction_id` / `task_id` via any alternative tool are blocked until a fresh instruction arrives.
  - Windows Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`) for secret storage (`fastuse permissions set-key` / `delete-key`), plus `fastuse onboarding` and `fastuse permissions`.
- **Full-Duplex Windows Audio & Zero-Interpolation SAPI TTS (`src/realtime/audio.rs`, `src/realtime/mod.rs`)**:
  - Triple-buffered `winmm` `WinWaveAudioDuplex` (`<= 256 KB` `PcmRing`s, `< 15 ms` `waveOutReset` barge-in), killable SAPI TTS passing file path via `FASTUSE_TTS_FILE` env var (zero script interpolation), and `_kbhit`/`_getch` live toggle/stop keys.
- **Filesystem-Verified Download Monitor (`src/downloads.rs`)**:
  - `DownloadBaseline`, duplicate stem normalization (`"file (1).ext"` -> `"file.ext"`), `select_last_missing`, `.crdownload`/`.part`/`.tmp` completion polling, unlocked read + SHA-256 verification, and `organize_verified_downloads`.

---

## 2. Exact Next Steps (Saved Continuation Blueprint for Phases 2–6)

If execution pauses due to session or quota limits, resume directly from the first uncompleted phase below on branch `feat/v0.2`. Always test with `$env:FASTUSE_DATA_DIR = <temp_dir>` and `cargo +stable-x86_64-pc-windows-msvc ...`, check `cargo +stable-x86_64-pc-windows-msvc check --target aarch64-apple-darwin --no-default-features --locked`, and keep competitor names strictly out of all repo files and commit messages.

### Phase 2 — 4-Layer High-Performance Execution Engine (Next Immediate Build)
1. **Layer 1: `< 30 ms` Multilingual Deterministic Intent Router (`src/intent.rs`)**:
   - Zero-LLM parser + contextual validator supporting **English, French, Arabic, Moroccan Darija (Arabic script & Latin Arabizi), and code-switched utterances** (Acceptance Test #18):
     - `OpenApp { app_query }` — safe Win32 Start Menu `.lnk` / `App Paths` registry / `PATH` lookup launched via fixed-argv `Command` / `ShellExecuteExW` (zero shell metacharacter execution).
     - `SwitchWindow { query, other_candidate: bool }` — supports `"open Brave"`, `"switch to Notepad"`, `"no, the other window"` (MRU window candidate ring).
     - `SelectBrowserTab { selector: First | Last | Index(usize) | Title(String), browser_window: Option<String> }` — supports `"go to the first tab"`, `"premier onglet"`, `"tab lwl"`, `"last tab"`.
     - `ScrollRegion { direction, region: Left | Right | Sidebar | Main | Focused, amount }` — supports `"scroll down the list on the left"`, `"scroll ltaht f sidebar"`.
     - `NavigateHistory { Back | Forward | Reload }` & `MediaControl { PlayPause | Mute }` (`"go back"`, `"rj3 loor"`, `"pause media"`).
     - `FocusSearch` & `KnownShortcut` (`ctrl+f`, `ctrl+l`, `ctrl+t`).
     - `SteerWorkers` — `"stop only the second task"`, `"continue the research but pause the downloads"`, `"actually download the last three"`, `"wait, don't send it"`.
     - `MemoryCommand` — `"remember how you did that"`, `"do the same thing as yesterday"`, `"always save these files in this folder"`, `"forget that workflow"`.
   - Ambiguous commands return `IntentMatch::FallbackToReasoning` so FastUse never guesses blindly.
   - Wire into `server.rs` (new MCP/CLI `intent` fast-path + `task run` pre-planner), `runner.rs`, `voice.rs`, and `realtime/local.rs`, recording `intent_parse_ms` (`< 30 ms` target) and `local_dispatch_ms` (`< 50 ms` target).
2. **Layer 2: Semantic UIA Upgrade (`src/platform/win/uia.rs`, `src/platform/win/input.rs`, `src/platform/win/mod.rs`)**:
   - Add `IUIAutomationScrollPattern` (`UIA_ScrollPatternId`) with before/after `CurrentVerticalScrollPercent` / `CurrentHorizontalScrollPercent` verification, falling back to `WM_MOUSEWHEEL` on the deepest child window at the spatial panel rect (`region: "left" | "right" | "sidebar" | "main"`).
   - Add `IUIAutomationSelectionItemPattern` (`CurrentIsSelected` post-check) for tab/list items.
3. **Layer 3: Native Windows WinRT OCR & Visual Targeting (`src/platform/win/ocr.rs`)**:
   - Enable `"Media_Ocr"`, `"Graphics_Imaging"`, `"Storage_Streams"`, `"Foundation"`, `"Collections"` features on `windows = "0.61"` in `Cargo.toml` (already inside `Cargo.lock` v0.61.3 — zero new dependencies!).
   - Run `OcrEngine::TryCreateFromUserProfileLanguages()` over captured BGRA `Frame` (`SoftwareBitmap`), returning word/line bounding boxes in `< 35 ms` with graceful fallback when language packs are absent, allowing `act` `ocr_target` / visual fallback without sending full screenshots to a cloud VLM.
4. **Layer 4: Adaptive Model Routing & Predictive Read-Only Prefetch**:
   - Tiered routing in `runner.rs` / `brain/provider.rs` (Layer 1 deterministic -> Layer 2 UIA/DOM -> Layer 3 local OCR -> small/fast model -> frontier multimodal model) + async read-only tree prefetch cache (`< 30 ms` cached state retrieval).
5. **Commit #2**: `feat(engine): add 4-layer execution engine with multilingual <30ms intent router, UIA scroll/selection patterns & WinRT OCR`.

### Phase 3 — True Parallel Multitasking DAG & Virtual Interaction Contexts (`src/parallel.rs`)
1. Implement `TaskGraph`, topological dependency resolver, and `ParallelScheduler` supporting `4` to `8+` concurrent workers across roles (`BrowserSession`, `DesktopApp`, `FileProcessor`, `Research`, `DownloadMonitor`, `Verification`, `Terminal`).
2. Implement `ResourceLockManager` (`BrowserScope`, `BrowserTab`, `DesktopWindow`, `FilePath`, `ExclusiveForegroundInput`) guaranteeing zero unintended foreground input conflicts and zero concurrent typing into the same field.
3. Wire live worker state directly to `overlay::set_worker_cursors(...)` with distinct worker colors, per-worker `CancelToken` & pause/resume latches (`"stop only the second task"`, `"pause one worker while others continue"`), emergency stop (`< 50 ms`), and `HardwareProfile::recommend_budget` auto-throttling when creative/GPU apps are active (Acceptance Tests #5, #6, #7, #8, #9, #10, #20).
4. Expose via MCP `task` (`action: "run_dag"`) and CLI `fastuse parallel '<json_or_goal>'`.
5. **Commit #3**: `feat(parallel): implement multi-worker DAG scheduler, resource locks, adaptive GPU throttling & live virtual cursors`.

### Phase 4 — Intelligent Browser Automation, Privacy-Preserving Memory & Self-Healing
1. **Browser Extension & Bridge (`extension/background.js`, `extension/actions.js`, `extension/reader.js`, `src/browser/mod.rs`)**:
   - Window identification & deterministic tab ordering (`tab_index: 0` for first tab, `-1` for last tab, post-switch active tab verification — Acceptance Tests #1 & #2).
   - Spatial & nested scrollable container discovery (`region: "left" | "right" | "sidebar" | "main"`, finding elements with `scrollHeight > clientHeight` and `overflowY` scroll/auto, verifying `scrollTop` delta, infinite/lazy list loading — Acceptance Test #3).
   - 2-frame bounding-box stability check, Shadow DOM + permitted same-origin iframe traversal, unexpected modal/preview dialog detection & recovery (Acceptance Tests #12 & #13), and end-to-end course missing-resource discovery + `src/downloads.rs` filesystem verification (Acceptance Test #4).
2. **Privacy-Preserving Local Memory (`src/memory.rs`)**:
   - SQLite tables (`memory_preferences`, `memory_terminology`, `memory_app_strategies`, `compiled_workflows`) in `tasks.db`, `Redactor`-enforced zero secret storage, untrusted webpage content quarantine, workflow compilation, and natural memory commands (`"remember how you did that"`, `"always save these files in this folder"`, `"forget that workflow"`).
3. **Self-Healing & Resumable Checkpoints (`src/verify.rs`)**:
   - Before/after DOM/UIA/visual/file verification, bounded recovery ladder (refresh -> scroll/dismiss dialog -> alternate UIA/OCR strategy -> verify -> stop), zero replay of ambiguous/irreversible actions, and crash/restart checkpoint resumption (Acceptance Test #14).
4. **Commit #4**: `feat(browser,memory,verify): add spatial container scroll, tab ordering, local workflow memory & self-healing checkpoints`.

### Phase 5 — Native Windows Companion HUD, System Tray, Hotkeys & Installer
1. **Windows Companion (`src/companion.rs`)**:
   - Pure Win32 non-activating floating HUD (`WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`) + `Shell_NotifyIconW` System Tray menu (preserving FastUse wing icon & `#2F6BFF` brand identity) + global emergency stop hotkey (`RegisterHotKey`, `< 50 ms`).
   - Displays `FASTUSE — N active tasks`, voice activity meter, live worker rows (`✓`, `↓`, `◉`, `⏸`), per-task `[Pause]` / `[Cancel]`, `[Pause All]` / `[Stop All]`, expandable history, permission mode switcher (`Ask Each Session` / `Always Allow UI` / `Revoke`), first-run onboarding dialog, and CPU/RAM/VRAM indicators (`fastuse companion`).
2. **Professional Installer (`install.ps1` + `src/setup.rs`)**:
   - Dependency/arch check, companion + Brave/Chrome/Edge native messaging setup, first-run onboarding & permission setup, health checks, upgrade handling, `--repair`, `--uninstall`, and `--rollback` without requiring admin elevation.
3. **Commit #5**: `feat(companion,install): add Win32 floating HUD, system tray, global stop hotkey & full lifecycle installer`.

### Phase 6 — 20 Real-World Acceptance Scenarios, Stability Soak & Final Benchmarks
1. Build reproducible automated harness (`bench/acceptance_suite.py` + Rust integration suite) executing all **20 required acceptance tests** against disposable browser profiles, local HTTP course/download fixtures, multi-window Win32 fixtures, synthetic GPU/creative load, and continuous workload memory/handle soak monitoring.
2. Measure full `p50` / `p95` / `p99` cold/warm latency, CPU, RAM, GPU, VRAM, tokens, cost, and 4–8 worker parallel speedup.
3. Author final deliverables:
   - `docs/PERFORMANCE_RESULTS.md`
   - `docs/TEST_REPORT.md`
   - `docs/KNOWN_LIMITATIONS.md`
   - Final `docs/DEVELOPMENT_STATUS.md`
4. Run final verification gate (`fmt --check`, `clippy` across feature sets, `cargo test` across feature sets, binary size gate, macOS target check, `node --check extension/*.js`, `install.ps1` AST parse, and zero-competitor-name repo scan) and create **Commit #6**.
