# FastUse Windows 11 Performance & Verification Baseline (`feat/v0.2`)

Captured `2026-12-28` on the primary Windows 11 development workstation prior to Phase 1–6 architectural upgrades.
*(Note: macOS M1 arm64 Track A measurements remain preserved separately in [BENCHMARKS.md](BENCHMARKS.md); platform rows are never mixed.)*

## 1. Verified Workstation Hardware & Toolchain

| Component | Verified Specification |
|---|---|
| **Operating System** | Windows 11 (`10.0.26300`, `x86_64`) |
| **CPU** | AMD Ryzen 7 5700G with Radeon Graphics (`8` cores / `16` logical processors, `3801 MHz` base) |
| **System Memory** | `34,220,892,160` bytes (`31.87 GiB` / `32 GB` physical RAM) |
| **Discrete GPU** | NVIDIA GeForce RTX 3070 (`8,192 MiB` total VRAM, `7,487 MiB` free at idle, driver `621.47`, `50 °C` idle) |
| **Primary Storage** | `KIOXIA-EXCERIA PLUS G3 SSD` (`1 TB` NVMe) + `TEAM T253X2512G` (`512 GB` SATA SSD) |
| **Rust Toolchains** | `rustc 1.99.1` (`stable-x86_64-pc-windows-msvc` & `stable-x86_64-pc-windows-gnu`, `clippy 0.1.99`, `rustfmt 1.10.0`) |
| **Runtimes & Browsers** | Node.js `v24.20.0`, Python `3.10.11` (`playwright` installed), Brave, Google Chrome, Microsoft Edge, Ollama `0.40.26` |
| **Baseline Branch / Commit** | `feat/v0.2` @ `94ee686` (`origin/feat/v0.2` head; note: requested reference `86a24e6` is not present on remote origin, so `94ee686` is the exact verified starting commit) |

---

## 2. Baseline Compilation & Verification Audit (`94ee686`)

- **Initial Windows Compile Check**: Failed on unmodified `94ee686` with `E0596` (`let dirs` missing `mut` behind `#[cfg(windows)]` in `src/browser/mod.rs:91`) plus unused-import/variable warnings on Windows-stubbed paths (`src/terminal.rs`, `src/setup.rs`).
- **After 3-line compile hygiene fix**:
  - `cargo test --no-default-features --locked`: **85 passed, 0 failed** (`0.14 s`)
  - `cargo test --locked`: **PASS (0 failed)**
  - `cargo test --all-features --locked`: **PASS (0 failed)**
  - `node --check extension/*.js`: **PASS** (all 5 extension JS modules valid)
  - `install.ps1` PowerShell AST parse check: **PASS**
  - `bench/browser/fake_browser.py`: **PASS**
    - Fail-closed default check (denies mutating `browser_act` without approval): **PASS**
    - Cold/first `browser_state`: **`3.1 ms`**
    - `browser_act` single click + live progress frame: **`1.5 ms`** (`arrival_ms = 0.017 ms`, `bridge_ready_ms = 0.590 ms`, `service_ms = 0.621 ms`, `first_injected_ms = 1.690 ms`)
    - 20 warm `browser_state` calls over Windows Named Pipe IPC: **`p50 = 2.1 ms`**, **`max = 2.5 ms`**
    - Native host clean exit: **`rc = 0`**, **`0` leftover host files**

---

## 3. Baseline Binary Size Audit (GNU vs Target Budget)

| Profile | GNU Baseline Size (bytes) | GNU Size (MiB) | CI Budget Gate | Finding |
|---|---:|---:|---:|---|
| `--no-default-features` | `4,823,148` | `4.60 MiB` | `<= 5.20 MiB` | **PASS** |
| default (`runner`) | `7,202,697` | `6.87 MiB` | `<= 6.50 MiB` | GNU toolchain bundles unstripped MinGW unwind/symbol tables; switching to MSVC + `strip = "symbols"` required to stay well under `6.50 MiB` |
| `--all-features` (`runner` + `realtime`) | `7,564,191` | `7.21 MiB` | `<= 6.50 MiB` | Same root cause (unstripped GNU symbols) |

---

## 4. Identified Architectural Gaps & Stubs at Baseline

1. **Windows Sandboxed Terminal Stubbed**: `src/terminal.rs` returns `WINDOWS_PENDING_MSG` on Windows; needs Win32 Job Object + `CreateRestrictedToken` persistent shell pool.
2. **Windows Overlay & Audio Stubs**: `WinSurface` uses system-wide `GetDpiForSystem()` instead of per-monitor DPI, lacks Guide cue layer and clickable `ConfirmCard`, rebuilds banner HWNDs unnecessarily, and `src/realtime/audio.rs` uses `WinAudioStub` instead of triple-buffered `winmm` duplex audio + SAPI TTS.
3. **Single-Threaded `Server` Bottleneck**: Desktop and cross-app execution serialize on a single mutable `Server` instance without a multi-worker DAG scheduler, target resource locks, or per-worker virtual cursors.
4. **No Sub-30ms Local Deterministic Intent Router**: Natural-language commands in `fastuse run` / `voice` / `live` invoke an LLM turn (`1,000–4,000 ms`) even for routine commands (`"open Brave"`, `"go to the first tab"`, `"scroll the left side"`, `"go back"`).
5. **Browser Scroll, Tab Ordering & Unverified Downloads**: `actions.js` `scroll` does not auto-discover spatial scrollable panels (`left`/`right` sidebar) or verify `scrollTop` delta, and downloads lack filesystem `.crdownload`/SHA-256 completion verification.
6. **Persistent Scoped UI Permissions & Companion HUD Missing on Windows**: Lacks persistent `Ask Each Session` / `Always Allow UI` onboarding, instruction-scoped denial non-retry latch, and native Windows floating task dashboard + tray menu.
