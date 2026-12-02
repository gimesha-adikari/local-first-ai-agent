# Stage 06-E voice questions about the screen

In a local voice conversation, a spoken question can be answered from the
screen being watched. This joins [local voice](stage-06-b2-local-voice.md) to
the [screen ask](stage-06-c2a-screen-ask.md) under the
[screen watching](stage-06-c2b-watch-screen.md) lease. The screen pipeline
(recogniser, line selection, two-phase helper, budget of 1200 tokens), the
helper protocol, the models, the downloader, `wire.rs` and cloud voice are
unchanged.

## The switch

The voice panel shows **Include my screen** while a conversation runs. It is off
at the start of every session and applies from the next turn: a turn keeps what
the switch said when it began. It can be turned on only while a screen share is
running and its screen model has not failed; otherwise it is disabled with the
reason. The host checks this itself.

The switch stays on if watching ends. Turns are then refused with the reason and
are **not** sent to the chat model or saved; turning the switch off, which is
always possible, returns to ordinary turns. This follows the Chat composer: a
question marked for the screen never becomes ordinary Chat by itself.

Watching has its own approval dialog, which takes the window's focus and so ends
a running conversation. Start watching first.

Cloud voice has no switch. The policy refuses screen data to any network
destination and does not admit it to the cloud voice operation.

## A screen turn

| Step | What happens |
| --- | --- |
| Transcript | Whisper, as in any turn. It is the question, and untrusted data |
| Look | wait for the model if needed, settle for up to 1.5 s, take the latest frame |
| Answer | the existing OCR and two-phase vision job, with the app-written "screen was changing" note when it was |
| Speech | the completed answer is read by Kokoro and shown in the panel |

The local chat model is not used and need not be loaded.

The turn is **one operation**: the voice slot and the operation gate it takes are
held from transcription to the end of playback. Speech starts only after the
vision answer is complete, so the vision job never runs beside another
inference. Whisper has finished before the screen is looked at.

An answer that reached the 64-token limit is marked, shown whole and spoken
through its last complete sentence (D-075). The 120-token voice instruction of
D-075 belongs to the chat model and does not reach the screen model.

If the transcript is empty, silent or has no letters or digits, no screen
question is made, the panel says so and the conversation goes on listening. (In
an ordinary turn silence still ends the session, as before.) Any other
transcription failure ends the session, as before.

## Priority

| Work | A voice turn that starts |
| --- | --- |
| Typed screen question | cancels it and takes the gate (06-C2b, unchanged) |
| Model loading | cancels it |
| The screen part of that turn | is not cancelled: it is the turn |

In code this is `Admission` in `engine::live::vision`: `Own` work takes the gate
and offers to give way; `VoiceTurn` work takes nothing, offers nothing and
requires that the turn still holds both.

Model loading stays held back during a voice turn with one exception: while a
turn's screen part is waiting for the model, loading runs inside that turn. A
model lost after the answer waits for the turn to end. A typed question that the
turn stopped is waited for before the turn's own question is put.

## Ending a screen turn

| Event | Result |
| --- | --- |
| Interrupt button, Alt+Shift+I | stops whichever step is running; the session listens on |
| Speech, headphones only | the same, from the moment the question is understood, and during playback |
| Screen watching ends | the screen part stops with the reason; voice goes on |
| Microphone lease revoked | the screen part and the session end |
| A cloud voice session opens | the screen part stops (the desktop already refuses to open one here) |
| The question cannot be taken up | the reason is shown; nothing is queued |

A question still waiting for the model's thread is left at once and never
reaches the model. Once the model has it, the turn waits for the job to stop, so
that the turn cannot end while the model is still working. Image encoding cannot
be interrupted (06-C2a2); the helper is ended if it does not confirm.

## What is kept

- A screen turn is **not saved to Chat**: neither the transcript nor the answer.
  It creates no conversation and Chat is not reloaded for it. The panel says
  "Screen questions and answers are not saved."
- The panel's screen turns (the latest 16) are held in memory, wiped when
  dropped and cleared when the session ends.
- Every screen turn leaves one screen ask receipt, whatever happened, with
  `origin: "voice"`; typed ones say `typed`. It holds no word of the
  transcript, screen or answer. The voice session receipt is unchanged and
  counts the turn.
- Frames and screen text stay in memory as before. Nothing is logged.

A turn that is refused the operation gate (`Busy`) ends the session before any
screen question is made, so it leaves only the session receipt.

## Authority

The policy admits one more mixture, `builtin.voice-screen-question/1`: exactly
the screen input classes of a microphone transcript, processing only, for the
session, with no destination. No new command or window permission was added:
`voice_conversation_control` takes `include_screen` and `exclude_screen`. The
gesture the engine requires is the user's switch.

No resource governor was added. Priorities are those of 06-C2b.

## Verification

Linux, release profile, offline.

| Check | Result |
| --- | --- |
| `cargo fmt --all --check`, Clippy with warnings denied (workspace, all targets) | clean |
| `cargo test --release --workspace --locked` | passed, see the report of the stage |
| Frontend `npm test`, `typecheck`, `build` | passed |

### Real models

`live_voice::measure::measure_voice_screen_turns` ([harness](stage-06-e-measure/README.md))
runs the app's voice session loop with real PipeWire capture and playback,
Whisper Base, the screen model with Tesseract, Kokoro and a loaded Chat model
(LFM2.5-1.2B Q4_K_M). Questions are Flite speech (offline, no microphone)
played into a virtual microphone; screens are the 06-C2b synthetic dense and
sparse screens. Each session makes an ordinary turn, the screen turns of its
group, and an ordinary turn. Two complete runs (13 screen turns each).
Times are from the end of speech as the turn detector found it, in ms.

| | Turns | Transcript | First text | Screen answer | First audio |
| --- | --- | --- | --- | --- | --- |
| Dense, run 1 | 8 | median 1861, max 2831 | 11076, 12780 | 11243, 13853 | **16111, 20922** |
| Dense, run 2 | 8 | 1853, 1971 | 10779, 12789 | 11237, 13428 | **16037, 20495** |
| Sparse, run 1 | 5 | 1784, 1827 | 5838, 5995 | 5938, 6134 | 9639, 10895 |
| Sparse, run 2 | 5 | 1798, 1848 | 5912, 6206 | 5954, 6297 | 9533, 10972 |

(median, max.) The screen part (OCR, picture, prompt, answer) is most of the
time; first audio then follows the answer by about 4.5 to 7 s (Kokoro starts
only after the answer, then the first sentence is synthesized). The ordinary
turns first spoke after 5.7 to 6.8 s. Every screen turn left a receipt with
`origin: "voice"`; every session's saved Chat held exactly the ordinary turns
(4 messages per conversation, none from screen turns).

Sanity only: 10 of 13 text lookups matched the expected value, in both runs.
The three misses were an answer cut at the token limit, and two questions Whisper
mis-heard ("the Sun awarded", "the very branch"). No accuracy claim is made.

### Memory

Peak proportional set size (PSS) of this program and the helpers it starts, in
MiB, over the whole run; `app` includes the loaded Chat model. The window's own
processes are not part of the harness and are not counted.

| Stage | Run 1 | Run 2 | Made up of (run 2) |
| --- | --- | --- | --- |
| Engine only | 143 | 143 | |
| Chat model loaded | 1260 | 1257 | app |
| Screen model loading | 2967 | 3010 | app 1295, screen helper 1715 |
| Watching, idle | 3083 | 3140 | app 1323, helper 1817 |
| Ordinary voice turn | 3470 | 3528 | + Kokoro 391 |
| Screen turn, dense | 3539 | **3629** | app 1308, helper 1816, Kokoro 504 |
| Screen turn, sparse | 3479 | 3535 | |

The peak is 3.5 GiB, under the 10 GiB threshold. Whisper and Tesseract are
short-lived and never overlapped the largest total, so they are not in that
breakdown. (The Whisper worker and Tesseract hide their proportional size, so a
resident-size fallback was added; they still never made a peak.)

### A threshold tripped

**First audio on a dense screen passed 20 s** in both runs (max 20.9 s and
20.5 s; three of sixteen dense turns at or above 20 s), with a median of 16 s.
As decided, no resource governor was built. Options, none built:

1. Start Kokoro (process and asset load) while the screen model works, so it is
   ready when the answer arrives. Built in
   [Stage H1](stage-h1-packaging-and-latency.md): it cut about 1.6 s from the
   median and more from the tail; the 13 s target was still not met.
2. Start speaking the first sentence while the rest of a long answer is still
   being produced. Cut answers (the slowest) would gain most.
3. A lower token cap for spoken screen answers. This touches the frozen
   screen budget and was not considered.
4. Accept it and say that a dense screen takes about 16 s to answer aloud.

## Not verified

- A real microphone, speakers or window. The indicator was marked by the
  harness, the confirmation dialog was skipped and the switch was set directly,
  so the switch in the window and the dialog flow are covered by component and
  unit tests only.
- Starting screen watching while a voice session runs: from the code, its
  dialog takes focus and revokes the voice session. Not observed.
- Memory of the window's processes, and PSS of the Whisper worker and
  Tesseract.
- Interruption in headphones by speech with real audio (unit tests only).
- X11, a Debian package, and any real person's speech: questions were
  synthetic.
- The harness was run with `--test-threads=1` on one machine.
