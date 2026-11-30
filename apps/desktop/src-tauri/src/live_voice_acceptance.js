// Disposable native desktop acceptance with no model or media downloads.
void (async () => {
  const { invoke } = window.__TAURI_INTERNALS__;
  const data = document.documentElement.dataset;
  const result = { pass: false };
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const panel = () => document.querySelector(".live-voice");
  const state = () => window.liveVoiceState;
  function assert(ok, message) { if (!ok) throw new Error(message); }
  async function until(read, message, timeout = 18_000) {
    const end = performance.now() + timeout;
    while (performance.now() < end) {
      const value = read();
      if (value) return value;
      await sleep(25);
    }
    throw new Error(message + " (" + (state()?.phase ?? "no session") + ")");
  }
  async function click(label, root = document) {
    const button = await until(() => [...root.querySelectorAll("button")].find((item) =>
      item.textContent.trim() === label && item.getClientRects().length && !item.disabled),
      "Missing control " + label);
    button.click();
  }
  const play = (action) => { data.liveVoiceNative = action; };
  async function native(action) {
    play(action);
    await until(() => data.liveVoiceAck === action, "Native action did not finish: " + action);
  }
  const chat = (id) => invoke("get_conversation", { id });
  const status = (phase) => state()?.phase === phase;
  // The voice token cap often ends decoding before the interrupt arrives, so
  // cancellation is required only when the interrupt found decoding active.
  function assertDecodeEnded(metrics, reason, message) {
    const active = metrics.decodeActiveAtInterrupt;
    assert(typeof active === "boolean", "The interrupt did not record the decode state");
    assert(active ? reason === "cancelled" : reason === "token_limit" || reason === "end_of_generation",
      message + " (" + (active ? "active" : "already ended") + ", " + reason + ")");
  }
  async function start(mode) {
    const selects = await until(() => {
      const fields = panel().querySelectorAll("select");
      return fields.length === 2 && fields;
    }, "Voice setup did not return after stopping");
    const mic = [...selects[0].options].find((item) => item.text === "LiveVoiceFixtureMic");
    assert(mic, "The synthetic microphone was not offered");
    for (const [select, value] of [[selects[0], mic.value], [selects[1], mode]]) {
      select.value = value;
      select.dispatchEvent(new Event("change", { bubbles: true }));
    }
    await click("Start", panel());
    await until(() => status("listening") && panel().textContent.includes("Microphone on"),
      "The microphone did not start after native approval");
  }

  try {
    const { id } = window.liveVoiceFixture;
    await click("Synthetic voice fixture");
    await click("Voice conversation");
    await click("Start", panel());
    await until(() => panel().querySelector('[role="alert"]')?.textContent.includes("Install Kokoro"),
      "Missing Kokoro did not fail visibly");
    await native("assets");
    await start("speakers");
    await invoke("create_conversation");
    play("speaker-1");
    await until(() => status("thinking"), "Synthetic speech did not reach the turn pipeline");
    const busy = await invoke("create_conversation").then(() => false, (error) => error.code === "busy");
    assert(busy, "Ordinary Chat did not see Busy during voice inference");
    await until(() => status("speaking"), "The model answer never reached native playback");
    assert(!state().listening, "Speakers mode listened during playback");
    assert(/capital of france/i.test(panel().querySelector(".live-voice-turn p")?.textContent),
      "The live transcript did not match the synthetic speech");
    assert(panel().querySelectorAll(".live-voice-turn p").length === 2, "The streamed answer did not appear");
    await until(() => state()?.settled === 1, "The first voice turn did not settle");
    result.completed = state().metrics;
    const completed = (await chat(id)).messages.at(-1);
    assert(completed.state === "complete" && /paris/i.test(completed.content), "The completed answer was not saved");
    await native("long-reply");
    play("speaker-2");
    await until(() => status("speaking"), "The second speaker reply did not play");
    play("speaker-noise");
    await sleep(360);
    assert(status("speaking") && !state().listening, "Speakers mode listened to injected speech");
    await click("Interrupt", panel());
    await until(() => state()?.settled === 2, "The explicit interrupt did not settle");
    result.speakers = state().metrics;
    const stopped = (await chat(id)).messages.at(-1);
    assert(stopped.state === "interrupted" && stopped.content.trim(), "The partial speaker answer was not saved");
    result.speakersDecodeReason = stopped.stats?.reason ?? null;
    assertDecodeEnded(result.speakers, result.speakersDecodeReason,
      "The speakers interrupt did not cancel active decoding");
    await click("Stop", panel());
    await until(() => status("stopped") && state().receipt?.interruptions === 1, "The speakers receipt did not close");
    assert(state().receipt.transmittedGroups === 0 && state().receipt.turns === 2, "Incorrect speakers receipt");

    await start("headphones");
    play("headphone-1");
    await until(() => status("speaking"), "The headphone reply did not play");
    assert(state().listening, "Headphones mode did not admit microphone input while speaking");
    await sleep(300);
    play("barge");
    await until(() => state()?.metrics.interruptMs, "Injected speech did not interrupt headphones playback");
    result.headphones = state().metrics;
    await until(() => state()?.settled >= 1, "The barge-in did not settle the prior reply");
    const saved = (await chat(id)).messages;
    assert(saved[5]?.state === "interrupted" && saved[5]?.content.trim(), "The partial headphone answer was not saved");
    result.headphonesDecodeReason = saved[5]?.stats?.reason ?? null;
    assertDecodeEnded(result.headphones, result.headphonesDecodeReason,
      "The headphone interruption did not cancel active decoding");
    await until(() => state()?.metrics.endpointMs !== result.headphones.endpointMs
      && state()?.metrics.firstTokenMs, "The barge-in utterance did not become a follow-up turn", 25_000);
    const followUp = (await chat(id)).messages[6];
    assert(/capital of australia/i.test(followUp?.content), "The retained barge-in speech was not transcribed");
    await native("revoke");
    await until(() => status("stopped") && state().receipt?.stopReason === "revoked", "Revocation did not stop voice");
    result.revocation = state().receipt.revocation ?? null;
    assert(result.revocation === "indicator_unavailable", "Another check revoked voice: " + result.revocation);
    await sleep(450);
    assert(status("stopped") && !panel().textContent.includes("Microphone on"), "Revoked microphone resumed");
    assert(state().receipt.onDevice && state().receipt.transmittedGroups === 0, "Incorrect headphones receipt");
    result.pass = true;
  } catch (error) {
    result.error = String(error);
  } finally {
    data.liveVoiceResult = JSON.stringify(result);
  }
})();
