# Stage 06-C1 local screen vision

A local engine for answering one question about one screen frame, and the
optional download of its model. Screen capture, the watching lease UI and Chat
integration belong to 06-C2, so nothing in the app starts a vision job yet.

[06-C2a](stage-06-c2a-screen-ask.md) changed how a question is answered: screen
text is read and sent with the picture, the answer limit is 64 tokens and the
helper counts tokens and tokenizes the prompt differently. The measurements
below describe 06-C1.

## Design

| Part | Role |
| --- | --- |
| `agent_core::vision` | The `core.screen-vision/1` capability, limits, the `VisionRuntime` interface, data classes and the helper protocol |
| `agent-vision-worker` | Helper process running llama.cpp's multimodal library, and the host code that supervises it |
| `engine::live::vision` | `Engine::answer_screen_question` |
| `engine::downloads` | The two-file "Screen vision" catalog item |

`answer_screen_question` needs a user gesture and an active portal screen
watching session of the same engine. It reserves the engine's operation gate,
so a job never runs beside a voice turn or another operation, and a voice turn
that starts during a job is refused as busy. The screen session already holds
the one `vision-inference` governor slot for its lease. The job shares that
claim instead of taking a second one, so the slot stays held until the job
returns even if the session closes first.

The policy rule `builtin.screen-question/1` allows processing only, retention
for the session only, and exactly screen image, typed user input and system
text (06-C2a added screen text). Answers carry those classes plus model output. Ending the
session, lease expiry or cancellation stops the job and returns no answer.
Empty answers, answers over 8 KiB and answers containing thinking tags are
refused. Pieces are passed on as they arrive, so a caller must drop them when
the job returns an error.

The receipt lives in memory and holds the session, grant, locality
(on-device), model id, frame size, sent size, token counts and timings. It
holds no pixels or text. This stage stores nothing and adds no network request
apart from the model download.

### Helper process

The host starts at most one helper and sends `Load`, `Observe` (RGB or BGRx
frame with width, height and stride, prompt, token limit, longest side),
`Cancel`, `Unload` and `Shutdown`. The helper answers with `Loaded`, `Text`,
`Done` (tokens and timings), `Failed` or `Unloaded`.

It downscales by integer area averaging and never enlarges, then wipes the
received frame; the downscaled copy and the host's buffers are wiped on drop.
Thinking is disabled in the chat template, sampling is greedy, it uses four
threads, and every job gets a new 4096-token context.

| Limit | Value |
| --- | --- |
| Idle time before the helper exits | 120 s |
| Model load | 60 s |
| One job | 90 s |
| Wait for a cancelled job before killing the helper | 500 ms |
| Longest side, accepted range | 64 to 1024 px |
| Answer tokens asked for by the engine | 64 (128 before 06-C2a) |

A crash, hang or load failure returns a typed error and the next job starts a
new helper. A reused helper that exits cleanly before replying, as at the idle
limit, is replaced once.

### Containment

The same as the speech helpers: a private socket pair as standard input and
output, an empty environment, discarded standard error, no core dumps, a kill
signal when the spawning thread or the app ends, and the two model files passed
as already opened read-only descriptors.

This was not a sandbox when 06-C1 was written: there was no network namespace
or filesystem restriction, so the containment above did not deny network or
file access. **Stage H2a changed that.** The helper now always runs in a
bubblewrap sandbox with no network at all, no files but its own binary and
the system libraries, and nothing writable but a small tmpfs; it is not
started where that cannot be made. See
[Stage H2a](stage-h2a-hardening.md). The helper's own code still makes no
network request, and its descriptors still keep the model paths out of the
protocol.

## Model

| File | Bytes | SHA-256 |
| --- | ---: | --- |
| `LFM2.5-VL-1.6B-Q4_K_M.gguf` | 730,896,256 | `aefc3c97c9eb30d9c0dd6af4c38250f5f5106b57c8cf92de7914c7d0a9c94da2` |
| `mmproj-LFM2.5-VL-1.6b-Q8_0.gguf` | 583,109,888 | `2ce89e610c56f3198ece2b86cf61743a08b9307279c89125eb2412ebb908689d` |

Both come from `huggingface.co/LiquidAI/LFM2.5-VL-1.6B-GGUF` at revision
`36fc16bc95133424921bcc3da009e83b2f23ffb5`, under the LFM Open License v1.0,
which does not license commercial use by organizations with annual revenue of
US$10 million or more (qualified non-profits are exempt for non-commercial or
research use). The app shows this in Models and in About & Licenses and links
the published text; it does not carry a copy.

The pair is one optional item, started by the user, Linux only. A manifest
entry may now name a `companion` file. The files download one after the other
under one transfer, each with its own consent, record and SHA-256 check; no
database migration was needed. The item is installed only when both are. Retry
fetches what is missing, and discard or remove deletes both.
`Engine::open_verified_vision_model` hashes both again before handing them
over.

## Resolution

The rule was: the smallest longest side, up to 1024 px, that answers at least
80% of text lookups. **No size met it.** `VISION_LONGEST_SIDE` is therefore a
provisional 512 and needs an owner decision.

Four synthetic 1920x1080 screens (code editor, terminal, web page,
spreadsheet) with 12 to 14 px text and two lookups each. LFM2.5-VL-1.6B on the
app's llama.cpp (`llama-cpp-2` 0.1.161, `mtmd`), i5-8500, four threads, greedy,
the helper's downscaler, three runs. Medians with ranges. Answers were the same
in every run, with median lengths of 2 to 5 tokens.

| Longest side | Correct | Image tokens | First token | Total |
| --- | ---: | ---: | ---: | ---: |
| 512 | 0 of 8 | 144 | 3.37 s (3.27–3.92) | 3.54 s (3.31–4.00) |
| 768 | 1 of 8 | 252 | 5.99 s (5.81–6.57) | 6.07 s (5.84–6.60) |
| 1024 | 2 of 8 | 764, in three parts | 17.71 s (17.25–19.14) | 17.85 s (17.37–19.35) |

At 1024 px the terminal text is readable by eye, and the model still answered
"0" for exit code 137 and "80" for port 5817.

Control: the same harness on the 06-C0 screens (1366x768, larger text) scored
14 of 15 at 512 px on that spike's resized images, with the same single miss,
and 13 of 15 at 512 and 768 px with this downscaler. All five text lookups were
right each time.

An extra single run used six 960x720 regions of the dense screens, each
holding an answer and chosen by hand:

| Longest side | Correct | Median first token |
| --- | ---: | ---: |
| 512 | 3 of 8 | 4.4 s |
| 768 | 4 of 8 | 5.5 s |
| 960 (native) | 7 of 8 | 40.4 s |

So on this model, small screen text is read mostly at native size, and that was
slow. Options to decide before 06-C2: accept large text only; send a window or
selected region (accurate here only at native size and about 40 s); use OCR for
text lookups beside vision (not measured on these screens); or evaluate another
model. SmolVLM2-500M is a lighter model that loads here; 06-C0 scored it 8 of
15 at 512 px, and it was not measured on these screens.

## Real-model run through the engine

The ignored test ran once on the 15 large-text 06-C0 questions, three times
over, at 512 px with model files already in the page cache.

| Measure | 06-C1 engine | 06-C0 spike |
| --- | ---: | ---: |
| 64 tokens, first token, n=3 | 3.34 s (3.24–3.37) | 3.31 s (3.23–3.35) |
| 64 tokens, total, n=3 | 5.17 s (5.12–5.24) | 5.31 s (5.27–5.33) |
| Image tokens | 144 | 144 |
| Peak resident memory | 1.84 GiB | 1.87 GiB |

Short answers (n=44, warm) took a median 3.29 s to the first token and 3.35 s
in total; 39 of 45 were correct. Loading took 0.70 s. One cancellation during
image encoding returned 595 ms after it was requested and ended the helper; one
during the answer returned after 230 ms and kept it.

The screens and measurement scripts are in `agent-measure-evidence-06c1/`
beside the repository. The test has since been replaced by the one described in
06-C2a.

## Known limits

- Small text is often misread, with a confident wrong answer.
- Image encoding cannot be interrupted, so cancelling during it kills the
  helper and the next job reloads the model.
- llama.cpp's own buffers are freed but not wiped, and memory may be swapped.
  The helper stays loaded for up to two minutes after a job. For INV-11, 06-C2
  should call `VisionWorker::unload` when watching ends.
- The app does not bundle or locate the helper yet.
- The helper dies with the thread that started it, so 06-C2 should run jobs on
  one long-lived thread.
- Only typed questions pass the policy rule. A spoken question during a voice
  turn also needs to share that turn's operation reservation.
- Not measured or tested: real captured screens, other hardware, GPU, the live
  download of this pair through the app, and death of the host process.
