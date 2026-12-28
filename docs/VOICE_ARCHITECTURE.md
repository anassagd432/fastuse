# FastUse Realtime Voice & Multilingual Conversation Architecture

FastUse provides low-latency, interruptible voice interaction across two complementary modes:
1. **`fastuse live` (`realtime` feature)**: Full-duplex streaming voice + adaptive semantic delta companion with Guide Mode and Takeover Mode, `< 150 ms` total barge-in (`< 15 ms` audio stop), and cloud/local provider routing.
2. **`fastuse voice`**: Push-to-talk capture with explicit STT provider selection (`whisper-cpp` local CUDA, `openai`, `gemini`, or fixed-argv custom command), live listening banner, transcript editing, and confirmation.

---

## 1. Independent Execution Paths (Zero Blocking)

Microphone capture, VAD/barge-in, playback, model streaming, and tool execution run on decoupled non-blocking paths so tool execution never stalls audio or delays interruption:

```text
[Mic Hardware: winmm triple-buffer / macOS AudioQueue]
       │  20 ms PCM16 frames (lock-free SPSC PcmRing, <= 128 KB)
       ▼
[Local Energy + ZCR VAD] ──(SpeechStart while playing)──► [TurnEpoch::barge_in < 150 ms]
       │                                                     ├── 1. waveOutReset / AudioQueueReset (< 15 ms)
       │                                                     ├── 2. Advance epoch + cancel child CancelToken
       │                                                     │      (marks in-flight mutating tools AMBIGUOUS)
       │                                                     ├── 3. Clear Guide cues (< 30 ms, keeps ConfirmCard)
       │                                                     └── 4. Truncate/cancel provider response (< 50 ms)
       ▼
[Multilingual Intent & Steering Router (EN / FR / AR / Moroccan Darija)]
       ├── Fast local steering / Layer-1 intent (< 30 ms, immediate ack + execution)
       └── Streaming WebSocket / Local STT+LLM turn + Adaptive AX/DOM Delta Stream (0 tokens when idle)
```

---

## 2. Windows Native Audio & Zero-Key Local TTS (`src/realtime/audio.rs`)

- **Triple-Buffered `winmm` Duplex Engine (`WinWaveAudioDuplex`)**:
  - Uses 3 rotating `20 ms` `WAVEHDR` input buffers on `waveInOpen` pushing into a lock-free `128 KB` `PcmRing` (`<= 256 KB` combined capture + playback ring budget).
  - Uses rotating `20 ms` output buffers on `waveOutOpen` pulling from the playback `PcmRing`.
  - Barge-in invokes `waveOutReset(hwo)` immediately flushing hardware playback in `< 15 ms` and tracking exact `played_ms` for provider transcript truncation.
- **Local Acoustic Echo & Noise Suppression**:
  - Adaptive noise-floor estimator updates strictly during non-voiced frames (`alpha = 0.12` downward, `0.02` upward) paired with zero-crossing-rate (`0.005..=0.45`) speech-band gating to reject DC hum and fan hiss.
  - Playback-active ducking offset raises the VAD threshold while output audio is playing so speaker bleed does not self-trigger false barge-ins while still catching human interruption within `120 ms` (6 frames).
- **Killable Zero-Injection Windows SAPI TTS (`LocalTts`)**:
  - Passes text exclusively via a private `O_EXCL` temp file path in an environment variable (`FASTUSE_TTS_FILE`) to a fixed-argv `System.Speech.Synthesis.SpeechSynthesizer` child process — **zero shell/PowerShell string interpolation** — killable immediately on barge-in.

---

## 3. Multilingual & Code-Switched Understanding (EN · FR · AR · Moroccan Darija)

FastUse supports single-language and mixed code-switched commands natively across English, French, Modern Standard Arabic, and Moroccan Darija (both Arabic script and Latin/Arabizi transliteration `3`/`7`/`9`/`kh`/`gh`/`ch`):

| Intent Category | Supported Multilingual Examples |
|---|---|
| **Open / Switch App** | `"Open Brave"`, `"Ouvre Notepad"`, `"افتح بريف"`, `"Fteh Brave"`, `"7el Calculator"` |
| **Window Disambiguation** | `"No, the other window"`, `"Non, l'autre fenêtre"`, `"La, lwindow lakhor"`, `"نافذة أخرى"` |
| **Tab Navigation** | `"Go to the first tab"`, `"Premier onglet"`, `"Mchi l first tab"`, `"Sir l tab lwl"`, `"التبويب الأول"` |
| **History Navigation** | `"Go back"`, `"Retour"`, `"Précédent"`, `"Rj3 loor"`, `"ارجع للوراء"` |
| **Spatial Scrolling** | `"Scroll the left side"`, `"Défile la liste à gauche"`, `"Scroll ltaht f sidebar on the left"`, `"هبط القائمة على اليسار"` |
| **Mid-Workflow Correction** | `"Actually download the last three"`, `"Finalement télécharge les trois derniers"`, `"Blati, telechargi lkhrin tlata"` |
| **Background Coexistence** | `"Keep doing that while I work"`, `"Continue pendant que je travaille"`, `"Kmmel hadchi b7al hakka"` |
| **Selective Task Control** | `"Stop only the second task"`, `"Arrête seulement la deuxième tâche"`, `"Hbes ghir task tania"` |
| **Split Task Control** | `"Continue the research but pause the downloads"`, `"Kmmel research walakin w9ef downloads"` |
| **Immediate Abort / Hold** | `"Wait, don't send it"`, `"Attends, n'envoie pas"`, `"Blati matssiftch"`, `"انتظر لا ترسل"` |

### Mid-Workflow Correction Without Full Restart
When the operator issues a parameter or scope correction (`"No, the other window"`, `"Actually download the last three"`, `"Continue the research but pause the downloads"`, `"Wait, don't send it"`):
1. `IntentRouter` classifies the utterance as a **Live Steering Delta** rather than a destructive full reset.
2. Unrelated workers (e.g., `ResearchWorker`) keep running uninterrupted.
3. Affected pending/in-flight steps receive a targeted `TaskControl::redirect(delta)` or per-worker `pause`/`stop` before irreversible submission occurs.
