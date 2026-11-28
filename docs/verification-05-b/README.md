# Stage 05-B · Read aloud

On Linux x86-64, open **Settings → Models → Speech settings** to install Kokoro, choose Maple or Sol, set the rate from 0.75× through 1.5×, and play the fixed preview. A completed Chat answer has a **Read aloud** action. Its controls follow the native output stream. A rate change applies to the next playback. Speech and dictation take turns on the local audio and inference resources, and the selected Chat model stays loaded.

## Runtime and asset provenance

- The worker is compiled locally against the pinned sherpa-onnx **2.0.3** C header and carries two Linux x86-64 CPU libraries alongside it. The exact release archive is 29,936,514 bytes with SHA-256 `615b1bf0140bf09051c15fde6579e48543696352ebd477217d2e69b49d9aec13`. The staged C API library hashes to `f45e3c716dcaaf910b344f834d96f362868c00a75898e0a14845410ab57fd853`. The ELF links ONNX Runtime and system glibc and GCC libraries. Local symbols identify OpenFST, Kaldi-family helpers, simple-sentencepiece and Kiss FFT. The sherpa build pins these dependencies in its CMake sources. Their checked licenses include Apache-2.0, MIT and BSD-3-Clause. The C API library contains no eSpeak or piper-phonemize symbols, and the worker starts with a lexicon alone. [Sherpa release](https://github.com/k2-fsa/sherpa-onnx/releases/tag/v2.0.3) · [Pinned build recipes](https://github.com/k2-fsa/sherpa-onnx/tree/v2.0.3/cmake) · [Sherpa license](https://github.com/k2-fsa/sherpa-onnx/blob/v2.0.3/LICENSE) · [Sherpa 2.x phonemization](https://k2-fsa.github.io/sherpa/onnx/faqs/update-v1.x-to-v2.x-espeak-ng.html)
- The staged `libonnxruntime.so` hashes to `4b3607aebd1784b26b6f9b20e4bd974c7ab8287043e4d095cb7d2cb40b5e566e`. It byte-matches the corresponding member of sherpa's pinned 1.28.2 CPU ZIP. The ZIP has Microsoft’s MIT license and third-party notices. The ELF contains Eigen, whose MPL-2.0 terms and source availability apply when distributing the runtime. The exact ZIP supplies the ONNX Runtime notices, and its build records source revision `33ca9628233dc8f002435e868d4c2e9f82766ca1`. [Sherpa ONNX Runtime pin](https://github.com/k2-fsa/sherpa-onnx/blob/v2.0.3/cmake/onnxruntime-linux-x86_64.cmake) · [1.28.2 CPU archive and notices](https://github.com/csukuangfj/onnxruntime-libs/releases/download/v1.28.2/onnxruntime-linux-x64-glibc2_17-Release-1.28.2.zip) · [ONNX Runtime build recipe](https://github.com/csukuangfj/onnxruntime-libs/blob/5cc3d2e84d9eade2562cf29a93fa3a520a75ca57/.github/workflows/linux-shared-217.yaml)
- The optional **Kokoro 82M v1.1 INT8** archive is GitHub release asset **677614055**, 147,052,523 bytes, SHA-256 `259c9c8bc906d6078e4e0570421885dabb68b539c2f970fcbb890a58eeaf3e9c`. The archive contains Apache-2.0 Kokoro weights and voices. The checked upstream Maple and Sol tensors match their exact voice blocks in `voices.bin`. The publisher's conversion reproduced the English lexicon digest using the pinned Apache-2.0 Misaki US data. The release also contains other resources that remain inert inside the download. Mandarin is unavailable because provenance of the bundled Mandarin lexicon remains unresolved. Its generator uses a phrase-data pipeline that loads a CC BY-SA source, and the precise pronunciation contribution could not be traced. [Kokoro model card](https://huggingface.co/hexgrad/Kokoro-82M-v1.1-zh/blob/01e7505bd6a7a2ac4975463114c3a7650a9f7218/README.md) · [Pinned publisher mirror](https://huggingface.co/csukuangfj/kokoro-int8-multi-lang-v1_1/tree/1355334be009ccce397060ee639a874137a128fa) · [Export workflow](https://github.com/k2-fsa/sherpa-onnx/blob/v2.0.3/.github/workflows/export-kokoro.yaml) · [Misaki lexicon inputs and license](https://github.com/hexgrad/misaki/tree/fba1236595f2d2bf21d414ba6e57d25256afada3) · [Mandarin frontend](https://github.com/hexgrad/misaki/blob/main/misaki/zh_frontend.py) · [Phrase-data inputs](https://github.com/mozillazg/phrase-pinyin-data/blob/master/Makefile) · [CC-CEDICT terms](https://cc-cedict.org/wiki/)

| Runtime input | Bytes | SHA-256 |
| --- | ---: | --- |
| `model.int8.onnx` | 114,203,914 | `05d793700b0b507f760c183c0e39bdd6a97b43d32fdc7bf7b54a5179f1b11222` |
| `voices.bin` | 53,790,720 | `e64a5a581d8c2a350d848f51c3121657cd83aa07ed6109172177345874a7244c` |
| `tokens.txt` | 1,111 | `931ab2df2400cd65d580a22402024c2347ced8ae9ea300e545144b1aacc48e14` |
| `lexicon-us-en.txt` | 5,956,885 | `7daaab53a181be9885b853a8582bf1838186317e5dadacbcef9c426d6fa0da14` |

The installer accepts the fixed GitHub release route followed by its exact CDN asset path. It verifies the download length, archive digest, member inventory, selected payload sizes, and hashes before activation. All archive names and types are checked, and the installer rejects links and traversal. Playback obtains four sealed memory files. Their verified public bytes may be reused between jobs until removal or app exit. The worker uses the CPU runtime, with no production dependency on Python or PyTorch. Local build prerequisites are a C compiler, GNU tar with bzip2 support, curl, and sha256sum. The Tauri developer build prepares the runtime libraries, and the app's Models action acquires the weights explicitly through trusted Rust transport.

## Speech rendering and privacy

Speech reads the stored answer text with its inherited labels. It uses visible prose rather than Chat generation or hidden reasoning. Link labels are spoken, exposed raw URLs become “link,” and citation markers are skipped. Code blocks are announced so the listener knows to consult the answer for code. Inline code is passed as text. Tables preserve headings, row order and cell contents with pauses between cells and rows. Plain decimal numbers and percentages are read by digit. The adapter spells unfamiliar English words and identifiers using the verified lexicon’s letter names, since the upstream runtime can otherwise drop them. Unsupported words outside that spelling fallback produce a playback error. Expressive pronunciation remains unevaluated.

Each operation uses a new native output stream and a private worker socket. Chat permits one active playback. Output uses mono, signed 16-bit PCM at 24 kHz, with one segment in the output adapter and at most one additional segment being synthesized or waiting. Individual segments are limited to 180 characters and 30 seconds of PCM. Generated audio inherits its source labels, stays in trusted session memory and is dropped on completion or Stop. The app neither saves audio nor sends speech to a provider. Receipts include the selected source, on-device provider, output labels, completed synthesis usage, and retention. Native failure responses identify the error locally. Later features can use the typed synthesis contract independently of Chat, and any remote synthesis would require a separate trusted transport integration and permission.

## Reproduce

Build the normal desktop binary or packaged WebView fixture as described in the project README. The bench below uses the C worker and an explicitly supplied, verified archive. The packaged fixture runs its own keyring, X display, PipeWire graph and WirePlumber session with hardware devices disabled. The monitor logs only 20 ms level summaries from the synthetic output. `AGENT_KOKORO_FIXTURE_CHAT_MODEL`, `AGENT_KOKORO_FIXTURE_WHISPER_MODEL` and `AGENT_KOKORO_FIXTURE_MIC_SAMPLE` can point to explicitly supplied local files for the affected regression check.

```bash
scripts/build-kokoro-worker.sh release /path/to/verified-sherpa-runtime.tar.bz2
npm --prefix apps/desktop run build
cargo test --release --locked -p local-first-ai-agent --features tauri/custom-protocol --no-run
AGENT_KOKORO_FIXTURE_ARCHIVE=/path/to/verified-kokoro.tar.bz2 \
  /path/to/desktop-test-binary --ignored --exact \
  kokoro_process::tests::real_kokoro_worker_measures_cold_warm_and_voices --nocapture
docs/verification-05-b/run-fixture.sh /path/to/desktop-test-binary /path/to/verified-kokoro.tar.bz2
AGENT_TEST_PUBLIC_KOKORO=1 cargo test --release --locked -p engine \
  real_kokoro_download_uses_the_governed_transport -- --ignored --nocapture
```

## Measured results

Tests ran on the six-core Intel Core i5-8500 at 3.00 GHz with 14.8 GiB of RAM. Kokoro used the CPU execution provider with four intra-op threads. The process benchmark and packaged fixture both used the verified INT8 archive.

| Measurement | Observed |
| --- | ---: |
| Cold archive verification and preparation in the process benchmark | 13.03 s |
| Isolated worker startup after asset preparation | 1.68 s |
| First synthesis after worker startup, Maple at 1× | 3.36 s for 2.79 s of audio, RTF 1.20 |
| Warm synthesis, Sol at 1× | 3.84 s for 3.17 s of audio, RTF 1.21 |
| Warm synthesis, Sol at 1.5× | 2.27 s for 2.12 s of audio, RTF 1.07 |
| First non-silent sink output from the cold preview click | 14.13 s |
| First non-silent sink output from the following Chat playback click | 5.17 s |
| Process benchmark peak worker RSS | 429,428 KiB (419 MiB) |
| Cancellation during synthesis through worker reaping | 62 ms from request start, with cancellation issued at 25 ms |

The peak worker RSS omits the roughly 166 MiB of public model assets held in sealed memory files. The local resource gate reserves 768 MiB of available memory and excludes active Chat inference or dictation while the speech job owns it. The measured real-time factor is synthesis duration divided by generated audio duration. Short segments start output before the full answer is ready, and slower synthesis can leave gaps between segments.

The packaged fixture used real LFM2.5 1.2B Chat weights and Whisper Base. It exercised explicit model setup, actual native audio, preview and rate, pause, resume, Stop, switching between saved answers, cancellation before output, active model removal protection, output disconnection, inherited classifications, and local receipts. Real Whisper dictation resumed after speaking stopped and produced the expected editable draft. The monitor found speech output, silence while paused and after Stop, and no activation before the preview gesture. The isolated profile contained no recording files. Monitoring audio levels establishes playback behavior. Pronunciation was not verified by listening.

Whisper Base reproduced all words in four short known-vocabulary sentences after case and punctuation normalization, covering both voices and rates of 0.75×, 1× and 1.5×. The probe resampled the synthetic worker output in memory and produced neither recording files nor a subjective quality rating. An initial probe exposed omitted out-of-vocabulary inflections in the stock lexicon. The adapter now spells those terms, which has a focused regression test.

A separate disposable-profile run downloaded the public 147,052,523-byte archive through the production Rust boundary and completed full verification and atomic activation in 158 seconds. The packaged audio fixture used local recovery from the explicitly supplied archive to exercise the installer without network access.

The Linux release build and model-free launch, workspace unit and integration tests, separate workspace documentation test pass, focused desktop tests, affected-crate Clippy with warnings denied, formatting, and frontend tests and TypeScript build passed. The packaged check uses virtual devices and a disposable profile.
