# FastUse v0.2 Benchmarks (macOS arm64 — Track A)

Captured `2026-12-26` on `macOS-27.4-arm64-arm-64bit` (`arm64`, `rustc 1.97.1 (8bab26f4f 2026-07-14)`). Raw JSON: [v0.2.0-m1-arm64.json](../bench/results/v0.2.0-m1-arm64.json). Baseline snapshot: [v0.1.2-m1-arm64.json](../bench/results/v0.1.2-m1-arm64.json).

## Release Binary Sizes (`target/release/fastuse`)

| Profile | Size (bytes) | Size (MiB) | Notes |
|---|---:|---:|---|
| v0.1.2 installed baseline | 3,217,088 | 3.07 | Read-only baseline |
| `--no-default-features` | 3,868,752 | 3.69 | Fresh rebuild (`<= 5.20 MiB` gate) |
| default (`runner`) | 5,731,888 | 5.47 | Fresh rebuild (`<= 6.50 MiB` gate) |
| `--all-features` (`runner` + `realtime`) | 6,049,312 | 5.77 | Fresh rebuild (`rustls` + `ring`, zero `aws-lc-rs`, `<= 6.50 MiB` gate) |

## Verification & Fake-Browser E2E

| Check | Result |
|---|---|
| `cargo clippy --all-targets --no-default-features --locked -- -D warnings` | **PASS** (0 errors, 0 warnings) |
| `cargo clippy --all-targets --locked -- -D warnings` | **PASS** (0 errors, 0 warnings) |
| `cargo clippy --all-targets --all-features --locked -- -D warnings` | **PASS** (0 errors, 0 warnings) |
| `cargo test --no-default-features --locked` | `93 passed; 0 failed` (`0.47s`) |
| `cargo test --locked` (parallel) | `101 passed; 0 failed` (`0.49s`) |
| `cargo test --all-features --locked` (parallel) | `120 passed; 0 failed` (`0.56s`) |
| `bench/browser/fake_browser.py` | **PASS** — default denies `browser_act`; with `--approve-tools`: `browser_state` `1.3 ms`, `browser_act` `0.7 ms` (`events=1`, `arrival_ms=0.011`, `bridge_ready_ms=0.258`, `state_id=b-t5-s1`), 20 reads `p50=0.8 ms` / `max=1.3 ms`, host exit `0`, 0 leftover host files |
| `fastuse doctor` | `Accessibility: granted`, `Screen Recording: granted`, `seatbelt sandbox: ok`, `sqlite task store: ok (173048 B)`, `policy config: ok` |
| Strict Seatbelt dev tools & escapes | **PASS** — `git --version` and `python3 --version` exit `0` via `/Library/Developer/CommandLineTools/usr/bin` (with `/Library/Preferences` and `mach-lookup` still strictly restricted); `~/.ssh`, `~/.fastuse`, Keychains, `.git/config` write, symlink escape, outside write, and outbound TCP (`allow_network=false`) all denied |
| macOS `screencapture` on `TempCapture` | **PASS** — `rc=0`, valid `BM` magic (`65,674 B`); `screencapture` recreates file as `0o644` inside the `0o700` per-user directory |
| `node --check extension/*.js` & `bash -n install.sh` | **PASS** |

## Seatbelt Startup Overhead (`N = 15`)

| Command | p50 (ms) | p95 (ms) | min (ms) | max (ms) |
|---|---:|---:|---:|---:|
| `/usr/bin/true` | 3.18 | 3.37 | 2.91 | 4.15 |
| `/usr/bin/sandbox-exec -p <strict> /usr/bin/true` | 14.95 | 15.26 | 14.79 | 15.28 |

Observed Seatbelt process-launch delta: **`+11.77 ms` p50** (persistent pooled shell amortizes this across commands).

## Still Unverified Locally (Carry-Over)

- **Windows 11 runtime:** Job Object + `CreateRestrictedToken` isolation, Win32 overlay/audio, and `install.ps1` (see [WINDOWS_HANDOFF.md](WINDOWS_HANDOFF.md)).
- **Live cloud Realtime keys:** OpenAI Realtime and Gemini Live cloud API calls (local mock WS + `TurnEpoch` barge-in tests pass).
- **Live Playwright browser regression:** `background_regression.py` against rebuilt binary & extension (`playwright` Python package not installed on this Mac).
- **Remote GitHub Actions CI:** runs on push (`macos-latest` billing caveat noted in repo docs).
