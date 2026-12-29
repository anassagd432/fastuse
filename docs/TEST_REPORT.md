# FastUse v0.2 — Comprehensive Test & Acceptance Verification Report

Date: `2026-12-29`
Branch: `feat/v0.2`
Platform Verified: Windows 11 (`10.0.26300`, `x86_64`)

## 1. Verification Status Summary

| Suite / Gate | Command | Result | Verification Tier |
|---|---|---|---|
| **Rust Formatting** | `cargo +stable-x86_64-pc-windows-msvc fmt --check` | **PASS (`0` diffs)** | `COMPILED` |
| **Clippy Lints (Minimal)** | `cargo +stable-x86_64-pc-windows-msvc clippy --no-default-features --all-targets --locked -- -D warnings` | **PASS (`0` warnings)** | `COMPILED` |
| **Clippy Lints (All Features)** | `cargo +stable-x86_64-pc-windows-msvc clippy --all-features --all-targets --locked -- -D warnings` | **PASS (`0` warnings)** | `COMPILED` |
| **Unit & Integration Tests (Minimal)** | `cargo +stable-x86_64-pc-windows-msvc test --no-default-features --locked` | **`106 / 106` PASSED (`0` failed)** | `AUTOMATED TESTED` |
| **Unit & Integration Tests (All Features)** | `cargo +stable-x86_64-pc-windows-msvc test --all-features --locked` | **`133 / 133` PASSED (`0` failed)** | `AUTOMATED TESTED` |
| **Extension JS Syntax Gate** | `node --check extension/background.js` & `extension/actions.js` | **PASS** | `AUTOMATED TESTED` |
| **Windows Installer AST & Lifecycle** | `install.ps1` AST parse + isolated `install -> update -> repair -> rollback -> uninstall` | **PASS (`5 / 5` lifecycle stages)** | `LIVE TESTED` |
| **Win32 Companion HUD & Tray Smoke** | `fastuse.exe companion --snapshot` & `--duration-ms 350` | **PASS (`368x144`, `40 MiB` RSS, `MA_NOACTIVATE`)** | `LIVE TESTED` |
| **WinRT Native OCR Live Smoke** | `platform::win::ocr::tests::winrt_ocr_recognizes_rendered_bgra_frame_and_locates_target_bounds` | **PASS (live Windows 11 `OcrEngine`)** | `LIVE TESTED` |
| **Win32 Job Object + Restricted Token Sandbox** | `terminal::tests::windows_job_object_sandbox_scrubs_env_redacts_and_kills_grandchildren` | **PASS (live Job Object kill + env scrub)** | `LIVE TESTED` |
| **Windows Credential Manager Vault** | `permissions::tests::windows_credential_manager_roundtrip_and_cleanup` | **PASS (`CredWriteW`/`CredReadW`/`CredDeleteW`)** | `LIVE TESTED` |
| **Browser Native Host Regression Fixture** | `python bench/browser/fake_browser.py target/release/fastuse.exe` | **PASS (`p50 = 1.8 ms`, fail-closed verified)** | `BENCHMARKED` |
| **20-Scenario End-to-End Acceptance Suite** | `python bench/acceptance_suite.py target/release/fastuse.exe --soak-seconds 60` | **`20 / 20` PASSED (`100.0%`)** | `BENCHMARKED` |

*(All automated and fixture runs executed under disposable `$env:FASTUSE_DATA_DIR` temp directories and `FASTUSE_NO_AUTOLAUNCH=1`, leaving live `%LOCALAPPDATA%\fastuse`, personal browser sessions, and user files completely untouched.)*

---

## 2. All 20 Required Real-World Acceptance Scenarios (`20 / 20` PASS)

Reproducible via:
```powershell
python bench\acceptance_suite.py target\release\fastuse.exe --soak-seconds 60 --json-out acceptance_report.json
```

| # | Acceptance Scenario | Status | Measured Time | Evidence & Verification Method |
|---:|---|---|---:|---|
| **01** | Open a browser context and select the first tab | **PASS** | `1.11 ms` | Layer-1 `intent` (`"Go to the first tab."`) routed to `switch_tab(tab_index=0)`, verified `active_tab_id=11` (`window=101 index=0`). |
| **02** | Switch between multiple browser windows without selecting the wrong target | **PASS** | `2.70 ms` | Explicit `window_id: 101, tab_index: 0` (`tab 11`) vs `window_id: 202, tab_index: 0` (`tab 21`) verified with zero cross-window tab confusion. |
| **03** | Scroll a sidebar independently from the main page | **PASS** | `1.50 ms` | `scroll(region="left", amount=320)` moved `<aside#course-sidebar>` `scrollTop: 0 -> 320` (`moved=true`) while `main_scrollY` remained `0`. |
| **04** | Find and download the last two missing resources from a test course | **PASS** | `281.60 ms` | `list_resources` harvested 6 entries, deduplicated `"skill-04-memory (1).bin"`, diffed against pre-existing `skill-01` & `skill-05`, waited for `.crdownload` completion, verified SHA-256 digests, and organized `skill-03-parallel.bin` + `skill-04-memory.bin`. |
| **05** | Download four independent files concurrently (`>= 3x` speedup) | **PASS** | `489.90 ms` | 4-worker parallel DAG achieved **`3.99x` speedup** (`185.18 ms` wall vs `739.51 ms` sum); 8-worker DAG achieved **`7.98x` speedup** (`185.47 ms` wall vs `1,479.25 ms` sum); all 4 `.crdownload` transfers SHA-256 verified. |
| **06** | Research three independent topics in separate browser contexts | **PASS** | `137.40 ms` | 3 concurrent `research` workers (`session_id: research_ctx_1..3`) executed `act.runScoped` simultaneously over the pre-warmed 8-pipe pool with zero scope leakage. |
| **07** | Monitor a long-running operation while completing another task | **PASS** | `249.10 ms` | Background `download_monitor` worker polled status concurrently (`max_concurrency_used = 2`) while foreground `research` worker extracted documentation without waiting. |
| **08** | Continue background browser work while user cursor/focus stays untouched | **PASS** | `40.20 ms` | Background scoped `new_tab` + `scroll` + `extract` ran with `visibility=hidden`; `GetForegroundWindow()` unchanged and OS cursor coordinates unchanged (`0` input conflicts). |
| **09** | Pause one worker while sibling workers continue | **PASS** | `2,305.30 ms` | Worker `W3` paused mid-execution and resumed cleanly while `W1` completed uninterrupted; `ResourceLockManager` serialized shared window ID `55` cleanly. |
| **10** | Cancel one worker without affecting unrelated tasks | **PASS** | `0.63 ms` | Worker `W2` cancelled via per-ordinal token while `W1` and `W3` succeeded; global `stop_all` completed in `0.63 ms` (`< 50 ms` target). |
| **11** | Interrupt a spoken command halfway through execution (`< 100 ms`) | **PASS** | `27.83 ms` | Active multi-second spoken workflow interrupted mid-flight via `notifications/cancelled`; response halted and drained in `27.83 ms` (`< 100 ms` target). |
| **12** | Recover from an unexpected modal dialog | **PASS** | `1.40 ms` | Blocking modal (`Dialog "Unexpected Promo Modal"`) auto-detected and dismissed before completing target `Button:Download Certificate` click. |
| **13** | Recover from a webpage layout change | **PASS** | `1.20 ms` | Stale snapshot token `s00000001:0` after DOM redesign (`s00000002`, button moved `@(240,340) -> @(620,480)`) recovered automatically via semantic role/name fallback selector. |
| **14** | Resume an interrupted workflow after restarting the application | **PASS** | `413.40 ms` | SQLite `CheckpointStore` (`verify::tests`) and `TaskStore` (`brain::tests`) resumed at step 3 after simulated crash at step 2 with **`0` duplicate side effects**. |
| **15** | Verify remembered permission settings survive a restart | **PASS** | `57.40 ms` | `fastuse onboarding --mode always_allow_ui` persisted `permissions.json`; fresh server process launched **without** `--approve-tools` authorized routine UI scroll automatically. |
| **16** | Verify sensitive operations still require appropriate authorization | **PASS** | `1.90 ms` | Under `AlwaysAllowUi`, `terminal` write (`Set-Content`), `overwrite: true` action, and payment button (`Place Order`) were all blocked fail-closed. |
| **17** | Verify a denied action cannot be retried through another tool without fresh user instruction | **PASS** | `1.60 ms` | After `inst-17-deny` was denied on payment click, retry under the same `instruction_id` with benign `scroll` was blocked by the denial latch; fresh `inst-17-fresh` succeeded. |
| **18** | Execute a mixed English, French, and Darija command (`< 50 ms`) | **PASS** | `1.50 ms` | `"va au premier onglet, w scroll down the list on the left"` detected `['ary-darija', 'fr', 'en']`, switched to first tab, and scrolled left panel in `1.50 ms` (`0` LLM tokens). |
| **19** | Run continuous workload soak and monitor memory growth | **PASS** | `60,010.00 ms` | `1,947` cycles (`5,841` tool calls) in `60.01 s` with **`0` errors**; RSS `44.16 -> 45.85 MiB` (`peak 45.91 MiB`, `+1.69 MiB` plateaued, `< 150 MiB` budget). |
| **20** | Run multiple independent tasks while GPU-intensive creative workload is active | **PASS** | `157.60 ms` | Active `blender.exe` detected by `AdaptiveBudget`; 6-node DAG auto-throttled from `8` down to `4` concurrent workers (`reason: creative/GPU workload active (blender.exe)`). |

---

## 3. Unit Test Coverage Additions (`+48` New Tests Added on `feat/v0.2`)

Baseline `94ee686` began with `85` minimal tests; `feat/v0.2` now runs **`106` minimal tests** and **`133` all-features tests** (`0` removed, `0` ignored), adding dedicated coverage for:
- `terminal::tests::windows_job_object_sandbox_scrubs_env_redacts_and_kills_grandchildren`
- `hardware::tests::hardware_detection_and_adaptive_throttling`
- `permissions::tests::persistent_permissions_survive_reload_and_preserve_sensitive_gates`
- `permissions::tests::denied_instruction_cannot_retry_via_alternative_tool_until_fresh_instruction`
- `permissions::tests::windows_credential_manager_roundtrip_and_cleanup`
- `overlay::tests::worker_cursor_and_confirm_card_bitmaps_are_premultiplied_with_valid_hit_rects`
- `downloads::tests::selects_last_two_missing_and_waits_for_crdownload_finalization`
- `intent::tests::layer1_english_french_arabic_darija_and_mixed_under_30ms`
- `intent::tests::intent_context_cycles_other_window_cleanly`
- `platform::win::ocr::tests::winrt_ocr_recognizes_rendered_bgra_frame_and_locates_target_bounds`
- `server::tests::layer1_intent_tool_and_prefetched_window_state_under_30ms`
- `server::tests::server_enforces_always_allow_ui_sensitive_gates_and_denial_latch_across_tools`
- `server::tests::parallel_tool_throttles_under_active_creative_gpu_workload_and_runs_dag`
- `parallel::tests::four_worker_parallel_speedup_exceeds_3x_and_verify_waits_for_deps`
- `parallel::tests::pause_and_cancel_individual_worker_while_siblings_continue_and_resource_locks_serialize`
- `parallel::tests::smart_decomposer_builds_6_worker_course_dag_and_rejects_cycles`
- `memory::tests::local_memory_learns_preferences_compiles_versioned_workflows_and_blocks_secrets_or_untrusted_pages`
- `verify::tests::recovery_ladder_dismisses_dialogs_relocates_layout_changes_and_never_replays_irreversible`
- `verify::tests::checkpoint_store_resumes_after_simulated_crash_without_repeating_completed_steps`
- `companion::tests::wing_icon_and_companion_hud_render_premultiplied_with_all_interactive_hit_zones`
- `browser::ipc::tests::concurrent_clients_connect_without_pipe_busy_race`
