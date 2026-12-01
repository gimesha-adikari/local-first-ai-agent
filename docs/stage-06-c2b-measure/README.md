# Stage 06-C2b measurements

The harness is `apps/desktop/src-tauri/src/capture/measure.rs`, six ignored
tests that use the app's screen monitor, engine watch, model helper and text
recogniser. The portal and the window's IPC are not exercised: `controller.py`
takes the portal's place with a Mutter ScreenCast in a headless GNOME session,
and the tests call the engine the way `live_session_open` and `screen_ask` do.

Needs `gnome-shell`, `pipewire`, `wireplumber`, Python GObject bindings,
Tesseract, a release build of `agent-vision-worker`, and a profile directory
with the screen vision model installed (the ignored `vision_download` test
creates one).

```bash
cargo build --release --locked -p agent-vision-worker
cargo test --release --locked -p local-first-ai-agent --features tauri/custom-protocol --no-run
docs/stage-06-c2b-measure/run.sh <test binary> <evidence directory> <profile directory> <part>
```

The evidence directory holds `screens/*.ppm` (synthetic 1920×1080 pictures)
and `asks.json`, a list of `{"group", "screen", "question"}`. Its first entry is
the screen and question the revocation, idle and cancellation parts use.
`<part>` is `ready`, `revocation`, `idle`, `asks`, `cancel` or `memory`.
`ready` checks that the stream is reported running and needs no model, so an
empty profile directory will do. For `memory`,
set `AGENT_MEASURE_CHAT_MODEL` to a local chat model.

`run.sh` removes the network namespace and starts the session in a new
directory under `/tmp`. A session service can recreate an empty
`agent-06c2b-screen.*` directory after it is removed.
