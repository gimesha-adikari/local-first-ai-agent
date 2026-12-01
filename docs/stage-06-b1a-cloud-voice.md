# Stage 06-B1a hybrid cloud voice, backend

Implements Blueprint decision D-073 behind the
[06-A](stage-06-a-live-sessions.md) lease: a typed live session that streams
microphone audio to an OpenAI-compatible realtime server the person chose. This
stage is backend only and is accepted against a mock provider. No provider
account, key or network call was used, so **compatibility with any real
provider is unverified**. Settings, key entry, the grant dialog and Tauri
commands are 06-B1b.

Local voice ([06-B2](stage-06-b2-local-voice.md)) is unchanged. Neither mode
ever falls back to the other.

## Parts

| Part | Where | Role |
| --- | --- | --- |
| Session | `engine::live::cloud` | consent, lease, turn state, interruption, queues, receipts |
| Wire mapping | `engine/src/live/cloud/wire.rs` | the only file that knows provider event names; **unverified against the live provider** |
| Socket | `engine/src/network/socket.rs`, `frame.rs` | the policy-checked WebSocket, inside the network boundary |
| Policy | `engine::policy` | the one rule that lets audio be shared |
| Audio bridge | `apps/desktop/src-tauri/src/cloud_voice.rs` | connects the 06-B2 PipeWire capture and playback to a session |

## Consent and authority

1. `propose_cloud_voice` validates the settings and returns a disclosure: the
   destination, the data (raw microphone audio), the retention notice, the model
   id and the time limits.
2. The host shows it. Only after the person accepts, `approve(UserGesture)`
   turns that proposal into a grant. A grant is bound to the proposal, is used
   once and lasts one session.
3. `open_cloud_voice(grant, ..)` registers the destination, takes a 06-A
   microphone lease and mints a process grant and a share grant for one socket
   operation.

The policy admits a cloud voice operation only if its capability is
`core.cloud-voice/1`, its purpose `cloud-voice`, its labels **exactly** the
microphone's (`audio-mic`, `audio-others`), its destination the registered cloud
voice destination over TLS, and its retention declared. Screen, camera or any
other label refuses it. Every other capability still cannot share audio, and
nothing else can use the destination or open a socket.

The server's retention must be declared (as for 03-C providers); `unknown` is
refused. The app cannot verify the declaration and the notice says so.

## Time limits

A session defaults to 10 minutes. The person may choose up to 30. Only another
gesture renews, for at most 30 minutes from that gesture and never past 60
minutes from the start. Expired and ended sessions never renew. The session also
ends after 2 minutes without speech, as local voice does.

## Transport

`wss` only. There is no plaintext code path in any build, including tests; the
one socket test uses TLS on loopback, and loopback destinations are admitted only
under `cfg(test)`. A release-configuration integration test checks that `ws://`
and loopback are refused.

The host must resolve only to public addresses. No proxy, redirect, retry,
reconnect, extension or compression. The WebSocket client is project code (client
subset of RFC 6455, text messages only) over the transport's existing resolver,
address checks and rustls configuration. A library would have added a dependency
tree and still needed a wrapper to order every write against revocation. The only
manifest additions are `ring` and `base64`, both already in the lockfile.

The sharing grant is consumed before the upgrade request's first byte. Every
later data, ping and pong frame is written under the same lock as revocation.
The closing frame carries only the normal status code. It is tried once, without
waiting, when a session ends normally, after the grants have ended; a revoked
session is dropped without it.

| Bound | Value |
| --- | --- |
| Resolve / connect / TLS / upgrade reply | 5 / 10 / 10 / 10 s |
| `session.created` after the upgrade | 10 s |
| One write | 10 s |
| Ping / silence from the server | 15 / 45 s |
| Message in either direction | 1 MiB |
| One text delta | 64 KiB |
| Microphone queue | 50 chunks of at most 100 ms; a full queue drops the chunk and counts a gap |
| Output queue | 32 events; the reader waits, so TCP pushes back; 30 s without room ends the session |

## Audio, turns and interruption

48 kHz mono capture is low-passed and halved to 24 kHz PCM16. The provider
detects the end of a turn. Replies arrive as 24 kHz PCM16 and text.

The 06-B2 `VoiceActivity` and `TurnDetector` decide when the microphone is sent:

- **Speakers**: nothing is sent while a reply is pending or playing. The
  provider's input buffer is cleared when listening resumes.
- **Headphones**: audio is also sent during playback, and detected speech
  interrupts.

An interruption (speech or button) sends the cancel event, drops queued reply
audio, has the host stop playback at once and discards later pieces of that
reply. The receipt records the audio received but not played. The provider is
not told where playback stopped.

The session accepts no audio until the host confirms its cloud indicator is
shown. The status carries a distinct cloud processing state.

## Credentials

The key is read from OS secure storage by the boundary when a session opens,
bound to this server's origin, placed in the upgrade request and dropped. It is
zeroed on drop and appears in no log, receipt or error. A missing or locked key
ends the session before any connection with a fixed message. TLS library buffers
are outside this zeroing.

## Trust model

Everything the server sends is untrusted data. Its text is shown, never
interpreted; no event can change a setting, grant, destination or limit. Unknown
event types are ignored and counted. A malformed or oversized message ends the
session. Error messages are the application's own fixed strings; server text
never enters them. Audio is held in native memory for the session and is never
written. What the provider does with received audio is outside the app's control.

## Failure behaviour

| Event | Result |
| --- | --- |
| No or locked key, refused address, DNS, TLS, timeout, HTTP 401/403/429 | ends with that error; receipt written |
| Provider error event (including rate limit) | ends with that error; a "no active response" reply to a cancel is ignored |
| Server close frame | ends as provider closed |
| Connection lost without a close frame | ends as disconnected |
| Malformed or oversized message | ends with a protocol error |
| Stop, cap, idle | microphone stops, a close frame is attempted without waiting, socket dropped |
| Revocation, host asleep, source lost | microphone stops, socket dropped, nothing more written |
| Consumer stops taking events | ends after 30 s |

No path reconnects or starts a local session.

## Receipts

Kept in memory (the latest 32), from system records only, one for every granted
open including refused and failed ones: destination host and port, model id,
start and stop reason, error kind, duration, whether it connected, transport
state (unsent, sent, unknown), message and byte counts in each direction, audio
milliseconds sent, received and not played, turns, interruptions, gaps, ignored
events, renewals, data labels, grant ids, local retention and declared provider
retention. No audio, text or key material.

A renewal or an interruption changes only the running session. A receipt says
`not_opened` when a granted open was refused before a session existed, for
example because another cloud session holds the one slot.

"Received and not played" counts reply audio the engine dropped and audio the
host reported as discarded. Audio the host had taken but not yet played when
the whole session ended is not counted, because the receipt is already made.

## Wire events

The mapping uses `session.created`, `session.update`,
`input_audio_buffer.append`, `.clear` and `.committed`, `response.cancel`, the
response start, audio delta, text delta and done events, and `error`. It sends
no `input_audio_buffer.commit`, `conversation.item.create`, `response.create`
or truncation event: the design relies on the server detecting the end of a turn
and starting the reply. Whether a real server behaves that way, and every event
name and field, is unverified. A change belongs in `wire.rs`; a change of turn
protocol also touches the session state.

## Desktop audio bridge

`cloud_voice.rs` reuses the 06-B2 PipeWire capture and playback. Nothing calls
it yet; it registers no command and is granted to no window.

- `open(engine, grant)` takes the sleep guard local voice uses and opens the
  session, which runs on its own thread.
- `run(session, microphone, capture, indicator, observe)` blocks until the
  session ends, so it belongs on a blocking thread, not in an async task.
  `capture` is the shared microphone guard, so local and cloud voice cannot
  capture at once.
- The cloud indicator has 2 s to appear and must then stay. Losing it revokes.
- The microphone opens only once the session listens, so a failed connection
  never touches it. While the session is not listening, samples are not read.
- At most about 1 s of reply audio is taken ahead of the speaker. The bridge
  stops playback on its next poll (every 5 ms) after an interruption, a newer
  reply or the end.
- A lost microphone ends the session as in local voice; a failed speaker ends it
  as an error. `run` returns that local failure; the receipt records only that
  it was an error.

## What 06-B1b builds on

All in `engine::live::cloud` unless noted.

| Need | API |
| --- | --- |
| Settings | `CloudVoiceSettings { url, model, retention, mode, cap_seconds }` (camelCase); errors `CloudVoiceSettingsError::message()` |
| Limits to show | `DEFAULT_CAP`, `MAX_CAP`, `MAX_SESSION`, `DATA_SENT` |
| Key entry | `Engine::cloud_voice_key_status(url)`, `store_cloud_voice_key(url, Secret)`, `delete_cloud_voice_key(url)`; errors `CloudVoiceKeyError::message()` |
| Grant dialog | `Engine::propose_cloud_voice(settings)`, `CloudVoiceProposal::disclosure()`, `approve(UserGesture)` |
| Open | desktop `cloud_voice::open`, or `Engine::open_cloud_voice(grant, host_is_awake)` |
| Run audio | desktop `cloud_voice::run` |
| Indicator and status | `CloudVoiceSession::status()` gives `CloudVoiceStatus { id, processing: "cloud", phase, sending, remaining_ms }` |
| Controls | `interrupt()`, `renew(gesture, lifetime)` (connected sessions only), `stop()`, `control()` (revoke and other stops) |
| Events for the UI | the `observe` callback gets `Connected`, `Text`, `Interrupted` and `Closed(receipt)` |
| Errors and history | `CloudVoiceError::message()`, `Engine::cloud_voice_receipts()` |

06-B1b still has to build the settings and key screens, the grant dialog, the
cloud indicator window behaviour (focus, visibility and cover checks that revoke,
as local voice has), narrow Tauri commands with their window permissions, and
the exclusion of other microphone and screen features while a session runs.

## Verification

Run on Linux, release profile, offline, with synthetic audio and a mock server.

| Check | Result |
| --- | --- |
| `engine` tests | library 335 passed, 15 ignored; release test 3; translation contract 1; doctests 3 |
| `agent-core` tests | 99 passed |
| Desktop crate tests | 88 passed, 39 ignored |
| Clippy, warnings denied, all targets, those three crates | clean |
| `cargo fmt --check` | clean |

`tests/cloud_voice_release.rs` failed when the test-only guard on loopback
servers was removed, and passed with it restored.

Not verified:

- Any real provider, account or key, and so every wire name and field, the turn
  protocol and real latency.
- The desktop bridge on real PipeWire. Its tests use a fake session, microphone
  and speaker; the real adapter is compiled and linted only. The speaker's count
  of unplayed frames is tested without a stream.
- Real devices, echo behaviour with speakers or headphones, and anything in a
  window: there is no UI or command yet.
- A real OS keyring for this key.
- The 60 minute ceiling over a real session; it is tested as a calculation.
- Grant revocation during connection setup beyond the socket tests.
- The ignored tests.
