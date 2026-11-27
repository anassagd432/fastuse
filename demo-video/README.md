# Fastuse — for people who build by prompting

25-second, 60fps launch film: FastuseVertical (1080x1920) and
FastuseLandscape (1920x1080). The viewer gives an AI assistant ordinary-language
tasks, keeps creating, and sees Fastuse carry out actions in desktop apps and
their existing browser. No manual coding, JSON, or terminal instructions appear.

The five beats are: a task that takes over your mouse; Fastuse working while you
keep prompting; your logged-in browser; less waiting between actions; asking your
assistant to help install Fastuse. Assistant conversations and app interfaces
are illustrative simulations, not recordings of executed tasks or guaranteed
one-prompt installation. Fastuse provides computer/browser control to the AI
assistant; it is not itself an AI app builder.

The two speed comparisons remain narrowly labeled: finding open apps (437ms vs
0.9ms, approximately 485x), and set + click + observe (~66ms). They are documented
Windows 11 persistent-session benchmarks versus cua-driver 0.37.0, not claims
about total app building speed. Source facts remain in the repository README,
skills/fastuse/SKILL.md, and src/server.rs.

Narration: ElevenLabs Charlie / Eleven v4, rewritten for prompt builders.
The current take fits all five beats at natural speed. Quiet pauses are trimmed;
music ducks beneath speech. No added synthetic click/whoosh effects.

Commands:

```sh
npm ci
npm run voice
npm run audio
npm run typecheck
npm run check:layouts
npm run build
```

Voice generation uses the existing ELEVENLABS_API_KEY environment configuration;
no secret is stored in this project. A matching cached take avoids another API
request; python generate_voice.py --force requests a new take and uses credits.
Standalone voice: public/audio/voiceover.mp3. Mix: public/audio/launch_mix.wav.
Script and provider alignment: narration-script.txt and public/audio/narration/.

Outputs: out/fastuse_reel.mp4 and out/fastuse_landscape.mp4, H.264 BT.709,
yuv420p, AAC stereo. Inter and JetBrains Mono and their licenses are bundled.
Older exports under out/ are historical; use the prompt-builders exports for
this revised audience positioning.
