# Stage 06-A live sessions

`agent-core::live` defines typed offers, negotiation limits, events, input
provenance, and receipts. The loopback offer supports four queued groups
and four queued events, up to 64 KiB per payload. The engine stamps group
provenance at ingress and revalidates lease and source at each queue crossing.
Native payloads zero their buffers on drop. The main-window commands expose
status and receipt metadata only. Receipts report queue gaps, observed
loopback delivery, discarded groups, actual egress (zero), retention, and
one terminal reason. They live in memory. SQLite remains authoritative for
existing personal state and continuity.

The live lease holds a voice or vision resource slot while it waits for
input. It does no inference or database work, so Chat and other operations
can still reserve the engine's single operation gate. Future work that uses
inference or writes durable state must acquire the ordinary operation guard.
The default governor provides one slot of each kind. A trusted governor can
preempt with the stop-only control handle. The slot releases after provider
teardown.

One lock orders renewal, boundary checks, and shutdown. At or after the
deadline, expiry wins. Before the deadline, the first terminal transition
wins. Shutdown closes the policy session, revokes its observation grant,
clears both queues, and wakes the independent executor. The executor drops
the provider's I/O future before publishing the terminal event. The
loopback and scripted provider own their I/O in the future, including when
a poll is waiting indefinitely. Any future adapter needs the same
nonblocking, drop-cancellable I/O contract.

## Screen consent and revocation

The desktop confirms open and renewal in native dialogs. Screen open also
requires fresh ScreenCast picker consent. The 10-minute maximum starts at
native confirmation, including any subsequent setup. Renewal replaces the
observation grant and can extend only to 10 minutes from the new confirmation.
The portal owner and PipeWire registry monitor run independently of the
webview. Either the exact portal session's `Closed` signal or removal of
the exact PipeWire node revokes the lease. A lost monitor fails closed. On
Linux, a change in the relationship between the boot-time and monotonic
clocks detects suspend on resume and cancels the session.

GNOME Wayland provides the sharing indicator and may hide it in fullscreen.
Stage 06-A holds the portal session and watches its PipeWire node without
dequeueing pixels. Audio and camera commands negotiate synthetic loopback
sessions with no device access. Device observation continues to use the
existing microphone and camera grant rules. This stage adds no persistent
permission or media path.

## Manual GNOME Wayland check

From a GNOME Wayland terminal, run the ignored test and choose one display in
the portal picker. Confirm GNOME shows the sharing indicator, then use that
indicator to stop sharing. The test requires one `Revoked` terminal receipt,
zero admitted and transmitted groups, and native teardown within its
five-second post-terminal test timeout.

```sh
cargo test --release --locked --offline -p local-first-ai-agent \
  --features tauri/custom-protocol \
  capture::live::tests::real_portal_revokes_held_screen_session \
  -- --ignored --exact --nocapture
```

The default tests call both native signal mappings with fakes, including a
node unrelated to the held share and duplicate events. The manual check
exercises the actual compositor, portal, and PipeWire together.
