# FastUse v0.2 — Comprehensive Test & Acceptance Verification Report

Date: `2026-12-29`
Branch: `feat/v0.2`
Platform Verified: Windows 11 (`10.0.26300`, `x86_64`)

## 1. Verification Status Summary

| Suite / Gate | Command | Result | Verification Tier |
|---|---|---|---|
| **Rust Formatting** | `cargo +stable-x86_64-pc-windows-msvc fmt --check` | **PASS (`0` diffs)** | `COMPILED` |
| **Clippy Lints (Minimal & All Features)** | `clippy --no-default-features` & `clippy --all-features -- -D warnings` | **PASS (`0` warnings)** | `COMPILED` |
| **Unit & Integration Tests (Minimal)** | `cargo +stable-x86_64-pc-windows-msvc test --no-default-features --locked` | **`109 / 109` PASSED (`0` failed)** | `AUTOMATED TESTED` |
| **Unit & Integration Tests (All Features)** | `cargo +stable-x86_64-pc-windows-msvc test --all-features --locked` | **`137 / 137` PASSED (`0` failed)** | `AUTOMATED TESTED` |
| **Extension JS Syntax Gate** | `node --check extension/background.js` & `extension/actions.js` | **PASS** | `AUTOMATED TESTED` |
| **Live Headed Brave Chromium V8 E2E** | `python bench/chromium_e2e.py` (real `brave.exe` + unpacked MV3 extension) | **`8 / 8` PASSED (`100.0%`)** | `LIVE TESTED` |
| **Windows Installer AST & Lifecycle** | `install.ps1` AST parse + isolated `install -> update -> repair -> rollback -> uninstall` + live deploy | **PASS (`5 / 5` stages + Start Menu shortcut)** | `LIVE TESTED` |
| **Native Windows Setup, Mic & PC Access GUI** | `fastuse.exe setup-ui --duration-ms 450` + live `winmm` mic probe | **PASS (`SETUP_UI_LIVE_SMOKE_OK`)** | `LIVE TESTED` |
| **Win32 Companion HUD, Tray & Toasts** | `fastuse.exe companion --snapshot` & `--duration-ms 300` | **PASS (`368x196` onboarding / `368x144` HUD, `40 MiB` RSS)** | `LIVE TESTED` |
| **Direct3D11 DXGI Desktop Duplication** | `platform::win::capture::tests::dxgi_duplication_and_desktop_capture_produce_valid_bgra_frame` + `fastuse doctor` | **PASS (`DXGI D3D11 capture active`)** | `LIVE TESTED` |
| **Duplex Voice NLMS AEC + HPF + NS DSP** | `realtime::dsp::tests::nlms_aec_achieves_over_12db_erle_and_ns_suppresses_stationary_noise` | **PASS (`>= 12 dB` ERLE, `>= 10 dB` NS, `< 5 ms`/frame)** | `AUTOMATED TESTED` |
| **WinRT Native OCR Live Smoke** | `platform::win::ocr::tests::winrt_ocr_recognizes_rendered_bgra_frame_and_locates_target_bounds` | **PASS (live Windows 11 `OcrEngine`)** | `LIVE TESTED` |
| **Win32 Job Object + Restricted Token Sandbox** | `terminal::tests::windows_job_object_sandbox_scrubs_env_redacts_and_kills_grandchildren` | **PASS (live Job Object kill + env scrub)** | `LIVE TESTED` |
| **Windows Credential Manager Vault** | `permissions::tests::windows_credential_manager_roundtrip_and_cleanup` | **PASS (`CredWriteW`/`CredReadW`/`CredDeleteW`)** | `LIVE TESTED` |
| **Live Layer-4 Ollama RTX 3070 Runner** | `fastuse.exe run --provider ollama --model qwen2.5:1.5b` | **PASS (`2` turns, `2,729 ms`, `63.2 ms` warm `p50`, `231.1 tok/s`)** | `LIVE TESTED` / `BENCHMARKED` |
| **Browser Native Host Regression Fixture** | `python bench/browser/fake_browser.py target/release/fastuse.exe` | **PASS (`p50 = 1.8 ms`, fail-closed verified)** | `BENCHMARKED` |
| **20-Scenario Acceptance + Full 30-Minute Soak** | `python bench/acceptance_suite.py target/release/fastuse.exe --soak-seconds 1800` | **`20 / 20` PASSED (`100.0%`, `24,293` soak cycles, `0` errors)** | `BENCHMARKED` |

---

## 2. All 20 Required Real-World Acceptance Scenarios (`20 / 20` PASS — 30-Minute Run)

Reproducible via:
```powershell
python bench\acceptance_suite.py target\release\fastuse.exe --soak-seconds 1800 --json-out acceptance_30m_soak.json
```

| # | Acceptance Scenario | Status | Measured Time | Evidence & Verification Method |
|---:|---|---|---:|---|
| **01** | Open a browser context and select the first tab | **PASS** | `1.30 ms` | Layer-1 `intent` (`"Go to the first tab."`) routed to `switch_tab(tab_index=0)`, verified `active_tab_id=11` (`window=101 index=0`). |
| **02** | Switch between multiple browser windows without selecting the wrong target | **PASS** | `2.10 ms` | Explicit `window_id: 101, tab_index: 0` (`tab 11`) vs `window_id: 202, tab_index: 0` (`tab 21`) verified with zero cross-window confusion. |
| **03** | Scroll a sidebar independently from the main page | **PASS** | `1.40 ms` | `scroll(region="left", amount=320)` moved `<aside#course-sidebar>` `scrollTop: 0 -> 320` (`moved=true`) while `main_scrollY` remained `0` (also `LIVE TESTED` in real Brave V8). |
| **04** | Find and download the last two missing resources from a test course | **PASS** | `342.40 ms` | `list_resources` harvested 6 entries, deduplicated `"skill-04-memory (1).bin"`, diffed against pre-existing `skill-01` & `skill-05`, waited for `.crdownload` completion, verified SHA-256 digests, and organized `skill-03-parallel.bin` + `skill-04-memory.bin`. |
| **05** | Download four independent files concurrently (`>= 3x` speedup) | **PASS** | `581.60 ms` | 4-worker parallel DAG achieved **`3.99x` speedup**; 8-worker DAG achieved **`7.98x` speedup**; all 4 `.crdownload` transfers SHA-256 verified. |
| **06** | Research three independent topics in separate browser contexts | **PASS** | `112.50 ms` | 3 concurrent `research` workers (`session_id: research_ctx_1..3`) executed `act.runScoped` simultaneously over the pre-warmed 8-pipe pool with zero scope leakage (`2.02x` speedup). |
| **07** | Monitor a long-running operation while completing another task | **PASS** | `277.80 ms` | Background `download_monitor` worker polled status concurrently (`max_concurrency_used = 2`) while foreground `research` worker extracted documentation without waiting. |
| **08** | Continue background browser work while user cursor/focus stays untouched | **PASS** | `47.40 ms` | Background scoped `new_tab` + `scroll` + `extract` ran with `visibility=hidden`; `GetForegroundWindow()` unchanged and OS cursor coordinates unchanged (`0` input conflicts). |
| **09** | Pause one worker while sibling workers continue | **PASS** | `452.70 ms` | Worker `W3` paused mid-execution and resumed cleanly while `W1` completed uninterrupted; `ResourceLockManager` serialized shared window ID `55` cleanly. |
| **10** | Cancel one worker without affecting unrelated tasks | **PASS** | `0.51 ms` | Worker `W2` cancelled via per-ordinal token while `W1` and `W3` succeeded; global `stop_all` completed in `0.51 ms` (`< 50 ms` target). |
| **11** | Interrupt a spoken command halfway through execution (`< 100 ms`) | **PASS** | `16.40 ms` | Active multi-second spoken workflow interrupted mid-flight via `notifications/cancelled`; response halted and drained in `16.40 ms` (`< 100 ms` target). |
| **12** | Recover from an unexpected modal dialog | **PASS** | `1.40 ms` | Blocking modal auto-detected and dismissed before completing target `Button:Download Certificate` click (also `LIVE TESTED` in real Brave V8). |
| **13** | Recover from a webpage layout change | **PASS** | `1.10 ms` | Stale snapshot token `s00000001:0` after DOM redesign recovered automatically via semantic role/name fallback selector (also `LIVE TESTED` in real Brave V8). |
| **14** | Resume an interrupted workflow after restarting the application | **PASS** | `420.30 ms` | SQLite `CheckpointStore` (`verify::tests`) and `TaskStore` (`brain::tests`) resumed at step 3 after simulated crash at step 2 with **`0` duplicate side effects**. |
| **15** | Verify remembered permission settings survive a restart | **PASS** | `58.50 ms` | `fastuse onboarding --mode always_allow_ui` persisted `permissions.json`; fresh server process launched **without** `--approve-tools` authorized routine UI scroll automatically. |
| **16** | Verify sensitive operations still require appropriate authorization | **PASS** | `2.10 ms` | Under `AlwaysAllowUi`, `terminal` write (`Set-Content`), `overwrite: true` action, and payment button (`Place Order`) were all blocked fail-closed. |
| **17** | Verify a denied action cannot be retried through another tool without fresh user instruction | **PASS** | `1.60 ms` | After `inst-17-deny` was denied on payment click, retry under the same `instruction_id` with benign `scroll` was blocked by the denial latch; fresh `inst-17-fresh` succeeded. |
| **18** | Execute a mixed English, French, and Darija command (`< 50 ms`) | **PASS** | `1.80 ms` | `"va au premier onglet, w scroll down the list on the left"` detected `['ary-darija', 'fr', 'en']`, switched to first tab, and scrolled left panel in `1.80 ms` (`0` LLM tokens). |
| **19** | Run a **30-minute continuous workload** and monitor memory growth | **PASS** | **`1,800,090 ms`** (`30m 00s`) | **`24,293` cycles (`72,879` tool calls)** in `1,800.09 s` with **`0` errors**; RSS `40.61 -> 53.03 MiB` (`peak 53.03 MiB`, `+12.42 MiB`, `< 150 MiB` budget). |
| **20** | Run multiple independent tasks while GPU-intensive creative workload is active | **PASS** | `150.60 ms` | Active `blender.exe` detected by `AdaptiveBudget`; 6-node DAG auto-throttled from `8` down to `4` concurrent workers (`reason: creative/GPU workload active (blender.exe)`). |

---

## 3. Live Headed Brave Chromium V8 E2E Verification (`bench/chromium_e2e.py` — `8 / 8` PASS)

Executed directly inside `C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe` (disposable temp profile) with unpacked `extension/`:

| # | Live Brave V8 Test | Result | Time | Evidence |
|---:|---|---|---:|---|
| 1 | MV3 extension service worker boot | **PASS** | `0.0 ms` | `chrome-extension://andnpcpahlilpjlipaogpekbnljedfcb/background.js` active |
| 2 | `chrome.tabs` `windowId + index` first-tab ordering | **PASS** | `7.9 ms` | Identified `index: 0` (`"First Tab Dashboard"`) |
| 3 | `extension/reader.js` main + open Shadow DOM scan | **PASS** | `25.6 ms` | `30` elements scanned in `1.8 ms` V8 time (`Shadow Confirm` resolved) |
| 4 | `extension/actions.js` spatial left-sidebar scroll | **PASS** | `33.2 ms` | `<aside#course-sidebar>` `scrollTop: 0 -> 300`, `window.scrollY == 0` |
| 5 | `extension/actions.js` Shadow DOM button click | **PASS** | `31.6 ms` | `#shadow-status == "shadow_clicked"` |
| 6 | `extension/actions.js` blocking ARIA modal auto-dismissal | **PASS** | `30.7 ms` | `modalOpen == False`, underlying `Download Certificate` clicked |
| 7 | `extension/actions.js` DOM layout-shift fallback recovery | **PASS** | `30.6 ms` | Stale `s99999999:99` recovered via `role_name` fallback |
| 8 | `extension/actions.js` `list_resources` course harvester | **PASS** | `163.2 ms` | Auto-scrolled sidebar and harvested `27` live downloadable links |
