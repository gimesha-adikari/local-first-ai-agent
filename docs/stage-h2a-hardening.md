# Stage H2a: security hardening for v0.6.0

Three pieces of work on `feature/live-intelligence-v0.6.0` (HEAD `4a87d35` at
the start). The screen pipeline, its budget, the helper protocols, the models,
the downloader, the cloud wire mapping and the cloud policy are unchanged.

## 0. The Kokoro runtime step in the committed build configuration

**Finding.** The committed `apps/desktop/src-tauri/tauri.conf.json` was never
changed. Its `beforeBuildCommand` already runs `scripts/build-kokoro-worker.sh
release` before `npm run build`, and `beforeDevCommand` runs the debug form. In
H1 that step was left out of one build only, by a `--config` override passed on
the command line for that run. A clean checkout therefore downloads, checks and
unpacks the pinned runtime before it builds. Nothing had to be restored.

What changed is how the step finds the archive, so that an offline build does
not need the network:

1. an archive named as the script's second argument,
2. else the one named by `AGENT_KOKORO_ARCHIVE`,
3. else the cached `$CARGO_TARGET_DIR/kokoro-runtime/<name>.tar.bz2`,
4. else a download over https only, capped at the pinned size.

Every archive, whichever way it is found, is checked against the pinned size
and SHA-256 (`sherpa-onnx-v2.0.3-linux-x64-shared.tar.bz2`, 29,936,514 bytes)
before it is unpacked. A named archive that is missing or wrong stops the
build; it never falls back to a download. The cache directory held nothing on
the machine used here (`target/kokoro-runtime/` was empty), so a clean build
here downloads the archive once.

`scripts/check-kokoro-archive-handling.sh` checks this without a network: it
runs the script against a stub `curl` for five cases (empty cache, missing
named archive, wrong named archive, wrong archive as an argument, wrong cached
archive) and asserts that the committed `tauri.conf.json` still runs the
script before the frontend build. It passes with the new script and fails with
the old one.

Not done: the script was not run end to end with the real archive (no
download was made), and the `.deb` was not rebuilt.

## 1. The hand-written WebSocket client

`crates/engine/src/network/frame.rs` and `socket.rs`. Tests are in
`frame_tests.rs`, `socket/hardening.rs` and `socket_tests.rs`. No dependency
was added. Randomised tests are seeded and repeatable: `AGENT_WS_SEED`,
`AGENT_WS_ITERATIONS` and `AGENT_WS_CASE` (a failing case prints its seed).

### Design the tests assert

| Matter | Behaviour |
| --- | --- |
| Fragmented text | reassembled; control frames may sit between fragments |
| Binary frames, unknown opcodes (0x3 to 0x7, 0xb to 0xf) | protocol error |
| Continuation with no message started; text inside a started message | protocol error |
| Reserved bits; any masked server frame | protocol error |
| Control frames | must be final and at most 125 bytes; a close of exactly one byte is malformed; the close reason is never read |
| Length forms | non-minimal encodings are accepted; a 64-bit length that exceeds the bound or does not fit in memory is refused |
| Size bound | 1 MiB, counted over all fragments of one message, decided from the header before any storage is made |
| Text | UTF-8 is checked when the message ends, across fragment boundaries |
| After a close frame, an error or the end of the stream | nothing more is delivered |
| Sender | every frame final and masked with a fresh random key; control payloads above 125 bytes refused; nothing is written once the lease is revoked |
| Handshake | `HTTP/1.1 101`, exactly one correct `Sec-WebSocket-Accept`, every `Upgrade` header `websocket`, `Connection` tokens include `upgrade`, no extensions, no subprotocol; every other status, including redirects, fails and no redirect target is contacted |
| Request | the path is at most 512 bytes, starts with `/` or `?` and holds only ASCII graphic characters; the host comes from the registered destination, never from the caller |
| Timeouts | a server that is silent, or that drips bytes, is cut at the connect limit |

### Cases covered

- Frame header parsing: every combination of the first two header bytes in
  both decoder states (about 130,000 headers checked against an independent
  model), all three length forms (minimal, 16-bit, 64-bit) at the boundaries,
  64-bit lengths that are huge or overflow `usize`, with a counting allocator
  that shows no more than 256 bytes were requested when the bound was
  exceeded.
- Reserved bits, unknown opcodes, masked server frames, control frames over
  125 bytes or fragmented, fragmentation and continuation rules, invalid UTF-8
  (including a character split across fragments), a close of one byte.
- Truncated frames and streams that end in the middle of a frame, at random
  cut points, with fast and slow chunking.
- Ping, pong and close in every order with data and with revocation. A
  transport that counts its polls shows the transport is not touched again once
  `revoke` has returned.
- The handshake against a real loopback TLS server that misbehaves: wrong,
  missing and repeated accept headers, every status except 101, redirects (the
  target listener must see no connection), oversized, malformed and truncated
  response heads, a silent server and a slow-drip server, a frame bomb right
  after the reply, a revocation during the handshake, and hostile paths and
  URLs (control characters, spaces, `\r\n`, a second request, non-ASCII,
  dot-segments).

### Iteration counts (release build, one test thread)

| Test | Cases | Time |
| --- | --- | --- |
| frame decoder: arbitrary bytes, corrupted streams, prefixes, valid streams (each) | 1,000,000 | 406.96 s for all 14 frame tests |
| frame decoder, second seed (7777): corrupted streams | 1,000,000 | 40.6 s |
| frame decoder, second seed (7777): valid streams | 500,000 | 143.5 s |
| handshake replies, model-based | 5,000,000 | 3.85 s |
| request paths | 5,000,000 (551,089 valid) | 0.56 s |
| generated upgrade requests (parsed by `httparse`; 525,442 reached the checks) | 2,000,000 | 2.86 s |
| frames cut at a random byte | 100,000 | 3.35 s |
| revocation race | 20,000 | 33.8 s |

Seeds are 20261202 unless stated. The full engine suite afterwards was 404
passed and 15 ignored (the ignored tests need real models or a network).

### Bugs found and fixed

Each has a test that failed first.

1. The sender wrote control frames longer than 125 bytes
   (`pong(&[0; 126])`), which RFC 6455 forbids. It now refuses them.
2. The receiver delivered data after a close frame, and went on decoding
   after an error. It now ends the stream at the first of close, error or end
   of input.
3. `HTTP/1.0 101` completed the upgrade. HTTP/1.1 is now required.
4. The `Upgrade` and `Connection` verdict depended on the order of the headers
   (the last one won). It now looks at all of them.

### Mutation check

Each guard was removed (or weakened) in turn, and `cargo test -p engine --lib
network::` run. Every mutant was caught by a named test.

| Guard removed | Result | Named tests that failed (some of them) |
| --- | --- | --- |
| F1 masked server frames accepted | 6 failed | `frame::tests::malformed_frames_are_protocol_errors`, `frame_tests::a_masked_or_reserved_header_is_refused_before_its_length_is_complete`, `frame_tests::every_first_two_header_bytes_are_judged_as_the_model_judges_them` |
| F2 1 MiB bound not enforced | 10 failed | `frame::tests::oversized_messages_are_refused_before_they_arrive`, `frame_tests::a_length_over_the_bound_is_refused_from_the_header_before_anything_is_allocated`, `hardening::a_message_of_exactly_the_bound_arrives_and_one_byte_more_is_refused`, `socket_tests::a_frame_bomb_sent_with_the_reply_is_refused_at_the_first_receive` |
| F3 control frames over 125 bytes accepted | 4 failed | `frame_tests::control_frames_over_125_bytes_or_fragmented_or_malformed_are_refused` |
| F4 close frame of one byte accepted | 4 failed | `frame_tests::control_frames_over_125_bytes_or_fragmented_or_malformed_are_refused` |
| S1 accept header "at least one" instead of exactly one | 3 failed | `hardening::an_accept_value_must_be_present_once_and_right`, `hardening::random_replies_are_accepted_exactly_when_the_model_accepts_them`, `socket_tests::a_wrong_missing_or_repeated_accept_value_is_refused_and_a_right_one_opens` |
| S2 any 2xx status accepted | 4 failed | `hardening::a_status_other_than_101_is_reported_as_that_status_and_nothing_else`, `socket::tests::the_upgrade_reply_must_prove_a_plain_websocket`, `socket_tests::every_status_but_101_is_refused_and_a_redirect_is_never_followed` |
| S3 no 125-byte limit when sending a control frame | killed | `hardening::a_control_frame_is_never_written_with_more_than_125_bytes` |
| S4 delivery continues after a close frame | killed | `hardening::nothing_is_delivered_after_a_close_frame` |
| S5 `HTTP/1.0` accepted | killed | `hardening::the_reply_must_be_http_1_1`, `hardening::random_replies_are_accepted_exactly_when_the_model_accepts_them` |
| T1 the write is polled outside the revocation lock | killed, with a caveat below | `hardening::the_transport_is_not_touched_once_revoke_has_returned` |

T1 is a race, so it is caught with a probability. At the first default of 500
cases it survived one run; at 20,000 cases and at the new default of 3,000 it
was killed (3 of 3 runs at 3,000). The default was raised for that reason. A
run of fewer cases could still miss it.

## 2. The model helpers run in a sandbox

`agent-vision-worker`, `agent-speech-worker` (Whisper) and
`agent-kokoro-worker` used to run with the app's own file and network access:
a bug in a model runtime, or a hostile model file or screen, could have read
the person's files or opened a socket. They now run in the same kind of
bubblewrap sandbox as the OCR runs, and there is no way to start one without
it.

### Design

`agent_core::helper_sandbox` (std only, Linux) builds the command; the three
hosts (`crates/vision-worker/src/host.rs`, `apps/desktop/src-tauri/src/speech_process.rs`,
`kokoro_process.rs`) call it and keep their own `pre_exec` (parent-death
signal, core limit, descriptors). The command is:

```
/usr/bin/bwrap
  --unshare-user --unshare-ipc --unshare-pid --unshare-uts --unshare-cgroup
  --unshare-net --disable-userns --die-with-parent --new-session
  --cap-drop ALL --clearenv --hostname sandbox
  --ro-bind /usr/lib /usr/lib  --ro-bind-try /usr/lib64 /usr/lib64
  --symlink usr/lib /lib  --symlink usr/lib64 /lib64
  --proc /proc  --dev /dev  --size 16777216 --tmpfs /tmp
  --ro-bind <helper or its directory> <the same>
  --remount-ro /dev  --remount-ro /  --chdir /  --
  <helper> <the helper's own arguments>
```

Why it is not the OCR profile unchanged: that one adds a seccomp filter that
denies `clone`, `fork`, sockets and `io_uring`, which a multi-threaded model
runtime needs (`clone3` for its thread pool). It also adds `prlimit` address
space limits, which would stop a model from loading. Neither is used here; the
helpers get their isolation from namespaces and mounts.

What that gives:

- **No network at all.** A new network namespace that nobody configures: no
  interface but a loopback device that is down. Connecting to `127.0.0.1` or
  to a public address fails at once, and the host's loopback is out of reach.
- **No files.** The root is an in-memory filesystem, made read-only after the
  mounts. There is no home directory, no `/etc`, no `/sys`, no other process
  (a new pid namespace and a fresh `/proc`), no environment (only `PWD=/`,
  which bubblewrap sets itself).
- **Nothing writable** except a 16 MiB tmpfs at `/tmp`. `/dev` is made
  read-only too, as it is a tmpfs of its own with no size limit.
- **No privileges.** `NoNewPrivs` is 1 and every capability set is empty.
  User namespaces cannot be created inside it (`--disable-userns`).
- **Dies with its parent.** The host's parent-death signal is on bubblewrap;
  `--die-with-parent` carries it to the helper. A helper still ends when the
  thread that started it ends, as before.
- **Only the existing channel.** The helper's standard input and output are
  the private socket pair, as before. Models are open descriptors the helper
  inherits (`/proc/self/fd/N`, or fd 3 for Whisper), so no model path or
  directory is bound.

If bubblewrap is missing, or user namespaces are off, `command` runs a short
self-test once and returns an error, and the feature refuses to start with the
message "The model helper needs a sandbox and none is available (…). Install
bubblewrap and allow unprivileged user namespaces." There is no fallback to an
unsandboxed helper: the only constructors of those helpers' commands are in
`helper_sandbox`, and nothing else in the three hosts calls `Command::new`.
A success of the self-test is remembered for the process; a failure is
retested on the next start.

`arguments` cannot be influenced by a user-controlled string: the only
strings that are not constants are the helper's path, an optional directory
and the helper's own arguments. The paths must be absolute, resolve (symbolic
links followed) to a file or directory, and appear only as operands of
`--ro-bind`; the helper's arguments come after `--`. A test builds them from
names such as `--share-net` and `--bind` and checks that none of them is ever
read by bubblewrap as an option.

### Binds of each helper

| Helper | Read-only binds, all at their own path | Why |
| --- | --- | --- |
| `agent-vision-worker` | `/usr/lib`, `/usr/lib64`, the helper file (`/usr/bin/agent-vision-worker`, or `target/release/agent-vision-worker` in development) | its only libraries are libstdc++, libgcc, libm and libc; the two model files arrive as descriptors |
| `agent-speech-worker` | `/usr/lib`, `/usr/lib64`, the helper file | same libraries; the Whisper model arrives as fd 3 |
| `agent-kokoro-worker` | `/usr/lib`, `/usr/lib64`, the `agent-kokoro-runtime` directory | `libsherpa-onnx-c-api.so` and `libonnxruntime.so` are found through `RUNPATH=$ORIGIN`; the four asset files arrive as memory-backed descriptors |

Nothing else is bound for any of them. In particular **none of the workers
uses PipeWire**: audio reaches Whisper as PCM bytes on the socket and leaves
Kokoro the same way; capture and playback belong to the app. This was checked,
not assumed: each real helper was run under `strace -f -e trace=file,network,process`
(unsandboxed) while it loaded its model and handled a request.

| Helper | Outside its libraries and descriptors it touched | Network or `fork`/`exec` calls |
| --- | --- | --- |
| Whisper | `/proc/cpuinfo`, `/proc/self/maps`, `/proc/self/cgroup`, `/proc/sys/vm/overcommit_memory`, `/sys/devices/system/cpu/online` and the `cpu.max` of its cgroups (CPU quota); all read-only | none; 22 `clone3` for threads |
| Kokoro | only its own directory | none; 3 `clone3` |
| Vision | `/proc/cpuinfo` and `/proc/self/maps`; read-only | none; 31 `clone3` for threads |

`/proc` is mounted, so the first four Whisper paths exist; `/sys` is not, so
the last two are absent and Whisper falls back to the number of CPUs it is
allowed to use (it takes at most three threads regardless).

### Tests

`crates/agent-core/tests/helper_sandbox.rs` runs probes from inside the
sandbox. The program inside is the test executable itself, started as
`--ignored --exact probe <what>`; it exits 0 when the sandbox held. Where it
makes sense the same probe is also run without the sandbox, so a refusal is
known to mean something.

| Requirement | Test | Result |
| --- | --- | --- |
| `connect` to `127.0.0.1` fails, and the host's own listener on that port sees nothing | `the_helper_cannot_reach_loopback_where_the_host_is_listening` | the probe connects without the sandbox; inside, it is refused and the listener's `accept` stays empty |
| `connect` to a public address fails and sends nothing | `the_helper_cannot_connect_to_a_public_address_and_sends_nothing` | `1.1.1.1:443`, `8.8.8.8:53` and `93.184.216.34:80` fail with "network unreachable" (there is no route, so no packet is made); packets sent on the real interfaces during the test: 0 |
| no network interface but loopback | `the_helper_has_a_network_namespace_with_no_real_interface` | `/proc/net/dev` inside lists only `lo`; outside it lists more |
| files under the home directory, `/etc/passwd`, `/etc/shadow`, `/etc/hostname`, `/etc/os-release`, `/root`, the workspace `Cargo.toml`, `/sys`, `/var/lib` cannot be read | `files_outside_the_binds_cannot_be_read_or_listed` | all refused inside; `/etc/passwd` and `Cargo.toml` are read by the same probe outside |
| nothing outside the tmpfs can be written (`/usr/lib`, `/usr`, `/etc`, `/`, `/proc`, `/dev`, `/dev/shm`, `/home`, the home directory, the helper's own directory) | `nothing_outside_the_tmpfs_is_writable` | all refused; the same write beside the binary succeeds outside; 4 MiB fits in `/tmp` and 64 MiB does not |
| no new privileges, no capabilities, own pid space, no environment | `no_privileges_no_capabilities_a_private_pid_space_and_no_environment` | `NoNewPrivs: 1`, `CapEff`, `CapPrm`, `CapBnd` all zero, a small pid in its own namespace, at most three processes visible, only `PWD=/` |
| the existing pipes are the channel | `standard_input_and_output_still_carry_the_conversation` | a line written to standard input comes back reversed on standard output |
| models arrive as descriptors | `an_inherited_model_descriptor_is_readable_through_proc_self_fd` | an inherited descriptor reads through `/proc/self/fd/N`; the same file's path does not exist inside |
| the helper ends with the thread that started it | `the_helper_dies_when_the_thread_that_started_it_ends`, `killing_the_sandbox_process_ends_the_helper_behind_it` | the helper is gone about 1 ms after its thread ends, or after bubblewrap is killed |
| ending a helper waits for the helper, not only for bubblewrap | `ending_a_helper_returns_only_when_it_has_released_its_memory` | a helper holding 1.5 GiB is gone when `end` returns (about 100 ms) |
| no sandbox, no helper | `where_namespaces_cannot_be_made_the_helper_is_refused_with_a_clear_message`; `a_start_without_a_sandbox_is_refused_and_no_helper_runs` in the vision supervision tests | run where the limit on nested user namespaces is 0: `command` and `VisionWorker` both refuse, with the message above, and no process is started (checked below the test's own pid) |
| nothing a user chooses becomes an option | `nothing_a_user_chooses_can_become_a_bubblewrap_option`, `relative_missing_and_odd_paths_are_refused`, in `helper_sandbox::tests` | paths named `--share-net` and `--bind` and hostile helper arguments never leave their operand positions |

The supervision tests of the vision host (31) run their stand-in helper, which
is the test program, through the sandbox too, and its `containment` probe now
also reports that it is sandboxed (no new privileges, only loopback, cannot
read `/etc/passwd`, cannot write under `/etc`, cannot connect).

### Real models through the sandbox

All numbers below are from this machine (CPU only), with the sandbox on
("after") and, for "before", the commit before the sandbox was wired in
(`f4beb3a`'s parent state, helpers started directly). Harnesses: the
06-C2a2 product test (`target/measure-h2a/product.sh`), the 06-C2b harness
(`docs/stage-06-c2b-measure/run.sh`) and the 06-E voice harness
(`docs/stage-06-e-measure/run.sh`).

**Frozen screen questions.** The 57 questions of the frozen set (42 dense, 15
from the 06-C0 screens) were asked through the sandboxed vision helper and the
answers compared, by question id and as a set, with the unsandboxed answers
recorded in the 06-C2a2 evidence (`logs/final.log`) with
`docs/stage-h2a-measure/compare_answers.py`.

| Check | Before (no sandbox) | After (sandbox) |
| --- | --- | --- |
| Answers identical to the recorded 06-C2a2 answers | 57 of 57 | 57 of 57 |

That run was made before the final change to how a helper is ended (`end`
waits for the inner helper); the code that produces answers is not touched by
that change. Whisper's wording for the voice questions is not deterministic:
11 of 13 voice turns were word for word the same as the unsandboxed run, and
two unsandboxed runs of the same audio differ from each other in 3 to 4 of 13.

**One voice turn each, with both models.** 10 dense and 7 sparse turns ran
with Whisper and Kokoro behind the sandbox; every turn answered, spoke, and
reported `onDevice` true. Peak memory is the same (below).

### Overhead

| Measure | Before | After |
| --- | --- | --- |
| Start of a sandbox (`bwrap` around `true`, median of 50) | 0.8 ms directly | 9.7 ms; the first start of a process adds the same again for the self-test |
| Frozen-set product run, wall time (57 questions) | 470 s | 489 s |
| Dense ask, product test, median total (ms) | 9181 | 9333 |
| Sparse ask, product test, median total (ms) | 4262 | 4140 |
| 06-C2b preload, vision model load (ms) | 667 | 717 |
| 06-C2b preload, open (ms) | 5555 | 5561 |
| 06-C2b dense asks, median / max (ms) | 9160 / 12409 | 9185 / 11495 |
| 06-C2b sparse asks, median (ms) | 4227 | 4101 |
| Peak PSS of the vision helper, watching / asking (MiB) | 1760 / 1926 | 1758 / 1926 |
| Voice, Kokoro / vision PSS (MiB) | 504.4 / 1814.8 | 504.4 / 1814.0 |
| Voice, first audio, dense, median (ms) | 15396 (H1: 15321, 14891) | 15723 |
| Voice, first audio, sparse, median (ms) | 8367 (H1: 8198, 8070) | 8733 |
| Voice, transcript time, dense / sparse (ms) | 1858 / 1780 | 1891 / 1817 |

The sandbox adds about 10 ms at start and nothing measurable to model memory.
Voice first audio is 2% (dense) and 4% (sparse) slower in the one sandboxed run
made. The dense figure is inside the spread of the unsandboxed runs; the
sparse figure is slightly outside it. Only one sandboxed run was made, nothing in the sandbox is on the
path of a turn after the helpers have started, and the cause is not known, so
it is reported here as a possible small cost and not as noise.

One cold vision load in the product test took 7.5 s against 0.67 s: it came
after unrelated heavy work had pushed the model file out of the page cache. A
later preload in the sandbox took 717 ms against 667, so this is not the
sandbox.

### Revocation and cancel latencies (06-C2b)

Median, in milliseconds, from the 06-C2b harness (7 idle runs, 3 mid-ask
runs per case). "Helper gone" now means that no helper is running and the
app has collected its sandbox process, which is what it meant before (the
helper's slot was free). "Exited" is the earlier moment at which no helper is
running.

| Case | Revoked, before | Revoked, after | Frame dropped, before | Frame dropped, after | Helper gone, before | Helper gone, after |
| --- | --- | --- | --- | --- | --- | --- |
| Node removed, idle | 17.2 | 9.6 | 24.9 | 18.3 | 95.8 | 17.7 |
| Node removed, mid-ask | 26.8 | 18.3 | 26.8 | 18.3 | 605.7 | 523.3 |
| Session closed, idle | 7.3 | 0.0 | 17.8 | 12.5 | 97.3 | 7.8 |
| Session closed, mid-ask | 14.2 | 0.0 | 23.2 | 13.5 | 611.0 | 511.9 |

The question that was running when the node was removed returned `Cancelled`
after 603 to 609 ms (before: 604 to 612 ms), and when the session was closed
after 600 to 604 ms (before: 605 to 618 ms).

Cancel latency by phase of an ask (median ms, 3 runs each):

| Phase cancelled | Before | After |
| --- | --- | --- |
| model loading | 3.6 | 3.8 |
| settling | 9.3 | 0.6 |
| reading and image | 605.2 | 617.0 |
| prompt | answered before the cancel | 465.1 (277 to 617) |
| generating | 43.0 | 36.7 |

Nothing is slower by more than 100 ms. The longest figures (about 600 ms) are
where a vision helper is in its image encoder and a cancel is only seen at the
end of that step; they are the same before and after. "Helper gone" is
faster after because `end` kills the sandbox and waits for the helper behind
it in one step, where before the helper was ended and collected separately.
The "prompt" row has no earlier figure because in that run the answer was
already out before the cancel arrived.

An earlier after-run showed revoked and frame-dropped times of about 40 ms
instead of 18 to 25. That was the measuring loop: it read the process table
three times in each pass, which delayed the stamping of the cheap flags. The
loop now stamps those first and reads the table once; the run above is
with that loop. (Three earlier runs with the old loop agree with each other
and are not used.)

The helper still ends when the thread that started it ends: a test starts
a sandboxed helper from a thread, lets the thread end, and sees the helper gone
about 1 ms later. Killing the sandbox process directly also ends the helper
behind it.

### Known gaps and limits

- A helper is now a grandchild of the app; `Child::process_id()` is the
  sandbox's pid. `helper_sandbox::end` finds the processes below it, kills the
  sandbox, waits for it, and waits up to 3 s for them to be gone (start times
  protect against a reused pid). Ending a vision helper with 1.5 GiB takes about 100 ms
  longer than killing a direct child, and the harness takes that into account.
- There is no seccomp filter and no address-space limit, on purpose (see
  Design). A compromised helper could still use the CPU and up to the memory of
  the machine, and could signal processes in its own pid namespace only.
- The helper's libraries come from `/usr/lib` of the host, read-only. A
  host with its libraries elsewhere (`/lib` as a real directory) is not
  supported by this profile and refuses to start, with the message above.

## Not done or not verified

- The `.deb` was not rebuilt, and the packaged layout (`/usr/bin`,
  `/usr/bin/agent-kokoro-runtime`) was not run; the profile was run only in the
  development layout (`target/release`). The packaged paths follow the same
  code path (an absolute helper file or directory) and are covered by the
  path tests, not by a real run.
- The Kokoro archive script was not run end to end with a real archive, and
  no download was made.
- No run with the live PipeWire capture and playback; the voice run used the
  harness's fixture audio. The workers do not use PipeWire (checked with
  `strace`), so the sandbox cannot affect it.
- The first-audio difference (+2% dense, +4% sparse) is unexplained and rests
  on one sandboxed run.
- The T1 mutant is caught by a randomised race test, so it is caught with a
  probability (3 of 3 runs at the default of 3,000 cases).
- Mutation checks were run on the engine's `network::` tests only.
- The AFTER frozen-set run used the build before the final `end` change; the
  revocation, cancel and the sandbox tests were re-run on the final build.
  The voice and frozen-set answers were not repeated on it.
- The real-model tests run without a network namespace for the app, but the
  host-side "nothing left the machine" check was made only for the public-IP
  test (0 packets on the real interfaces during the test), not for the
  real-model runs.
