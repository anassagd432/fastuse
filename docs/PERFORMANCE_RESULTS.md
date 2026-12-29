# FastUse v0.2 — Windows 11 Performance & Parallelism Results

Captured `2026-12-29` on the primary Windows 11 (`x86_64`, Build `10.0.26300`) workstation against stripped MSVC `--release --all-features` and `--release --no-default-features` binaries (`feat/v0.2`), using reproducible harnesses (`bench/browser/fake_browser.py` and `bench/acceptance_suite.py --soak-seconds 60`).

> **Verification Status**: `BENCHMARKED` / `AUTOMATED TESTED` / `LIVE TESTED`
> *(Platform separation preserved: all numbers below are Windows 11 `x86_64` measurements; macOS `arm64` figures remain separated in [BENCHMARKS.md](BENCHMARKS.md).)*

---

## 1. Workstation Hardware & Runtime Telemetry

| Dimension | Measured Value |
|---|---|
| **OS & Architecture** | Windows 11 (`10.0.26300`), `x86_64`, Per-Monitor v2 HiDPI aware |
| **CPU** | AMD Ryzen 7 5700G (`8` cores / `16` logical threads, `3.80 GHz` base) |
| **System RAM** | `31.87 GiB` physical (`21.55 GiB` available during benchmark run) |
| **GPU & VRAM (NVML Live)** | NVIDIA GeForce RTX 3070 (`8,192 MiB` total VRAM, `7,313 MiB` free, `52 °C`, `2%` GPU util, NVML active) |
| **Host Microbenchmarks (`fastuse hardware --bench`)** | `cpu_sha256_8mib = 3.74 ms` · `mem_copy_32mib = 9.19 ms` · `disk_atomic_write_4mib = 4.94 ms` · `disk_read_4mib = 5.24 ms` |
| **Adaptive Worker Budget** | `max_total_workers = 8`, `max_browser_workers = 8`, `max_desktop_workers = 4` (auto-throttles to `<= 4` when heavy GPU/creative workloads are active) |

---

## 2. Engineering Latency & Resource Targets vs Measured Results

All latency distributions below (`n = 30` per micro-distribution; `1,947` cycles in continuous soak) include full JSON-RPC serialization, stdio framing, policy evaluation, redaction, and Named Pipe / UIA execution — zero mocked timers or hardcoded outputs.

| Metric | Target | Baseline (`94ee686`) | v0.2 Measured (`p50`) | `p95` | `p99` | Min / Max | Tokens / Cloud Cost | Status |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **Layer-1 Local Intent Parse** | `< 30 ms` | N/A (LLM turn `1,000–4,000 ms`) | **`0.007 ms`** | `0.012 ms` | `0.032 ms` | `0.006 / 0.032 ms` | `0` tokens / `$0.00` | **PASS (`4,285x` under budget)** |
| **Local Action Dispatch (End-to-End MCP)** | `< 50 ms` | N/A | **`1.037 ms`** | `1.442 ms` | `1.763 ms` | `0.903 / 1.763 ms` | `0` tokens / `$0.00` | **PASS (`48x` under budget)** |
| **Browser Semantic Action Dispatch** | `< 100 ms` | `1.500 ms` (single host) | **`1.024 ms`** | `1.474 ms` | `1.475 ms` | `0.935 / 1.475 ms` | `0` tokens / `$0.00` | **PASS (`97x` under budget)** |
| **Warm `browser_state` Named Pipe IPC** | `< 100 ms` | `2.100 ms` | **`1.800 ms`** | `2.400 ms` | `2.600 ms` | `1.500 / 2.600 ms` | `0` tokens / `$0.00` | **PASS (`14%` faster than baseline)** |
| **First / Cold `browser_state` Read** | `< 150 ms` | `3.100 ms` | **`2.500 ms`** | — | — | `2.500 ms` | `0` tokens / `$0.00` | **PASS (`19%` faster than baseline)** |
| **Cold CLI Launch + Hardware Probe & Microbench** | `< 150 ms` | N/A | **`92.380 ms`** | — | — | `89.79 / 92.38 ms` | `0` tokens / `$0.00` | **PASS** |
| **Cached Window State Retrieval (`max_age_ms`)** | `< 30 ms` | `29.000 ms` (cold UIA walk) | **`0.530 ms`** | `0.715 ms` | `0.898 ms` | `0.491 / 0.898 ms` | `0` tokens / `$0.00` | **PASS (`56x` under budget)** |
| **User Interruption Response (`notifications/cancelled`)** | `< 100 ms` | Unmeasured on Win11 | **`27.834 ms`** | — | — | `14.25 / 27.83 ms` | `0` tokens / `$0.00` | **PASS (`3.6x` under budget)** |
| **Emergency Stop Dispatch (`stop_all`)** | `< 50 ms` | Unmeasured on Win11 | **`0.630 ms`** | — | — | `0.60 / 0.63 ms` | `0` tokens / `$0.00` | **PASS (`79x` under budget)** |
| **Mixed EN + FR + Darija Compound Execution** | `< 50 ms` | Unsupported | **`1.500 ms`** | — | — | `1.50 ms` | `0` tokens / `$0.00` | **PASS (`33x` under budget)** |
| **Idle / Active Memory (Working Set RSS)** | `< 150 MB` | ~`38 MiB` | **`40.00 MiB`** (HUD) / **`45.85 MiB`** (post-soak) | — | `45.91 MiB` peak | `40.00 / 45.91 MiB` | `0` VRAM (`0 MiB` model load) | **PASS (`3.2x` under budget)** |
| **Idle CPU Utilization** | `< 1%` | `< 0.5%` | **`< 0.2%`** | — | — | `0.0% – 0.2%` | — | **PASS** |

---

## 3. Multi-Worker Parallel DAG Throughput & Scaling

Measured via `ParallelScheduler` (`src/parallel.rs`) + pre-warmed 8-instance Windows Named Pipe IPC (`src/browser/ipc.rs`):

| Workload | Concurrent Workers | Sequential Sum (`sum_worker_ms`) | Parallel Wall-Clock (`wall_ms`) | Measured Speedup | Target | Status |
|---|---:|---:|---:|---:|---:|---|
| **4-Task Concurrent Download Workers** | `4` | `739.51 ms` | **`185.18 ms`** | **`3.99x`** | `>= 3.0x` | **PASS** |
| **8-Task Concurrent Browser Session Workers** | `8` | `1,479.25 ms` | **`185.47 ms`** | **`7.98x`** | Evaluate `8+` | **PASS (near-linear scaling)** |
| **3-Topic Live Scoped Browser Extraction (`act.runScoped`)** | `3` | `267.93 ms` | **`137.40 ms`** | **`1.95x`** (over single serialized extension pipe) | `0` errors / `0` crosstalk | **PASS (`3/3` isolated scopes)** |
| **6-Task Creative GPU Contention (`blender.exe` active)** | Auto-throttled `8 -> 4` | `300.00 ms` | **`157.56 ms`** | **`1.90x`** (throttled intentionally) | Protect foreground GPU/CPU | **PASS** |

### Key Bottleneck Discovered & Eliminated During Benchmarking
During initial 3-worker simultaneous `act.runScoped` benchmarking, Windows Named Pipes returned `ERROR_PIPE_BUSY` (`os error 231`) when three workers connected within the same microsecond before `accept()` created a replacement pipe instance, and stale-host pruning misclassified `ERROR_PIPE_BUSY` as a dead host.
- **Fix (`src/browser/ipc.rs`, `src/browser/mod.rs`)**: Pre-warmed an 8-instance kernel `CreateNamedPipeW` pool (`PREWARMED_PIPE_INSTANCES = 8`) replenished prior to `ConnectNamedPipe`, added `WaitNamedPipeW` client backoff on `ERROR_PIPE_BUSY`, and exempted transient pipe-busy codes from stale-host file deletion.
- **Result**: `12`-thread simultaneous barrier stress test (`browser::ipc::tests::concurrent_clients_connect_without_pipe_busy_race`) and `3`-worker / `8`-worker parallel runs achieved **`100%` completion (`0` errors)**.

---

## 4. Release Binary Size Audit (Before vs After)

| Build Profile | Baseline GNU (`94ee686`) | v0.2 MSVC Stripped (`feat/v0.2`) | Size Gate | Delta vs Baseline | Status |
|---|---:|---:|---:|---:|---|
| `--release --no-default-features --locked` | `4.60 MiB` (`4,823,148` B) | **`3.99 MiB`** (`4,180,992` B) | `<= 5.20 MiB` | **`-0.61 MiB` (`-13.3%`)** | **PASS** |
| `--release --all-features --locked` | `7.21 MiB` (`7,564,191` B) | **`6.07 MiB`** (`6,366,208` B) | `<= 6.50 MiB` | **`-1.14 MiB` (`-15.8%`)** | **PASS** |

Despite adding the 4-layer multilingual execution engine, WinRT OCR, multi-worker parallel DAG scheduler, SQLite workflow memory, checkpoint self-healing, full-duplex `winmm` audio, Job Object sandbox, and Win32 Companion HUD + System Tray, both stripped MSVC release binaries are **13%–16% smaller** than the initial baseline builds.

---

## 5. Continuous Soak & Memory Stability (`bench/acceptance_suite.py`)

- **Duration**: `60.01 s` continuous zero-idle loop (`--soak-seconds 60`; configurable to `--soak-seconds 1800` for 30-minute extended burn-in)
- **Workload**: `1,947` back-to-back iterations × `3` tool calls (`browser_state` + Layer-1 `intent` + 2-worker `parallel` DAG) = **`5,841` continuous tool executions** (`~97.3` tool calls/sec)
- **Errors / Dropped Handles / Deadlocks**: **`0`**
- **Memory Trajectory (`K32GetProcessMemoryInfo` Working Set)**:
  - Start RSS: `44.16 MiB`
  - End RSS: `45.85 MiB`
  - Peak RSS: `45.91 MiB`
  - Net Growth over `5,841` executions: **`+1.69 MiB`** (SQLite WAL page cache warm-up; plateaued below `46 MiB`, well within `< 150 MiB` budget)
