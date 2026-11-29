void (async () => {
  const data = document.documentElement.dataset;
  const invoke = window.__TAURI_INTERNALS__.invoke;
  const surface = new URLSearchParams(location.search).has("captions") ? "captions"
    : new URLSearchParams(location.search).has("interpreter") ? "interpreter" : "main";
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const assert = (condition, message) => { if (!condition) throw Error(message); };
  const metrics = {};
  async function waitFor(find, label, timeout = 16000) {
    const deadline = performance.now() + timeout;
    do {
      const value = await find();
      if (value) return value;
      await sleep(55);
    } while (performance.now() < deadline);
    throw Error(`${label} · ${[...document.querySelectorAll('[role="alert"]')].map((item) => item.textContent).join(" · ")}`);
  }
  const button = (name) => [...document.querySelectorAll("button")].find(
    (item) => !item.disabled && item.getClientRects().length && (item.textContent.trim() === name || item.getAttribute("aria-label") === name)
  );
  const click = async (name) => (await waitFor(() => button(name), `Missing button ${name}`)).click();
  const field = (name) => [...document.querySelectorAll("label")].find(
    (label) => label.firstChild?.textContent.trim() === name
  )?.querySelector("select");
  async function select(name, value, byLabel = false) {
    const select = await waitFor(() => !field(name)?.disabled && field(name), `Missing field ${name}`);
    const option = await waitFor(() => [...select.options].find((option) =>
      (byLabel ? option.textContent : option.value) === value), `Missing value ${value} for ${name}`);
    select.value = option.value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
    await sleep(80);
  }
  let serial = 0;
  async function native(action) {
    const request = ++serial;
    data.translationNative = `${request}:${action}`;
    const raw = await waitFor(() => data.translationReply?.startsWith(`${request}:`)
      && data.translationReply.slice(String(request).length + 1), `Missing fixture reply to ${action}`);
    const result = JSON.parse(raw);
    if (result.error && !["baseline", "chat"].includes(action)) throw Error(JSON.stringify(result.error));
    return result;
  }
  const done = (stage) => {
    data.translationNative = `${++serial}:done=${JSON.stringify({ pass: true, stage, metrics })}`;
  };
  try {
    if (surface === "main") {
      for (const key of ["whisper-base-multilingual", "kokoro-v1.1-zh-int8"]) {
        await invoke("finish_model_installation", { key });
        const entry = await waitFor(async () => {
          const catalog = await invoke("model_catalog");
          return !catalog.transferActive && catalog.entries.find((entry) => entry.artifact.key === key);
        }, `Asset verification stalled for ${key}`, 25000);
        assert(entry.status === "installed", `Fixture asset install failed: ${JSON.stringify(entry)}`);
      }
      const denied = await invoke("translation_offers").then(() => false, () => true);
      assert(denied, "Main unexpectedly accessed audio translation offers");
      const originalModel = (await invoke("bootstrap")).activeModelId;
      await click("Live captions");
      const caption = await waitFor(() => data.captionsResult && JSON.parse(data.captionsResult), "Caption translation fixture", 180000);
      if (!caption.pass) {
        data.translationResult = JSON.stringify(caption);
        return;
      }
      await waitFor(() => data.captionsClosed === "yes", "Caption window did not close");
      await click("Interpreter");
      const interpreter = await waitFor(() => data.interpreterResult && JSON.parse(data.interpreterResult), "Interpreter fixture", 100000);
      if (!interpreter.pass) {
        data.translationResult = JSON.stringify({ ...interpreter, caption });
        return;
      }
      await waitFor(() => data.interpreterClosed === "yes", "Interpreter window did not close");
      await click("Interpreter");
      const reopen = await waitFor(() => data.reopenedResult && JSON.parse(data.reopenedResult), "Interpreter did not reopen cleanly");
      assert(reopen.pass, reopen.error);
      assert(originalModel === (await invoke("bootstrap")).activeModelId, "Translation silently switched Chat model");
      data.translationResult = JSON.stringify({ pass: true, caption, interpreter, reopen, originalModel });
      return;
    }

    const offers = await invoke("translation_offers");
    const lfm = offers.find(({ model }) => model.startsWith("lfm2.5"));
    const qwen = offers.find(({ model }) => model.startsWith("qwen3.5"));
    assert(lfm && qwen, "Both exact registered local models must be offered");
    assert(await invoke("bootstrap").then(() => false, () => true), "Audio window can access Chat state");

    if (surface === "captions") {
      const phase = () => document.querySelector("[data-caption-phase]")?.dataset.captionPhase;
      const rows = () => [...document.querySelectorAll("[data-caption-id]")];
      const translated = () => [...document.querySelectorAll(".caption-translated")];
      const status = (value) => waitFor(() => phase() === value, `Expected caption phase ${value}`);
      await select("Source type", "system_audio");
      await select("Audio device", "FixtureSinkB", true);
      await select("Spoken language", "en");
      await click("Translate captions");
      await select("Translation provider", String(lfm.modelId));
      await select("Translate to", "es");
      await click("Start");
      await status("listening");
      metrics.chatBaseline = await native("baseline");
      assert(metrics.chatBaseline.completed, "Ordinary baseline Chat failed");
      await native("play=B/en.wav");
      await waitFor(() => translated()[0], "Spanish translation did not appear", 35000);
      const first = translated()[0].closest("li");
      assert(first.querySelector("p[lang=en]")?.textContent.includes("window"), "Translation did not retain the original segment");
      assert(first.querySelector("p[lang=es]")?.textContent.toLowerCase().includes("ventana"), "Expected Spanish target text");
      metrics.first = await native("caption-stats");
      await click("Settings");
      await select("Display", "translated");
      await waitFor(() => !first.querySelector("p[lang=en]"), "Original text is still visible");
      await select("Display", "original");
      await waitFor(() => !first.querySelector("p[lang=es]"), "Translated text is still visible");
      await select("Display", "bilingual");

      const initialRows = rows().length;
      await native("play=B/translation-burst.wav");
      const burstStarted = performance.now();
      await waitFor(() => rows().length >= initialRows + 4 && translated().length >= 4,
        "Sustained LFM captions did not stay responsive", 32000);
      metrics.sustained = await native("caption-stats");
      await native("translation-delay");
      metrics.overload = await waitFor(async () => {
        const stats = await native("caption-stats");
        return stats.translation.skipped > metrics.sustained.translation.skipped
          && stats.segments >= metrics.sustained.segments + 2 && stats;
      }, "Injected translation delay did not report a new skip while recognition continued", 26000);
      assert(metrics.overload.receipt.skippedMs === 0 && metrics.overload.translation.waitingId,
        "Injected translation delay did not leave exactly one waiting segment with intact audio coverage");
      const lastOriginal = rows().at(-1).dataset.captionId;
      await select("Translation provider", String(qwen.modelId));
      await select("Translate to", "ar");
      await waitFor(() => !translated().some((item) => item.lang === "es"), "Old provider output leaked after switch");
      await native("translation-warm");
      await sleep(Math.max(0, 49000 - (performance.now() - burstStarted)));
      await native("play=B/en.wav");
      const arabic = () => translated().filter((item) => item.lang === "ar");
      const windowCaptionInArabic = () => arabic().find((item) =>
        /window/i.test(item.closest("li").querySelector("p[lang=en]")?.textContent ?? ""));
      await waitFor(() => arabic().length > 0, "Arabic translation did not appear", 75000);
      if (!windowCaptionInArabic()) {
        await native("play=B/en.wav");
        await waitFor(windowCaptionInArabic, "Qwen did not translate an English caption containing window", 35000);
      }
      assert(arabic().every((item) => Number(item.closest("li").dataset.captionId) > Number(lastOriginal)
        && item.dir === "auto" && /[\u0600-\u06ff]/u.test(item.textContent)),
      "Arabic output was retroactive, lacked RTL handling or was associated with the wrong segment");
      metrics.qwen = await native("caption-stats");
      await native("play=B/en.wav");
      await waitFor(() => /Translating|delayed/.test(document.querySelector(".caption-translation")?.textContent ?? ""),
        "No live translation for concurrent Chat measurement", 17000);
      metrics.chatConcurrent = await native("chat");
      assert(metrics.chatConcurrent.completed && metrics.chatConcurrent.modelId === metrics.chatBaseline.modelId,
        "Concurrent translation blocked ordinary Chat or changed its model");
      await click("Pause");
      await status("paused");
      metrics.paused = await native("caption-stats");
      assert(!metrics.paused.translation.activeId && !metrics.paused.translation.waitingId,
        "Pause retained queued or active translation");
      assert((await native("capture-quiet")).quiet, "Pause left a capture stream");
      await click("Resume");
      await status("listening");
      await click("Stop");
      await status("stopped");
      assert((await native("capture-quiet")).quiet, "Stop left a capture stream");
      await click("Start");
      await status("listening");
      await native("play=B/en.wav");
      await waitFor(() => /Translating|delayed/.test(document.querySelector(".caption-translation")?.textContent ?? ""),
        "No active translation at close", 23000);
      done("captions");
      return;
    }

    if ((await invoke("interpreter_update", { indicator: false })).turns.length === 0
        && document.querySelector(".interpreter-window")) {
      const state = await invoke("interpreter_update", { indicator: false });
      assert(state.id === null && state.turns.length === 0, "Interpreter reopened with work or turn history");
    }
    // Native fixture marks the reopened window after the first successful Interpreter run.
    if (window.__translationReopened) {
      assert(!(await invoke("interpreter_update", { indicator: false })).turns.length, "Closed turn history returned");
      assert((await native("capture-quiet")).quiet, "Interpreter reopened with capture running");
      done("reopened");
      return;
    }

    const phase = () => document.querySelector("[data-interpreter-phase]")?.dataset.interpreterPhase;
    async function record(name, file) {
      await click(name);
      await waitFor(() => phase() === "recording", "Interpreter never opened the microphone");
      await native(`play=A/${file}`);
      await sleep(file === "es.wav" ? 6000 : 4800);
      await click("Finish recording");
      const state = await waitFor(async () => {
        const state = await invoke("interpreter_update", { indicator: false });
        const turn = state.turns.at(-1);
        return !state.id && turn && (turn.translation || turn.error) && turn;
      }, "Interpreter translation did not finish", 35000);
      assert(state.translation, state.error?.message ?? "No interpreter translation");
      assert((await native("capture-quiet")).quiet, "Microphone remained open between turns");
      return state;
    }
    await select("Microphone", "FixtureMicA", true);
    const first = await record("Speak English", "en.wav");
    assert(first.source.code === "en" && first.target.code === "es" && /window/i.test(first.original)
      && /ventana/i.test(first.translation.text), "English to Spanish interpreter turn lost source, meaning or direction");
    assert(document.querySelector(`[data-turn-id="${first.id}"]`)?.textContent.includes("Voice unavailable for Spanish."),
      "Unsupported synthesis language did not remain text only");
    metrics.englishToSpanish = first;
    await click("Swap languages");
    const second = await record("Speak Spanish", "es.wav");
    assert(second.source.code === "es" && second.target.code === "en"
      && /buenos|gracias|mañana/i.test(second.original) && /morning|thank|tomorrow/i.test(second.translation.text),
      "Spanish to English interpreter turn lost source, meaning or direction");
    metrics.spanishToEnglish = second;
    const playStarted = performance.now();
    const playEpoch = Date.now();
    await click("Play translation");
    await waitFor(() => document.querySelector('[data-speech-state="playing"]'), "No real translated speech", 28000);
    metrics.playToAudioMs = Math.round(performance.now() - playStarted);
    assert((await native("capture-quiet")).quiet, "Starting translated playback opened capture");
    assert(!button("Speak English") && !button("Speak Spanish"), "Recording was enabled during playback");
    metrics.output = await waitFor(async () => {
      const result = await native(`playback-monitor=${playEpoch}`);
      return result.heard && result;
    }, "No audio on the virtual playback monitor");
    await click("Pause playback");
    await waitFor(() => document.querySelector('[data-speech-state="paused"]'), "Speech did not pause");
    await click("Resume playback");
    await waitFor(() => document.querySelector('[data-speech-state="playing"]'), "Speech did not resume");
    await click("Stop playback");
    await waitFor(() => document.querySelector('[data-speech-state="stopped"]'), "Speech did not stop");
    await click("Speak Spanish");
    await waitFor(() => phase() === "recording", "Second speaking turn could not restart after playback");
    await click("Cancel turn");
    await waitFor(async () => (await native("capture-quiet")).quiet, "Cancel left the microphone open");
    assert((await invoke("interpreter_update", { indicator: false })).turns.length === 2, "Cancellation retained another turn");
    await click("Speak English");
    await waitFor(() => phase() === "recording", "Could not start a turn before window close");
    done("interpreter");
  } catch (error) {
    const stage = window.__translationReopened ? "reopened" : surface;
    const result = JSON.stringify({ pass: false, stage, error: error instanceof Error ? error.message : JSON.stringify(error), metrics });
    if (surface === "main") data.translationResult = result;
    else data.translationNative = `${++serial}:done=${result}`;
  }
})();
