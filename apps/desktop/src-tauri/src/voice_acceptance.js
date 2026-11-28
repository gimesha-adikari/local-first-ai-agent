// Runs only in the packaged WebView fixture with a private PipeWire graph.
void (async () => {
  const ipc = window.__TAURI_INTERNALS__;
  const { invoke } = ipc;
  const dataset = document.documentElement.dataset;
  const result = { pass: false, steps: [] };
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const assert = (condition, message) => { if (!condition) throw new Error(message); };
  const waitFor = async (find, message, ms = 9000) => {
    const end = performance.now() + ms;
    while (performance.now() < end) {
      const found = await find();
      if (found) return found;
      await sleep(40);
    }
    throw new Error(message);
  };
  const button = (name) => [...document.querySelectorAll("button")].find((item) =>
    item.getClientRects().length && !item.disabled
    && (item.getAttribute("aria-label") === name || item.textContent.trim() === name));
  const click = async (name) => (await waitFor(() => button(name), `Enabled button missing: ${name}`)).click();
  const composer = () => document.querySelector("#composer-input");
  function type(text) {
    const input = composer();
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value").set.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  }
  const setSelect = (element, value) => {
    element.value = value;
    element.dispatchEvent(new Event("change", { bubbles: true }));
  };
  const open = async () => {
    await click("Voice input settings");
    return waitFor(() => document.querySelector(".voice-setup"), "Voice setup did not render")
      .catch((error) => {
        const toggle = document.querySelector('[aria-label="Voice input settings"]');
        throw new Error(`${error.message} (expanded=${toggle?.getAttribute("aria-expanded")}, disabled=${toggle?.disabled}; ${document.querySelector(".composer-status")?.textContent})`);
      });
  };
  async function record(language = "") {
    const setup = await open();
    const [mic, lang] = setup.querySelectorAll("select");
    assert(mic && lang, `Microphone setup is incomplete: ${setup.textContent}`);
    const source = [...mic.options].find((item) => item.textContent === "FixtureMicA");
    const other = [...mic.options].find((item) => item.textContent === "FixtureMicB");
    assert(source && other, `Both virtual microphones must be offered: ${mic.textContent}`);
    setSelect(mic, source.value);
    setSelect(lang, language);
    await click("Record");
    assert(document.querySelector(".voice-indicator")?.textContent === "Opening microphone…", "No indicator before recording");
    await waitFor(() => button("Stop recording"), `No microphone frames. ${document.querySelector(".voice-setup")?.textContent ?? ""}`);
    assert(document.querySelector('meter[aria-label="Microphone level"]'), "No audio meter");
  }
  async function play(name) {
    dataset.audioPlayed = "";
    dataset.voiceAudio = name;
    await waitFor(() => document.querySelector("meter")?.value > 0.05, "Virtual speech did not move the audio meter");
    await waitFor(() => dataset.audioPlayed === "yes", "Virtual playback did not finish");
    dataset.voiceAudio = "";
  }
  const key = "whisper-base-multilingual";
  const channel = () => `__CHANNEL__:${ipc.transformCallback(() => {})}`;
  try {
    const boot = await invoke("bootstrap");
    assert(boot.activeModelId, "Chat model fixture was not loaded");
    const initialSetup = await invoke("voice_setup");
    assert(!initialSetup.modelAvailable, "A speech model was available before installation");
    await sleep(700);
    composer()?.focus();
    const missing = await open();
    assert(missing.textContent.includes("Install Whisper Base") && button("Open Models"), "Missing model setup action");
    await click("Close");
    await invoke("finish_model_installation", { key });
    await waitFor(async () => !(await invoke("model_catalog")).transferActive, "Speech model verification stalled");
    const model = (await invoke("model_catalog")).entries.find((item) => item.artifact.key === key);
    assert(model.status === "installed" && model.modelId === null && !model.loaded, `Speech model installation failed: ${JSON.stringify(model)}`);
    assert((await invoke("bootstrap")).activeModelId === boot.activeModelId, "Installing speech changed the Chat model");
    result.steps.push("Missing-model setup and verified installation of the exact multilingual model");

    const input = (await invoke("voice_setup")).devices.find((item) => item.name === "FixtureMicA");
    const unauthorized = await invoke("voice_start", { request: {
      id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", conversationId: null, device: input.id, language: null,
    }, events: channel() }).catch((error) => error);
    assert(unauthorized.code === "cancelled", `Indicator-free invocation did not return cancellation: ${JSON.stringify(unauthorized)}; focus=${document.hasFocus()}`);
    result.steps.push("Native capture rejected when the indicator was absent");

    type("Typed draft.");
    await click("Attach files");
    await waitFor(() => button("Remove dictation fixture note.txt"), "The draft attachment did not appear");
    await record();
    await play("en");
    const stopAt = performance.now();
    await click("Stop recording");
    await waitFor(() => composer().value.includes("glass of water"), `No English dictation: ${composer().value}`, 14_000);
    result.stopToDraftMs = Math.round(performance.now() - stopAt);
    assert(composer().value.startsWith("Typed draft.\n\n"), "Dictation replaced the draft");
    assert(button("Remove dictation fixture note.txt"), "Dictation lost the draft attachment");
    assert((await invoke("list_conversations", { query: "" })).length === 0, "Dictation submitted automatically");
    result.steps.push("English auto detection, visible indicator, live meter, Stop, and editable draft with its attachment");

    type(composer().value.replace("glass of water", "cup of water"));
    await click("Send message");
    const saved = await waitFor(async () => {
      const [first] = await invoke("list_conversations", { query: "" });
      if (!first) return null;
      const { messages } = await invoke("get_conversation", { id: first.id });
      if (messages.length !== 2 || messages[1].state === "streaming") return null;
      assert(["complete", "truncated"].includes(messages[1].state), `Chat turn ended as ${messages[1].state}`);
      assert(messages[0].content.includes("cup of water"), "Edits did not reach the saved message");
      return first.id;
    }, "Explicit send did not finish the normal Chat turn", 20_000);
    await waitFor(() => composer().value === "", "Sent composer did not clear");
    dataset.voiceAudio = `validate:${saved}`;
    await waitFor(() => dataset.voiceProvenance === "yes", "Submitted Chat turn lost transcript provenance");
    assert((await invoke("bootstrap")).activeModelId === boot.activeModelId, "Recognition replaced the Chat model");
    result.steps.push("Explicit send after editing, persisted transcript provenance, and existing Chat worker");

    await record("es");
    await play("es");
    await click("Stop recording");
    await waitFor(() => composer().value.trim().length > 2, "Spanish recognition did not return a draft", 14_000);
    result.spanishDraft = composer().value;
    await click("New thread");
    await waitFor(() => composer().value === "", "An unsent dictation appeared in the next conversation");
    result.steps.push("Explicit Spanish selection and isolation of a completed unsent draft");

    await record();
    await click("Cancel voice input");
    await waitFor(() => !document.querySelector(".voice-indicator"), "Cancel left the recording indicator active");
    assert(composer().value === "", "Cancelled recording entered the draft");
    await sleep(250);
    await record();
    await play("en");
    await click("Stop recording");
    await waitFor(() => document.querySelector(".voice-indicator")?.textContent.includes("Transcribing"), "Recognition state did not appear");
    await click("New thread");
    await waitFor(() => !document.querySelector(".voice-indicator"), "Navigation did not cancel recognition");
    await sleep(500);
    assert(composer().value === "", "A stale recognition result entered the new draft");
    result.steps.push("Cancel releases microphone and navigation cancels in-flight recognition");

    await record();
    await sleep(600);
    await click("Stop recording");
    await waitFor(() => document.querySelector(".voice-setup[role=alert]")?.textContent.includes("too quiet"), "Silence did not produce a clear outcome");
    assert(composer().value === "", "Silence produced text");
    result.steps.push("Silence safely produces no transcript");

    await record();
    await play("noise");
    await click("Stop recording");
    await waitFor(() => !document.querySelector(".voice-indicator"), "Noise recognition did not finish", 14_000);
    assert(composer().value === "", `Noise generated text: ${composer().value}`);
    result.steps.push("Synthetic broadband noise produces no transcript");

    await record();
    dataset.voiceAudio = "disconnect";
    await waitFor(() => document.querySelector(".voice-setup[role=alert]")?.textContent.includes("disconnected"), "Source removal did not end recording");
    assert(composer().value === "", "Source removal produced a draft");
    result.steps.push("Selected-source disconnection ends capture without fallback or draft text");
    result.pass = true;
  } catch (error) {
    result.error = error?.message || String(error);
  } finally {
    dataset.voiceResult = JSON.stringify(result);
  }
})();
