# Stage 06-B1b hybrid cloud voice, desktop

The settings, key entry, grant dialog, controls, indicator and Tauri commands
for the [06-B1a](stage-06-b1a-cloud-voice.md) backend. As there, no provider
account, key or network call to any provider was used, so **compatibility with a
real provider is unverified**. `wire.rs`, the socket transport and the policy
are unchanged. No fault was found in the 06-B1a engine session.

## Parts

| Part | Where |
| --- | --- |
| Saved settings | `engine::live::cloud` (`config.rs`), storage table `cloud_voice_settings` (schema 21) |
| Commands, consent, run state | `apps/desktop/src-tauri/src/cloud_voice/commands.rs` |
| Audio bridge | `apps/desktop/src-tauri/src/cloud_voice.rs` |
| Window | `apps/desktop/src/CloudVoice.tsx`, `cloud-voice.ts`, Settings, App |

A database upgraded to schema 21 cannot be opened by an earlier build.

## Settings and key

Cloud voice is off in a new profile and is a category in Settings (Linux only,
as local voice). Settings are the server address, a model identifier typed
freely, the retention the person declares, speakers or headphones, and a session
length (default 10 minutes, at most 30). The engine validates them and writes
every message. Turning it on adds a **Cloud voice** button to Chat. Saving
settings discards any pending approval.

The key is typed into the application's masked native dialog, not into the
window, and goes to the system keyring bound to the server's origin. It never
enters the webview or application IPC (Blueprint INV-10, D-037, D-048). The
window learns only whether a key exists, and can ask to delete it. This replaces
the password field in the stage brief, by the person's decision.

## Commands

Thirteen commands, all in the `main` capability only; each also checks that the
calling window is `main`.

| Command | Does |
| --- | --- |
| `cloud_voice_settings`, `cloud_voice_settings_save` | read and save the non-secret settings |
| `cloud_voice_key_status`, `_enter`, `_delete` | key present or absent; native entry; delete |
| `cloud_voice_propose`, `_discard` | the engine's disclosure for the saved settings; drop it |
| `cloud_voice_approve` | native question; only its answer makes the gesture |
| `cloud_voice_start` | uses the approval once, within 30 s, and starts |
| `cloud_voice_update` | the window reports its indicator and receives status |
| `cloud_voice_control` | stop or interrupt |
| `cloud_voice_renew` | native question, then renewal |
| `cloud_voice_receipts` | metadata of past sessions in this run |

## Consent

1. **Review and start…** asks for a proposal. The dialog shows the engine
   disclosure as written: destination, data, model, retention notice and time
   limits. Cancel and Start are the only ways out.
2. Start asks the system question with the same text. A click in the webview
   cannot create the gesture.
3. The approval is held for one start. A closed panel discards it.

Nothing starts at launch, and nothing resumes after a restart or revocation.

## Indicator and revocation

The window's **Cloud voice** indicator is a warning-coloured pill that says
whether audio is being sent and to which host. Every 50 ms the window reports
whether it is visible (document visibility, geometry and hit testing). The host
renews the heartbeat only while the main window is also focused, visible and not
covered (X11). The session is revoked if the indicator does not appear within
2 s, if reports stop, or if any of those checks fail. The microphone is opened
only after the indicator is confirmed and the server has accepted the session.
A modal dialog over the indicator, including Settings and the provider key
dialog, therefore ends the session.

While the renewal question is open the microphone is not read, and loss of focus
or an X11 cover caused by the question is tolerated. A hidden or closed window,
or a stale indicator, still revokes. After the answer the window has 2.2 s to
take focus back.

## Exclusions

While a cloud session runs, local voice, dictation, Live captions and
Interpreter are refused with "A cloud voice session is using the microphone.
Stop it first.", and the local voice panel shows that reason. Screen questions,
screen-model preload and screen watching give way as for a local voice turn.
Starting cloud voice is refused while local voice or another capture holds the
microphone. Neither mode ever falls back to the other.

## What is kept

- Replies are held in memory (at most 32 KiB), shown while the session runs and
  cleared when it ends. They are **not saved to Chat**, unlike local voice,
  which saves the transcript and reply. There is no transcript of the person's
  speech. This was the person's decision.
- Audio is never written.
- Receipts stay in memory (the latest 32).
- Only the non-secret settings are stored. The key is in the system keyring.

## Verification

Run on Linux, release profile, offline, with synthetic audio. No real
microphone, provider, account or key was used.

| Check | Result |
| --- | --- |
| `cargo test --workspace` | passed; no failure |
| `agent-core` | 99 passed |
| `engine` | library 341 passed, 15 ignored; release test 3; translation contract 1; doctests 3 |
| `storage` | 75 passed |
| Desktop crate | 109 passed, 41 ignored |
| `inference` | 12 passed, 21 ignored |
| `agent-tools` | 39 passed, 15 ignored |
| `agent-vision-worker` | 27 passed, 1 ignored |
| Clippy, warnings denied, workspace, all targets | clean |
| `cargo fmt --all --check` | clean |
| Frontend `npm test`, `typecheck`, `build` | 150 passed; clean |

The workspace run was made before the two fixtures below were added. After them
the desktop tests, Clippy, formatting, frontend tests and type check were run
again.

### Headless fixtures

Both are ignored tests, run under
[`session.sh`](stage-06-b1b-measure/session.sh): a headless GNOME Shell, a
private PipeWire graph with hardware disabled and only virtual routes, and no
network.

```sh
(cd apps/desktop && npm run build)
cargo test -p local-first-ai-agent --release --locked --features tauri/custom-protocol --no-run
unshare --user --map-root-user --net docs/stage-06-b1b-measure/session.sh <test binary> --ignored --exact <test> --nocapture
```

**`cloud_voice::tests::pipewire_graph::cloud_voice_pipewire_fixture`** runs the
bridge's loop with the real PipeWire capture and playback and a scripted session
in place of the engine's. It makes the same calls as `cloud_voice::run`, which
needs an engine session. It passed three runs in a row.

| Behaviour | Observed (range of three runs) |
| --- | --- |
| Indicator never shown | revoked after 2.00 to 2.01 s; no capture stream, nothing sent |
| Before the session listens | no capture stream |
| Capture | first samples 14 to 18 ms after listening; 48128 samples per second of tone |
| Paused, or not listening | nothing sent; a pause keeps the stream |
| Playback of a 1 s reply | heard for 1.02 to 1.04 s on the output monitor; reported drained after 1.03 s |
| Interruption | last audible 68 to 70 ms after it; output stream closed; session continues |
| Indicator marks stop during capture and playback | revoked, bridge ended after 184 to 199 ms; last audible after 275 ms; no stream left |

The audible times include the virtual loopback and the recorder's buffering.

**`desktop_acceptance::cloud_voice_ipc_desktop_fixture`** runs the packaged
window. One passing run:

- All 13 commands answered the `main` window; those needing an approval, a
  session or a saved setting refused.
- `panel`, `captions`, `interpreter` and an unlisted window were refused all 13
  by the access control list.
- Settings showed the engine's message for an `http` address and saved a `wss`
  one. Chat showed Cloud voice only afterwards.
- The disclosure was shown and Cancel closed it.
- While the system question was open for 2 s the page ran 40 timer ticks and 39
  command calls returned, so a renewal question does not by itself stall the
  indicator reports. Refusing it started nothing.
- Accepting it opened a session that ended with "Secure storage is unavailable,
  so no key can be read." and a receipt: not connected, nothing sent.

## Not verified

- Any real provider, account or key, and so every wire name and field, the turn
  protocol, real latency and cost.
- A connected session in the app: the on-screen indicator, Interrupt, Renew,
  Stop, reply text, remaining time and revocation by focus, visibility or cover
  are covered only by unit and component tests.
- The renewal question during a live session, including taking focus back
  after it. The fixture checked the start question.
- Real microphones and speakers, echo with speakers or headphones, sleep, and
  device removal on real hardware.
- A real OS keyring, and typing a key into the native dialog for this server.
- X11. Both fixtures ran on headless Wayland.
- The other ignored tests, and a Debian package.
- How any of it looks: no screenshot was taken.
