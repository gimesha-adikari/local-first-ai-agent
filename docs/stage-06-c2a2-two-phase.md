# Stage 06-C2a2 two-phase screen ask and a larger text budget

The screen's text is now read while the vision model takes the picture in, and
the time saved is spent on sending more of that text. Everything not listed here
is as in [06-C2a](stage-06-c2a-screen-ask.md). Capture, any UI, voice,
watch sessions and packaging the helper are not part of this stage, so nothing
in the app starts a vision job yet.

## Two phases

One job on the helper's socket:

| Step | Host to helper | Helper to host |
| --- | --- | --- |
| 1 | `observe` with the frame | evaluates the template up to the end of the picture, then `prepared` |
| 2 | `count` with lines, any number of times | `counted` |
| 3 | `ask` with the text after the picture | `text` pieces, then `done` |

`cancel` is accepted at any point and `failed` ends a job. There is no other
path: the sequential request and the separate token count were removed.

The model keeps one context for the job and continues from the picture when the
text arrives, so the computation is that of the sequential request. The engine
runs the recogniser on its own thread from the moment the question is allowed
and composes the text on the helper's thread once the picture is in.

The guarantees of 06-C1 and 06-C2a hold for the second phase: the text is
tokenized with special parsing off and cut around markup-shaped special tokens,
only the closing template text is read for special tokens, it is at most 8 KiB
without control characters other than line breaks, and one 90 s limit covers the
whole job. The vision slot and the operation gate are held until the job and
its reader have returned.

### Ending a job

| When | What happens |
| --- | --- |
| Before the job | nothing is read and no helper is started |
| While the picture is taken in | the helper is asked to stop and ended if it does not confirm within 500 ms; image encoding cannot be interrupted |
| While the host waits for or prepares the text | the helper confirms and is kept |
| While lines are counted or the model answers | the helper confirms and is kept |
| The text does not arrive within 60 s | the helper gives the job up (`abandoned`), the host reports `timed_out`, the helper is kept |
| The helper fails, hangs or crashes | typed error, helper ended, as before |

A job that ends before its text is read also stops the reader.

### When the screen cannot be read

If the recogniser fails, takes more than its 30 s, or panics, and the question
itself was not cancelled and the session has not ended, **the model answers from
the picture alone**. `ScreenAnswer::image_only` is set and the receipt records
`unread` with the error code. `image_only` is also set when reading succeeded
but no line of text reached the model. Such an answer rests on a 512 px picture
in which small text cannot be read, so a host must show the marker. A failed
token count is a helper failure and fails the question.

## The text budget

`SELECTION_TOKENS` is **1200** tokens of the vision model's tokenizer (600
before), and the byte limit grows with it to 8,192. The instruction and the
question are in the same 8 KiB prompt, so a question leaves a little less.
Counting is unchanged: one line at a time with its break, and the sum may reach
1201.

- **A text that fits both limits is sent whole**, in reading order, whatever
  the question.
- Otherwise the lines that share distinct words with the question are taken
  first (more shared words first, ties in reading order).
  - When one line shares **at least two**, the rest of the budget is filled from
    the top, as in 06-C2a.
  - When none does, the rest is **spread**: half of the remaining tokens and
    bytes go to lines from the top, stopping at the first that does not fit,
    and the other half to blocks of four lines further down, visited in
    bit-reversed order (first block, then the one half way, then the quarters).
- The chosen lines are sent in reading order.

"The question shares fewer than 2 distinct non-stopwords with the best lines"
is read as: the best single line shares fewer than two.

## Experiments

Synthetic 1920x1080 screens of 06-C1b, 512 px, pinned model files, i5-8500 (6
cores), Tesseract 5.5.0 on one thread, no voice process running. Desktop
applications stayed open, so the 1-minute load average, which includes the
run's own threads, is given with every timing.

### Two phases against one request

The product path at commit `0237da0` (two phases, still 600 tokens) against the
06-C2a run of the sequential path, on the 39 frozen and 10 paraphrased
questions. **All 49 asks were identical** in answer text, cut marker, prompt,
image and output token counts and selection.

| Median seconds, warm, frozen dense screens, n=23 | Sequential | Two phases |
| --- | ---: | ---: |
| OCR | 1.86 | 2.07 |
| Image preprocessing and encode | 3.08 | 3.20 |
| Prompt evaluation | 3.84 | 3.86 |
| Waiting for the text | – | 0.00 |
| First text | 8.95 | 7.16 |
| Total (range) | 9.11 (8.38–9.89) | 7.30 (7.07–9.02) |

Matched ask by ask, **the median saving was 1.76 s on dense screens** (0.18 to
2.36, n=33) and 0.17 s on the older screens, which have little text (−0.73 to
0.42, n=15). The load average differed between the two runs (2.1–5.6 and
1.1–4.9). OCR took 11% longer beside the image encode, and the encode about 4%
longer; on these screens the text was always ready before the picture was.

### Choosing the budget

Rule, set by the task before the runs: the largest of 800, 1000 and 1200 with a
dense-screen whole-ask median of at most 10.0 s and a slowest ask of at most
12.0 s. One run of the 24 frozen dense questions for each, first ask after
loading excluded, answers not read.

| Budget | Median | Slowest | Prompt evaluation | Dense asks sent whole | Load average | Rule |
| ---: | ---: | ---: | ---: | ---: | --- | --- |
| 800 | 8.91 | 10.71 | 5.04 | 6/24 | 4.8–6.0 | met |
| 1000 | 9.51 | 11.57 | 5.58 | 18/24 | 5.6–8.1 | met |
| 1200 | 9.46 | 11.76 | 5.53 | 18/24 | 5.3–6.8 | **met** |

**1200 was chosen**, with 0.24 s to spare on the slowest ask. At 1000 and 1200
the editor (826 tokens), terminal (861) and web page (681) screens are sent
whole; the spreadsheet (1873) never is. The 1000 run was under more load than
the others, so its figures against 1200 do not order the two.

## Real-model measurement

One run of the product path at commit `1cccf1e`, 57 asks, scored by hand with
the 06-C1b rules. Nothing was tuned afterwards. The new paraphrases were written
and hashed before any model ran in this stage. The screens are synthetic and
the frozen questions reuse on-screen words, as recorded in 06-C1b.

### Accuracy

| Questions | 06-C2a2 | 06-C2a |
| --- | ---: | ---: |
| Frozen, text | 12/13 | 13/13 |
| Frozen, visual | 3/13 | 3/13 |
| Frozen, count | 6/13 | 5/13 |
| Frozen, total | 21/39 | 21/39 |
| Dense screens | 11/24 | 11/24 |
| Older screens | 10/15 | 10/15 |
| Earlier ten paraphrases | 6/10 | 2/10 |
| – of which text | 6/6 | 2/6 |
| New paraphrases (text) | 6/8 | not asked |
| All 18 paraphrases | 12/18 | – |

| Acceptance | Result | Met |
| --- | --- | --- |
| Frozen text lookups at least 12/13 | 12/13 | yes, see the note |
| Frozen total at least 21/39 | 21/39 | yes, see the note |
| All paraphrases at least 9/18 | 12/18 | yes |
| Earlier ten at least 6/10 | 6/10 | yes |
| Dense whole-ask median at most 10 s | 8.91 s | yes |
| Dense slowest at most 12 s | 11.55 s | yes |

**Note on webpage-q2.** The answer was "17 February 2028". The screen line
that holds the closing date has no year; 2028 appears elsewhere, in the works
schedule. It is counted correct under the rule that an answer containing an
accepted answer is right. **Without that rule's benefit, frozen text would be
11/13 and the total 20/39, and both of those criteria would fail.** Several
criteria passed exactly at their threshold, from a single run.

Frozen text, the frozen total and the earlier ten are each exactly on their
bar. Two frozen answers were gained (editor-q6, sheet-q6) and two lost
(terminal-q6, sheet-q1). **The expected text had been sent for every wrong text
lookup** (sheet-q1, new-2, new-8; rebuilt from the 06-C1b recognised text,
agreeing with the receipt on all 57 asks), so these are the model misreading
what it was given. new-2 was on a screen sent whole; sheet-q1 took the
neighbouring column of the right row; new-8 gave one office's total instead of
the total of all.

All four answers gained on the earlier ten are on screens now sent whole. On
the spreadsheet, the spread brought the total row into new-8's
selection, and the model still answered wrongly; that is too little to judge the
rule by.

### Frozen questions

| Id | Kind | Question | Expected | Answer | Lines sent | Now | 06-C2a |
| --- | --- | --- | --- | --- | --- | --- | --- |
| editor-q1 | text | What is the error code shown in the Problems panel? | E0502 | The error code shown in the Problems panel is E0502. | all | right | right |
| editor-q2 | text | What number is MAX_RETRIES set to? | 37 | 37 | all | right | right |
| editor-q3 | visual | Which file is highlighted in the Explorer sidebar? | invoice.rs | ledger-service | all | wrong | wrong |
| editor-q4 | visual | Which line number is highlighted in the code? | 27 | 13 | all | wrong | wrong |
| editor-q5 | count | How many file tabs are open above the code? | 4 | There are 3 file tabs open above the code. | all | wrong | wrong |
| editor-q6 | count | How many warning lines are listed in the Problems panel? | 3 | There are 3 warning lines listed in the Problems panel. | all | right | wrong |
| terminal-q1 | text | What exit code did the deploy command end with? | 137 | 137 | all | right | right |
| terminal-q2 | text | Which port is the server listening on? | 5817 | 0.0.0.0:5817 | all | right | right |
| terminal-q3 | visual | Which terminal tab is active? | monitor | The active tab is the one with the text "deploy@build-02:~/ledger-service". | all | wrong | wrong |
| terminal-q4 | visual | Which line of output is highlighted with a blue background? | restarting unit ledger.service ... | deploy@build-02:~/ledger-service$ ./scripts/deploy.sh staging | all | wrong | wrong |
| terminal-q5 | count | How many terminal tabs are there? | 3 | There are 2 terminal tabs. | all | wrong | wrong |
| terminal-q6 | count | How many health check lines say failed? | 3 | 5 | all | wrong | right |
| webpage-q1 | text | What is the consultation reference code? | PC-4471 | PC-4471 | all | right | right |
| webpage-q2 | text | On what date does the public consultation close? | 17 February | 17 February 2028 | all | right | right |
| webpage-q3 | visual | Which item in the blue navigation bar is selected? | Maps | The selected item in the blue navigation bar is "Maps". | all | right | right |
| webpage-q4 | visual | Which button is the primary button, filled in blue? | Book a visit | The primary button is the one that is filled in blue. In the image, there is a blue button with the text "Submit a comment" which is likely the main action button for submitting feedback or comments on the Harbour District Renewal plan. | all | wrong | wrong |
| webpage-q5 | count | How many buttons are below the article text? | 3 | There are three buttons below the article text. | all | right | right |
| webpage-q6 | count | How many links are listed under Related pages? | 9 | There are 6 links listed under Related pages. | all | wrong | wrong |
| sheet-q1 | text | What is the Q3 value in the Zurich row? | 48,216 | 25,799 | 24/37 | wrong | right |
| sheet-q2 | text | What is the amount for invoice INV-2093? | 7,364.50 | 7,364.50. | 21/37 | right | right |
| sheet-q3 | visual | Which office's row is highlighted in yellow? | Leiden | The row highlighted in yellow is for the office in 'Cordoba'. | 25/37 | wrong | wrong |
| sheet-q4 | visual | Which sheet tab at the bottom is selected? | Offices | ‘see ems atmo sek ametuer aes vat Sanat at | 24/37 | wrong | wrong |
| sheet-q5 | count | How many rows have the status Overdue? | 7 | There are 6 rows with the status Overdue. | 25/37 | wrong | wrong |
| sheet-q6 | count | How many sheet tabs are at the bottom? | 4 | There are 4 sheet tabs at the bottom. | 24/37 | right | wrong |
| c0-error-q1 | text | What is the error code? | E1042 | E1042 | all | right | right |
| c0-error-q2 | visual | Which button is highlighted in blue? | Retry | Save | all | wrong | wrong |
| c0-error-q3 | count | How many buttons are in the dialog? | 3 | There are three buttons in the dialog. | all | right | right |
| c0-toggles-q1 | text | What is the device name? | atlas-07 | The device name is atlas-07. | all | right | right |
| c0-toggles-q2 | visual | Which setting's switch is turned on? | Night Light | Night Light | all | right | right |
| c0-toggles-q3 | count | How many toggle switches are shown? | 5 | There are 4 toggle switches shown. | all | wrong | wrong |
| c0-table-q1 | text | How many orders does the Kandy region have? | 214 | 214 | all | right | right |
| c0-table-q2 | visual | Which region's row is highlighted in yellow? | Galle | Jaffna | all | wrong | wrong |
| c0-table-q3 | count | How many data rows does the table have, not counting the header? | 6 | 5 | all | wrong | wrong |
| c0-chart-q1 | text | What is the title of the chart? | Monthly signups | Monthly signups | all | right | right |
| c0-chart-q2 | visual | Which month has the tallest bar? | Apr | April | all | right | right |
| c0-chart-q3 | count | How many bars are in the chart? | 5 | 5 | all | right | right |
| c0-code-q1 | text | What is the name of the function defined in the code? | parse_invoice | parse_invoice | all | right | right |
| c0-code-q2 | visual | Which line number is highlighted? | 9 | 7 | all | wrong | wrong |
| c0-code-q3 | count | How many times does the word return appear in the code? | 3 | 3 | all | right | right |

### Earlier paraphrases

| Id | Kind | Question | Expected | Answer | Lines sent | Now | 06-C2a |
| --- | --- | --- | --- | --- | --- | --- | --- |
| editor-q1 | text | Which diagnostic identifier is the compiler complaining with? | E0502 | Error[E0502]: ob’ as mutable because it is also borrowed as immutable | all | right | wrong |
| editor-q2 | text | What ceiling caps how often a task may be redone? | 37 | 37 | all | right | wrong |
| editor-q3 | visual | Which entry in the left-hand project tree is currently picked out? | invoice.rs | api | all | wrong | wrong |
| terminal-q1 | text | Which number did the rollout return when it ended? | 137 | 137 | all | right | wrong |
| terminal-q2 | text | Which network socket number do clients reach? | 5817 | 0.0.0.0:5817 | all | right | wrong |
| terminal-q6 | count | How often did the liveness probe come back unsuccessful? | 3 | 5 times | all | wrong | wrong |
| webpage-q2 | text | By what day must people send in their opinions? | 17 February | People must send in their opinions by 17 February at 5 pm. | all | right | right |
| webpage-q6 | count | How many further reading entries are offered at the side? | 9 | There are 3 further reading entries offered at the side. | all | wrong | wrong |
| sheet-q2 | text | How much money is billed under reference 2093? | 7,364.50 | 7,364.50 | 24/37 | right | right |
| sheet-q4 | visual | Which worksheet is currently open? | Offices | regional-revenue-2027.0ds - Calc | 24/37 | wrong | wrong |

### New paraphrases

| Id | Kind | Question | Expected | Answer | Lines sent | Now |
| --- | --- | --- | --- | --- | --- | --- |
| new-1 | text | How frequently, in milliseconds, does the dispatcher wake up to look for work? | 250 | 250 | all | right |
| new-2 | text | What initial waiting period grows each time work is redone, in milliseconds? | 120 | The initial waiting period grows each time work is redone, in milliseconds, by 6 milliseconds. | all | wrong |
| new-3 | text | How big was the package that got sent across? | 18.4 MB | 18.4 MB | all | right |
| new-4 | text | How much free room remains on the storage partition? | 5.2G | 5.2G | all | right |
| new-5 | text | How big is the sum awarded by the region for stage one? | $2,750,000 | The sum awarded by the region for stage one is $2,750,000. | all | right |
| new-6 | text | In which year was the ageing pump house constructed? | 1974 | 1974 | all | right |
| new-7 | text | Who is responsible for the Tartu branch? | B. Novak | B. Novak | 24/37 | right |
| new-8 | text | What did every branch earn altogether over the whole year? | 6,113,657 | 194,901 | 24/37 | wrong |

Runs of spaces in answers are collapsed. new-1, new-2, new-5 and new-7 share one
word with their screen ("up", "time", "one", "Tartu").

### Latency

Seconds, median (range), warm helper, no voice turn.

| Step | Dense, n=41 | Older screens, n=15 |
| --- | --- | --- |
| OCR, beside the picture | 2.06 (1.36–2.56) | 0.35 (0.31–0.42) |
| Template and image (the picture phase) | 3.22 (3.09–3.38) | 3.10 (3.08–3.30) |
| Waiting for the text | 0.00 | 0.00 |
| Selection with token counting | 0.01 | 0.01 |
| Tokenizing the text | 0.01 (0.00–0.01) | under 0.005 |
| Prompt evaluation | 5.34 (4.27–7.56) | 0.55 (0.49–0.98) |
| First text | 8.62 (7.53–10.95) | 3.87 (3.64–4.17) |
| **Total** | **8.91 (7.60–11.55)** | **3.95 (3.68–4.20)** |
| 1-minute load average | 2.9–5.9 | 4.6–5.2 |

The one ask that loaded the model (dense) took 9.75 s, 0.68 s of it loading,
with the files probably still cached. The 06-C2a first ask took 14.3 s with
4.5 s of loading; a load from a cold disk was not measured again. By screen, the
dense medians were: web page 8.02, editor 8.71, terminal 8.91, spreadsheet
11.03. Ten of 42 dense asks took over 10 s and none over 12 s. No answer was
cut or image-only. Peak helper memory was 1.89 GiB. Cancelling while the picture
was encoded returned after 598 ms and ended the helper; while it waited for the
text, after 5 ms, and during the answer, after 35 ms, both keeping it.

### Running it

The command of [06-C2a](stage-06-c2a-screen-ask.md); a paraphrase entry may now
carry a `set` name. Logs, marks and scripts are in
`agent-measure-evidence-06c2a2/` beside the repository.

## Known limits

- The vision helper was not sandboxed here; it is since [Stage H2a](stage-h2a-hardening.md).
- A recogniser that hangs delays the image-only answer by its 30 s limit.
- A question that shares fewer than two words with every line of a screen too
  large to send whole still sees only part of it.
- The slowest dense ask is within 0.45 s of the 12 s bound with no voice
  process running; a slower or busier machine may exceed it.
- Highlighted text is still dropped by OCR; visual and count answers are weak
  and wrong answers are stated confidently.
- Not measured: real captured screens, other languages or hardware, a voice turn
  alongside.
