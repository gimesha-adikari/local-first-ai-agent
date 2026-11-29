// Drives the real caption UI in the packaged WebView. The native fixture
// sends test audio to separate virtual targets and inspects the PipeWire graph.
void (async () => {
  const data = document.documentElement.dataset;
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const main = !location.search.includes("captions=1");
  const steps = [];
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const check = (condition, message) => { if (!condition) throw Error(message); };
  async function waitFor(find, label, ms = 12000) {
    const until = performance.now() + ms;
    do {
      const value = await find();
      if (value) return value;
      await sleep(40);
    } while (performance.now() < until);
    throw Error(`${label}. Phase ${phase() || "unknown"}${alert() ? ` · ${alert()}` : ""}`);
  }
  const button = (name) => [...document.querySelectorAll("button")].find((item) =>
    !item.disabled && item.getClientRects().length &&
      (item.getAttribute("aria-label") === name || item.textContent.trim() === name));
  const click = async (name) => (await waitFor(() => button(name), `Missing ${name}`)).click();
  const phase = () => document.querySelector("[data-caption-phase]")?.dataset.captionPhase;
  const status = (expected) => waitFor(() => phase() === expected, `Expected ${expected}`);
  const provisional = () => document.querySelector(".caption-provisional p");
  const text = () => document.querySelector(".caption-transcript ol")?.textContent ?? "";
  const alert = () => document.querySelector(".caption-notice")?.textContent ?? "";
  function select(element, value) {
    element.value = value;
    element.dispatchEvent(new Event("change", { bubbles: true }));
  }
  async function source(kind, name, language = "") {
    const settings = await waitFor(() => document.querySelector(".caption-selects"), "Missing caption settings");
    select(settings.children[0].querySelector("select"), kind);
    const device = settings.children[1].querySelector("select");
    const option = await waitFor(() => [...device.options].find((item) => item.textContent === name), `Missing ${name}`);
    select(device, option.value);
    select(settings.children[2].querySelector("select"), language);
  }
  let serial = 0;
  async function native(action) {
    serial += 1;
    data.captionRequest = `${serial}:${action}`;
    const reply = await waitFor(() => data.captionReply?.startsWith(`${serial}:`) && data.captionReply.slice(String(serial).length + 1), `Native action timed out: ${action}`);
    const parsed = JSON.parse(reply);
    check(!parsed.error, `${action}: ${parsed.error}`);
    return parsed;
  }
  async function start() {
    await click("Start");
    await status("listening");
    check(document.querySelector(".caption-marked")?.textContent.includes("Listening"), "Missing listening indicator");
    return native("route");
  }
  async function stop() {
    await click("Stop");
    await status("stopped");
    return native("quiet");
  }

  const mode = window.__captionFixtureMode;
  const focusModes = ["x11-focus", "wayland-focus"];
  try {
    if (main) {
      const denied = await invoke("captions_update", { id: 1, epoch: 1, after: 0, indicator: true }).then(() => false, () => true);
      check(denied, "Main has access to caption state");
      await invoke("finish_model_installation", { key: "whisper-base-multilingual" });
      await waitFor(async () => (await invoke("voice_setup")).modelAvailable, "Whisper setup did not finish");
      check((await invoke("bootstrap")).activeModelId, "Chat model was not loaded");
      await click("Live captions");
      if (mode === "lifecycle" || focusModes.includes(mode)) {
        await waitFor(() => data.captionClosed === "yes", "Native close did not clean up captions", 172000);
        await click("Live captions");
        await waitFor(() => data.captionReopened === "yes", "Caption window did not reopen cleanly");
        check((await invoke("bootstrap")).activeModelId, "Captions unloaded the Chat model");
        data.captionResult = JSON.stringify({ pass: true, steps: JSON.parse(data.captionSteps) });
      }
      return;
    }
    if (mode === "reopened") {
      check(phase() === "ready" && !text(), "A closed session resumed or its transcript was retained");
      await native("reopened");
      return;
    }
    if (focusModes.includes(mode)) {
      await native("side-by-side");
      await source("microphone", "FixtureMicA", "en");
      if (mode === "wayland-focus") {
        check(!button("Keep above"), "An ordinary Wayland window offered unsupported pinning");
        async function focusCaption() {
          await native("focus-caption");
          await waitFor(async () => (await native("peer-state")).captionFocused, "Sway did not focus Live captions");
        }
        await focusCaption();
        await start();
        await native("mic-speech");
        await waitFor(provisional, "No partial caption before Wayland focus transfer");
        await native("focus-peer");
        const peer = await waitFor(async () => {
          const state = await native("peer-state");
          return state.focused && state;
        }, "Sway did not focus the independent Wayland client");
        check(peer.captionVisible, "Sway did not keep the floating caption window mapped");
        await status("stopped");
        check(alert().includes("Listening stopped because this window lost focus. Press Start to begin a new session."),
          "Wayland focus-loss recovery message was missing");
        const stopped = await native("quiet");
        check(stopped.receipt.captureStopMs <= 250, "Wayland focus fallback exceeded its capture bound");
        steps.push({ waylandPeer: peer, fallback: alert(), captureStopMs: stopped.receipt.captureStopMs });
        await focusCaption();
        await start();
        await native("hide");
        await status("stopped");
        await native("quiet");
        steps.push({ hidden: true });
        await native("show");
        await focusCaption();
        await start();
        await native(`close=${JSON.stringify(steps)}`);
        return;
      }

      await click("Translate captions");
      async function listenWithPeer(pinned, typedBefore) {
        const route = await start();
        check(pinned ? route.target === "fixture-sink-B" && route.monitor : route.target === "fixture-mic-A" && !route.monitor,
          "The X11 fixture used the wrong audio route");
        check(button("Settings")?.getAttribute("aria-expanded") === "false", "Active settings started expanded");
        check(!button("Translate captions"), "Translation configuration still occupies the listening view");
        if (pinned) {
          await click("Settings");
          await click("Translate captions");
          await waitFor(() => document.querySelector(".caption-translation-fields label:nth-child(2) select")?.value === "en",
            "English translation target was unavailable");
          await click("Settings");
        }
        const since = performance.now();
        await native(pinned ? "system-speech" : "mic-speech");
        await sleep(280);
        await native("focus-peer");
        const peer = await waitFor(async () => {
          const state = await native("peer-state");
          return state.focused && state.typed.length > typedBefore && state;
        }, "The independent X11 app did not receive the click and keystroke");
        check(peer.abovePeer === pinned, "The X11 stacking order did not reflect the pin setting");
        const first = await waitFor(provisional, "No progressive caption while another app had focus");
        const firstText = first.textContent;
        const firstPartialMs = Math.round(performance.now() - since);
        check(!text() && !document.querySelector(".caption-translated"), "Translation consumed a provisional caption");
        let revisionMs = null;
        if (!pinned) {
          await waitFor(() => provisional() === first && first.textContent !== firstText, "No in-place progressive update");
          revisionMs = Math.round(performance.now() - since) - firstPartialMs;
        }
        const original = pinned ? /buenos|gracias/i : /glass of water/i;
        await waitFor(() => original.test(text()), "No finalized caption while another app had focus");
        const translated = await waitFor(() => document.querySelector(".caption-translated"), "No finalized translation", 20000);
        const expected = pinned ? /hello|good|thanks|thank you/i : /ventana|agua/i;
        check(translated.lang === (pinned ? "en" : "es") && expected.test(translated.textContent), "Expected a translation of the selected sample");
        const after = await native("peer-state");
        check(phase() === "listening" && after.focused && after.typed === peer.typed, "A caption or translation update stole focus");
        check(translated.closest("[data-caption-id]"), "Final translation lost its segment association");
        steps.push({ pinned, route, firstPartialMs, revisionMs, firstText, translated: translated.textContent, peer: after });
        return after.typed.length;
      }
      const typed = await listenWithPeer(false, 0);
      await native("side-by-side");
      await click("Settings");
      const display = document.querySelector(".caption-translation-fields label:last-child select");
      check(display.getClientRects().length && display.value === "bilingual", "Display controls did not expand");
      check([...document.querySelectorAll(".caption-translation-fields select")].every((field) => field.size > 1),
        "Active settings could open a native popup over the caption window");
      select(display, "original");
      await waitFor(() => /glass of water/i.test(text()) && !document.querySelector(".caption-translated"), "Original-only mode broke");
      select(display, "translated");
      await waitFor(() => document.querySelector(".caption-translated") && !/glass of water/i.test(text()), "Translated-only mode broke");
      select(display, "bilingual");
      await waitFor(() => document.querySelector(".caption-translated") && /glass of water/i.test(text()), "Bilingual mode broke");
      await click("Pause");
      await status("paused");
      const paused = await native("quiet");
      check(paused.receipt.captureStopMs <= 250, "Pause did not stop capture promptly");
      await click("Resume");
      await status("listening");
      await native("route");
      const stopped = await stop();
      check(stopped.receipt.captureStopMs <= 250, "Stop did not revoke capture promptly");
      steps.push({ displayModes: true, pauseMs: paused.receipt.captureStopMs, stopMs: stopped.receipt.captureStopMs });

      await click("Translate captions");
      await waitFor(() => button("Translate captions")?.getAttribute("aria-pressed") === "false", "Translation remained enabled");
      await source("system_audio", "FixtureSinkB", "es");
      await click("Keep above");
      await waitFor(() => button("Keep above")?.getAttribute("aria-pressed") === "true", "Window manager did not confirm pinning");
      await native("overlap-peer");
      await listenWithPeer(true, typed);
      await native("minimize");
      await waitFor(async () => (await native("minimized")).minimized, "X11 window did not minimize");
      await status("stopped");
      const minimized = await native("quiet");
      check(/indicator/i.test(alert()) && minimized.receipt.captureStopMs <= 250, "Minimization did not revoke capture promptly");
      await native("show");
      await native("side-by-side");
      await click("Keep above");
      await waitFor(() => button("Keep above")?.getAttribute("aria-pressed") === "false", "Unpinning was not acknowledged");
      await start();
      await native("overlap-peer");
      await native("focus-peer");
      await status("stopped");
      const covered = await native("quiet");
      check(/indicator/i.test(alert()) && covered.receipt.captureStopMs <= 250, "A covered window did not revoke capture promptly");
      await native("side-by-side");
      await start();
      const indicator = document.querySelector(".caption-marked");
      indicator.style.visibility = "hidden";
      await status("stopped");
      const missing = await native("quiet");
      check(/indicator/i.test(alert()) && missing.receipt.captureStopMs <= 250, "Indicator hiding did not revoke capture promptly");
      indicator.style.removeProperty("visibility");
      steps.push({ minimizeMs: minimized.receipt.captureStopMs, coveredMs: covered.receipt.captureStopMs, indicatorMs: missing.receipt.captureStopMs });
      await start();
      await native("system-speech");
      await waitFor(provisional, "No active draft before closing X11 captions");
      await native(`close=${JSON.stringify(steps)}`);
      return;
    }
    if (mode === "overload") {
      await source("system_audio", "FixtureSinkB", "en");
      await start();
      await native("continuous");
      await waitFor(() => document.querySelector(".caption-warning")?.textContent.includes("running behind"), "No delay state", 14000);
      await waitFor(() => document.querySelector(".caption-warning")?.textContent.includes("were skipped"), "No skipped-audio state", 22000);
      await waitFor(() => text().length > 0, "No finalized caption after slow recognition");
      const stats = await stop();
      check(stats.receipt.skippedMs >= 4000, "Overload did not record skipped audio");
      check(stats.receipt.captureStopMs <= 250, "Overload capture revocation exceeded 250 ms");
      await native(`done=${JSON.stringify([{ overload: stats }])}`);
      return;
    }

    const denied = await invoke("bootstrap").then(() => false, () => true);
    check(denied, "Caption window has Chat privileges");
    await source("microphone", "FixtureMicA");
    const canTranslate = (await invoke("translation_offers")).length > 0;
    if (canTranslate) {
      await click("Translate captions");
      const target = await waitFor(() => document.querySelector(".caption-translation-fields label:nth-child(2) select"),
        "Target-language selector did not open");
      select(target, "es");
      await waitFor(() => !target.disabled, "Target-language selection did not finish");
    }
    await start();
    await native("mic-speech");
    const draft = await waitFor(() => provisional()?.textContent && provisional(), "English provisional caption missing");
    const firstDraft = draft.textContent;
    check(!text() && !document.querySelector(".caption-translated"), "Unstable text was finalized or translated");
    await waitFor(() => provisional() === draft && draft.textContent !== firstDraft, "The provisional row was not revised in place");
    await waitFor(() => /glass of water/i.test(text()), "English microphone speech missing");
    check(!provisional(), "Final result left a duplicate provisional row");
    if (canTranslate) {
      await waitFor(() => /ventana/i.test(document.querySelector(".caption-translated")?.textContent ?? ""),
        "The finalized segment did not reach translation", 20000);
    }
    check(!/gracias|buenos/i.test(text()), "Another fixture sink leaked into the selected microphone");
    const beforePause = text();
    steps.push({ microphone: await native("stats"), firstDraft, translatedFinal: canTranslate });
    await click("Pause");
    await status("paused");
    const paused = await native("quiet");
    check(paused.receipt.captureStopMs <= 250 && paused.receipt.interruptions === 1, "Pause did not revoke capture");
    await native("paused-audio");
    await sleep(4600);
    check(text() === beforePause, "Paused capture changed finalized captions");
    await click("Resume");
    await status("listening");
    await native("route");
    await native("noise");
    await sleep(3350);
    check(text() === beforePause && !provisional(), "Silence or broadband noise changed captions");
    await native("mic-speech");
    await waitFor(provisional, "Provisional caption missing before Pause");
    await click("Pause");
    await status("paused");
    check(!provisional() && text() === beforePause, "Pause retained an unfinished hypothesis");
    steps.push({ paused, microphoneStopped: await stop() });
    check(text() === beforePause, "Stop should temporarily retain finalized text");
    if (canTranslate) await click("Translate captions");

    await source("system_audio", "FixtureSinkB", "es");
    await start();
    await native("system-speech");
    await waitFor(() => provisional()?.lang === "es", "Explicit Spanish provisional caption missing");
    await waitFor(() => /gracias|buenos/i.test(text()), "Spanish system audio missing");
    check(!/glass of water/i.test(text()), "A microphone route leaked into system audio");
    check(document.querySelector(".caption-transcript p[lang=es]"), "Explicit language lost");
    steps.push({ systemAudio: await stop() });

    await source("system_audio", "FixtureSinkB", "en");
    await click("Keep above");
    await waitFor(() => button("Keep above")?.getAttribute("aria-pressed") === "true", "Window manager did not confirm Keep above");
    await start();
    const pinned = await native("chat");
    await native("continuous");
    check(pinned.activeChatModel && pinned.chatGenerated && pinned.captionStillVisible, `Chat or floating caption state was lost: ${JSON.stringify(pinned)}`);
    await sleep(121000);
    const sustained = await native("stats");
    check(sustained.receipt.windows >= 20 && sustained.receipt.skippedMs === 0 && sustained.waiting <= 1, "Sustained capture did not keep up");
    check(sustained.segments <= 160 && sustained.segments >= 20, "Finalized transcript did not stay bounded");
    const external = await native("route");
    check(external.target === "fixture-sink-B" && external.monitor, "System audio was not linked to the selected output monitor");
    steps.push({ sustained, chat: pinned });
    await native("disconnect");
    await status("stopped");
    check(/disconnected|route|interrupted/i.test(alert()), "No device-loss state");
    steps.push({ disconnected: await native("quiet") });

    await click("Start");
    await waitFor(() => phase() === "stopped" && !text() && /disconnected|route/i.test(alert()), "A stale source fell back to another device");
    await native("quiet");

    await source("microphone", "FixtureMicA", "en");
    await start();
    const indicator = document.querySelector(".caption-marked");
    indicator.style.visibility = "hidden";
    await status("stopped");
    check(/indicator/i.test(alert()), "Missing indicator did not stop capture");
    steps.push({ indicator: await native("quiet") });
    indicator.style.removeProperty("visibility");

    await start();
    await native("mic-speech");
    await native(`close=${JSON.stringify(steps)}`);
  } catch (error) {
    const result = JSON.stringify({ pass: false, error: String(error), steps });
    if (main) data.captionResult = result;
    else {
      data.captionRequest = `${++serial}:done=${result}`;
    }
  }
})();
