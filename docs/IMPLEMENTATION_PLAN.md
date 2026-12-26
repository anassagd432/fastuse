# FastUse implementation plan

The primary acceptance test is a browser task in an inactive FastUse tab while the user continues working elsewhere. The task must preserve foreground focus and personal tabs, display activity in the browser, and finish without displaying a desktop overlay. The desktop acceptance test distinguishes accessibility reads, background actions, and physical input.

## 1. Background execution

| Work | Implementation | Acceptance |
|---|---|---|
| 1, 2, 5, 10. Activity indicators | Tie the desktop frame to real foreground input. Keep browser progress in the badge and popup. Keep reads passive. Release the frame after input completes. | Observe a browser batch, desktop read, background action, and foreground action independently. Exercise failed and cancelled requests. |
| 3, 4, 13. Browser waits | Remove unconditional inter-step delays. Observe DOM changes for pending selectors and use tab events for navigation. Preserve explicit waits and bounded deadlines. | Run dynamic input, navigation, timeout, and four-click fixtures on a hidden tab. Compare latency and correctness. |
| 6, 7, 16, 17. Tab ownership | Authorize owned or explicitly shared tabs. Partition work by task scope. Reject unexpected focus requests. Serialize work on a given scope and allow independent scopes to overlap. | Open two scopes while a personal tab is active. Verify both jobs stay in scope and explicit sharing can be revoked. |
| 8, 29. Timing | Measure request arrival, bridge readiness, first action, and completion separately. Record durations without capturing prompts or page contents. | Compare warm and disconnected runs and expose p50 and p95 in a local report. |
| 9, 21, 22. User control | Cancel at step boundaries and wake pending waits. Report phase changes and let user input take priority during foreground actions. | Pause mid-batch and during a selector wait. Check no later step runs. Measure cancellation and overlay dismissal. |

## 2. Execution and startup

| Work | Implementation | Acceptance |
|---|---|---|
| 11, 20, 26. Progressive planning | Prefer a small first batch once intent is clear. Use deterministic routing for explicitly selected modes or saved workflows. Expand batches when the remaining operation is known. Integrate time-to-first-action hooks in the runner. | Time from request submission through the first injected action for both the local runner and any client with instrumentation. |
| 12. Bridge readiness | Maintain a connected host while the extension is running and expose reconnect state. Invalidate stale endpoints and retain a bounded launch path. | Compare warm, cold, and stale endpoint cases without duplicate execution. |
| 14, 15, 18. UI state | Keep semantic diffs compact and invalidate references on navigation or window changes. Profile tree construction before adding backend-specific incremental updates. | Compare bytes returned and backend read time on large UIs. Exercise stale tokens and changed targets. |
| 19, 27, 30. Reusable workflows | Extend saved playbooks with verified recording, stable selectors, and safe recovery for lookup failures. Never replay a completed action on an ambiguous result. | Record and replay against a harmless fixture with a changed layout. Verify order and exactly-once side effects. |
| 28. Cross-app coordination | Use explicit browser and desktop stages with state passed between stages. Stop on unclear or failed transitions. | Transfer fixture data between a browser tab and a desktop window and verify the destination. |

## 3. Optional interaction modes

| Work | Implementation | Acceptance |
|---|---|---|
| 23, 25. Visual fallback and annotations | Build on opt-in screenshots and the existing cursor. Add scoped target annotations with automatic cleanup. | Exercise an inaccessible control and verify that visual capture and annotations remain scoped. |
| 24. Voice | Accept text from an explicitly selected transcription provider using a push-to-talk session with clear listening state. Feed the transcript into the existing runner. | Test microphone cancellation, transcript correction, and action confirmation on a harmless task. |

## Benchmark and release gates

Use the local Brave fixture and Windows test application from the original audit as the initial baseline. Record the browser visibility state, counts completed, focus changes, and p50 and p95 durations. Initial goals are under 150 ms for four simple hidden-tab clicks, under 500 ms for desktop frame dismissal, and no focus changes during background browser runs. For a baseline comparison against another desktop agent, run the same tasks on the same machine and compare completion rate, time to first useful action, total task time, and interruptions. MCP transport timings alone cannot establish that comparison.

Stage changes behind their normal entry points and test the packaged browser extension with the matching native binary before updating the installed copy. Prioritize ownership and input visibility before enabling more concurrency.

## Current implementation checkpoints

| Delivered in this pass | Verification |
|---|---|
| Foreground-only desktop frame and passive reads | Overlay regression exercises background cursor motion and foreground frame release. |
| Background browser group and explicit per-tab sharing | Disposable Brave profile exercises personal-tab rejection and scope isolation. |
| Concurrent named browser sessions | Regression runs independent new-tab batches over separate MCP clients. |
| Event-based browser waits | Regression fills an input added after an asynchronous page update. A separate hidden Brave run measured a 12.2 ms median for four clicks and the resulting observation over ten batches. |
| Browser takeover and scoped activity | Regression activates a running tab during a wait and verifies that the batch is cancelled. |
| Startup measurements and shorter planning instructions | MCP results expose service time, browser requests can report bridge and dispatch durations, and the runner records model setup and first action dispatch. The browser popup shows median and p95 for the last 50 successful batches. |
| Opt-in browser annotations and safer stale references | A browser call can enable its in-page cursor. A stale token requires a fresh observation before use. |
| Desktop takeover, cancellation & fast frame dismissal | Regression exercises MCP `notifications/cancelled` mid-wait (1.4 ms) and foreground window focus takeover (`dismissal_ms` 1.85–15.66 ms, under 500 ms). |
| Step-level progress streaming | Native host and MCP emit live `notifications/progress` frames and popup displays active step/phase. |
| Privacy-safe metrics & combined performance dashboard | `fastuse report` and `fastuse dashboard` compute p50/p95 across browser (warm vs stale/cold) and desktop without storing prompts or page contents. |
| Windows incremental UIA & stale window-title tokens | Profiled 200+ control WinForms fixture: full `uia_build` 709.3 ms vs incremental 0.00 ms, plus `StructureChanged` refresh and stale-title rejection. |
| Verified workflow recording & exactly-once guard | Recorded and replayed workflow across changed HTML layout (`data-testid` fallback) and verified ambiguous post-dispatch steps are never replayed. |
| Explicit cross-app coordination | `coordinate` transfers extracted browser state into desktop fixture input and stops on unclear destination transitions. |
| Progressive & concurrent runner routing | `runner` warms bridge/windows in parallel with model resolution, routes `--mode` and `workflow:`/`macro:` deterministically, and records `first_action_injected_ms`. |
| Push-to-talk voice mode | `fastuse voice` enforces explicit STT provider selection, clear listening banner/state, mic cancellation, transcript correction, and user confirmation before execution. |
| Scoped visual fallback & automatic annotation cleanup | Opt-in `screenshot` supports background `<canvas>` capture without leaking personal tabs; browser/desktop annotations clean up automatically on exit/cancel. |

All planned capabilities have been implemented and verified against local fixtures (`cargo test` 39/39, `fake_browser.py`, staged `background_regression.py` with Edge, `desktop_regression.py`, and CLI voice/bridge checks). Direct external baseline timing and end-to-end runner timing with a live model still require separate runs.
