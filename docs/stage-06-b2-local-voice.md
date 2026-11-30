# Stage 06-B2 local voice

In Chat, open **Voice conversation**, select a microphone and a mode, then
press **Start** and confirm. The focused main window shows the microphone
indicator before capture begins. Rust reuses the caption visibility and
heartbeat checks, including X11 occlusion validation, and supervises a
Stage 06-A Audio lease. The session ends on Stop, indicator loss, suspend,
source loss, failure, two minutes of listening without speech, or the
ten-minute lease deadline. Starting again requires a new confirmation.

Fixed-frame RMS voice activity detection runs at 48 kHz mono. The defaults
are 20 ms frames, RMS 350 in signed 16-bit PCM units, a 60 ms onset, 180 ms
minimum voiced audio, 240 ms of pre-roll, 600 ms of ending silence and a 15 s
recording cap. The detector is project code under Apache-2.0. It uses the
existing dependency tree and runs without a VAD model.

Each accepted turn reserves the engine operation gate and the voice-inference
slot through Whisper, local Chat generation, Kokoro synthesis, playback and
the final SQLite write. Both reservations release between turns. A busy gate
ends the session with a visible message. The Chat path uses the loaded local GGUF, the conversation's instructions and context,
and a 256-token response cap. An empty Chat gets a conversation on its first
recognized turn. Kokoro processes complete sentences while text streams and
begins playback with the first synthesized sentence. Audio stays in bounded
native buffers. Chat saves the transcript and reply. The session receipt
stays in memory and contains the mode, user-gesture start reason, typed
terminal reason, counts, elapsed time and on-device processing metadata.

Speakers mode skips microphone PCM reads while a turn is running. Use
**Interrupt** or **Alt+Shift+I** in the focused window. Headphones mode also
accepts a spoken interruption during playback and keeps that speech for the
next turn. Interrupt cancels decoding and synthesis, flushes playback and
saves the text received so far as interrupted. There is no echo cancellation.
Kokoro output uses an English voice.

## Verification

The release-profile fixture ran on the six-core i5-8500 under normal GNOME
Wayland desktop load (one-minute load average 1.95, CPU governor
`powersave`). It fed synthesized speech into a virtual PipeWire
microphone and measured the separate virtual playback monitor.

| Turn | End of speech → transcript | → first LLM token | → first output PCM | Interrupt → monitor silence |
| --- | ---: | ---: | ---: | ---: |
| Short reply, completed | 1.77 s | 2.13 s | 5.89 s | |
| Longer reply, Speakers button | 1.88 s | 2.51 s | 14.14 s | 101 ms |
| Longer reply, Headphones speech | 1.78 s | 2.39 s | 13.93 s | 117 ms |

These are individual turns. End of speech is estimated from the detector's
last voiced frame. The output and silence figures use 20 ms monitor windows.
Both interrupted replies saved their partial text and recorded cancelled
decodes. The headphone utterance started the next turn. The fixture also
checked gate contention, the missing-Kokoro message and terminal revocation.

The fixture used Whisper Base, LFM2.5-1.2B-Instruct Q4_K_M and four existing
Kokoro runtime files whose sizes and SHA-256 hashes match the pinned
manifest. The full Kokoro archive preparation and first-use cost were
outside this run. Physical microphones, acoustic echo and real-room
behavior remain unmeasured.

## Voice inference threads (06-B2d)

Local voice turns evaluate the prompt on four threads and decode tokens on
two. Typed Chat keeps the loaded model's CPU thread setting for both, and
Kokoro stays at four threads. The voice values are fixed, so they apply
whatever that setting is.

The values come from the 06-B2c contention experiment on the i5-8500 with
LFM2.5-1.2B Q4_K_M. In its headless runs (medians, n=3), going from
four/four to four/two prompt/decode threads beside Kokoro changed Kokoro's
real-time factor from 1.47 to 1.18 and decoding during speech from 6.0 to
21.0 tokens/s. The first token of a 1078-token prompt took 6.65 s and
6.67 s. In the real app, with the opening cut disabled, median first audio of
a long reply was 14.53 s (n=9) before and 12.62 s (n=4) with the split.
Silences remained. These are small samples from one CPU and one model.

A real-model check of the implemented path without Kokoro (1011-token prompt,
128 output tokens, four alternating runs) read CPU time over wall time. It was
3.8–4.0 during prompt evaluation in both configurations, and during decoding
3.4–3.9 for typed Chat against 1.99 for voice. Median decoding alone was
about 28 tokens/s against 23, so the split decodes more slowly until
synthesis starts. The real-app voice fixture was not rerun on this change.
