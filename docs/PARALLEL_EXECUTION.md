# FastUse True Parallel Execution & Virtual Interaction Contexts

FastUse executes multiple independent tasks concurrently while the operator continues using their physical mouse and keyboard.

---

## 1. Windows Interactive Desktop Constraint & Engineering Strategy

Within a standard Windows interactive desktop (`WinSta0\Default`), the operating system maintains **one shared physical mouse cursor** and **one foreground keyboard focus window (`GetForegroundWindow()`)**. Rapidly teleporting `SetCursorPos` between windows is fake multitasking that fights the user and causes cross-window typing collisions.

FastUse achieves **true concurrent multitasking** without cursor hijacking by separating interactions into isolated background channels and gating physical input behind an exclusive yield-on-touch lock:

| Execution Channel | Concurrency Model | Steals Focus or Physical Cursor? |
|---|---|---|
| **Browser Session Workers** | Named `session_id` scopes inside the MV3 extension (`scopeQueues`), operating hidden background tabs in the `fastuse` tab group via DOM scripting & events | **Never** (personal active tab & window focus untouched) |
| **Semantic UIA Desktop Workers** | Multi-threaded MTA COM (`COINIT_MULTITHREADED`) invoking `InvokePattern`, `ValuePattern`, `TogglePattern`, `SelectionItemPattern`, `ScrollPattern`, `ExpandCollapsePattern` | **Never** |
| **Background Message Desktop Workers** | Win32 `PostMessageW` (`WM_CHAR`, `WM_KEYDOWN/UP`, `WM_LBUTTONDOWN/UP`, `WM_MOUSEWHEEL`) targeted directly at child HWNDs | **Never** |
| **Sandboxed Terminal & File Workers** | Pooled background Job Object shells & native Rust filesystem/hash workers | **Never** |
| **Download & State Monitor Workers** | Non-blocking directory/file-completion pollers & read-only UIA/DOM observers | **Never** |
| **Foreground Input Fallback** | Global `ExclusiveForegroundInput` lock + `GetForegroundWindow()` verification + `< 50 ms` yield on physical user input (`GetLastInputInfo` / `VK_ESCAPE`) | **Serialized & cooperative** (yields immediately if user touches mouse/keyboard) |

---

## 2. Multi-Worker DAG Architecture (`src/parallel.rs`)

```text
                       ┌──────────────────────────────────┐
                       │   Smart Task Decomposer / DAG    │
                       └────────────────┬─────────────────┘
                                        │
        ┌───────────────┬───────────────┼───────────────┬───────────────┐
        ▼               ▼               ▼               ▼               ▼
  [Worker A]      [Worker B]      [Worker C]      [Worker D]      [Worker E]
  BrowserScope1   BrowserScope2   File/Folder     ResearchTab     StatusMonitor
  (Download #1)   (Download #2)   (Dest + Watch)  (Docs Lookup)   (Job Poller)
        │               │               │               │               │
        └───────┬───────┴───────┬───────┘               │               │
                ▼               │                       │               │
          [Worker F: Verification & Summary] ◄──────────┴───────────────┘
          (Waits on A, B, C verified prerequisites; summarizes with D & E)
```

### Core Components

1. **`TaskGraph` & Dependency Resolver**:
   - Directed acyclic graph of `WorkerTaskSpec` nodes (`worker_id`, `role`, `priority`, `depends_on`, `retry_budget`, `target_resource`, `action`).
   - Rejects cyclic graphs upfront via topological validation (`Kahn's algorithm`).
   - Dispatches ready nodes concurrently as soon as all upstream `depends_on` prerequisites reach `Verified` state (downstream nodes halt cleanly as `Blocked` if an upstream prerequisite fails or becomes `Ambiguous`).
2. **Typed Worker Roles**:
   - `BrowserSession` — isolated `session_id` tab scope
   - `DesktopApp` — HWND-targeted UIA / background message worker
   - `FileProcessor` — atomic directory preparation, organization, and checksum verification
   - `Research` — read-only parallel information extraction across isolated browser tabs
   - `DownloadMonitor` — filesystem completion watcher (`.crdownload` / `.part` / byte-size stability)
   - `Verification` — cross-artifact assertion & summary synthesizer
   - `Terminal` — Job Object sandboxed command worker
3. **`ResourceLockManager` (Conflict Detection)**:
   - Fine-grained lock keys:
     - `BrowserScope(session_id)`
     - `BrowserTab(tab_id)`
     - `DesktopWindow(hwnd)`
     - `FilePath(canonical_path)`
     - `ExclusiveForegroundInput`
   - Guarantees two workers **never** type into or click the same window, tab, or file concurrently.
4. **Adaptive Resource Scheduler**:
   - Queries `HardwareProfile` & `LiveResourceSample` (`src/hardware.rs`).
   - Default browser/background concurrency: `4` workers (scalable to `8+` when RAM > 16 GiB and CPU/GPU headroom is clear).
   - Automatically throttles max active workers down (e.g., to `1–2` low-priority background workers) when free VRAM drops below `1.5 GiB`, CPU utilization exceeds `85%`, or a GPU-intensive creative/gaming workload is active.
5. **Independent Per-Worker Control & Virtual Cursors**:
   - Every worker owns a child `CancelToken`, independent `Pause`/`Resume` state, health heartbeat, and a distinct color-coded `VirtualCursorState` (`#2F6BFF` Cobalt, `#10B981` Emerald, `#F59E0B` Amber, `#EC4899` Magenta, `#06B6D4` Cyan, `#8B5CF6` Violet).
   - Pausing or cancelling `"worker-2"` (`"stop only the second task"`) aborts only that worker and any unstarted dependents while sibling workers continue at full speed.
