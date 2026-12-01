// Included only by the opt-in Rust desktop test, run inside
// docs/stage-06-b1b-measure/session.sh. It uses the packaged window and the real
// Tauri IPC with a synthetic server address, in a session with no network.
void (async () => {
  const ipc = window.__TAURI_INTERNALS__;
  const result = { pass: false, steps: [] };
  const assert = (condition, message) => {
    if (!condition) throw new Error(message);
  };
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const until = async (read, what, ms = 10000) => {
    const end = Date.now() + ms;
    for (;;) {
      const value = read();
      if (value) return value;
      if (Date.now() > end) throw new Error(`Timed out: ${what}`);
      await sleep(50);
    }
  };
  const outcome = (command, args) => ipc.invoke(command, args).then(
    (value) => ({ value }),
    (error) => ({ error: typeof error === "string" ? error : error.message }),
  );
  // `within` is null while a dialog that is being waited for is not open.
  const button = (text, within = document) => within && [...within.querySelectorAll("button")]
    .find((item) => item.textContent.trim() === text && !item.disabled);
  const click = async (text, within) => (await until(() => button(text, within?.()), `button ${text}`)).click();
  const field = (label) => [...document.querySelectorAll("label.field")]
    .find((item) => item.querySelector("span")?.textContent.startsWith(label))
    ?.querySelector("input, select");
  const type = async (label, value) => {
    const control = await until(() => { const found = field(label); return found && !found.disabled && found; }, label);
    const prototype = control.tagName === "SELECT" ? HTMLSelectElement : HTMLInputElement;
    Object.getOwnPropertyDescriptor(prototype.prototype, "value").set.call(control, value);
    control.dispatchEvent(new Event(control.tagName === "SELECT" ? "change" : "input", { bubbles: true }));
    await sleep(50);
  };
  const text = (selector) => document.querySelector(selector)?.textContent ?? "";
  // The expanded sidebar names it in text, the collapsed one in its label.
  const settingsButton = () => document.querySelector('[aria-label="Settings"]') ?? button("Settings");
  try {
    // Every command answers the main window and refuses without a grant.
    const calls = [
      ["cloud_voice_settings", {}],
      ["cloud_voice_key_status", { url: "x" }],
      ["cloud_voice_key_enter", { url: "x" }],
      ["cloud_voice_key_delete", { url: "x" }],
      ["cloud_voice_propose", {}],
      ["cloud_voice_discard", { id: 999 }],
      ["cloud_voice_approve", { id: 999 }],
      ["cloud_voice_start", { request: { grant: 999, graph: 0, device: "1" } }],
      ["cloud_voice_update", { id: 999, indicator: true }],
      ["cloud_voice_control", { id: 999, control: "stop" }],
      ["cloud_voice_renew", { id: 999 }],
      ["cloud_voice_receipts", {}],
      ["cloud_voice_settings_save", { config: { enabled: false, settings: null } }],
    ];
    await until(settingsButton, "the app");
    // The window needs the focus before the commands that require it.
    await until(() => document.hasFocus(), "window focus");
    const main = {};
    for (const [command, args] of calls) {
      main[command] = await outcome(command, args);
      assert(!/not allowed|not found/i.test(main[command].error ?? ""), `${command} unreachable: ${main[command].error}`);
    }
    assert(main.cloud_voice_settings.value.enabled === false, "Cloud voice is on in a new profile");
    assert(main.cloud_voice_settings.value.settings === null, "A new profile has cloud settings");
    for (const command of ["cloud_voice_key_enter", "cloud_voice_propose", "cloud_voice_approve", "cloud_voice_start",
      "cloud_voice_renew"]) assert(main[command].error, `${command} did not refuse`);
    assert(main.cloud_voice_update.value === null, "A session exists");
    assert(main.cloud_voice_receipts.value.length === 0, "A receipt exists");
    result.main = Object.fromEntries(Object.entries(main).map(([k, v]) => [k, v.error ?? "ok"]));
    result.steps.push("all 13 commands reachable from main; none acts without a grant");
    result.otherWindows = JSON.parse(await until(
      () => document.documentElement.dataset.cloudProbeResult, "the other windows", 60000));
    for (const label of ["panel", "captions", "interpreter", "unlisted"]) {
      const answers = Object.entries(result.otherWindows[label] ?? {});
      assert(answers.length === 13, `No answers from ${label}`);
      for (const [command, answer] of answers) {
        assert(/not allowed/i.test(answer), `${label} reached ${command}: ${answer}`);
      }
    }
    result.steps.push("panel, captions, interpreter and an unlisted window are refused all 13");
    assert(!button("Cloud voice"), "Chat offers cloud voice before it is turned on");

    // Settings: the engine's own message, then a usable configuration.
    settingsButton().click();
    await until(() => document.querySelector(".settings-nav"), "Settings");
    (await until(() => [...document.querySelectorAll(".settings-nav-item")]
      .find((item) => item.textContent.includes("Cloud voice")), "category")).click();
    await type("Server address", "http://voice.invalid/live");
    await type("Model identifier", "fixture-voice-1");
    await type("What the server keeps", "none");
    (await until(() => document.querySelector('[role="switch"]:not([disabled])'), "switch")).click();
    await click("Save cloud voice settings");
    result.invalidMessage = await until(() => text(".settings-panel [role=alert]"), "validation message");
    await type("Server address", "wss://voice.invalid/live");
    await click("Save cloud voice settings");
    await until(() => [...document.querySelectorAll(".settings-panel [role=status]")]
      .some((item) => item.textContent === "Saved."), "saved");
    assert(!document.querySelector('.settings-panel input[type="password"]'), "A key field exists");
    result.steps.push("settings validated by the engine and saved");
    document.querySelector("dialog.dialog-xl").dispatchEvent(new Event("cancel", { cancelable: true }));
    await until(() => !document.querySelector(".settings-nav"), "Settings closed");

    // The panel, the disclosure and Cancel.
    await click("Cloud voice");
    await until(() => document.querySelector(".cloud-voice select")?.selectedOptions[0]?.textContent
      === "LiveVoiceFixtureMic" || [...document.querySelectorAll(".cloud-voice option")]
      .some((item) => item.textContent === "LiveVoiceFixtureMic"), "microphone list");
    const microphone = document.querySelector(".cloud-voice select");
    const wanted = [...microphone.options].find((item) => item.textContent === "LiveVoiceFixtureMic").value;
    Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value").set.call(microphone, wanted);
    microphone.dispatchEvent(new Event("change", { bubbles: true }));
    await click("Review and start…");
    const dialog = () => document.querySelector("dialog[open]");
    result.disclosure = (await until(() => text(".cloud-disclosure"), "disclosure"));
    for (const part of ["wss://voice.invalid/live", "microphone", "fixture-voice-1", "10 minutes"]) {
      assert(result.disclosure.includes(part), `The disclosure lacks ${part}`);
    }
    await click("Cancel", dialog);
    await until(() => !dialog(), "dialog closed");
    result.steps.push("disclosure shown; Cancel closes it");

    // The webview must keep running while the system question is open, since a
    // renewal's indicator depends on it. The host answers Cancel after 2 s.
    await click("Review and start…");
    await until(() => button("Start", dialog()), "Start");
    let ticks = 0;
    let answered = 0;
    const timer = setInterval(() => {
      ticks += 1;
      void ipc.invoke("cloud_voice_receipts").then(() => { answered += 1; });
    }, 50);
    document.documentElement.dataset.cloudVoiceNative = "cancel";
    const asked = Date.now();
    button("Start", dialog()).click();
    await until(() => !dialog(), "the refusal", 20000);
    clearInterval(timer);
    result.whileNativeQuestion = { ms: Date.now() - asked, ticks, answered };
    assert(result.whileNativeQuestion.ms >= 1900, "The system question did not stay open");
    assert(ticks >= 25 && answered >= 25, `The webview stalled: ${ticks} ticks, ${answered} calls`);
    result.refused = await until(() => text(".cloud-voice [role=alert]"), "refusal message");
    assert((await ipc.invoke("cloud_voice_receipts")).length === 0, "A refused start left a session");
    result.steps.push("webview and IPC ran during the system question; refusal starts nothing");

    // Accepted: the session is opened behind the boundary and, with no keyring
    // and no network here, ends with a fixed message and a receipt.
    await click("Review and start…");
    await until(() => button("Start", dialog()), "Start");
    document.documentElement.dataset.cloudVoiceNative = "start";
    button("Start", dialog()).click();
    await until(() => !dialog(), "the start", 20000);
    result.receipt = (await until(() => {
      const items = document.querySelectorAll(".cloud-receipts li");
      return items.length && items[0].textContent;
    }, "a receipt", 30000));
    result.ended = [...document.querySelectorAll(".cloud-voice [role=alert]")].map((item) => item.textContent);
    const [receipt] = await ipc.invoke("cloud_voice_receipts");
    result.receiptData = receipt;
    assert(receipt.audioSentMs === 0 && receipt.transmission !== "sent", "Audio was sent");
    await until(() => button("Review and start…"), "controls after the session");
    result.steps.push("accepted start ends with a fixed message and a metadata receipt");
    result.pass = true;
  } catch (error) {
    result.error = String(error?.message ?? error);
    result.alerts = [...document.querySelectorAll("[role=alert]")].map((item) => item.textContent);
    result.buttons = [...document.querySelectorAll("button")].map((item) => item.textContent.trim()).slice(0, 40);
  }
  document.documentElement.dataset.cloudVoiceIpcResult = JSON.stringify(result);
})();
