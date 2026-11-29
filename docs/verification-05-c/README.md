# Stage 05-C · Live captions

Open **Live captions** from the main navigation. Choose a microphone or an audio output, choose a spoken language or automatic detection, and press **Start**. An output monitor can hear multiple applications playing through that output. Pause disconnects capture and discards unfinished audio. Resume requires a new gesture and revalidates the same PipeWire server and device. Stop keeps up to 160 finalized segments in the window for two minutes. Closing the window clears the native session, including any retained transcript. The session lasts at most 30 minutes, including pauses.

The Linux x86-64 desktop uses PipeWire's native client permissions. It requests an exact node by server cookie and object serial and disables fallback, movement and reconnect. It checks the actual incoming links before accepting frames. System audio links must originate at monitor ports on the selected sink. The visible listening state renews a short native lease. On native X11, capture can continue while another app has focus when the caption window is mapped, wholly on one monitor and unobscured. **Keep above** is available when the window manager advertises it and the toggle requires acknowledgement. On ordinary Wayland windows and XWayland, the app ends capture when it can no longer verify the indicator after loss of focus. PipeWire and the desktop handle their own platform permissions and indicators. [PipeWire key names](https://docs.pipewire.org/group__pw__keys.html)

The desktop splits speech into windows of up to five seconds with 800 ms overlap at forced boundaries. A 200 ms look-back preserves the start of speech and 350 ms of quiet closes a phrase. A lightweight energy and sample-difference check suppresses quiet input and uncorrelated broadband noise. The existing audio normalization converts capture to mono 16 kHz PCM. The isolated CPU Whisper worker keeps a verified Base Multilingual model loaded during each listening period. Pause and Stop terminate the worker, including any active inference. Resume opens and revalidates it again. [whisper.cpp v1.8.3 streaming example](https://github.com/ggml-org/whisper.cpp/tree/v1.8.3/examples/stream)

The engine emits finalized original-language segments with monotonic IDs, session-relative source timings and inherited audio and transcript classifications. The assembler trims matching text only across overlapping source time and keeps previously finalized rows intact. There is at most one recognition operation and one queued speech window. If the queue fills, the newest window is skipped. If Chat owns the inference gate, a caption window cannot take it and records skipped coverage. The window reports delays and omitted audio. Session receipts include device, locality, elapsed and captured time, attempted and processed audio, interruptions, skips and discards. Raw audio stays in the native capture and worker processes, and transcripts and receipts stay in temporary session state.

## Repeat the packaged fixture

Supply local copies of Whisper Base Multilingual and a Chat GGUF. The runner uses the existing disposable PipeWire and encrypted WebView fixture, a private X11 desktop and network namespace, and synthetic speech from eSpeak NG. It uses two virtual microphones and two virtual sinks. Its RSS and CPU sampler reads Linux process counters every 250 ms.

```sh
npm --prefix apps/desktop run build
cargo build --release --locked -p agent-speech-worker
cargo test --release --locked -p local-first-ai-agent --features tauri/custom-protocol --no-run
docs/verification-05-c/make-samples.sh /tmp/agent-stage-05-c-samples
docs/verification-05-c/run-fixture.sh /path/to/desktop-test-binary /path/to/ggml-base.bin /path/to/chat.gguf /tmp/agent-stage-05-c-samples
docs/verification-05-c/run-fixture.sh /path/to/desktop-test-binary /path/to/ggml-base.bin /path/to/chat.gguf /tmp/agent-stage-05-c-samples overload
```

The focused window-lifecycle modes use the same arguments and accept `x11-focus` or `wayland-focus` as the final argument. The X11 mode uses composited XFWM, a separate GTK application and X11 pointer and keyboard input. Supply the verified LFM2.5 Chat GGUF for actual translation. The Wayland mode uses a private nested Sway session with XWayland disabled. It switches focus through the real compositor and checks the compositor's view of each window.

## Focus and window lifecycle

The previous X11 focus and window-state handlers revoked listening when an unpinned pane lost activation. Native X11 now uses mapped-window geometry, visibility events and, on a composited screen, the native window stack. A covering window can leave a redirected X11 surface marked unobscured. The stack check covers that case without treating input focus or pinning as authorization. The WebView indicator heartbeat, source-specific authorization and native capture deadline still apply.

In the focused XFWM run, a separate GTK app received typed input and retained focus through real Whisper partials, finalized captions and LFM translations. This passed with an unpinned microphone window and with a pinned system-audio window that overlapped the other app. The first provisional text appeared about 1.1 s after playback was requested in both cases. English provisional text revised in place 0.83 s later. Initial partials misheard words in both synthetic samples. Expanding Settings exposed the original-only, translated-only and bilingual display modes. Pause, Stop, minimization, coverage, a missing WebView indicator and close each disconnected PipeWire within 3–11 ms of native cancellation. The fixture reopened an empty window after close.

In nested Sway 1.11, a real compositor focus change left the caption surface visible according to Sway IPC. The ordinary GTK client could no longer verify the indicator and ended capture with a specific explanation. Hiding and closing also disconnected capture, and reopening cleared the session. A separate isolated GNOME Shell 50.1 probe advertised ordinary toplevels and no layer-shell protocol. Sway advertised layer shell, whose overlay role depends on compositor support and does not supply the application with visibility proof for ordinary caption windows. A tray registration would likewise leave the icon's actual visibility up to the shell. The product enables pinning only on supported native X11 window managers. Wayland background listening, native minimization and the full GNOME lifecycle are outside the verified support. [Wayland xdg-shell](https://raw.githubusercontent.com/wayland-mirror/wayland-protocols/main/stable/xdg-shell/xdg-shell.xml) [GTK Layer Shell desktop support](https://github.com/wmww/gtk-layer-shell#supported-desktops)

## Measurements

The packaged Linux fixture ran on the six-core Intel Core i5-8500 with 14.8 GiB of RAM, PipeWire 1.6.2 and WirePlumber 0.5.13. It used the verified Whisper Base Multilingual model, the real LFM2.5 1.2B Chat model, and software audio. The ready and finalization times are measured in the native pipeline. WebView polling adds display latency. Revocation timing begins at the native cancellation request. The WebView indicator renews a 195 ms lease, and the capture loop rechecks it during its waits.

| Measurement | Observed |
| --- | --- |
| Start to first accepted PCM | 678 ms for the microphone, 672–679 ms for system audio |
| Resume to first accepted PCM | 821 ms with the selected microphone |
| Start to first useful caption | 6.43 s for the English microphone phrase with automatic detection, 3.00 s for explicit Spanish system audio |
| Speech end to first finalized caption | 2.09 s for the cold automatic English phrase, 597 ms for the first explicit Spanish phrase |
| Continuous audio, last detected speech in each window to finalization | 348 ms median, 549 ms p95 across 30 windows |
| Sustained recognition real-time factor | 0.067×, with 9.42 s spent recognizing 141.2 s of window audio including overlap |
| Sustained backlog | 121.5 s captured, 46 finalized segments, zero skipped audio, and an empty queue at the checkpoint |
| Sustained Whisper CPU and RSS | 22% of one core on average, 207–209 MiB RSS after warm-up, one worker PID |
| Other resident memory peaks | 325 MiB for the automatic-language Whisper worker, 1,396 MiB for the desktop process with Chat loaded, 204 MiB for the largest individual WebKit process |
| Capture revocation and full cleanup | 2–11 ms to drop the PipeWire stream, 16–28 ms to finish native cleanup after Pause, Stop, indicator loss or close |
| Deliberate overload | An 8.5 s test-only delay let the one-window queue fill. The UI reported the delay and 4.2 s skipped. A finalized result arrived before Stop. Capture stopped in 8 ms and cleanup finished in 19 ms. |

Five-second windows had processing headroom on the sustained sample. The overlap preserves context at forced cuts, and the silence boundary let the spaced Spanish phrases finalize sooner. Continuous speakers can wait for the window to fill, and the decoder can mishear text around a cut. Automatic language selection was inconsistent on some short synthetic clips. In a separate worker probe it recognized English, correctly detected Spanish with an empty transcript, and selected Latin for a short French clip. Explicit Spanish produced accented text. The surface therefore presents finalized captions only. These timings describe the synthetic samples and this hardware.

## Verification

The lifecycle fixture exercised the real packaged WebView, both production PipeWire capture routes, simultaneous decoy speech on the unselected source, automatic English and explicit Spanish, speech across window boundaries, silence and broadband noise, Pause and explicit Resume, Stop, indicator loss, device loss, stale-device rejection, and close and reopen. The Xfwm pin remained confirmed while the loaded LFM2.5 Chat model generated a response. The disposable profile contained no recording files. The separate overload run exercised recovery and visible loss reporting. Physical devices and Wayland behavior remain unverified.

The locked Rust workspace suite passed 414 default tests and the frontend suite passed 90 tests. Formatting, affected-target Clippy with warnings denied, TypeScript checking and the frontend production build passed. The shared-worker dictation fixture passed with real English and Spanish audio, cancellation, selected-device loss and persisted provenance only after an explicit Chat send.

The packaged Kokoro regression passed on an idle build, including native playback, pause and resume, audio admission, subsequent real Whisper dictation, and output-device loss. Its cold preview produced the first non-silent monitor frame in 13.78 s. The prior run reached the fixture's 20 s preview timeout while Rust was compiling.

The standalone release executable opened the caption window from the sidebar in a fresh, private profile. The window rendered at its default size and at 300 logical pixels wide. The isolated PipeWire graph had no capture stream while the window was idle.
