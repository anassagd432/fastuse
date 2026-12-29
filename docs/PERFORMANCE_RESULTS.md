# FastUse v0.2 — Windows 11 Performance, Parallelism & 30-Minute Soak Results

Captured `2026-12-29` on the primary Windows 11 (`x86_64`, Build `10.0.26300`) workstation against stripped MSVC `--release --all-features` and `--release --no-default-features` binaries (`feat/v0.2`), using reproducible harnesses:
- `bench/browser/fake_browser.py` (native host + fail-closed regression)
- `bench/chromium_e2e.py` (live headed Brave Chromium V8 + unpacked MV3 extension)
- `bench/acceptance_suite.py --soak-seconds 1800` (all 20 scenarios + full 30-minute continuous soak)
- Live Ollama RTX 3070 GPU inference + `fastuse run --provider ollama --model qwen2.5:1.5b`

> **Verification Status**: `BENCHMARKED` / `AUTOMATED TESTED` / `LIVE TESTED`
> *(Platform separation preserved: all numbers below are Windows 11 `x86_64` measurements; macOS `arm64` figures remain separated in [BENCHMARKS.md](BENCHMARKS.md).)*

---

## 1. Workstation Hardware & Runtime Telemetry

| Dimension | Measured Value |
|---|---|
| **OS & Architecture** | Windows 11 (`10.0.26300`), `x86_64`, Per-Monitor v2 HiDPI aware |
| **CPU** | AMD Ryzen 7 5700G (`8` cores / `16` logical threads, `3.80 GHz` base) |
| **System RAM** | `31.87 GiB` physical (`18.04–21.55 GiB` available during benchmark runs) |
| **GPU & VRAM (NVML Live)** | NVIDIA GeForce RTX 3070 (`8,192 MiB` total VRAM, `7,071 MiB` free idle, `51 °C`, `7%` util, NVML active) |
| **Capture & Vision Stack** | Direct3D11 DXGI 1.2 Desktop Duplication active (`src/platform/win/capture.rs`), `PrintWindow` fallback, native WinRT `Windows.Media.Ocr.OcrEngine` |
| **Host Microbenchmarks (`fastuse hardware --bench`)** | `cpu_sha256_8mib = 3.68 ms` · `mem_copy_32mib = 9.41 ms` · `disk_atomic_write_4mib = 6.06 ms` · `disk_read_4mib = 6.38 ms` |
| **Adaptive Worker Budget** | `max_total_workers = 8`, `max_browser_workers = 8`, `max_desktop_workers = 4` (auto-throttles to `<= 4` when heavy GPU/creative workloads are active) |

---

## 2. Engineering Latency & Resource Targets vs Measured Results

All latency distributions below (`n = 30` per micro-distribution; `24,293` continuous cycles in the 30-minute soak) include full JSON-RPC serialization, stdio framing, policy evaluation, redaction, and Named Pipe / UIA execution.

| Metric | Target | Baseline (`94ee686`) | v0.2 Measured (`p50`) | `p95` | `p99` | Min / Max | Tokens / Cloud Cost | Status |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **Layer-1 Local Intent Parse** | `< 30 ms` | N/A (LLM turn `1,000–4,000 ms`) | **`0.008 ms`** | `0.011 ms` | `0.022 ms` | `0.006 / 0.022 ms` | `0` tokens / `$0.00` | **PASS (`3,750x` under budget)** |
| **Local Action Dispatch (End-to-End MCP)** | `< 50 ms` | N/A | **`1.089 ms`** | `1.259 ms` | `1.457 ms` | `0.909 / 1.457 ms` | `0` tokens / `$0.00` | **PASS (`45x` under budget)** |
| **Browser Semantic Action Dispatch** | `< 100 ms` | `1.500 ms` (single host) | **`1.029 ms`** | `1.249 ms` | `1.480 ms` | `0.920 / 1.480 ms` | `0` tokens / `$0.00` | **PASS (`97x` under budget)** |
| **Warm `browser_state` Named Pipe IPC** | `< 100 ms` | `2.100 ms` | **`1.800 ms`** | `2.400 ms` | `2.600 ms` | `1.500 / 2.600 ms` | `0` tokens / `$0.00` | **PASS (`14%` faster)** |
| **First / Cold `browser_state` Read** | `< 150 ms` | `3.100 ms` | **`2.500 ms`** | — | — | `2.500 ms` | `0` tokens / `$0.00` | **PASS (`19%` faster)** |
| **Cold CLI Launch + Hardware Probe & Microbench** | `< 150 ms` | N/A | **`86.790 ms`** | — | — | `86.79 / 92.38 ms` | `0` tokens / `$0.00` | **PASS** |
| **Cached Window State Retrieval (`max_age_ms`)** | `< 30 ms` | `29.000 ms` (cold UIA walk) | **`0.529 ms`** | `0.769 ms` | `0.808 ms` | `0.491 / 0.808 ms` | `0` tokens / `$0.00` | **PASS (`56x` under budget)** |
| **User Interruption Response (`notifications/cancelled`)** | `< 100 ms` | Unmeasured on Win11 | **`16.403 ms`** | — | — | `14.25 / 27.83 ms` | `0` tokens / `$0.00` | **PASS (`6.1x` under budget)** |
| **Emergency Stop Dispatch (`stop_all`)** | `< 50 ms` | Unmeasured on Win11 | **`0.515 ms`** | — | — | `0.515 / 0.630 ms` | `0` tokens / `$0.00` | **PASS (`97x` under budget)** |
| **Mixed EN + FR + Darija Compound Execution** | `< 50 ms` | Unsupported | **`1.800 ms`** | — | — | `1.50 / 1.80 ms` | `0` tokens / `$0.00` | **PASS (`27x` under budget)** |
| **Real Brave V8 DOM + Shadow DOM Scan (`reader.js`)** | `< 100 ms` | Unverified in live V8 | **`1.800 ms`** (in-page) / `25.6 ms` E2E | — | — | `25.6 ms` | `0` tokens / `$0.00` | **PASS (`LIVE TESTED`)** |
| **Real Brave V8 Spatial Sidebar Scroll / Modal / Fallback** | `< 100 ms` | Unsupported | **`30.6–33.2 ms`** E2E | — | — | `30.6 / 33.2 ms` | `0` tokens / `$0.00` | **PASS (`LIVE TESTED`)** |
| **Idle / Post-30m-Soak Working Set RSS** | `< 150 MB` | ~`38 MiB` | **`40.61 MiB`** start / **`53.03 MiB`** after 30 min | — | `53.03 MiB` peak | `40.00 / 53.03 MiB` | `0` VRAM (`0 MiB` model load) | **PASS (`2.8x` under budget)** |
| **Idle CPU Utilization** | `< 1%` | `< 0.5%` | **`< 0.2%`** | — | — | `0.0% – 0.2%` | — | **PASS** |

---

## 3. Layer-4 Local RTX 3070 GPU Inference Benchmark (Ollama `qwen2.5:1.5b`)

Measured live against local Ollama (`0.40.26`) running on the NVIDIA GeForce RTX 3070 (`8,192 MiB` VRAM), keeping local execution and model inference strictly separated:

| Measurement | Value | Notes |
|---|---|---|
| **GPU VRAM Delta (NVML)** | `996 MiB` idle -> `2,143 MiB` loaded (**`+1,147 MiB`**) | Leaves **`5,875 MiB` free VRAM** untouched (`50.7 °C`) |
| **Cold Model Load + First Inference** | `84,521 ms` (`1.7 tok/s`) | Disk-to-VRAM model hydration; demonstrates why Layer-1 zero-LLM deterministic dispatch (`0.008 ms`) eliminates cold startup stalls |
| **Warm RTX 3070 Generation (`n = 5`)** | **`p50 = 63.2 ms`** (`62.15–65.26 ms`) at **`231.1 tokens/sec`** | `$0.00` cloud cost, 100% local privacy |
| **Live End-to-End `fastuse run --provider ollama`** | **`2,729 ms`** (`2` turns: `list_windows` -> grounded count) | `model_ms = 2,695 ms`, `tool_ms = 0.0 ms`, `6,672` input / `29` output tokens, `\$0.00` cost |

---

## 4. Multi-Worker Parallel DAG Throughput & Scaling

Measured via `ParallelScheduler` (`src/parallel.rs`) + pre-warmed 8-instance Windows Named Pipe pool (`src/browser/ipc.rs`):

| Workload | Concurrent Workers | Sequential Sum (`sum_worker_ms`) | Parallel Wall-Clock (`wall_ms`) | Measured Speedup | Target | Status |
|---|---:|---:|---:|---:|---:|---|
| **4-Task Concurrent Download Workers** | `4` | `930.39 ms` | **`232.97 ms`** | **`3.99x`** | `>= 3.0x` | **PASS** |
| **8-Task Concurrent Browser Session Workers** | `8` | `1,667.17 ms` | **`208.88 ms`** | **`7.98x`** | Evaluate `8+` | **PASS (near-linear scaling)** |
| **3-Topic Live Scoped Browser Extraction (`act.runScoped`)** | `3` | `227.25 ms` | **`112.50 ms`** | **`2.02x`** (over single serialized extension pipe) | `0` errors / `0` crosstalk | **PASS (`3/3` isolated scopes)** |
| **6-Task Creative GPU Contention (`blender.exe` active)** | Auto-throttled `8 -> 4` | `300.00 ms` | **`150.58 ms`** | **`1.99x`** (throttled intentionally) | Protect foreground GPU/CPU | **PASS** |

---

## 5. Full 30-Minute (`1,800 s`) Continuous Soak & Memory Stability

Executed via `python bench\acceptance_suite.py target\release\fastuse.exe --soak-seconds 1800`:

- **Duration**: **`1,800.09 s`** (`30.00` continuous minutes)
- **Workload**: **`24,293`** back-to-back iterations × `3` MCP tool calls (`browser_state` + Layer-1 `intent` + 2-worker `parallel` DAG) = **`72,879` continuous tool executions** (`48,586` parallel worker thread executions)
- **Errors / Dropped Handles / Crashes / Deadlocks**: **`0`**
- **Working Set RSS Trajectory (`K32GetProcessMemoryInfo`)**:
  - Start RSS: **`40.61 MiB`**
  - End RSS (minute 30): **`53.03 MiB`**
  - Peak RSS: **`53.03 MiB`** (`+12.42 MiB` total over `72,879` executions — **2.8x below the `< 150 MiB` budget**, zero runaway leak)

---

## 6. Release Binary Size Audit (Before vs After)

| Build Profile | Baseline GNU (`94ee686`) | Final v0.2 MSVC Stripped (`feat/v0.2`) | Size Gate | Delta vs Baseline | Status |
|---|---:|---:|---:|---:|---|
| `--release --no-default-features --locked` | `4.60 MiB` (`4,823,148` B) | **`4.01 MiB`** | `<= 5.20 MiB` | **`-0.59 MiB` (`-12.8%`)** | **PASS** |
| `--release --all-features --locked` | `7.21 MiB` (`7,564,191` B) | **`6.11 MiB`** | `<= 6.50 MiB` | **`-1.10 MiB` (`-15.3%`)** | **PASS** |
