// Include my screen in a local voice conversation, as the window renders it.
// Vite loads the TSX and React renders it to markup without a DOM, so events
// are delivered by calling the handlers on the elements. Synthetic states only.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import test, { after } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";
import { screenToggleBlock, voiceScreenBlock } from "./screen.ts";

const server = await createServer({
  root: fileURLToPath(new URL("..", import.meta.url)),
  configFile: false,
  appType: "custom",
  logLevel: "error",
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, ws: false, watch: null },
});
after(() => server.close());
const { default: LiveVoice, VoiceScreen } = await server.ssrLoadModule("/src/LiveVoice.tsx");

const live = (changes = {}, model = { state: "ready" }) => ({
  status: { id: 7, source: "portal_screen", remainingMs: 581_000, phase: { phase: "running" } },
  sourceReady: true,
  sourceReleased: false,
  screen: { lease: 7, model, preload: { totalMs: 3040 } },
  // The conversation asking is itself voice.
  voiceActive: true,
  ...changes,
});
const view = (changes = {}) => ({
  includeScreen: false, turnIncludesScreen: false, screenTurns: [], screenNotice: null, ...changes,
});
const turn = (changes = {}) => ({
  key: 1, question: "Which port is open?", text: "Port 5817.", state: "answered",
  cut: false, imageOnly: false, changing: false, note: null, ...changes,
});
const markup = (element) => renderToStaticMarkup(element)
  .replaceAll("&#x27;", "'").replaceAll("&quot;", "\"").replaceAll("&amp;", "&");
const shown = (status, changes) => markup(createElement(VoiceScreen, {
  status, view: view(changes), onInclude() {},
}));

function find(node, wanted) {
  if (Array.isArray(node)) {
    for (const child of node) {
      const found = find(child, wanted);
      if (found) return found;
    }
    return null;
  }
  if (!node || typeof node !== "object") return null;
  return wanted(node) ? node : find(node.props?.children, wanted);
}
/** The switch itself, as an element with its handler. */
function pressable(status, changes) {
  const asked = [];
  const tree = VoiceScreen({ status, view: view(changes), onInclude: (include) => asked.push(include) });
  return { input: find(tree, (node) => node.type === "input"), asked };
}

const failed = { state: "failed", code: "load_failed", message: "The model isn't installed." };
const reasons = [
  ["not watching", null, "Start screen watching to use this."],
  ["choosing a screen", live({ sourceReady: false }, { state: "awaiting_screen" }), "Choose a screen to share first."],
  ["watching ended", live({ status: { id: 7, source: "portal_screen", remainingMs: 0,
    phase: { phase: "closed", receipt: { reason: "revoked" } } }, sourceReleased: true }), "Start screen watching to use this."],
  ["the model failed", live({}, failed), "The screen model couldn't load. The model isn't installed."],
  ["the model is gone", live({}, { state: "ended" }), "Start screen watching to use this."],
];

for (const [name, status, reason] of reasons) {
  test(`the switch is disabled and says why when ${name}`, () => {
    assert.equal(voiceScreenBlock(status), reason);
    const { input } = pressable(status);
    assert.equal(input.props.disabled, true);
    assert.equal(input.props.checked, false);
    assert.ok(shown(status).includes(reason));
  });

  test(`a switch left on can be turned off when ${name}, and says why`, () => {
    const { input, asked } = pressable(status, { includeScreen: true });
    assert.equal(input.props.disabled, false);
    assert.equal(input.props.checked, true);
    input.props.onChange({ target: { checked: false } });
    assert.deepEqual(asked, [false]);
    const text = shown(status, { includeScreen: true });
    assert.ok(text.includes(reason));
    // Such a turn is refused, never turned into ordinary Chat.
    assert.match(text, /Turn off Include my screen to talk to the chat model\./);
    assert.doesNotMatch(text, /answered from your screen/);
  });
}

for (const state of ["ready", "loading", "waiting_for_voice", "awaiting_screen"]) {
  test(`while watching, the switch is off and usable with a model that is ${state}`, () => {
    const status = live({}, { state });
    assert.equal(voiceScreenBlock(status), null);
    const { input, asked } = pressable(status);
    assert.equal(input.props.disabled, false);
    assert.equal(input.props.checked, false);
    input.props.onChange({ target: { checked: true } });
    assert.deepEqual(asked, [true]);
  });
}

test("voice being active blocks the Chat toggle but not the voice switch", () => {
  assert.equal(voiceScreenBlock(live()), null);
  assert.equal(screenToggleBlock({ status: live(), dictated: false }),
    "Not available during a voice conversation or reply.");
});

test("the panel says that screen questions and answers are not saved", () => {
  for (const changes of [{}, { includeScreen: true }, { screenTurns: [turn()] }]) {
    assert.match(shown(live(), changes), /Screen questions and answers are not saved\./);
  }
});

test("the panel says plainly when turns and the turn in hand include the screen", () => {
  assert.doesNotMatch(shown(live()), /answered from your screen|includes your screen/);
  assert.match(shown(live(), { includeScreen: true }), /Your spoken questions are answered from your screen\./);
  assert.match(shown(live(), { includeScreen: true, turnIncludesScreen: true }), /This turn includes your screen\./);
  // Turned off during a screen turn, that turn still includes it.
  assert.match(shown(live(), { turnIncludesScreen: true }), /This turn includes your screen\./);
});

test("screen turns show their question, answer and markers as plain text", () => {
  const text = shown(live(), {
    screenTurns: [
      turn({ cut: true, changing: true, text: "<b>5817</b> and" }),
      turn({ key: 2, question: "What is the total?", text: "", state: "asking" }),
      turn({ key: 3, text: "Po", state: "failed", note: "Stopped. The answer is incomplete." }),
    ],
  });
  assert.match(text, /Which port is open\?/);
  assert.match(text, /From your screen/);
  assert.match(text, /Cut off at the length limit/);
  assert.match(text, /The screen was still changing/);
  assert.match(text, /&lt;b&gt;5817&lt;\/b&gt; and/);
  assert.match(text, /Looking at your screen…/);
  assert.match(text, /Stopped\. The answer is incomplete\./);
});

test("an answer awaited while the model loads says so", () => {
  const text = shown(live({}, { state: "loading" }), { screenTurns: [turn({ text: "", state: "asking" })] });
  assert.match(text, /Waiting for the screen model to load…/);
});

test("a question that asked nothing is explained", () => {
  assert.match(shown(live(), { includeScreen: true,
    screenNotice: "Your question wasn't understood, so your screen wasn't looked at." }),
  /Your question wasn't understood, so your screen wasn't looked at\./);
});

test("there is no switch before a conversation starts", () => {
  const text = markup(createElement(LiveVoice, {
    conversationId: null, onSettled() {}, onOpen() {}, screen: live({ voiceActive: false }),
  }));
  assert.doesNotMatch(text, /Include my screen/);
});

test("cloud voice has no way to include the screen", () => {
  for (const file of ["CloudVoice.tsx", "cloud-voice.ts"]) {
    const source = readFileSync(new URL(file, import.meta.url), "utf8");
    assert.doesNotMatch(source, /Include my screen|include_screen|VoiceScreen|voice_conversation_control/);
  }
});
