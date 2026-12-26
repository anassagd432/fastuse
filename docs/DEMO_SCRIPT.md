# 30-Second Authentic Demo Script (`fastuse v0.2.0`)

Designed for GitHub README hero GIF/MP4 (16:9, 1080p60) and Instagram/X vertical crop (9:16).
**Strict authenticity rule:** record the real `fastuse` binary live. Never fabricate latency numbers — overlay only the numbers printed by that run or archived in `bench/results/`.

## Pre-Recording Checklist

- Enable `FASTUSE_RECORDABLE=1` ONLY for this demo so the overlay glow, Guide arrows, and ConfirmCard appear in screen capture (default stays hidden from screenshots).
- Use a throwaway test repo + dummy workspace; **never** display real secrets, tokens, or `~/.ssh/id_ed25519` contents (even when blocked).
- Silence notifications, close personal tabs, keep text large (`16–18 pt` editor, `125%` browser zoom).
- Capture split screen: Editor on left (center focus), Brave/Chrome partially behind on right, compact terminal strip at bottom.

---

## Beat-by-Beat Timeline (`0–30s`)

### `0–5s` — Hidden Browser Clicks (Zero Focus Steal)
- **Visual:** Hands visibly typing a sentence in the editor on the left while `fastuse` triggers 4 semantic clicks/fills inside a partially hidden Brave tab on the right. Only the FastUse toolbar badge pulses; the cursor never jumps and editor focus never drops.
- **On-screen caption:** `Zero focus steal. Logged-in browser. One native binary.`
- **Voiceover (optional):** *"Your real browser keeps running behind your editor — fastuse clicks through it without stealing focus."*

### `5–14s` — `fastuse live`: Guide Mode -> Barge-In -> Takeover Mode
- **Visual:** Run `fastuse live`. Speak *"Show me where to filter open bugs."* An animated Guide Mode arrow + target ring + callout pill highlight the Issues filter without stealing focus.
- At `~9s`, interrupt mid-sentence: *"Stop — take over and filter `label:bug`."* Overlay clears immediately (barge-in target `<150 ms`), voice stops, and `fastuse` switches to **Takeover Mode** to fill and submit the filter.
- **On-screen caption:** `Guide Mode -> barge-in -> Takeover Mode`
- **Voiceover:** *"Point with Guide Mode, interrupt mid-sentence, and hand off to Takeover instantly."*

### `14–22s` — Safeguard Approval Card + Native Seatbelt Isolation
- **Visual:** Trigger a risky shell command (`cat ~/.ssh/id_ed25519`) and a safe command (`ls && echo ok`).
  1. Non-activating **Safeguard ConfirmCard** slides in top-right (showing risk badge, redacted preview, `Approve` / `Deny`). Show `OVERWRITE` / `TAINTED` note only when actually triggered.
  2. In Seatbelt (`sandbox-exec`), `cat ~/.ssh/id_ed25519` fails live with `Operation not permitted` (zero Docker/VM overhead).
  3. Safe workspace command succeeds and logs a redacted entry.
- **On-screen caption:** `Approval cards + native Seatbelt (zero Docker)`
- **Voiceover:** *"Risky actions stop for approval. Native Seatbelt blocks credentials before a single byte leaks."*

### `22–28s` — Self-Contained HTML Trace Replay + Honest Track A M1 Numbers
- **Visual:** Open the exported `trace.html` (`fastuse trace <task_id> --out trace.html`) showing step-by-step CSS replay, redacted args, `PASS`/denial badges, and SHA-256 integrity checksum. Cut to a clean dark benchmark card:
  - Header: `Track A · Local Fixtures · Apple M1 Air (8 GB RAM, macOS 27.4)`
  - Show baseline archived in `bench/results/v0.1.2-m1-arm64.json`: `v0.1.2` binary `3.2 MB` (`3,217,088 B`).
  - Fill post-M7 `v0.2.0` rows **only** from `bench/results/v0.2.0-m1-arm64.json` (hidden-tab click, AX read/diff, Seatbelt startup, barge-in stop, Guide draw/dismiss, binary size, idle RSS).
  - Footnote: `Track B (live cloud APIs) reported separately.`
- **On-screen caption:** `Redacted offline trace · Honest M1 benchmarks`
- **Voiceover:** *"Every run exports a redacted offline trace — verified on an 8 GB M1 Air."*

### `28–30s` — One-Line Install + MIT Badge
- **Visual:** Crisp end card with:
  ```bash
  curl -fsSL https://raw.githubusercontent.com/anassagd432/fastuse/main/install.sh | bash
  ```
  - Windows pill underneath: `irm https://github.com/anassagd432/fastuse/releases/latest/download/install.ps1 | iex`
  - Badges: `MIT License` · `Rust` · `Zero Docker` · `github.com/anassagd432/fastuse`
- **Voiceover:** *"MIT licensed. One line to install."*
