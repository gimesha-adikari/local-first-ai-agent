// The screen watching components as the window renders them. Vite, already the
// app's compiler, loads the TSX; React renders it to markup without a DOM, so
// events are delivered by calling the handlers on the rendered elements.
// Synthetic states only; Tauri calls go to its own mock, which counts them.
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import test, { after, beforeEach } from "node:test";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";
import {
  screenCanSend, screenComposerStatus, screenCopy, screenSendBlock, screenToggleBlock, settleTurn, startTurn,
} from "./screen.ts";

const server = await createServer({
  root: fileURLToPath(new URL("..", import.meta.url)),
  configFile: false,
  appType: "custom",
  logLevel: "error",
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, ws: false, watch: null },
});
after(() => server.close());
const { ScreenToggle, ScreenTurnView, ScreenWatchPanel, useScreenWatch } = await server.ssrLoadModule("/src/ScreenWatch.tsx");
const { default: Composer } = await server.ssrLoadModule("/src/Composer.tsx");

globalThis.window = globalThis;
let calls = [];
beforeEach(() => {
  clearMocks();
  calls = [];
  mockIPC((command) => {
    calls.push(command);
    return new Promise(() => {});
  });
});

const live = (changes = {}, model = { state: "ready" }) => ({
  status: { id: 7, source: "portal_screen", remainingMs: 581_000, phase: { phase: "running" } },
  sourceReady: true,
  sourceReleased: false,
  screen: { lease: 7, model, preload: { totalMs: 3040 } },
  voiceActive: false,
  ...changes,
});
const controller = (status, changes = {}) => ({
  status, pending: null, problem: null, included: false,
  setOpen() {}, setIncluded() {}, control() {}, ...changes,
});
/** Markup with its entities read back, so that text can be compared as written. */
const markup = (element) => renderToStaticMarkup(element)
  .replaceAll("&#x27;", "'").replaceAll("&quot;", "\"").replaceAll("&amp;", "&");
const panel = (status) => markup(createElement(ScreenWatchPanel, {
  screen: controller(status), unavailable: screenToggleBlock({ status, dictated: false }),
}));

/** The first element of a rendered tree that `wanted` accepts. */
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

test("the panel says the model is loading and how long watching lasts", () => {
  const shown = panel(live({}, { state: "loading" }));
  assert.match(shown, /Screen watching on/);
  assert.match(shown, /Loading the screen model… A question sent now waits for it\./);
  assert.match(shown, /9:41 left/);
  assert.match(shown, /Allow 10 more minutes/);
  assert.match(shown, /Stop watching/);
});

test("the panel says the model is waiting for voice", () => {
  const shown = panel(live({ voiceActive: true }, { state: "waiting_for_voice" }));
  assert.match(shown, /Waiting for voice: the screen model loads when the voice turn ends\./);
  assert.match(shown, /9:41 left/);
});

test("the panel says the model is ready", () => {
  assert.match(panel(live()), /Screen model ready \(loaded in 3\.0 s\)/);
});

test("the panel says why the model could not be loaded", () => {
  const shown = panel(live({}, { state: "failed", code: "load_failed", message: "The model isn't installed." }));
  assert.match(shown, /The screen model couldn't load\. The model isn't installed\./);
  assert.match(shown, /Include my screen: The screen model couldn't load\./);
});

test("the panel claims no watching while a screen is being chosen or after it ends", () => {
  const choosing = panel(live({ sourceReady: false }, { state: "awaiting_screen" }));
  assert.match(choosing, /Waiting for your screen choice/);
  assert.doesNotMatch(choosing, /Screen watching on|left<|Screen model ready/);
  const off = panel(null);
  assert.match(off, /Start watching/);
  assert.doesNotMatch(off, /Screen watching on|Stop watching/);
});

test("the panel says that screen questions and answers are not saved", () => {
  for (const status of [null, live(), live({}, { state: "loading" })]) {
    assert.match(panel(status), /Screen questions and answers are not saved\./);
  }
});

/** The toggle's element, the markup of it and what pressing it does. */
function toggle(status) {
  const unavailable = screenToggleBlock({ status, dictated: false });
  const done = [];
  const screen = controller(status, {
    setOpen: (open) => done.push(["open", open]),
    setIncluded: (included) => done.push(["include", included]),
  });
  const element = ScreenToggle({ screen, unavailable });
  element.props.onClick();
  return { element, shown: markup(element), done };
}

for (const [name, status, reason] of [
  ["not watching", null, "Start screen watching to use this."],
  ["a voice turn is active", live({ voiceActive: true }), "Not available during a voice conversation or reply."],
  ["the model failed", live({}, { state: "failed", code: "load_failed", message: "No model." }),
    "The screen model couldn't load. No model."],
]) {
  test(`the toggle is disabled and says why when ${name}`, () => {
    const { element, shown, done } = toggle(status);
    assert.equal(element.props["aria-disabled"], true);
    assert.equal(element.props.title, reason);
    assert.match(shown, /aria-disabled="true"/);
    // Pressing it turns nothing on: it opens the panel, which explains.
    assert.deepEqual(done, [["open", true]]);
  });
}

test("the toggle stays usable while the model loads, since a question waits for it", () => {
  const { element, done } = toggle(live({}, { state: "loading" }));
  assert.equal(element.props["aria-disabled"], false);
  assert.equal(element.props.title, screenCopy.sends);
  assert.deepEqual(done, [["include", true]]);
});

/**
 * The composer with Include my screen on, wired to the screen watch's own ask
 * as the window wires it. Both ways of sending are tried.
 */
function send(extra) {
  const status = live();
  const blocked = screenSendBlock({
    status, dictated: false, research: false, attachments: 0, documents: false, ...extra,
  });
  let screen;
  let tree;
  const noop = () => {};
  function Window() {
    screen = useScreenWatch(true, status);
    tree = Composer({
      inputRef: { current: null }, mode: "chat", onModeChange: noop, agentAvailable: true, agentUnavailable: null,
      draft: "What is the total?", onDraftChange: noop, onStop: noop, inputDisabled: false, showStop: false,
      stopLabel: "Stop", canStop: false, stopping: false, enterToSend: true, models: [], activeModelId: null,
      modelBusy: null, modelLocked: false, onSelectModel: noop, onManageModels: noop, thinkingSupported: false,
      thinking: false, onThinkingChange: noop, savedMaxTokens: null, outputOverride: "", onOutputOverride: noop,
      contextLength: null, onOpenModelSettings: noop, timeout: "300", onTimeoutChange: noop, scopes: [],
      scopeRemaining: () => 0, scopeAction: null, scopeError: null, onGrant: noop, onRevoke: noop,
      onManageAccess: noop, grantDisabled: false, placeholder: "Ask about your screen…",
      status: screenComposerStatus({ asking: false, stopping: false, included: true, busy: false, blocked }),
      canSend: screenCanSend({ idle: true, draft: "What is the total?", blocked, threadOpen: true }),
      onSubmit: () => void screen.ask({ question: "What is the total?", dictation: null, scope: "new", after: 0 }),
    });
    return tree;
  }
  const shown = markup(createElement(Window));
  find(tree, (node) => node.type === "form").props.onSubmit({ preventDefault: noop });
  find(tree, (node) => node.type === "textarea").props.onKeyDown({
    key: "Enter", shiftKey: false, ctrlKey: false, altKey: false, metaKey: false,
    nativeEvent: { isComposing: false }, preventDefault: noop,
  });
  return { shown, blocked };
}

test("an unblocked screen question is sent to the backend once, and the composer says it is not saved", () => {
  const { shown, blocked } = send({});
  assert.equal(blocked, null);
  assert.match(shown, /Screen questions and answers are not saved\./);
  // The second way of sending finds the first question in flight.
  assert.deepEqual(calls, ["screen_ask"]);
});

for (const [name, extra, reason] of [
  ["Search", { research: true }, "A screen question can't use Search. Turn off Search or Include my screen."],
  ["attachments", { attachments: 1 },
    "A screen question can't use attached files. Turn off the attached files or Include my screen."],
  ["documents", { documents: true },
    "A screen question can't use documents. Turn off the documents or Include my screen."],
]) {
  test(`a send with ${name} selected shows why and calls nothing`, () => {
    const { shown } = send(extra);
    assert.ok(shown.includes(reason), shown);
    assert.match(shown, /<button type="submit" class="send-button" disabled=""/);
    assert.deepEqual(calls, []);
  });
}

test("a question needs words, an open thread and an idle window", () => {
  const ready = { idle: true, draft: "Why?", blocked: null, threadOpen: true };
  assert.equal(screenCanSend(ready), true);
  assert.equal(screenCanSend({ ...ready, draft: "  " }), false);
  assert.equal(screenCanSend({ ...ready, idle: false }), false);
  assert.equal(screenCanSend({ ...ready, threadOpen: false }), false);
});

const answered = (answer, frame = "settled") => settleTurn(
  [startTurn({ key: 1, lease: 7, scope: "new", after: 0, question: "What is the total?" })], 1,
  { receipt: { outcome: "answered", refusal: null, frame }, answer, error: null },
).turns[0];
const turn = (value) => markup(createElement(ScreenTurnView, { turn: value, loading: false }));

test("an answer is marked as from the screen", () => {
  const shown = turn(answered({ text: "Forty two", cut: false, imageOnly: false }));
  assert.match(shown, /<li>From your screen<\/li>/);
  assert.match(shown, /Forty two/);
  assert.doesNotMatch(shown, /Cut off|Picture only/);
});

test("a cut answer and a picture-only answer are marked", () => {
  assert.match(turn(answered({ text: "Forty", cut: true, imageOnly: false })),
    /<li>Cut off at the length limit<\/li>/);
  assert.match(turn(answered({ text: "A chart", cut: false, imageOnly: true })),
    /<li>Picture only: the screen's text wasn't used<\/li>/);
});

test("an answer in progress carries no marker, and its text is not read as markup", () => {
  const asking = { ...answered({ text: "x", cut: false, imageOnly: false }), state: "asking", text: "<img src=x> **bold**" };
  const shown = turn(asking);
  assert.doesNotMatch(shown, /From your screen|<img|<strong>/);
  assert.ok(shown.includes("&lt;img src=x&gt; **bold**"), shown);
});
