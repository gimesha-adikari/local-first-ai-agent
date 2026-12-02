# Stage 06-E measurements

`apps/desktop/src-tauri/src/live_voice/measure.rs` holds one ignored test,
`live_voice::measure::measure_voice_screen_turns`. It runs the app's own voice
session loop (`run_session`) with real PipeWire capture and playback, Whisper,
Kokoro, the screen model and text recogniser, and a loaded local Chat model.
Spoken questions are synthetic: `speak.py` renders each question of the 06-C2b
`asks.json` with the system's Flite voice, and the test plays the files into a
virtual microphone with `pw-play`. The screen is the headless GNOME session of
`docs/stage-06-c2b-measure`. There is no real microphone, portal, window or
user data, and no network.

What the window would do is done by the test: it marks the indicator, skips the
confirmation dialog and sets Include my screen on the session. The window's own
processes are therefore **not** in the memory figures.

Per session (dense screens, then sparse screens) the test makes one ordinary
turn, one screen turn for each question of the group, and one more ordinary
turn. It prints `TURN`, `CHAT`, `RESULT`, `SESSION`, `SAVED` and `MEMORY` lines.
Times are from the end of the speech, as the turn detector found it.

```bash
cargo test --release --locked -p local-first-ai-agent --features tauri/custom-protocol --no-run
export AGENT_MEASURE_VISION_PROFILE=<directory with profile.sqlite and profile.sqlite.models>
export AGENT_MEASURE_WHISPER=<ggml-base.bin>
export AGENT_MEASURE_CHAT_MODEL=<a local GGUF chat model>
export AGENT_MEASURE_KOKORO=<directory with the four Kokoro files>
docs/stage-06-e-measure/run.sh <test binary> <06-C2b evidence directory>
```

`run.sh` copies only the small `profile.sqlite` and bind-mounts the model files
read-only into a temporary profile inside a mount namespace, so the model
profiles are never written. The temporary profile is deleted at the end.
Needs `gnome-shell`, `pipewire`, `wireplumber`, `pw-loopback`, `pw-play`,
Python GObject bindings, Flite, Tesseract, and release builds of the speech,
Kokoro and vision helpers.
