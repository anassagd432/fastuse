# FastUse Windows-Native Engineering Architecture

Windows 11 is FastUse's primary development and release platform. All core OS capabilities are implemented directly against Win32, COM/UI Automation, DXGI, WinRT, and Windows Multimedia/Security APIs in pure Rust (`windows` crate `0.61`) without Electron, .NET runtime requirements, or external driver dependencies.

---

## 1. Verified Development Workstation Baseline

Measured on the target development host (`2026-12-28`):
- **OS**: Windows 11 (`Build 26300`)
- **CPU**: AMD Ryzen 7 5700G (8 physical cores, 16 hardware threads, 3.80 GHz base)
- **RAM**: 32 GB (`34,220,892,160` bytes / `31.87 GiB`)
- **GPU**: NVIDIA GeForce RTX 3070 (`8,192 MiB` GDDR6 VRAM, `~7,487 MiB` free at desktop idle, driver `621.47`)
- **Storage**: `KIOXIA-EXCERIA PLUS G3` 1 TB NVMe SSD (primary) + `TEAM T253X2512G` 512 GB SATA SSD

All optimizations dynamically probe actual host capabilities at runtime via `src/hardware.rs` and fall back cleanly to CPU/GDI paths on integrated-graphics or VM hosts.

---

## 2. Windows Native Subsystems

### A. COM & Windows UI Automation (`src/platform/win/uia.rs`, `input.rs`)
- Thread-safe MTA COM apartment initialization (`CoInitializeEx(None, COINIT_MULTITHREADED)`).
- Single cross-process `ElementFromHandleBuildCache` pass for cold reads, paired with `IUIAutomationStructureChangedEventHandler` and `IUIAutomationPropertyChangedEventHandler` for `< 1 ms` incremental reads.
- Background semantic pattern dispatch without stealing window focus or physical mouse position:
  - `IUIAutomationInvokePattern` (buttons, links, toolbar actions)
  - `IUIAutomationValuePattern` (text boxes, editable controls)
  - `IUIAutomationTogglePattern` (checkboxes, switches)
  - `IUIAutomationSelectionItemPattern` (tabs, list items, radio buttons — with `CurrentIsSelected` verification)
  - `IUIAutomationScrollPattern` (scrollable sidebars, panels, virtualized lists — reading `CurrentVerticalScrollPercent` / `CurrentHorizontalScrollPercent` before and after to verify real movement)
  - `IUIAutomationExpandCollapsePattern` (tree nodes, combo boxes, menus)
  - `IUIAutomationLegacyIAccessiblePattern` fallback (`DoDefaultAction`)
- Direct child-HWND message delivery (`PostMessageW` with `WM_CHAR`, `WM_KEYDOWN/UP`, `WM_LBUTTONDOWN/UP`, `WM_MOUSEWHEEL` / `WM_MOUSEHWHEEL`) for Win32 controls lacking UIA patterns.

### B. Per-Monitor DPI v2 Multi-Cursor, Guide & `ConfirmCard` (`src/platform/win/cursor.rs`)
- Process-wide `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` with per-monitor `GetDpiForMonitor` (`MDT_EFFECTIVE_DPI`) scaling so overlays, Guide halos, and virtual cursors align across mixed-DPI multi-monitor layouts.
- Click-through layered windows (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`) updated via `UpdateLayeredWindow` with premultiplied `AC_SRC_ALPHA` bitmaps.
- Screen-capture exclusion via `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` so vision/OCR captures never see FastUse's own overlays (overridable via `FASTUSE_RECORDABLE=1` for demo recording).
- Non-focus-stealing interactive `ConfirmCard` (`WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` — omits `WS_EX_TRANSPARENT` and handles `WM_MOUSEACTIVATE -> MA_NOACTIVATE` + `WM_LBUTTONUP` button hit-testing) so clicking **Approve** or **Deny** never steals keyboard focus from the user's active window.
- Multi-worker color-coded virtual cursor pool (`WorkerCursor` layers) rendering active background worker positions.

### C. Sandboxed Terminal: Win32 Job Object + Restricted Token (`src/terminal.rs`)
- Creates an isolated Win32 Job Object (`CreateJobObjectW`) configured with:
  - `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (guarantees zero orphan child/grandchild processes on timeout, cancellation, or crash)
  - `JOB_OBJECT_LIMIT_JOB_MEMORY` (`512 MiB` default per-session ceiling)
  - `JOB_OBJECT_LIMIT_ACTIVE_PROCESS` (`32` max concurrent child processes to block fork bombs)
  - `JOBOBJECT_BASIC_UI_RESTRICTIONS` (prevents clipboard snooping, desktop switching, global atom tampering, and system parameter changes)
- Derives a least-privilege token via `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE)` stripping `WinBuiltinAdministratorsSid`, launches a persistent PowerShell worker with a scrubbed environment (`env_clear()`), enforces canonical workspace root checks, and bounds command execution with 128-bit cryptographic nonce sentinels (`BCryptGenRandom`).

### D. Screen Capture, DXGI Telemetry & Native WinRT OCR (`src/platform/win/capture.rs`, `ocr.rs`, `hardware.rs`)
- Background window rendering via `PrintWindow(..., PW_RENDERFULLCONTENT)` (captures occluded/background windows without bringing them to front) with `BitBlt` virtual-desktop fallback.
- Native WinRT `Windows.Media.Ocr.OcrEngine` over BGRA `SoftwareBitmap` frames for `< 35 ms` local text & bounding-box detection across English, French, and Arabic language packs without external binaries or VRAM consumption.
- DXGI (`IDXGIFactory1::EnumAdapters1`) + dynamic NVML (`nvml.dll`) GPU/VRAM/temperature monitoring: leaves VRAM completely untouched by default and throttles background concurrency or local GGUF context windows when free VRAM drops below `1.5 GiB` during gaming, video generation, or creative workloads.

### E. Companion HUD, Tray, Hotkeys, Credentials & Clean Teardown
- System tray integration via `Shell_NotifyIconW`, floating non-activating task dashboard (`src/companion.rs`), and global emergency stop hotkey (`RegisterHotKey`).
- Per-user secret storage in **Windows Credential Manager** (`CredWriteW` / `CredReadW` / `CredDeleteW`).
- Cryptographic randomness via `BCryptGenRandom` (`BCRYPT_USE_SYSTEM_PREFERRED_RNG`).
- `SetConsoleCtrlHandler` signaling a dedicated teardown watcher thread (zero mutex/GDI/audio calls inside the OS handler routine) to clear overlays, terminate Job Objects, cancel browser scopes, and flush SQLite WAL cleanly.
