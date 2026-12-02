# Stage 06-C2b watch my screen

While the person allows screen watching, they can type a question about the
screen. This wires the [06-C2a](stage-06-c2a-screen-ask.md) pipeline, as
changed by [06-C2a2](stage-06-c2a2-two-phase.md), behind the
[06-A](stage-06-a-live-sessions.md) screen lease. The pipeline, the 1200 token
text budget, the helper protocol and the models are unchanged. Nothing analyses
the screen between questions.

## Watching

Watching is the screen lease. It starts from the person's action, lasts at most
10 minutes and is renewed only by another action.

| When | What happens |
| --- | --- |
| The lease starts | the portal asks for a screen: `awaiting_screen`, with nothing opened or started |
| The share is granted and its stream is running | a model thread verifies and loads both model files in the background: `loading`, `ready` or `failed` |
| Consent is denied, cancelled or fails | watching ends; no file is opened and no helper starts |
| A voice turn is going on, or starts during loading | `waiting_for_voice`: loading is not started, or is given up, and runs again after the turn |
| A frame arrives | it replaces the one held; only the latest is kept |
| A question is asked while loading | it waits, at most 180 s, and can be cancelled |
| The helper is lost | it is loaded again while the lease lasts |
| Close, revocation, expiry, source ending, stop or drop of the watch or session | the question is cancelled, the helper released and the frame zeroed and dropped; later frames are not kept |
| The main window is destroyed | the desktop cancels the question and the session and stops the screen monitor |

There is no helper without a lease. The helper is also killed by the kernel if
the app's process dies (`PR_SET_PDEATHSIG`). Since
[Stage H2a](stage-h2a-hardening.md) the helper runs in a bubblewrap sandbox
with no network and no files but its own binary and the system libraries; the
supervised process is bubblewrap, and ending the helper waits for the helper
behind it.

"Running" is the PipeWire stream reaching its streaming state, within 5 s of
connecting to it. Seven runs in the headless session took 15 to 21 ms from the
request for the screen.

Loading gives way to voice through the voice slot, which a voice turn holds. It
does not take the engine's operation gate: holding that gate would make a voice
turn started during the load fail as busy. Loading given up during the helper's
start begins that step again without verifying the files a second time. Frequent
voice turns can keep the model from ever loading. The reload of a lost helper
waits in the same way, and the preload time reported excludes the waiting.

The portal's `Session.Closed` and the removal of the PipeWire node revoke the
lease. Watching never resumes by itself.

The stream is asked for at most 5 pictures a second. That is a request in the
format negotiation, which Mutter honoured; the app does not enforce it.

## Asking

`screen_ask` is a separate command of the main window. The composer calls it
when "Include my screen" is on. It takes the frame once the picture has been the
same for 400 ms. If that has not happened after 1.5 s it takes the latest frame
and the app adds a sentence saying the screen was changing, outside the
untrusted screen text and question.

The engine refuses a question that is not typed, is invalid, has no live watch,
arrives during a voice turn, arrives while another is being answered or while
something else holds the engine, or whose model failed. Nothing is queued.

### Voice has priority

A voice turn that starts while a question is being answered stops it. This holds
from the moment the picture is taken: while the question waits for the model's
thread, takes the picture in, waits for or counts the screen's text, evaluates
it or answers. The receipt says `cancelled` with `voice_started`, and the window
says "Stopped because a voice turn started. Ask again when it ends." A turn that
starts earlier, while the question waits for the model or a still screen,
refuses it as before; one that starts during the settle wait is noticed when
that wait ends, at most 1.5 s later.

The turn does not wait. The question holds the operation gate on loan, and the
starting turn takes it over. The helper and the text recogniser are then stopped
as for any cancellation: the helper is kept if it confirms and ended after
500 ms if it cannot, as while taking the picture in. So the job may run beside
the voice turn while it winds down, which is an exception to the 06-C1 rule that
a screen job never runs beside another operation. This was not measured with the
real model and a real voice turn.

The composer also blocks the send, and says why, when watching was lost, when
Search, attachments or documents are selected, or during a voice conversation.
It never sends such a question as ordinary Chat. A send blocked in the window
never reaches the engine, so it has no receipt.

Answers carry "from your screen", and say when they were cut at the token limit
or came from the picture alone. A screen vision request has no network
destination.

## Receipts

Every question that reaches the engine gets one receipt: `answered`, `cut`,
`image_only`, `refused`, `failed`, `cancelled` or `timed_out`, with the error
and refusal codes, settled or changing, OCR status, truncation, selection mode,
model id, lease id and phase timings. It holds no question, screen text, answer
or image. The engine keeps the latest 64 in memory and the command returns each
one to the window. Nothing shows a list of them.

## What is kept

Frames, screen text, questions and answers are not written to disk or logged.
The question and answer are shown in the open window only and are cleared when
watching ends.

They are deliberately not saved to Chat history: screen content is never
persisted, and both are made from it. This is a decided exception to the rule
that every Chat turn is saved, recorded in `AGENTS.md`. The watch panel and the
composer say "Screen questions and answers are not saved." Receipts hold no
content.

## Limits shown to the person

Exact on-screen text is reliable. Highlights, counts and layout on dense screens
are best-effort. Watching lasts 10 minutes unless renewed. A fullscreen
application can hide GNOME's top-bar indicator (D-071). Microphone and camera
are not part of watching.

## Model download

The two screen vision files were fetched once through the app's downloader,
cancelled after 67,113,208 bytes (stopped in 1.21 s, partial file kept),
resumed and installed in 1174 s in total. Sizes and SHA-256 matched the pins:

| File | Bytes | SHA-256 begins |
| --- | --- | --- |
| Q4_K_M model | 730,896,256 | `aefc3c97` |
| Q8_0 projector | 583,109,888 | `2ce89e61` |

The TLS server names in the trace were `huggingface.co` and
`us.aws.cdn.hf.co`. Both were already allowed; the allowlist is unchanged.

## Measurements

Synthetic screens in a headless GNOME session without a network, on an i5-8500
with 14 GiB. The [harness](stage-06-c2b-measure/README.md) uses a Mutter
ScreenCast in place of the portal and calls the engine directly. Load average
reached about 3 to 4 in some runs.

### Revocation

Milliseconds, minimum / median / maximum.

| Cause | Runs | Lease revoked | Frame dropped | Helper gone |
| --- | --- | --- | --- | --- |
| Node removed, idle | 7 | 12.8 / 13.3 / 15.5 | 14.9 / 21.8 / 23.2 | 92.6 / 99.2 / 107.0 |
| Node removed, during a question | 3 | 18.5 / 20.8 / 24.1 | 24.1 / 27.5 / 29.3 | 604.3 / 610.6 / 611.4 |
| Closed callback, idle | 7 | 5.6 / 5.7 / 5.8 | 12.5 / 16.1 / 19.9 | 96.4 / 99.4 / 100.6 |
| Closed callback, during a question | 3 | 9.1 / 9.4 / 12.1 | 19.3 / 21.0 / 21.3 | 606.0 / 606.1 / 609.9 |

Node removal is timed from sending `Session.Stop` to Mutter. The closed rows
call the app's callback directly; no D-Bus `Session.Closed` signal was sent.
Questions in flight ended `cancelled` after 605 to 612 ms.

### Idle watching, 60 s each

| Screen | Frames | Frames a second | App CPU | Helper CPU |
| --- | --- | --- | --- | --- |
| Still | 1 | 0.02 | 0.37% | 0 |
| Changing at 30 Hz | 287 | 4.78 | 3.00% | 0 |
| Still again | 0 | 0 | 0.35% | 0 |

GNOME Shell's CPU is not included. Preloading took about 6.2 s, of which about
5.5 s was opening and verifying the files and 0.7 s loading.

### Questions

| Screens | Questions | Total ms, minimum / median / maximum |
| --- | --- | --- |
| Dense | 8 | 7733 / 8915.5 / 11061 |
| Sparse | 5 | 3818 / 4055 / 4393 |

The dense median and slowest are inside 10 s and 12 s; the slowest has under 1 s
to spare. All 13 were answered from a settled frame with text read, and 11
contained the expected answer ("April" counted for "Apr"). An editor question
expected 120 and got 6; a spreadsheet question expected 6,113,657 and got
194,901. This was a timing run, not a new accuracy run.

### Cancelling

Three runs each, milliseconds.

| Phase | Minimum / median / maximum | Helper |
| --- | --- | --- |
| Model loading | 3.7 / 3.7 / 4.1 | loading continues |
| Settling | 0.4 / 2.5 / 7.1 | kept |
| Reading and picture | 596.8 / 599.0 / 604.2 | ended, reloaded in about 670 ms |
| Prompt | 599.7 / 604.2 / 605.6 | ended, reloaded in about 670 ms |
| Generating a long answer | 36.6 / 40.9 / 64.0 | kept |

The next question was answered every time.

### Peak memory

Proportional set size in MiB. While asking, the text recogniser and other
processes add the rest of the total.

| State | Total | App | Helper |
| --- | --- | --- | --- |
| Engine only | 32 | 32 | 0 |
| Chat model loaded | 1228 | 1228 | 0 |
| Watching, loading | 3007 | 1254 | 1760 |
| Watching, idle | 3007 | 1247 | 1760 |
| Asking | 3216 | 1295 | 1927 |
| After watching ended | 1250 | 1250 | 0 |

The chat model was LFM2.5-1.2B. Speech recognition, speech output and the
window's WebView were not loaded, so this is not the figure for a voice session.

## Known gaps

- The real portal, a real `Session.Closed` signal, the Tauri commands and the
  window have not been exercised together; the UI has not been run. This is
  left to owner acceptance (06-F).
- The panel, toggle, composer and answer components are tested without a DOM
  (`apps/desktop/src/screen-components.test.mjs`): markup is rendered and
  handlers are called directly. The wiring in `App.tsx` that connects them has
  no test.
- Preloading does not take the engine's operation gate, so it can compete with
  Chat and other work. It gives way only to voice turns.
- Voice priority covers voice turns. Dictation and read-aloud still find the
  operation gate held while a screen question is answered.
- A compositor offering only DMA-BUF frames would deliver none, and questions
  would time out.
- `tauri.deb.conf.json` listed no helper binaries, so a Debian package did not
  contain this helper or the speech worker. Fixed in
  [Stage H1](stage-h1-packaging-and-latency.md).
