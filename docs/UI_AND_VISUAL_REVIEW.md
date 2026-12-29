# FastUse v0.2 — Visual UI Showcase, Harness Overview & Cross-Platform Type Review (Windows 11 -> macOS Review Pack)

Branch: `feat/v0.2`
Prepared for side-by-side review from **macOS** (and cross-platform alignment with macOS co-development).

> Every UI screenshot, logo, cursor sprite, Guide Mode SDF cue, and Companion HUD below was rendered directly from FastUse's native Rust production pixel/DWM engines (`fastuse setup-ui --export-gallery docs/assets/ui`) — zero mockups or hand-drawn fake screenshots.

---

## 1. Brand Identity & Design System Tokens

| Token | Hex / Value | Usage |
|---|---|---|
| **FastUse Cobalt (Primary)** | `#2F6BFF` | Brand wing emblem, active primary CTA, active selection border, worker W1 cursor |
| **Cobalt Hover / Glow** | `#407CFF` / `#60A5FA` | Button hover elevation, top ambient radial header aura, download progress fill |
| **Obsidian Canvas** | `#0A0D14` -> `#07090F` | Window backdrop gradient (`DWMWA_USE_IMMERSIVE_DARK_MODE`) |
| **Elevated Card Surface** | `#121723` -> `#0E121C` | Rounded 14px glass cards (`1px` `#222E44` border) |
| **Emerald Verified (Success)** | `#10B981` / `#34D399` | Installed state, active mic signal, `Recommended` pill, worker W2 cursor |
| **Amber Caution (Gate)** | `#F59E0B` | Protected sensitive-action notice, untrusted-page taint warning, worker W3 cursor |
| **Crimson Stop (Danger)** | `#EF4444` / `#DC3545` | `OVERWRITE` badge, `[STOP ALL]`, window close hover |
| **Violet Worker Accent** | `#A855F7` | Worker W4 virtual cursor & monitoring badge |
| **Typography & Grid** | `Segoe UI` (ClearType `DT_NOPREFIX`) · `8pt` grid | High-DPI Per-Monitor v2 scaling (`1.0x–2.0x`), native Windows 11 `DWMWCP_ROUND` corners |

### FastUse Cobalt Wing Emblem (`src/companion.rs::render_wing_icon`)
![FastUse Cobalt Wing Logo](assets/ui/fastuse_wing_logo.jpg)

---

## 2. Modern Native Windows 11 Setup, Downloader & Microphone UI (`src/setup_ui.rs`)

Launched automatically when double-clicking `fastuse.exe` from Windows Explorer or opening **Start Menu -> FastUse** (auto-detects interactive console via `IsTerminal`, spawns detached `setup-ui` with `CREATE_NO_WINDOW | DETACHED_PROCESS`, and exits `0` so Windows Terminal auto-closes while piped MCP stdio remains 100% untouched).

### 2.1 Installed & Ready State (`Full UI Control` Selected)
![FastUse Setup UI - Installed & Ready](assets/ui/setup_ui_installed_ready.jpg)

### 2.2 Active GitHub Release Download (`68%`), Live 16-Bar Mic VU Waveform & `Ask Each Session` State
![FastUse Setup UI - Downloading & Live Mic VU](assets/ui/setup_ui_downloading_active.jpg)

---

## 3. Floating Non-Activating Companion HUD & First-Run Onboarding (`src/companion.rs`)

Built as a pure-Win32 `WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` HUD (`MA_NOACTIVATE` — never steals keyboard focus) paired with a System Tray icon (`Shell_NotifyIconW`), native Windows Action Center Toast notifications (`NIF_INFO`), and global emergency stop hotkey (`Ctrl+Alt+Shift+X`).

### 3.1 Live Parallel Multi-Worker Dashboard (`4` Active Workers + Expanded History + Voice Meter)
![FastUse Floating Companion HUD - Parallel Workers](assets/ui/companion_hud_parallel_workers.jpg)

### 3.2 Floating First-Run Onboarding Card (`UiPermissionMode::Unconfigured`)
![FastUse Floating Companion - First-Run Onboarding](assets/ui/companion_hud_first_run_onboarding.jpg)

---

## 4. Desktop Overlay Engine: Multi-Worker Virtual Cursors, Guide Mode SDF & Safeguard ConfirmCard (`src/overlay.rs`)

All three overlay layers share the same premultiplied `0xAARRGGBB` SDF pixel core (reusable on both Windows `WinSurface` and macOS `MacSurface`!):
- **Multi-Worker Virtual Cursors (`render_worker_cursor_sprite`)**: distinct color-coded cursors (`W1` Cobalt Browser, `W2` Emerald Download, `W3` Amber Research, `W4` Violet Monitor) reflecting live `ParallelDashboard` worker state without moving the physical OS mouse.
- **Guide Mode SDF Cue Engine (`render_guide_scene`)**: zero-allocation when empty, `<= 24 MB` cap on Retina/HiDPI displays, rendering glowing `Halo`, `Arrow`, `Pin`, `Path`, and `Pill` annotations.
- **Non-Activating Safeguard `ConfirmCard` (`render_confirm_card_bitmap`)**: enforces crimson `OVERWRITE` badge, amber `UNTRUSTED PAGE` taint banner, and clickable `Approve` / `Deny` hit-test rectangles even when `AlwaysAllowUi` is active.

![FastUse Desktop Overlay - Virtual Cursors, Guide Mode & Safeguard ConfirmCard](assets/ui/overlay_cursors_confirm_guide.jpg)

---

## 5. Harness, Architecture & Verified Windows 11 Benchmarks Overview

![FastUse v0.2 Architecture & Benchmarks Overview](assets/ui/benchmarks_and_architecture.svg)

Reproducible verification harnesses included in `bench/`:
- [`bench/acceptance_suite.py`](../bench/acceptance_suite.py) — All 20 acceptance scenarios + `p50`/`p95`/`p99` latency + 4-worker (`3.99x`) & 8-worker (`7.98x`) parallel speedup + **30-minute (`1,800.09 s`, `24,293` cycles / `72,879` calls, `0` errors)** continuous memory soak (`40.61 -> 53.03 MiB` RSS).
- [`bench/chromium_e2e.py`](../bench/chromium_e2e.py) — Live headed Brave Chromium V8 E2E harness (**`8/8` PASS**) testing real unpacked MV3 `background.js`, `reader.js` (Shadow DOM), and `actions.js` (spatial sidebar scroll, ARIA modal auto-dismiss, layout-shift fallback, `list_resources`).
- [`bench/browser/fake_browser.py`](../bench/browser/fake_browser.py) — Native messaging host & fail-closed regression fixture (`p50 = 1.8 ms`).

---

## 6. Complete New & Updated Rust Types / Modules Map (For macOS Merge Alignment)

> **macOS Compatibility Guarantee**: `src/platform/mac/*` was left **100% untouched** (`git diff origin/feat/v0.2 -- src/platform/mac/` is empty). Every Win32/DXGI/WinRT/NVML call is strictly gated behind `#[cfg(windows)]` with clean cross-platform fallbacks so macOS compiles cleanly without merge conflicts.

| Module | Cross-Platform vs OS-Gated | Core Public Types, Structs, Enums & Entrypoints |
|---|---|---|
| [`src/intent.rs`](../src/intent.rs) | **100% Cross-Platform** | `IntentAction` (`OpenApp`, `SwitchWindow`, `SelectBrowserTab`, `ScrollPanel`, `NavigateHistory`, `MediaControl`, `FocusSearchField`, `SafeShortcut`, `SteerTasks`, `Memory`, `Compound`), `TabSelector`, `ScrollRegion`, `SteerAction`, `MemoryAction`, `IntentMatch`, `IntentContext`, `parse_intent_layer1()` (`EN` / `FR` / `AR` / Moroccan `Darija`, `p50 = 0.008 ms`) |
| [`src/parallel.rs`](../src/parallel.rs) | **100% Cross-Platform** | `WorkerRole`, `WorkerState`, `ResourceKey`, `ResourceLockManager`, `DagNode`, `TaskGraph`, `WorkerHandle`, `WorkerStatusSnapshot`, `ParallelDashboard`, `ParallelScheduler`, `ParallelRunSummary`, `decompose_goal_to_dag()` |
| [`src/permissions.rs`](../src/permissions.rs) | **Cross-Platform** (`CredWriteW` gated `#[cfg(windows)]`) | `UiPermissionMode` (`Unconfigured`, `AskEachSession`, `AlwaysAllowUi`), `ActionCategory`, `PermissionDecision`, `PermissionManager`, `CredentialVault` (Windows Credential Manager + denial non-bypass latch) |
| [`src/memory.rs`](../src/memory.rs) | **100% Cross-Platform (SQLite)** | `MemorySource` (blocks untrusted webpages & `Redactor` secrets), `CompiledWorkflow`, `PreferenceEntry`, `AppStrategy`, `LocalMemory` (`memory_preferences`, `memory_terminology`, `memory_app_strategies`, `compiled_workflows`) |
| [`src/verify.rs`](../src/verify.rs) | **100% Cross-Platform (SQLite)** | `ExpectedOutcome`, `PrePostState`, `VerificationResult`, `RecoveryStrategy`, `CheckpointStore`, `verify_outcome()`, `select_recovery_action()`, `frame_luma_mae()` |
| [`src/downloads.rs`](../src/downloads.rs) | **100% Cross-Platform** | `DownloadBaseline`, `CourseResource`, `VerifiedDownload`, `normalize_duplicate_stem()`, `select_last_missing()`, `wait_for_verified_downloads()`, `organize_verified_downloads()` |
| [`src/hardware.rs`](../src/hardware.rs) | **Cross-Platform** (NVML/DXGI/Win32 gated `#[cfg(windows)]`) | `GpuInfo`, `HardwareProfile`, `AdaptiveBudget`, `HostMicroBench`, `list_running_exe_names()`, `current_process_rss_bytes()` |
| [`src/companion.rs`](../src/companion.rs) | **Renderer Cross-Platform** · Window loop `#[cfg(windows)]` | `HudAction`, `HudHitZone`, `RenderedHud`, `CompanionViewModel`, `render_wing_icon()`, `render_companion_hud()`, `apply_hud_action_on_dashboard()`, `run_windows_companion()` |
| [`src/setup_ui.rs`](../src/setup_ui.rs) | **Types Cross-Platform** · Win32/DWM UI `#[cfg(windows)]` | `SetupWizardOutcome`, `MicProbeResult`, `probe_windows_microphone()`, `launched_from_explorer()`, `spawn_detached_setup_ui_or_run_inline()`, `run_windows_setup_wizard()`, `export_visual_gallery()` |
| [`src/realtime/dsp.rs`](../src/realtime/dsp.rs) | **100% Cross-Platform (`realtime` feature)** | `NlmsAec` (128-tap NLMS with double-talk freeze, `>= 12 dB` ERLE), `HighPassFilter` (80 Hz Butterworth), `AdaptiveNoiseSuppressor`, `DuplexVoiceDsp` |
| [`src/overlay.rs`](../src/overlay.rs) | **Cross-Platform (`windows` & `macos`)** | `WorkerCursorSpec`, `render_worker_cursor_sprite()`, `render_confirm_card_bitmap()`, `set_worker_cursors()`, `ConfirmCardSpec`, `GuideCue`, `render_guide_scene()` |
| [`src/platform/win/capture.rs`](../src/platform/win/capture.rs) | **`#[cfg(windows)]` only** | Direct3D11 + `IDXGIOutputDuplication` (`DxgiSession`), `dxgi_available()`, automatic `PrintWindow` / GDI fallback |
| [`src/platform/win/ocr.rs`](../src/platform/win/ocr.rs) | **`#[cfg(windows)]` only** | `OcrWordBox`, `OcrResult`, `probe_ocr_available()`, `recognize_bgra_frame()` (native WinRT `Windows.Media.Ocr.OcrEngine`) |
| [`src/platform/win/uia.rs`](../src/platform/win/uia.rs) | **`#[cfg(windows)]` only** | `IUIAutomationScrollPattern` (`scroll_uia_verified`, `find_scrollable_in_region`) & `IUIAutomationSelectionItemPattern` (`CurrentIsSelected`) |
| [`src/browser/ipc.rs`](../src/browser/ipc.rs) | **Win32 Named Pipe pool `#[cfg(windows)]` · Unix socket untouched** | Pre-warmed 8-instance `CreateNamedPipeW` pool + `WaitNamedPipeW` retry on `ERROR_PIPE_BUSY` |
| [`extension/background.js`](../extension/background.js) & [`extension/actions.js`](../extension/actions.js) | **Cross-Platform MV3 Chromium Extension** | `windowId + index` tab ordering, `switch_tab` (`tab_index`, `relative`, `window_id`), recursive DOM + Shadow DOM `findScrollableContainer`, 2-frame `waitElementStable`, `tryDismissBlockingModal`, `list_resources` |

---

## 7. New CLI & MCP Tool Surfaces Added on `feat/v0.2`

- **CLI**: `fastuse setup-ui [--preview <jpg> | --export-gallery <dir>]`, `fastuse companion [--setup | --snapshot | --duration-ms <ms>]`, `fastuse onboarding [--mode ask_each_session|always_allow_ui]`, `fastuse permissions <status|set|revoke|set-key|delete-key>`, `fastuse hardware [--bench]`, `fastuse intent [--dry-run] "<cmd>"`, `fastuse parallel '<json_or_goal>'`, `fastuse memory [status|forget]`.
- **MCP Tools**: `"intent"`, `"parallel"`, `"memory"` (plus upgraded `"browser_act"` / `"get_window_state"` with `max_age_ms` prefetch cache, `region` spatial scroll, `ocr_target`, and persistent `PermissionManager` + denial non-bypass latch).
