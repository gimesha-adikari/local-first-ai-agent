// Real packaged WebView and native speech, using disposable synthetic inputs.
void (async () => {
  const { invoke, transformCallback } = window.__TAURI_INTERNALS__;
  const data = document.documentElement.dataset;
  const result = { pass: false, steps: [] };
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  function assert(condition, message) { if (!condition) throw new Error(message); }
  async function until(read, message, limit = 20_000) {
    const end = performance.now() + limit;
    while (performance.now() < end) {
      const value = await read();
      if (value) return value;
      await wait(35);
    }
    throw new Error(message);
  }
  const channel = (events) => `__CHANNEL__:${transformCallback((event) => events.push((event.message ?? event).state))}`;
  const state = (name) => document.querySelector(`[data-speech-state="${name}"]`);
  const button = (name) => [...document.querySelectorAll("button")].find((element) => !element.disabled && element.getClientRects().length &&
    (element.getAttribute("aria-label") === name || element.textContent.trim() === name));
  const click = async (name) => (await until(() => button(name), `Missing button: ${name}`)).click();
  const readButton = (index) => [...document.querySelectorAll('.assistant-turn [aria-label="Read aloud"]')][index];
  const request = (values) => ({ id: crypto.randomUUID(), voice: "af_maple", rate: 1.0, ...values });
  const play = (args, events = []) => invoke("speech_play", { request: args, events: channel(events) });
  const control = (id, action) => invoke("speech_control", { id, action });
  const key = "kokoro-v1.1-zh-int8";
  async function finishInstall(model) {
    await invoke("finish_model_installation", { key: model });
    const entry = await until(async () => {
      const catalog = await invoke("model_catalog");
      return !catalog.transferActive && catalog.entries.find((item) => item.artifact.key === model);
    }, `Model verification stalled for ${model}`);
    assert(entry.status === "installed", `Model setup failed: ${JSON.stringify(entry)}`);
  }

  try {
    const { conversationId, whisper, microphoneSample, realChat } = window.speechFixture;
    const boot = await invoke("bootstrap");
    assert(boot.activeModelId, "A Chat model must remain loaded");
    assert((await invoke("speech_settings")).available, "Native runtime missing");
    assert(!(await invoke("speech_settings")).installed, "Kokoro unexpectedly available");
    await click("Synthetic speech fixture");
    await until(() => readButton(2), "Complete responses did not show Read aloud");
    await wait(450);
    assert(!state("preparing") && !state("playing"), "Playback began automatically");
    readButton(0).click();
    await click("Open speech settings");
    await until(() => document.body.textContent.includes("Speech settings"), "Speech settings did not open");
    await finishInstall(key);
    if (whisper) await finishInstall("whisper-base-multilingual");
    assert((await invoke("speech_settings")).installed, "Verified model was not activated");
    result.steps.push("Explicit setup and verified activation in the model-free profile");
    const voice = await until(() => document.querySelector('select[aria-label="Voice"]') || [...document.querySelectorAll("label")].find((label) => label.textContent.trim().startsWith("Voice"))?.querySelector("select"), "Voice settings did not appear");
    voice.value = "af_sol";
    voice.dispatchEvent(new Event("change", { bubbles: true }));
    result.coldClickEpochMs = Date.now();
    await click("Preview voice");
    await until(() => state("playing"), "Voice preview did not reach native output");
    result.coldPlayingEpochMs = Date.now();
    await wait(550);
    await click("Stop playback");
    await until(() => state("stopped"), "Voice preview did not stop");
    await click("Close");
    await until(() => !document.querySelector('[role="dialog"]'), "Settings did not close");
    await wait(300);
    await until(() => readButton(0)?.getClientRects().length, "Chat did not reopen");

    result.firstClickEpochMs = Date.now();
    readButton(0).click();
    await until(() => state("playing"), "First answer did not start");
    result.firstPlayingEpochMs = Date.now();
    await wait(650);
    await click("Pause playback");
    await until(() => state("paused"), "Playback never paused");
    result.pauseEpochMs = Date.now();
    await wait(900);
    await click("Resume playback");
    await until(() => state("playing"), "Playback never resumed");
    result.resumeEpochMs = Date.now();
    await wait(600);
    readButton(1).click();
    await until(() => state("preparing"), "Switching answers did not prepare the replacement");
    await until(() => state("playing"), "Replacement answer did not play");
    await wait(500);
    await click("Stop playback");
    await until(() => state("stopped"), "Stop did not terminate playback");
    result.stopEpochMs = Date.now();
    await wait(600);
    result.steps.push("Native playback, pause, resume, answer switching and Stop through Chat controls");

    const chat = await invoke("get_conversation", { id: conversationId });
    const answers = chat.messages.filter((message) => message.role === "assistant");
    const events = [];
    const args = request({ conversationId, messageId: answers[2].id, voice: "af_sol", rate: 1.25 });
    const spoken = play(args, events);
    await until(() => events.includes("playing"), "Alternate voice did not reach playback");
    const removal = await invoke("remove_model_download", { key, installed: true }).catch((error) => error);
    assert(removal?.code === "busy", "Removing the active model was not blocked");
    const receipt = await spoken;
    assert(receipt.state === "completed" && receipt.provider?.locality === "on_device", `Unexpected receipt ${JSON.stringify(receipt)}`);
    assert(receipt.external.length === 0 && receipt.used[0].record === answers[2].id, "Receipt has unrelated sources or egress");
    assert(receipt.output_labels.includes("core.synthesized-audio/1") && receipt.output_labels.includes("core.model-output/1"), "Receipt is missing inherited labels");
    assert(receipt.usage.some((usage) => usage.unit === "audio_milliseconds" && usage.amount > 1000), "Missing measured audio duration");
    result.steps.push("Alternate voice at selected rate, active-model protection, completion and classified local receipt");

    const pending = request({ conversationId, messageId: answers[1].id });
    const pendingEvents = [];
    const cancelled = play(pending, pendingEvents).catch((error) => error);
    await until(() => pendingEvents.includes("preparing"), "Pending speech did not prepare");
    await control(pending.id, "stop");
    const stopped = await cancelled;
    assert((stopped.state === "cancelled" || stopped.code === "cancelled") && !pendingEvents.includes("playing"), "Cancellation allowed pending speech to play");
    result.steps.push("Cancelled during initial synthesis setup");

    if (whisper) {
      data.speechNative = "focus";
      await until(() => document.hasFocus(), "The fixture could not focus Chat");
      const voice = await invoke("voice_setup");
      assert(voice.modelAvailable && voice.devices.length, "Whisper setup was lost");
      const playbackEvents = [];
      const playback = request({});
      const active = play(playback, playbackEvents);
      await until(() => playbackEvents.includes("playing"), "Concurrent resource check did not play");
      const attempt = await invoke("voice_start", { request: {
        id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", conversationId, device: voice.devices[0].id, language: "en",
      }, events: channel([]) }).catch((error) => error);
      assert(attempt.code === "busy", `Capture overlapped speech: ${JSON.stringify(attempt)}`);
      await control(playback.id, "stop");
      await active;
      result.steps.push("Whisper installed and capture denied while the native output was active");
      if (microphoneSample) {
        await click("Voice input settings");
        await click("Record");
        await until(() => button("Stop recording"), "Virtual microphone did not produce frames");
        data.speechNative = "speak";
        await until(() => data.speechMicFinished === "yes", "Synthetic microphone playback did not finish");
        await click("Stop recording");
        await until(() => /glass of water/i.test(document.querySelector("#composer-input")?.value ?? ""), "Whisper did not return the expected editable draft");
        result.steps.push("Real Whisper dictation resumed after speech output stopped");
      }
    }

    const failureEvents = [];
    const disconnection = play(request({ conversationId, messageId: answers[1].id }), failureEvents).catch((error) => error);
    await until(() => failureEvents.includes("playing"), "Disconnection check did not play");
    data.speechNative = "disconnect";
    const failure = await disconnection;
    assert(failure.code && failure.state !== "completed", `Output disappeared without error: ${JSON.stringify(failure)}`);
    assert((await invoke("bootstrap")).activeModelId === boot.activeModelId, "Speech changed the loaded Chat model");
    result.steps.push("Output device loss reported and Chat model stayed loaded");
    result.realChat = realChat;
    result.pass = true;
  } catch (error) {
    result.error = error.message || JSON.stringify(error);
  }
  data.speechResult = JSON.stringify(result);
})();
