# Stage 06-C2a screen ask pipeline

One question about one screen frame is now answered from the picture and from
the text recognised in it (method C2 of the 06-C1b measurement). Capture, the
watching lease UI, Chat and voice integration and packaging the helper are not
part of this stage, so nothing in the app starts a vision job yet. Engine and
helper facts not listed here are as in
[06-C1](stage-06-c1-screen-vision.md).

**Since [06-C2a2](stage-06-c2a2-two-phase.md)** the text is read while the
picture is encoded, in two phases, the budget is 1200 tokens and a text that
fits is sent whole. The pipeline, selection, latency and limits below describe
06-C2a.

## Pipeline

`Engine::answer_screen_question` takes the session, the user gesture, the
question and frame, a `ScreenReader` and a `VisionRuntime`.

1. The same permission checks, operation gate and session `vision-inference`
   slot as 06-C1. Nothing is read before they pass.
2. `agent_tools::screen_text::ScreenOcr` encodes the frame as a PNG in memory
   and runs the existing sandboxed Tesseract (`eng`, `tessdata_fast`, one
   thread). One frame may take at most 30 s.
3. The text is cleaned: control characters become spaces, display-reordering
   marks are removed, blank lines are dropped.
4. The helper counts each line's tokens with the vision model's tokenizer.
5. Lines are chosen (below), and the helper sees the 512 px picture followed by
   one instruction sentence, the chosen lines under "Text read from the
   screen:", and the question.
6. At most 64 new tokens. An answer that reaches the limit is marked as cut.

Cancellation and the end of the session are checked before reading, while
Tesseract runs (it is killed), while lines are counted and while the model
works. The gate and slot are freed only when the job returns.

### Line selection

Distinct words shared between a line and the question, case ignored, split at
anything that is not a letter or digit, one trailing "s" removed, stopwords
removed from the question. Lines sharing more words come first, ties and lines
sharing none in reading order; a line that does not fit is skipped. When no line
shares a word this is reading order from the top. The chosen lines are sent in
reading order.

Two limits apply: 600 tokens of the vision model's tokenizer, and 4 KiB. Tokens
are counted exactly rather than estimated (a byte-based estimate differed from
the measured selection by many lines), one line at a time with its line break,
and the sum may reach 601 so that the text's last break is on top of the 600
that 06-C1b measured. This reproduced the measured selection on all 39
questions. The sum counts lines separately, so if the tokenizer joined a line
break to a following character differently the sent text could differ from the
sum by a token.

## Untrusted text

The screen's text and the question are data. llama.cpp's `parse_special=false`
skips only control and unknown tokens: user-defined tokens are still read from
plain text. In the app's local text model these include `<think>` and
`</think>`. The vision model's only user-defined tokens are the words `Mathias`
and `python`, so for it every markup token is a control token and the setting
alone keeps them out; the helper does not depend on that. It

- renders the chat template around the picture marker and a placeholder, never
  around the prompt, and requires the placeholder directly after the one marker;
- gives the multimodal tokenizer only the template text before the prompt;
- tokenizes the prompt without special tokens, and cuts it wherever the text of
  a markup-shaped special token begins, so no piece holds a whole one;
- accepts at most 8 KiB of prompt without control characters other than line
  breaks.

Tests assert on token sequences: with a stand-in tokenizer in `prompt.rs`, and
with the real vocabulary in an ignored test of `model.rs`. That test, on the
pinned model, found no special token in text holding every special token's
text, and composed an ordinary prompt into the same tokens as tokenizing it
whole.

This protects the template's structure only. Text on screen that reads as an
instruction still reaches the model as words and may influence its answer; the
answer is model output over screen content and grants nothing.

## Privacy and receipts

The frame is `core.screen-image` and the text `core.screen-text`; the policy
rule and the answer's labels include both. Frame, PNG, text, selection and
prompt live in memory and are dropped when the job ends. The engine's, the
adapter's and the frame's buffers are wiped; Tesseract's sandbox pipes, the PNG
encoder's internal buffers, the helper's token lists and llama.cpp's buffers
are freed without wiping.

The receipt holds the outcome (`answered` or `cut`), the reader's version, byte,
line and token counts, whether any line shared a word with the question, and
durations. It holds no pixels or text.

The policy now refuses a destination for `core.screen-vision/1` whatever grant
is asked for; before this stage a grant could be issued for such a request. A
static test checks that the pipeline's sources name nothing that reaches a
network. **The vision helper was not sandboxed at this stage**, so nothing at
the operating-system level stopped that process from opening a socket. It has
run in a sandbox with no network since [Stage H2a](stage-h2a-hardening.md).

## Experiments

Both rules were written before their runs. Synthetic 1920x1080 screens of
06-C1b, i5-8500, Tesseract 5.5.0 on one thread.

### Recovering highlighted text

A second OCR pass over a colour-inverted copy, adding lines the first pass did
not find. Run with the product's Tesseract arguments, outside the sandbox. Adopt
only if it recovers at least half of the missing highlighted items, adds at most
1.0 s median OCR time and at most 5% spurious lines.

| Measure | Result | Rule | Met |
| --- | --- | --- | --- |
| Highlighted items recovered | 1 of 7 | at least 4 | no |
| Added OCR time, dense frames, median | 1.78 s (1.17–2.71) | at most 1.0 s | no |
| Spurious added lines, dense frames | 3 of 246 (1.2%) | at most 5% | yes |

**Not adopted.** `invoice.rs`, code line 27, "Book a visit", "Leiden", "Retry"
and "Galle" are still missing from the recognised text.

### Reading the text while the picture is encoded

OCR on its own thread beside a vision job of one output token, against the two
in sequence, four repeats on each dense frame in alternating order, model
loaded, load average 4.1–4.8. Adopt only if it saves at least 1.0 s median per
ask without slowing image encode or prompt evaluation by more than 10%.

| Median over 16 pairs | Sequential | Parallel | Change |
| --- | ---: | ---: | ---: |
| OCR | 1.94 s | 2.03 s | +5.1% |
| Image encode | 3.07 s | 3.17 s | +3.2% |
| Prompt evaluation | 3.80 s | 3.79 s | −0.2% |
| Both steps | 8.91 s | 7.05 s | saves 1.79 s (1.12–2.34) |

**The rule is met, and it is not adopted yet.** The product cannot do this with
one request: the prompt needs the text, so the helper would have to encode the
picture first and receive the prompt afterwards. That two-phase protocol was not
built. This measurement shows that OCR fits inside image encoding on these
frames; it is not a timing of a whole parallel ask. The product reads the text
first.

## Real-model measurement

One run of the product path at commit `239cced` (product code), 512 px, pinned
model files, scored by hand with the 06-C1b rules. The screens favour this
method as recorded in 06-C1b: the frozen questions reuse on-screen words.

### Accuracy

| Questions | 06-C2a | C2 in 06-C1b |
| --- | ---: | ---: |
| Text, all | 13/13 | 13/13 |
| Visual, all | 3/13 | 4/13 |
| Count, all | 5/13 | 6/13 |
| Total | 21/39 | 23/39 |
| Dense screens | 11/24 | 11/24 |
| Older screens | 10/15 | 12/15 |
| Older screens, visual and count | 5/10 | 7/10 |

The acceptance bar (text at least 12/13, total within 3 of 23) is met. The two
answers lost are a toggle count and a highlighted line number on the older
screens; the cause was not investigated. No answer was cut. None of the 18 wrong
answers said it was unsure.

### Paraphrased questions

Ten questions on the dense screens, written before the run to avoid on-screen
words: **2 of 10** (text 2/6, visual 0/2, count 0/2). The same ten in their
frozen wording scored 7 of 10 overall and 6 of 6 on text.

| Question | Selection | Expected text sent | Result |
| --- | --- | --- | --- |
| editor-q1 | from the top | no | wrong |
| editor-q2 | from the top | yes | wrong |
| editor-q3 | from the top | not recognised | wrong |
| terminal-q1 | from the top | no | wrong |
| terminal-q2 | from the top | no | wrong, said it could not answer, cut |
| terminal-q6 | from the top | count question | wrong |
| webpage-q2 | from the top | yes | right |
| webpage-q6 | from the top | count question | wrong |
| sheet-q2 | matched `2093` | yes | right |
| sheet-q4 | from the top | no | wrong |

Nine of ten shared no word with any line. On dense screens the 600 tokens then
hold only the upper part (13 of 37 to 75 of 91 lines), so what is lower on the
screen never reaches the model. **Word overlap is brittle: the 13 of 13 text
result depends on questions that reuse what is on screen.** Which text was sent
was rebuilt from the 06-C1b recognised text and the model's tokenizer; the line,
token and byte counts agreed with the receipt on all 49 asks.

### Latency

Seconds, median (range), warm helper, sequential OCR, no voice turn.

| Step | Dense, n=23 | Older screens, n=15 |
| --- | --- | --- |
| OCR | 1.86 (1.33–2.41) | 0.33 (0.29–0.39) |
| Selection, with token counting | 0.01 | 0.01 |
| Template and prompt tokenizing | under 0.001 | under 0.001 |
| Image preprocessing and encode | 3.08 (3.06–3.20) | 3.07 (3.06–3.16) |
| Prompt evaluation | 3.84 (3.78–3.92) | 0.56 (0.49–0.98) |
| First text | 8.95 (8.29–9.56) | 4.13 (3.95–4.51) |
| Total | 9.11 (8.38–9.89) | 4.31 (4.01–4.56) |
| 1-minute load average | 2.1–5.6 | 4.6–5.2 |

The load average includes the run's own threads. **The first ask, which loads
the model, took 14.3 s (4.5 s loading)**; the helper unloads after two idle
minutes. The paraphrases took 9.21 s median; two took over 10 s (10.14 s, and
10.96 s for the answer cut at 64 tokens). Peak helper memory was 1.89 GiB.
Cancelling during image encoding returned after 599 ms and ended the helper;
during the answer, after 30 ms and kept it.

### Running it

```bash
AGENT_VISION_WORKER=target/release/agent-vision-worker AGENT_VISION_MODEL=… AGENT_VISION_MMPROJ=… AGENT_VISION_FRAMES=… AGENT_VISION_PARAPHRASES=… cargo test --release -p engine --lib --locked -- --ignored --exact live::vision::tests::the_real_model_answers_questions_about_synthetic_screens --nocapture
```

`AGENT_VISION_FRAMES` holds `manifest.json` and one `<id>.ppm` for each screen;
`AGENT_VISION_PARAPHRASES` is a list of `{screen, id, q}`. The test prints the
answers for hand scoring and asserts none of them. Logs, marks and scripts are in
`agent-measure-evidence-06c2a/` beside the repository.

## Known limits

- Questions that share no word with the screen see only its upper part.
- Highlighted text is still dropped by OCR; visual and count answers are weak
  and wrong answers are stated confidently.
- The first ask after the helper unloads takes about 14 s.
- The helper was not sandboxed (it is since [Stage H2a](stage-h2a-hardening.md)).
- Not measured: real captured screens, other languages or hardware.
