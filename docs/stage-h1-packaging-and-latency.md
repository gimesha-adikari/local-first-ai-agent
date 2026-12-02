# Stage H1: runtime packaging and voice-screen first audio

Two pieces of work on `feature/live-intelligence-v0.6.0` (HEAD `cc21bbf` at the
start). The screen pipeline, its budget, the helper protocol, the models and
the downloader are unchanged.

## A. The Debian package carries its helpers

**Defect found.** The 0.2.0 package built from `tauri.deb.conf.json` held only
`/usr/bin/local-first-ai-agent`. `agent-vision-worker`, `agent-speech-worker`
and the Kokoro runtime were built but never packaged, so on an installed system
screen watching, local dictation and local read-aloud would all have reported a
missing runtime.

**Where the app looks.** Every resolver looks beside the running executable:
`screen_watch::helper_beside`, `speech_process::executable` and
`kokoro_process::executable` (the last in `agent-kokoro-runtime/` beside it).
Installed, that is `/usr/bin`. The stage 06-C2b tests already cover the
`usr/bin` layout for the vision helper, so the resolvers did not change. A new
test, `screen_watch::tests::the_debian_package_installs_every_helper_where_the_resolvers_look`,
fails if `tauri.deb.conf.json` stops installing a helper at the path a resolver
expects, or lists anything with `model` in its path or a `.gguf` file.

### Inventory

| Item | How supplied | Why |
| --- | --- | --- |
| `agent-vision-worker` | bundled, `/usr/bin/` | the screen model runs in it; its libraries are only libstdc++, libgcc and libc |
| `agent-speech-worker` | bundled, `/usr/bin/` | Whisper; same libraries |
| `agent-kokoro-runtime/` (`agent-kokoro-worker`, `libsherpa-onnx-c-api.so`, `libonnxruntime.so`) | bundled, `/usr/bin/agent-kokoro-runtime/` | Kokoro; the worker's RUNPATH is `$ORIGIN`, so the two pinned libraries must sit beside it (`ldd` on the extracted copy resolves both there) |
| Whisper, Kokoro, chat, vision and embedding models | **not bundled**; the app downloads or imports them | policy; the package holds no `.gguf`, `.onnx` or `voices.bin` |
| WebKitGTK 4.1, GTK 3 and the other linked libraries | `Depends`, filled in by Tauri (`libwebkit2gtk-4.1-0`, `libgtk-3-0`) | the executable cannot start without them |
| `libpipewire-0.3` | `Depends` (`libpipewire-0.3-0t64 \| libpipewire-0.3-0`) | opened with `dlopen` for capture, microphone and playback |
| `bubblewrap`, `util-linux` (`prlimit`) | `Depends` | every sandboxed tool and OCR run goes through `/usr/bin/bwrap` and `/usr/bin/prlimit` and refuses without them; since Stage H2a the vision, Whisper and Kokoro helpers also run only through `/usr/bin/bwrap` and refuse to start without it |
| `tesseract-ocr`, `tesseract-ocr-eng` | `Depends` | text recognition for screen and attachments; `/usr/bin/tesseract` and the tessdata directory are fixed paths |
| `poppler-utils` | `Depends` | `pdftotext` and `pdfinfo` for PDF attachments, at fixed paths |
| `gnome-keyring \| kwalletmanager` | `Recommends` | a Secret Service for provider keys; keys are refused without one but the app starts |
| `xdg-desktop-portal` | `Recommends` | ScreenCast and the global shortcut |
| `pipewire` (new) | `Recommends` | the PipeWire daemon the client library talks to; most desktops have it |
| `gdbus`, `python3`, `ffmpeg`, `xclip`, `pw-play`, `pw-dump`, `dbus-daemon` | not declared | used only by tests and measurement harnesses |

A note on the hard dependencies. By the rule "hard only if the app cannot
start without it", only the libraries Tauri detects qualify: the app starts
without `bubblewrap`, Tesseract or poppler and reports the feature as
unavailable. Those four stay in `Depends` because earlier stages (03-E, G6)
set them as hard and this stage was not asked to loosen a decision about
sandboxing and OCR. This is raised as a decision for the owner.

### Build and verification

One build, no network (the pinned Kokoro runtime from the earlier build was
reused, so the script that would download it was left out of
`beforeBuildCommand` for this run only; the other two helpers were built
by the normal command):

```sh
npm --prefix apps/desktop run tauri -- build --config src-tauri/tauri.deb.conf.json \
  --config <override with beforeBuildCommand without build-kokoro-worker.sh> --bundles deb -- --locked
```

`local-first-ai-agent_0.5.0_amd64.deb`, 30,529,324 bytes (29.1 MiB), installed
size 90,022 KiB. The default command in the README still rebuilds the
runtime and needs its archive (cached under `target/kokoro-runtime/`, or one
download of the pinned 29.9 MB sherpa-onnx release).

Checked without installing:

- `dpkg-deb -I`: `Depends` and `Recommends` as in the table.
- `dpkg-deb -c`: executable at `/usr/bin`, the three helpers and the two
  libraries listed; no `.gguf`, `.onnx`, `voices.bin`, `.sqlite`, key, `.env`
  or evidence file in the package.
- Extracted to a temporary directory: each helper exists and is executable;
  `agent-kokoro-worker --version` prints `2.0.3`; `ldd` shows no missing
  library, and the Kokoro libraries load from the extracted directory;
  `agent-vision-worker` started with empty input exits 0 and
  `agent-speech-worker` without arguments exits 1 (it has no `--version`);
  the vision helper is byte-identical to the build output.
- The extracted application started in a private session (Xvfb, loopback-only
  network namespace, temporary profile and session bus) and was still running
  after 25 s, with its profile created and the Secret Service activated.

## B. First audio on a spoken screen question

Harness: the 06-E real run (`docs/stage-06-e-measure/`), unchanged apart from
four timestamps the test build records per turn (`speak_ms`, `kokoro_ready_ms`,
`first_segment_ms`; test builds only). Times are from the end of speech.

### Where the time goes after the answer (baseline run)

| Step | Dense, median (max) | Sparse, median (max) |
| --- | --- | --- |
| Screen answer complete | 12,092 (15,014) | 6,308 (11,938) |
| Kokoro load (process and its model) | **1,624 (8,627)** | 1,644 (4,497) |
| First sentence synthesized | **2,414 (5,640)** | 2,184 (3,443) |
| Playback starts | 23 (35) | 26 (44) |
| First audio | 17,424 (24,774) | 10,094 (19,248) |

The load is over 1.5 s on every turn, with a long tail, and the screen model is
the only thing running while it could load. The harness plays assets from
memory (cached after the first turn in the app); opening the archive per turn
is not in these numbers.

### The change

When a screen question's transcript has words, the turn starts a thread that
opens the speech assets and starts the Kokoro worker, which loads and signals
ready. It synthesizes nothing and sees no text. The turn takes the worker when
the answer is ready; if loading failed or has not finished it waits for it or
starts one as before. The thread stays until the turn ends because the worker is
killed when the thread that started it exits. It all stays inside the voice
slot and operation gate the turn already holds, so the single-operation rule
and voice priority are as built. A cancelled turn or one that ends without an
answer stops the thread, and dropping the unused worker ends the process.
`KokoroProcess::start` was split into `spawn` and `attach` for this.

### Result (two runs, same screens)

| | First audio, dense | First audio, sparse | Screen answer, dense (median) |
| --- | --- | --- | --- |
| Before, this session | 17,424 / max 24,774 | 10,094 / 19,248 | 12,092 |
| Before, 06-E run 1 and 2 | 16,111 / 20,922 and 16,037 / 20,495 | 9,639 and 9,533 | 11,243 and 11,237 |
| After, run 1 | **15,321 / max 19,186** | 8,198 / 9,656 | 12,585 |
| After, run 2 | **14,891 / max 18,863** | 8,070 / 9,657 | 11,675 |

(median / max.) Kokoro load before the answer is 0 in every turn after the
change. Peak memory is unchanged (about 3.6 GiB, the Kokoro worker 504 MiB at
the dense turn). The saving is about 1.6 s in the median, and more in the tail.

**The target is not met.** Dense median first audio of at most 13 s needs
about 2 s more. The remaining time after the answer is the first sentence's
synthesis (median 2.3 s, up to 5.6 s) and the screen answer itself
(about 12 s, which this stage was told not to touch). The measured machine
was also loaded (about 10 GiB of swap in use), which explains part of the
spread between runs. Options, none built:

1. Synthesize and play the first sentence of the answer on its own while the rest
   is spoken after it; this attacks the 2.3 s directly.
2. Speak while the answer is still being written, which also reaches the
   screen-answer time and touches the two-phase job.
3. Accept about 15 s on a dense screen.

## Not verified

- The packaged application was not installed, and not launched with real
  models, so helper resolution is checked from the layout and the resolver
  tests, not by a run of the packaged app that uses a helper.
- The `.deb` was not tested on another system, or with the recommended
  packages missing.
- The first-turn cost of preparing assets in the real app (hash and lexicon)
  is not in the harness numbers.
- Whether to loosen the hard dependencies is undecided.
