# Stage 05-A audio foundation

On Linux, the microphone control in Chat starts a recording from the previously
chosen source or the only available microphone. The adjacent settings control
lets the user choose a PipeWire microphone and recognition language. With several
sources and no previous selection, the microphone control opens that chooser.
Stop releases the stream and runs local transcription. The resulting text is
appended to the editable draft. The user sends the draft separately.

The app uses the desktop user's PipeWire graph and honors the graph's access and
linking decisions. It displays its own microphone indicator before requesting
the stream. The main window must be focused and visible and must keep sending
indicator heartbeats. The stream is released on Stop, Cancel, focus loss, source
removal, missed audio or lease expiry. The desktop does not request the XDG
Camera portal for microphone access. System indicator behavior depends on the
desktop environment.

A recording is limited to 30 seconds. The PipeWire client requests 48 kHz
mono signed PCM and the normalization stage filters and resamples to 16 kHz.
Capture and speech processing use separate deterministic policy decisions.
The process receives audio through a private socket and never writes a
recording. Draft edits keep the transcript's origin classes. Sending to local
Chat saves the edited prompt as a normal encrypted user message. Remote Chat
and research cannot transmit a draft carrying microphone provenance. The
existing remote Chat history filter omits history that carries disallowed
classes.

## Runtime and model

Whisper Base Multilingual is an optional 147,951,465-byte download from the
existing Models catalogue. The app checks the exact pinned conversion against
SHA-256, installs it in the managed directory, and verifies the open file again
before use. The file has its own capability and never passes through the Chat
GGUF inspector. A shared inference reservation keeps the selected Chat model
resident and protects the speech artifact from removal while it is in use.

The companion `agent-speech-worker` runs CPU-only whisper.cpp 1.8.3 via
`whisper-rs` 0.16.0 and `whisper-rs-sys` 0.15.0. Its three-thread limit applies
even on larger hosts. The native archives for the app's llama.cpp and
whisper.cpp both export `ggml_init`, `ggml_free` and `ggml_new_tensor_1d`.
The headers report 101 vs 95 GGML operations and 43 vs 40 GGML types,
respectively. Keeping the libraries in different processes avoids binding
either runtime to the other runtime's static symbols or enum layout.
Whisper and whisper.cpp use MIT terms. The Rust bindings use the Unlicense.
[Whisper weights and license](https://github.com/openai/whisper/blob/v20250625/LICENSE)
· [whisper.cpp](https://github.com/ggml-org/whisper.cpp)
· [Rust bindings](https://crates.io/crates/whisper-rs/0.16.0)
· [Pinned model artifact](https://huggingface.co/ggerganov/whisper.cpp/tree/5359861c739e955e79d9a303bcbc70fb988958b1)

Tauri's Linux development and build commands compile the companion. For a direct
Cargo build, place both executables in the same directory.

```sh
npm --prefix apps/desktop run build
cargo build --release --locked -p local-first-ai-agent -p agent-speech-worker --features tauri/custom-protocol
```

## Repeat the desktop fixture

Supply the verified local Whisper Base file explicitly. The fixture requires
Xvfb, XFWM, a Secret Service keyring, PipeWire, WirePlumber, jq, and permission
to create a user and network namespace. The samples script uses eSpeak NG and
FFmpeg. The fixture creates a private XDG profile and two disposable microphone
sources in its own PipeWire graph with hardware enumeration disabled. Set `AGENT_VOICE_FIXTURE_CHAT_MODEL` to an
absolute path to an existing Chat GGUF to exercise native Chat and Whisper
together. The default uses the desktop's scripted Chat worker.
[PipeWire loopback module](https://docs.pipewire.org/page_module_loopback.html)

```sh
cargo test --release --locked -p local-first-ai-agent --features tauri/custom-protocol --no-run
docs/verification-05-a/make-samples.sh /tmp/agent-stage-05-a-samples
docs/verification-05-a/run-fixture.sh /path/from/cargo/test/output /path/to/ggml-base.bin /tmp/agent-stage-05-a-samples
```

## CPU measurements

The i5-8500 host has six logical CPUs. These are one-shot worker measurements
with three recognition threads and a fresh model context for every query.
Elapsed time includes model loading. Real-time factor is elapsed time divided
by clip duration. Peak RSS covers the recognition process only.

| Generated clip | Language setting | Audio | Wall time | Real-time factor | CPU | Peak RSS | Result |
| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |
| English, window and water | Auto | 3.88 s | 3.13 s | 0.81 | 289% | 325 MiB | Detected English and matched the sentence |
| Spanish, greetings | Auto | 5.55 s | 3.78 s | 0.68 | 265% | 325 MiB | Detected Spanish and matched the words after normalizing accents and punctuation |
| Spanish, greetings | Spanish | 5.55 s | 1.74 s | 0.31 | 280% | 325 MiB | Matched the words after normalization |
| French, greetings | Auto | 3.78 s | 3.36 s | 0.89 | 283% | 326 MiB | Misidentified the clip as Japanese |
| French, greetings | French | 3.78 s | 1.78 s | 0.47 | 279% | 326 MiB | Recognized part of the sentence and omitted the opening |

Recognition accuracy varied even within a language. A separate short Spanish
clip about a window produced several wrong words with Spanish selected.
These generated samples are an initial check of the language path and resource
use. Natural speech, physical-microphone compatibility, and desktop-provided
microphone indicators remain unverified.


## Verified on Linux

The packaged WebView fixture completed all nine stages using a real Whisper
Base model and the existing LFM2.5 1.2B Chat GGUF. It verified device selection,
the visible recording indicator and live audio meter, Stop, Cancel, focus and
indicator authorization, interruption on source removal, and transcription of
English and Spanish. Silent and broadband noise input returned no draft. The
fixture verified that an attachment and earlier text remained in the draft,
that navigating away suppressed a late result, and that sending saved the
edited text and its transcript provenance in the encrypted profile. The
profile scan found zero recording files. English reached the composer in
3.2–3.8 seconds after Stop across the WebView runs. One Spanish run
misrecognized “¿Cómo estás?” and another matched the words.

While Whisper was recognizing, the desktop process with LFM2.5 loaded and its
speech subprocess peaked at a sampled combined RSS of about 1.65 GiB. That
figure excludes WebKit subprocesses. Two standalone probes of the production
PipeWire capture path returned approximately 5 ms and 20 ms after revocation,
respectively. The probes used the same virtual sources as the WebView fixture.

The download regressions used the production managed downloader against a
loopback TLS host and simulated corrupt bytes, valid bytes and removal while
the inference reservation was held. The desktop fixture completed verified
installation of the exact public artifact after it was fetched separately.
A live end-to-end download through the application was not exercised.

The affected locked Rust suites passed 348 tests with 38 opt-in cases skipped
in that invocation. The separate voice and model-manager WebView fixtures
passed. Frontend tests passed 87 cases, and frontend type-check, formatting,
targeted Clippy and the Linux release build passed. The production executable
mapped its 1120 × 780 main window in a separate isolated X11 profile.
