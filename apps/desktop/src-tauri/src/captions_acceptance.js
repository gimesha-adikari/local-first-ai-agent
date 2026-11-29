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
    await native("route");
  }
  async function stop() {
    await click("Stop");
    await status("stopped");
    return native("quiet");
  }

  const mode = window.__captionFixtureMode;
  try {
    if (main) {
      const denied = await invoke("captions_update", { id: 1, epoch: 1, after: 0, indicator: true }).then(() => false, () => true);
      check(denied, "Main has access to caption state");
      await invoke("finish_model_installation", { key: "whisper-base-multilingual" });
      await waitFor(async () => (await invoke("voice_setup")).modelAvailable, "Whisper setup did not finish");
      check((await invoke("bootstrap")).activeModelId, "Chat model was not loaded");
      await click("Live captions");
      if (mode === "lifecycle") {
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
