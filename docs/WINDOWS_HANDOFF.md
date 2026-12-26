# Windows 11 Handoff Checklist (`v0.2.0`)

Target dev PC: **Windows 11 · AMD Ryzen 7 5700G · 32 GB RAM · NVIDIA RTX 3070 OC (8 GB VRAM)**

Branch `feat/v0.2` was developed macOS-first with clean `#[cfg(windows)]` stubs so existing Windows code keeps compiling. Once pushed, pull the branch on the Windows PC and complete the items below in order.

## 1. Environment & Sync

- `git fetch && git checkout feat/v0.2`
- Verify MSVC toolchain + `rustup update stable` + Node.js + Python 3.
- Check `Cargo.toml` Windows features on `windows = "0.61"`:
  - Add `"Win32_System_JobObjects"` and `"Win32_Security_Cryptography"` (if not already enabled) and refresh `Cargo.lock` once before running `--locked`.
- Note: never overwrite live `%LOCALAPPDATA%\fastuse` during tests — always set `FASTUSE_DATA_DIR=<temp>` and `FASTUSE_DISABLE_METRICS=1`.

## 2. `#[cfg(windows)]` Stubs to Complete

- **`src/terminal.rs` — Job Object + Restricted Token:**
  - Create a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, memory cap (`512 MiB` default), and `JOBOBJECT_BASIC_UI_RESTRICTIONS` via `Win32_System_JobObjects`.
  - Spawn PowerShell child suspended or assign immediately using `CreateRestrictedToken` (strip admin/high privileges, restrict write access to canonical workspace root).
  - Verify `Win32_System_JobObjects` kills grandchild processes on timeout/cancel/parent crash.
  - *Optional v0.2.1 follow-up:* evaluate AppContainer SID profile isolation for stricter filesystem/network separation without Docker.
- **`src/platform/win/cursor.rs` — HiDPI, Multi-Cue Guide Layer & ConfirmCard:**
  - Replace `GetDpiForSystem()` (`:252`) with per-monitor `GetDpiForMonitor` scaling so Guide overlays align across mixed-DPI multi-monitor setups.
  - Upgrade `annotate` (`:367-368`) to render `_label` and support multiple cues (`Halo`, `Arrow`, `Pin`, `Path`, `Pill`) in a multi-cue `guide` layer cleared on TTL / `ClearAll` (zero full-screen allocation when empty).
  - Implement clickable `WS_EX_NOACTIVATE` ConfirmCard (`show_confirm_card` + `poll_card_reply`) showing explicit `OVERWRITE` badge and `TAINTED` warning banner without stealing keyboard focus.
  - Cache the banner HWND instead of calling `monitors()` + `rebuild_banner` on every `set_banner_text` call (`:387-391`).
- **`src/realtime/audio.rs` — Triple-Buffered `winmm` & SAPI TTS:**
  - Upgrade `win_mic` pattern from single blocking buffer (`src/voice.rs:287-406`) to triple-buffered `winmm` input ring buffers (<=256 KB total).
  - Wire `waveOutReset` for `<15 ms` barge-in playback stop.
  - Add killable PowerShell SAPI TTS fallback (no shell string interpolation — pass text via stdin/env) so zero-key local voice mode works on Windows.
- **`src/fsutil.rs` — CSPRNG:**
  - Replace Windows stub in `random_hex` with `BCryptGenRandom` (`Win32_Security_Cryptography`, `BCRYPT_USE_SYSTEM_PREFERRED_RNG`).
- **Process Teardown (`src/main.rs`):**
  - Register `SetConsoleCtrlHandler` writing to the same atomic/watcher-thread shutdown path (never call mutexes/overlay/audio inside the handler itself) so `Ctrl+C`/console close clears overlays, cancels scoped jobs, and closes SQLite cleanly.

## 3. RTX 3070 OC (8 GB VRAM) Local-GPU Preset

Use CUDA-accelerated local inference for zero-API-cost `fastuse run` / `delegate` / `fastuse live` fallback:

```powershell
# LLM (Qwen 2.5/3 7B-8B Q4_K_M fits comfortably in 8 GB VRAM with 8K ctx)
llama-server.exe -m .\models\Qwen2.5-7B-Instruct-Q4_K_M.gguf -c 8192 -ngl 99 --port 8080

# Optional local STT (whisper.cpp CUDA build on 127.0.0.1:8178/inference)
whisper-server.exe -m .\models\ggml-small.en.bin --host 127.0.0.1 --port 8178

# Point fastuse at local endpoints
fastuse run --provider llamacpp --endpoint http://127.0.0.1:8080 "Check open PRs in Brave"
fastuse voice --stt-provider whisper-cpp
```

- Tune VRAM: `Q4_K_M` 7B–8B + `-c 8192 -ngl 99` leaves ~1.5–2 GB VRAM headroom for Windows DWM + `whisper.cpp` small/base CUDA model. If running a larger vision model or game simultaneously, drop `-c 4096`.

## 4. Verification Commands (Must All Pass Before Release)

```powershell
$tmp = Join-Path $env:TEMP ("fastuse-win-verify-" + [guid]::NewGuid().ToString("N"))
$env:FASTUSE_DATA_DIR = $tmp
$env:FASTUSE_DISABLE_METRICS = "1"

cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --no-default-features --locked
cargo test --locked
cargo test --all-features --locked
cargo build --release --locked

Get-ChildItem extension/*.js | ForEach-Object { node --check $_.FullName }
python bench/browser/fake_browser.py target/release/fastuse.exe
python bench/desktop_regression.py
python bench/browser/background_regression.py

# Installer smoke check (syntax + checksum matching logic)
pwsh -NoProfile -Command "[scriptblock]::Create((Get-Content install.ps1 -Raw)) | Out-Null; 'install.ps1 parse OK'"

Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
```

Check binary sizes against CI budgets:
- `--no-default-features` <= `5.20 MiB`
- default release <= `6.50 MiB`
- Record Windows 11 Track A numbers separately from Apple M1 Air numbers — never mix platforms in the same benchmark row.
