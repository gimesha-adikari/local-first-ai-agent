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
