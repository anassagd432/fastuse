# FastUse v0.2 — Known Limitations, Operational Constraints & Honest Scope Boundaries

FastUse distinguishes strictly between `LIVE TESTED` / `BENCHMARKED` capabilities and remaining OS, browser, or cross-platform constraints.

---

## 1. Windows OS & Desktop Automation Constraints

1. **UAC Secure Desktop & Elevated Integrity (`UIPI`)**:
   - FastUse runs at standard user Medium Integrity (and its terminal sandbox lowers child tokens via `CreateRestrictedToken`). By Windows User Interface Privilege Isolation (UIPI) design, non-elevated processes cannot inject input into High-Integrity / Administrator windows or interact with the Winlogon UAC Secure Desktop. This boundary is preserved intentionally and never bypassed.
2. **Legacy Custom-Drawn / DirectX / Vulkan Canvases Without UIA Providers**:
   - Layer-2 background UIA (`InvokePattern`, `ValuePattern`, `ScrollPattern`, `SelectionItemPattern`) requires the target application to expose Windows UI Automation peers (WinUI, WPF, Win32 controls, Chromium/Electron, Qt).
   - When an application paints raw GPU canvases without accessibility peers, FastUse falls back to Layer-3 local WinRT `Windows.Media.Ocr.OcrEngine` over DXGI D3D11 / `PrintWindow` capture (`PW_RENDERFULLCONTENT`). If foreground physical input is strictly required, `ResourceLockManager` acquires `ExclusiveForegroundInput` and yields immediately when physical user input is detected.
3. **WinRT OCR Language Pack Dependency**:
   - Layer-3 local WinRT OCR uses language packs installed in Windows Settings (`Time & language -> Language & region`). Latin/English/French scripts work out of the box on standard Windows 11 installs; Arabic script bitmap OCR requires the Windows Arabic OCR language capability (Layer-1 text/voice Arabic & Darija intent parsing does **not** require OCR packs).

---

## 2. Browser Extension & Chromium Multi-Worker Constraints

1. **Cross-Origin Iframe & Sensitive-Site Restrictions**:
   - Chrome Manifest V3 content script policies forbid extension injection into `chrome://`, `edge://`, `brave://`, Chrome Web Store pages, and FastUse's hardcoded sensitive-site blocklist (authentication providers, banking, payment processors, password vaults, crypto wallets). FastUse refuses automated execution on blocklisted origins by design.
2. **Single Extension Service Worker Event Loop**:
   - While `ParallelScheduler` runs `8` concurrent OS threads and `src/browser/ipc.rs` maintains an 8-instance pre-warmed Named Pipe pool, a single Chromium profile runs one MV3 `background.js` service worker. Concurrent `act.runScoped` calls targeting separate tabs overlap tab navigation, network loads, and content-script execution across Chromium's multi-process renderers (`2.02x–3.99x+` measured speedup); scaling beyond 8 heavy browser workers benefits from multiple isolated profiles (`fastuse browser-open --isolated`).
3. **Reloading the Updated Extension in Already-Running Personal Browsers**:
   - After updating `%LOCALAPPDATA%\fastuse\extension`, an already-running Brave/Chrome instance caches the previous unpacked extension JS until the operator clicks **Reload** once in `brave://extensions` / `chrome://extensions` (or launches via `fastuse browser-open`).

---

## 3. Voice, Local Inference & Cross-Platform Notes

1. **Optional Neural Weights Are External**:
   - To keep `fastuse.exe` compact (`4.01 MiB` minimal / `6.11 MiB` all-features) and steady-state RSS at `40–53 MiB`, neural weights are not bundled inside the binary. Layer-1 multilingual intent recognition (`EN` / `FR` / `AR` / `Darija`), NLMS AEC + HPF + NS duplex DSP (`src/realtime/dsp.rs`), and SAPI / `winmm` audio run with zero external downloads; Layer-4 local reasoning connects to Ollama (`qwen2.5:1.5b` verified at `63.2 ms` warm `p50` / `231.1 tok/s` on RTX 3070) or `llama-server`, and freeform speech-to-text connects to `whisper.cpp` or configured cloud providers via Windows Credential Manager.
2. **macOS Cross-Platform Co-Development & Native CI**:
   - All Windows-native modules added in v0.2 (`JobObject` sandbox, `nvml.dll`/DXGI telemetry, DXGI D3D11 Desktop Duplication, WinRT `OcrEngine`, `IUIAutomationScrollPattern`, `winmm` duplex audio, Win32 Companion HUD/Tray/Toasts, and Win32 Setup/Mic/PC Access GUI Wizard) are strictly isolated under `#[cfg(windows)]` with cross-platform fallbacks, leaving `src/platform/mac/*` 100% untouched for conflict-free merging with macOS `feat/v0.2` work.
   - Native macOS `cargo test` compilation requires macOS `clang` + SDK (`libsqlite3-sys` C compilation) and remains `PLANNED` for macOS CI / macOS workstation merge verification.
