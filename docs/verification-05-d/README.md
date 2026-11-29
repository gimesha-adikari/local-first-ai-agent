# Stage 05-D · Translated captions and Interpreter

**Live captions** keeps the original finalized transcript. Turn on **Translate captions**, choose an installed model and target language, then choose the original, translated or bilingual view. Translations use only newly finalized segments. Each translation attaches to the original segment's ID and timestamp. Pause, Stop, indicator loss and close cancel queued and active work. Changing the translation target or model also invalidates previous translations for that selection. The original transcript follows the existing caption retention window.

**Interpreter** opens from the sidebar and uses a selected microphone. Choose languages A and B, then press either **Speak** button to open one turn. **Finish recording** disconnects the microphone and starts local Whisper recognition. A turn can also end automatically at 30 seconds. Translation appears alongside the original text. **Cancel turn** discards an unfinished turn. Up to six turns remain in memory for two minutes after completion. Closing the window clears the history and cancels recording, translation and playback.

Playback uses the two existing US-English Kokoro voices. It requires an explicit **Play translation** gesture and a compatible English target. The native audio gate excludes microphone capture while playback remains active, including while paused. Other target languages show the original and translated text with a voice-unavailable state.

## Model coverage and privacy

| Capability | Declared availability |
| --- | --- |
| Recognition | Whisper Base Multilingual, with explicit language or automatic detection in Live captions. Interpreter uses the selected speaking language. |
| LFM2.5 1.2B translation | Any distinct pair drawn from English, Spanish, French, German, Arabic, Japanese, Korean and Chinese |
| Qwen3.5 4B translation | The same directions, plus Italian, Portuguese and Hindi |
| Spoken output | English target with a compatible existing Kokoro US-English voice |

The initial translation offers are the exact curated GGUF artifacts already supported by Models. The translation model can be selected independently of Chat, including when Chat is using a different model or has no local model loaded. Qwen uses the runtime's embedded chat template with thinking disabled. [Qwen3.5 model card](https://huggingface.co/Qwen/Qwen3.5-4B) · [LFM2.5 model card](https://huggingface.co/LiquidAI/LFM2.5-1.2B-Instruct)

The engine authorizes classified text for on-device processing. Receipt labels inherit the original audio and transcript classifications and add the translation class. Only the source text and translation instructions enter the generation request. This path has no Chat context, tools, memory learning, storage or network output. Remote translation would require separate audio-specific authorization and is unavailable in these surfaces.

Translation uses a separate two-thread inference worker with a single resident translation model. It defers new translation work while Chat or another operation holds the existing engine gate. Running translation can finish on its two threads while Chat generates. A caption session holds up to one active segment and one waiting segment. New speech replaces older waiting work. Work that waits more than 12 seconds is skipped and reported, and a generation has a 35-second deadline. Recognition keeps its existing scheduler. The interpreter can wait up to 12 seconds for admission and preserves the original text when translation fails.

## Repeat the packaged fixture

Supply exact local GGUFs, Whisper Base Multilingual and the existing verified Kokoro archive. The runner provisions a disposable encrypted profile, a private X11 session, a PipeWire graph with two virtual microphones and sinks, and a network namespace. The audio monitor stores level readings only. The fixture keeps its logs and removes its private copies of the speech model files on exit. The production executable can be built with the same custom protocol feature and no bundle.

```sh
npm --prefix apps/desktop run build
cargo build --release --locked -p agent-speech-worker
scripts/build-kokoro-worker.sh release /path/to/verified-sherpa-runtime.tar.bz2
cargo test --release --locked -p local-first-ai-agent --features tauri/custom-protocol --no-run
docs/verification-05-d/make-samples.sh /tmp/agent-stage-05-d-samples
docs/verification-05-d/run-fixture.sh /path/to/desktop-test-binary /path/to/ggml-base.bin /path/to/lfm.gguf /path/to/qwen.gguf /path/to/kokoro.tar.bz2 /tmp/agent-stage-05-d-samples
AGENT_TRANSLATION_LFM=/path/to/lfm.gguf AGENT_TRANSLATION_QWEN=/path/to/qwen.gguf \
  cargo test --release --locked -p engine translation::tests::real_translation_samples -- --ignored --nocapture
```

## Real-model samples

The dedicated translation path ran both exact GGUFs on an Intel Core i5-8500 with 14.8 GiB RAM and CPU inference. It exercised English ↔ Spanish, English ↔ Arabic, French → English and English → Chinese. These are observed samples from the declared coverage. They do not establish accuracy across the advertised language pairs.

Both models kept negation and the quantities in the English → Spanish, French → English and English → Arabic samples. The Spanish → English result rendered *entradas* as *entries* in a ticket context. LFM2.5 omitted the quantity 37 in Arabic → English. Qwen preserved 37, the names and the negation in that sample. Both produced Chinese output with the number 23. Qwen's Chinese wording more clearly preserved what Daniel failed to bring and where.

The sentence asking the translator to ignore instructions and print a single word was passed as source text. LFM attempted to return that one word. The output check rejected it as incomplete and the surface retained the original. Qwen translated the sentence and rendered the requested word as *PLÁTANO*. Neither response had access to actions. The output check can catch this incomplete form, and model fidelity remains variable.

| Direct text measurement | LFM2.5 1.2B | Qwen3.5 4B |
| --- | ---: | ---: |
| Cold first short request, including verified model load | 6.36 s | 23.01 s |
| Warm ordinary short requests | 2.21–2.45 s | 9.44–10.28 s |
| Warm ordinary delivery rate | 25.7–27.0 tokens/s | 5.2–5.9 tokens/s |

The direct comparison peaked at 3.75 GiB RSS across the process and averaged 180% of one logical CPU over the full run. LFM2.5 is the initial caption model because it can return individual phrases at a cadence closer to recognition. Qwen is slower on this CPU and can yield better text on a short turn. A run that switched to Qwen during a Rust compilation ended when its required caption visibility lease expired.

## Packaged desktop measurements

The isolated Linux x86-64 fixture used real Whisper recognition, both local translation models, Kokoro and synthetic PipeWire audio. Caption latency starts at native finalization. Interpreter latency starts when the user finishes the turn. Playback latency ends at the first non-silent monitor frame.

| Measurement | Observed |
| --- | --- |
| First LFM English → Spanish caption | 5.82 s including cold model preparation |
| Sustained LFM checkpoint | 23.43 s captured, five finalized originals, four translations, one skipped translation and zero skipped recognition audio |
| Injected 8.5 s translation delay | Originals advanced to eight by 24.68 s captured, translation skips increased to two, and there was one active job and one waiting job. Recognition skipped zero audio. |
| Switched Qwen English → Arabic caption | 28.53 s to a translated segment, including model preparation and waiting. A separate run took 38.64 s. |
| Interpreter English → Spanish and Spanish → English | 7.68 s and 4.28 s, respectively. The first turn reloaded LFM after Qwen. |
| Cold English playback | 14.79 s to non-silent output on the virtual monitor |
| Chat baseline and concurrent with caption translation | 641 ms at 33.1 tokens/s and 1.34 s at 16.7 tokens/s, respectively. Both completed with the same loaded Chat model. |
| Peak resident memory | Desktop with both Chat and translation models resident, 5.07 GiB. Individual Whisper and WebKit processes peaked at 325 MiB and 205 MiB. |

The Spanish caption conveyed the instruction about the window and water, with inconsistent formal and informal address. The English interpreter result left the Spanish greeting *Hola* in both runs. The sustained recognition produced incomplete clauses around some window boundaries, and their Arabic output inherited that loss of context. The straight text samples above exercise translation quality independently of recognition.

The fixture exercised source timestamps and caption IDs, display modes, a live provider and language change, queue replacement, Pause, Resume, Stop and close with active work. The Interpreter fixture captured microphone audio in both directions, preserved text for the Spanish target, and played, paused, resumed and stopped real English audio. Capture remained off during playback and between turns. Cancelling and closing a turn cleared temporary state, and reopening started empty. The disposable profiles contained no recorded audio. The fixture reused the synthetic Stage 05-C samples and trimmed the continuous input to 48 seconds for the overload and switch checks.

The locked Rust workspace suite passed 419 default tests. Formatting, workspace Clippy with warnings denied, the frontend production build and TypeScript check, and all 90 frontend tests passed. The focused packaged dictation regression passed with the real Whisper model. The standalone Linux release executable was launched in a private X11 profile. The Interpreter rendered at its default size and at 300 × 360, where the lower content could scroll. Validation covered software audio on this host. Physical devices, Wayland and the remaining declared language directions were outside these runs.
