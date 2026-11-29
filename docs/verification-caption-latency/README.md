# Live caption responsiveness

Baseline is `44dfd69`. Both packaged runs use the same Whisper Base Multilingual file, synthetic speech routed through disposable PipeWire audio nodes and the same Intel Core i5-8500 CPU. The fixture uses a private X11 session and profile. The native speech model is ready before the revised run reports capture readiness.

The window keeps one provisional row. The resident Whisper worker decodes a growing audio prefix, beginning at about 1.0 s of buffered audio for a selected language and 1.4 s for automatic detection. Preview opportunities are 800 ms apart during sustained speech. The interval can increase to 2.4 s when decoding cost rises. A new snapshot replaces older pending preview work. Previews use a single decoding attempt. Final windows retain Whisper’s fallback attempts. A completed window has priority over pending previews and invalidates late responses for that window.

A preview can commit matching interior segments when consecutive hypotheses agree on the text and their timestamps remain close. The trailing segment stays provisional until a boundary. The normal boundary still uses 350 ms of quiet. A window that has reached 3.5 s can close at a 180 ms quiet gap without replaying that audio. Continuous speech has a six-second cap with 1.2 s of trailing context carried into the next window. Finalized segment IDs, source-relative timestamps and inherited labels go through the existing transcript and translation path. Pause, Stop, indicator loss and close clear provisional text.

Automatic detection uses the resident Whisper state with a compact initial encoder context. The worker keeps the language after two matching detections with at least 50% model confidence and some recognized text. The later detection requires at least 1.7 s of buffered audio. An explicitly selected language bypasses this step. Resume starts a new recognition run.

## Packaged measurements

| Measurement | Baseline | Progressive |
| --- | ---: | ---: |
| English microphone capture ready after Start | 669 ms | 929 ms, including Whisper preparation |
| First visible text after capture readiness, English microphone | 5.73 s, finalized text | 1.66 s, provisional text |
| First provisional text after speech onset | No provisional text | 1.49 s with automatic detection for English, 1.13 s with Spanish selected |
| First useful English update after speech onset | No provisional text | 2.28 s in the measured run |
| English microphone speech end → final | 2.12 s | 573 ms |
| Sustained English system audio, first text after capture readiness | 5.68 s, finalized text | 1.46 s, provisional text |
| Sustained final-window latency after last detected speech, median / p95 | 366 / 617 ms | 542 / 707 ms |
| Same-window intervals between changed previews, median / p95 | No provisional text | 853 / 1,244 ms across 86 intervals |
| Sustained audio backlog | 121.57 s captured, zero skipped, empty final queue at checkpoint | 121.55 s captured, zero skipped, empty final queue at checkpoint |
| Sustained Whisper CPU, as a share of one core | 22% | 94% |
| Sustained Whisper peak resident memory | 209 MiB | 213 MiB |

The revised sustained run showed 111 draft updates and 38 finalized segments from 25 completed windows. The longer bound and additional decoding raised sustained final-window latency while text became visible earlier. Short automatic-language prefixes remain a limitation. Whisper initially chose Welsh in the measured English microphone run and revised to English on its next update. A diagnostic replay of that fixture also produced a useful first English draft at 1.33 s. Explicit Spanish kept its selected language in the packaged run.

With an injected 8.5 s delay, the fixture reported 6.0 s of skipped audio, eventually finalized a segment, and disconnected capture in 8 ms after Stop. The lifecycle fixture passed real microphone and system-audio selection, silence and broadband noise, partial replacement, finalized-only LFM translation, Pause, Resume, Stop, indicator loss, device loss and close. The private profiles contained no recorded audio.

Four engine caption tests, four desktop windowing tests, the caption translation queue test and three frontend speech tests passed. Formatting, affected-target Clippy, the frontend production build with TypeScript checking, and the optimized Linux build passed. The production executable opened Live captions in the isolated X11 profile. A direct real-model check also verified the existing dictation wire protocol. Physical audio devices and Wayland were outside these runs.

## Boundary comparison

An offline diagnostic replay used the same 159-word synthetic English passage for both window shapes. It sent the respective final windows through the exact local Whisper worker and aligned normalized words against the script. The timing and scheduling tests below use the packaged desktop and PipeWire separately.

| Final-window replay | Insertions | Deletions | Substitutions | Word error rate |
| --- | ---: | ---: | ---: | ---: |
| Five seconds with 800 ms overlap | 34 | 0 | 13 | 29.6% |
| Six-second cap with quiet cuts and 1.2 s hard-cut overlap | 5 | 0 | 12 | 10.7% |

Many insertions were repeated words near a forced boundary. Both runs produced wording errors. English, Spanish, and French worker probes also showed that short prefixes can be wrong or empty before more audio arrives. The improvement in this replay describes the synthetic material and does not establish a general recognition accuracy rate.

## Reproduction

Build the frontend, speech worker and packaged desktop test binary. Run the Stage 05-C fixture once per checkpoint using identical local model and WAV paths. The revised fixture adds checks for provisional rendering, in-place revisions, explicit Spanish previews, Pause cleanup and finalized-only translation with an available curated LFM file.

```sh
npm --prefix apps/desktop run build
cargo build --release --locked -p agent-speech-worker
cargo test --release --locked -p local-first-ai-agent --features tauri/custom-protocol --no-run
docs/verification-05-c/make-samples.sh /tmp/caption-samples
docs/verification-05-c/run-fixture.sh /path/to/desktop-test-binary /path/to/ggml-base.bin /path/to/lfm.gguf /tmp/caption-samples
docs/verification-05-c/run-fixture.sh /path/to/desktop-test-binary /path/to/ggml-base.bin /path/to/lfm.gguf /tmp/caption-samples overload
```
