# FastUse v0.2 — Known Limitations, Operational Constraints & Honest Scope Boundaries

FastUse distinguishes strictly between `BENCHMARKED` / `LIVE TESTED` capabilities and remaining OS, browser, or environment constraints.

---

## 1. Windows OS & Desktop Automation Constraints

1. **UAC Secure Desktop & Elevated Integrity (`UIPI`)**:
   - FastUse runs at standard user Medium Integrity (and its terminal sandbox lowers child tokens via `CreateRestrictedToken`). By Windows User Interface Privilege Isolation (UIPI) design, non-elevated processes cannot inject input into High-Integrity / Administrator windows or interact with the Winlogon UAC Secure Desktop. This boundary is preserved intentionally and never bypassed.
2. **Legacy Custom-Drawn / DirectX / Vulkan Canvases Without UIA Providers**:
   - Layer-2 background UIA (`IUIAutomationInvokePattern`, `ValuePattern`, `ScrollPattern`, `SelectionItemPattern`) requires the target app to expose standard Windows UI Automation peers (WinUI, WPF, Win32 controls, Chromium/Electron, Qt with accessibility enabled).
   - When an application paints raw GPU canvases without accessibility peers, FastUse falls back to Layer-3 local WinRT `Windows.Media.Ocr.OcrEngine` over `PrintWindow` / GDI capture (`PW_RENDERFULLCONTENT`). If a custom-rendered app also requires physical focus for keyboard/mouse events, `ResourceLockManager` acquires `ExclusiveForegroundInput` and yields immediately if physical user mouse/keyboard motion is detected.
3. **WinRT OCR Language Pack Dependency**:
   - Layer-3 local WinRT OCR uses language packs installed in Windows Settings (`Time & language -> Language & region`). English/Latin scripts work out of the box on standard English/French Windows 11 systems; Arabic script OCR on desktop bitmaps requires the Windows Arabic OCR language capability to be installed (Layer-1 text/voice Darija & Arabic intent parsing does **not** depend on OCR packs).

---

## 2. Browser Extension & Chromium Multi-Worker Constraints

1. **Cross-Origin Iframe & Sensitive-Site Restrictions**:
   - Chrome Manifest V3 content script policies forbid extension injection into `chrome://`, `edge://`, `brave://`, Chrome Web Store pages, and FastUse's own hardcoded sensitive-site blocklist (authentication providers, banking, payment processors, password vaults, crypto wallets). FastUse refuses automated execution on blocklisted origins by design and hands control back to the operator.
2. **Single Extension Service Worker Event Loop**:
   - While `ParallelScheduler` runs 8 concurrent OS threads and `src/browser/ipc.rs` maintains an 8-instance pre-warmed Named Pipe pool, a single Chromium profile runs one MV3 extension `background.js` service worker. Concurrent `act.runScoped` calls targeting **different** tabs (`session_id` scopes) overlap tab navigation, network loads, and `chrome.scripting.executeScript` execution in Chromium's multi-process renderer pool (`1.95x–3.99x+` measured speedup depending on page I/O), whereas CPU-bound JS inside `background.js` shares the service worker's V8 thread. Scaling beyond 8 heavy browser workers benefits from multiple isolated browser profiles (`fastuse browser-open --isolated`).
3. **First-Time Extension Load on Pre-Existing Unbridged Browser Windows**:
   - Standard user-level registry native host installation (`fastuse browser-install`) registers `com.fastuse.browser` for Chrome, Brave, and Edge without admin rights, while loading an unpacked MV3 extension into an already-running personal browser requires either launching via `fastuse browser-open` or enabling Developer Mode -> Load unpacked once in `chrome://extensions`.

---

## 3. Voice, Local Inference & Extended Soak Notes

1. **Local Whisper / Local VLM Weights Are Optional External Binaries**:
   - To keep the FastUse release binary compact (`3.99 MiB` minimal / `6.07 MiB` all-features) and idle RAM under `46 MiB`, FastUse does not bundle gigabyte neural weights inside `fastuse.exe`. Layer-1 multilingual intent recognition (`EN` / `FR` / `AR` / `Darija`) and SAPI / `winmm` audio work natively with zero external models; freeform open-ended speech transcription or Layer-4 multimodal reasoning connects to local `whisper.cpp` / `Ollama` / `llama-server` (when installed) or configured cloud API keys stored in Windows Credential Manager.
2. **60-Second Automated Soak vs 30-Minute Extended Burn-In**:
   - Automated verification in `docs/PERFORMANCE_RESULTS.md` executed the `60.01 s` high-frequency soak (`1,947` cycles / `5,841` tool executions, `+1.69 MiB` plateaued RSS, `0` errors). The harness supports full 30-minute burn-in runs on demand via:
     ```powershell
     python bench\acceptance_suite.py target\release\fastuse.exe --soak-seconds 1800 --json-out soak_30m.json
     ```
3. **macOS Cross-Platform Co-Development**:
   - All Windows-native modules added in v0.2 (`JobObject` sandbox, `nvml.dll`/DXGI telemetry, WinRT `OcrEngine`, `IUIAutomationScrollPattern`, `winmm` duplex audio, and Win32 `FastuseCompanionHud` + `Shell_NotifyIconW`) are isolated behind `#[cfg(windows)]` with clean cross-platform fallbacks, leaving `src/platform/mac/*` untouched for parallel macOS development. Full macOS `cargo test` execution requires macOS `clang`/SDK (`libsqlite3-sys` C compilation) and was not cross-linked on this Windows host (`PLANNED` for macOS CI / macOS workstation merge verification).
