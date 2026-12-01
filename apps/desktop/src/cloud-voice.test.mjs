// Cloud voice as the window renders it. Vite loads the TSX and React renders it
// to markup without a DOM, so events are delivered by calling the handlers on
// the elements. Synthetic settings, sessions and receipts only; Tauri calls go
// to its own mock, which records them. No server, key or audio is involved.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import test, { after, beforeEach } from "node:test";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createServer } from "vite";
import {
  approveAndStart, configFrom, draftFrom, indicatorText, keyActions, timeLeft,
} from "./cloud-voice.ts";
import { screenSendBlock, screenToggleBlock } from "./screen.ts";

const server = await createServer({
  root: fileURLToPath(new URL("..", import.meta.url)),
  configFile: false,
  appType: "custom",
  logLevel: "error",
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, ws: false, watch: null },
});
after(() => server.close());
const {
  CloudGrantDialog, CloudKeySection, CloudReceipts, CloudSessionView, CloudSettingsForm, CloudStartControls,
} = await server.ssrLoadModule("/src/CloudVoice.tsx");
const { default: LiveVoice } = await server.ssrLoadModule("/src/LiveVoice.tsx");

globalThis.window = globalThis;
let calls = [];
let answer = () => new Promise(() => {});
beforeEach(() => {
  clearMocks();
  calls = [];
  answer = () => new Promise(() => {});
  mockIPC((command, args) => {
    calls.push([command, args]);
    return answer(command, args);
  });
});

/** Markup with its entities read back, so that text can be compared as written. */
const markup = (element) => renderToStaticMarkup(element)
  .replaceAll("&#x27;", "'").replaceAll("&quot;", "\"").replaceAll("&amp;", "&");

/** Every element of a rendered tree that `wanted` accepts. */
function all(node, wanted, found = []) {
  if (Array.isArray(node)) {
    for (const child of node) all(child, wanted, found);
  } else if (node && typeof node === "object") {
    if (wanted(node)) found.push(node);
    all(node.props?.children, wanted, found);
  }
  return found;
}
const text = (node) => Array.isArray(node) ? node.map(text).join("")
  : typeof node === "string" || typeof node === "number" ? String(node)
    : node && typeof node === "object" ? text(node.props?.children) : "";
const buttons = (tree) => all(tree, (node) => node.type === "button");
const button = (tree, label) => buttons(tree).find((node) => text(node) === label);

const settings = {
  url: "wss://voice.example.test/v1/realtime", model: "synthetic-realtime-1",
  retention: "provider_policy", mode: "headphones", capSeconds: 900,
};
const disclosure = {
  destination: "wss://voice.example.test/v1/realtime",
  host: "voice.example.test",
  model: "synthetic-realtime-1",
  data: "Raw microphone audio, which may include other people's voices",
  retentionNotice: "Synthetic notice: you declared the retention and this app cannot check it.",
  capSeconds: 600,
  maxTotalSeconds: 3600,
  idleSeconds: 120,
};
const view = (changes = {}) => ({
  id: 4, processing: "cloud", phase: "listening", sending: true, paused: false, connected: true,
  remainingMs: 581_000, host: "voice.example.test", model: "synthetic-realtime-1",
  reply: null, notice: null, receipt: null, ...changes,
});
const receipt = (changes = {}) => ({
  id: 4, destinationHost: "voice.example.test", model: "synthetic-realtime-1", startReason: "user_gesture",
  stopReason: "user_stopped", error: null, durationMs: 62_000, connected: true, transmission: "sent",
  messagesSent: 40, bytesSent: 51_200, messagesReceived: 12, bytesReceived: 2048, audioSentMs: 8000,
  audioReceivedMs: 3000, audioUnplayedMs: 500, turns: 2, interruptions: 1, inputGaps: 0, unknownEvents: 0,
  renewals: 1, labels: [], authorization: [], localRetention: "memory_only",
  providerRetention: "provider_policy", retentionNotice: "Synthetic notice.", ...changes,
});

const form = (changes = {}) => ({
  enabled: false, draft: draftFrom(null), saving: false, problem: null, saved: false,
  onEnabled() {}, onDraft() {}, onSave() {}, ...changes,
});

test("cloud voice is off at first and says it sends microphone audio to the chosen server", () => {
  const shown = markup(createElement(CloudSettingsForm, form()));
  assert.match(shown, /role="switch" aria-checked="false"/);
  assert.match(shown, /sends your microphone audio, which may include other people's voices, to the server you choose/);
  assert.match(shown, /Optional and off unless you turn it on/);
  assert.match(shown, /This app can't check what you declare/);
  assert.doesNotMatch(shown, /[$€£]|price|per minute|per hour/i);
});

test("a new configuration lasts ten minutes and declares nothing by itself", () => {
  assert.deepEqual(draftFrom(null), { url: "", model: "", retention: "", mode: "speakers", minutes: "10" });
  assert.deepEqual(draftFrom(settings), {
    url: settings.url, model: settings.model, retention: "provider_policy", mode: "headphones", minutes: "15",
  });
});

test("what is saved is left to the engine to judge", () => {
  // Nothing typed and switched off: nothing is kept.
  assert.deepEqual(configFrom(false, draftFrom(null)), { enabled: false, settings: null });
  // An undeclared retention and an unusable length reach the engine as such,
  // so that its own messages say what is wrong.
  const draft = { ...draftFrom(settings), retention: "" };
  assert.equal(configFrom(true, draft).settings.retention, "unknown");
  for (const minutes of ["", "0", "1.5", "-3", "ten", "1e9"]) {
    assert.equal(configFrom(true, { ...draftFrom(settings), minutes }).settings.capSeconds, 0, minutes);
  }
  assert.equal(configFrom(true, { ...draftFrom(settings), minutes: "31" }).settings.capSeconds, 1860);
  assert.equal(configFrom(true, { ...draftFrom(settings), url: `  ${settings.url} ` }).settings.url, settings.url);
  assert.deepEqual(configFrom(true, draftFrom(settings)), { enabled: true, settings });
});

for (const message of [
  "Only an encrypted wss:// address can be used.",
  "Declare what the server keeps before using it.",
  "Choose a session length of up to 30 minutes.",
]) {
  test(`the engine's message is shown as written: ${message}`, () => {
    const shown = markup(createElement(CloudSettingsForm, form({ problem: message })));
    assert.ok(shown.includes(`role="alert">${message}<`), shown);
  });
}

const key = (changes = {}) => ({
  host: "voice.example.test", present: false, busy: false, changed: false, problem: null,
  onAdd() {}, onDelete() {}, ...changes,
});

test("the window never has a place to type or show the key", () => {
  for (const props of [key(), key({ present: true }), key({ present: null }), key({ host: null })]) {
    const shown = markup(createElement(CloudKeySection, props));
    assert.doesNotMatch(shown, /<input|<textarea|type="password"/);
    assert.match(shown, /never shown in this window/);
  }
  const source = readFileSync(new URL("./CloudVoice.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(source, /type="password"|localStorage|sessionStorage|console\./);
});

test("the key is reported only as saved or not saved", () => {
  const absent = markup(createElement(CloudKeySection, key()));
  assert.match(absent, /No key is saved for voice\.example\.test/);
  assert.match(absent, />Add key…</);
  assert.doesNotMatch(absent, />Delete key</);
  const present = markup(createElement(CloudKeySection, key({ present: true })));
  assert.match(present, /A key is saved in your keyring for voice\.example\.test/);
  assert.match(present, />Replace key…</);
  assert.match(present, />Delete key</);
  assert.match(markup(createElement(CloudKeySection, key({ host: null }))), /Save the server address first/);
  const changed = CloudKeySection(key({ present: true, changed: true }));
  assert.equal(button(changed, "Replace key…").props.disabled, true);
});

test("key actions send only the server address and receive no key", async () => {
  answer = (command) => command === "cloud_voice_key_status" ? { present: true } : null;
  const actions = keyActions(settings.url);
  assert.equal(await actions.present(), true);
  await actions.add();
  await actions.remove();
  assert.deepEqual(calls, [
    ["cloud_voice_key_status", { url: settings.url }],
    ["cloud_voice_key_enter", { url: settings.url }],
    ["cloud_voice_key_delete", { url: settings.url }],
  ]);
});

const grant = (changes = {}) => ({
  disclosure, pending: false, onStart() {}, onCancel() {}, ...changes,
});

test("the grant dialog shows the engine's disclosure as written", () => {
  const shown = markup(createElement(CloudGrantDialog, grant()));
  for (const part of [disclosure.destination, disclosure.model, disclosure.data, disclosure.retentionNotice]) {
    assert.ok(shown.includes(part), part);
  }
  assert.match(shown, /Ends after 10 minutes, or after 2 minutes without speech\. Only you can renew it, up to 60 minutes in all\./);
  assert.match(shown, /A system confirmation follows/);
});

test("Start is the only way forward from the grant dialog", () => {
  const done = [];
  const props = grant({ onStart: () => done.push("start"), onCancel: () => done.push("cancel") });
  const tree = CloudGrantDialog(props);
  assert.deepEqual(buttons(tree).map(text), ["Cancel", "Start"]);
  // Closing the dialog (its close button and Escape) cancels.
  tree.props.onClose();
  button(tree, "Cancel").props.onClick();
  assert.deepEqual(done, ["cancel", "cancel"]);
  button(tree, "Start").props.onClick();
  assert.deepEqual(done, ["cancel", "cancel", "start"]);
  // No form submits it, so no key press elsewhere starts it.
  assert.equal(all(tree, (node) => node.type === "form").length, 0);
  assert.equal(button(tree, "Start").props.type, "button");
  const waiting = CloudGrantDialog(grant({ pending: true }));
  assert.equal(button(waiting, "Waiting for confirmation…").props.disabled, true);
});

test("a session starts only through the native approval of that proposal", async () => {
  answer = (command) => command === "cloud_voice_approve" ? 12 : command === "cloud_voice_start" ? 31 : null;
  assert.equal(await approveAndStart(12, { graph: 5, device: "77" }), 31);
  assert.deepEqual(calls, [
    ["cloud_voice_approve", { id: 12 }],
    ["cloud_voice_start", { request: { grant: 12, graph: 5, device: "77" } }],
  ]);
  calls = [];
  answer = (command) => {
    if (command === "cloud_voice_approve") throw "The cloud voice session was not approved.";
    return null;
  };
  await assert.rejects(approveAndStart(13, { graph: 5, device: "77" }));
  assert.deepEqual(calls.map(([command]) => command), ["cloud_voice_approve"]);
});

test("a panel closed while the confirmation was open starts nothing", async () => {
  answer = (command) => command === "cloud_voice_approve" ? 14 : null;
  assert.equal(await approveAndStart(14, { graph: 5, device: "77" }, () => false), null);
  assert.deepEqual(calls, [
    ["cloud_voice_approve", { id: 14 }],
    ["cloud_voice_discard", { id: 14 }],
  ]);
});

const session = (changes = {}, props = {}) => ({
  view: view(changes), indicator: null, pending: null,
  onInterrupt() {}, onRenew() {}, onStop() {}, ...props,
});

test("the cloud indicator says it is cloud voice and where the audio goes", () => {
  assert.equal(indicatorText(null), "Cloud voice · connecting");
  assert.equal(indicatorText(view({ connected: false, sending: false })), "Cloud voice · connecting");
  assert.equal(indicatorText(view()), "Cloud voice · sending audio to voice.example.test");
  assert.equal(indicatorText(view({ sending: false })), "Cloud voice · not sending now");
  assert.equal(indicatorText(view({ paused: true, sending: false })), "Cloud voice · microphone paused");
  const shown = markup(createElement(CloudSessionView, session()));
  assert.match(shown, /class="cloud-indicator" role="status"/);
  // It must not be mistakable for the local voice indicator.
  assert.doesNotMatch(shown, /caption-marked|Microphone on|On device/);
  const css = readFileSync(new URL("./styles.css", import.meta.url), "utf8");
  assert.match(css, /\.cloud-indicator \{/);
});

test("a running session shows its time, its controls and the reply it will not save", () => {
  assert.equal(timeLeft(581_000), "9:41 left");
  assert.equal(timeLeft(0), "0:00 left");
  const shown = markup(createElement(CloudSessionView, session({
    phase: "speaking", reply: { text: "Synthetic reply.", interrupted: false },
  })));
  assert.match(shown, /9:41 left/);
  assert.match(shown, /Speaking/);
  assert.match(shown, /Synthetic reply\./);
  assert.match(shown, /Not saved/);
  for (const label of ["Interrupt", "Renew", "Stop"]) assert.ok(shown.includes(`>${label}</button>`), label);
});

test("the controls follow the session's state", () => {
  const disabled = (props) => Object.fromEntries(buttons(CloudSessionView(props)).map((node) => [text(node), node.props.disabled]));
  assert.deepEqual(disabled(session({ phase: "listening" })), { Interrupt: true, Renew: false, Stop: false });
  for (const phase of ["thinking", "speaking"]) {
    assert.equal(disabled(session({ phase })).Interrupt, false, phase);
  }
  assert.deepEqual(disabled(session({ connected: false, phase: "connecting" })), { Interrupt: true, Renew: true, Stop: false });
  assert.deepEqual(disabled(session({ paused: true }, { pending: "renew" })), { Interrupt: true, Renew: true, Stop: false });
  assert.deepEqual(disabled(session({}, { pending: "stop" })), { Interrupt: true, Renew: true, Stop: true });
  const done = [];
  const tree = CloudSessionView(session({ phase: "speaking" }, {
    onInterrupt: () => done.push("interrupt"), onRenew: () => done.push("renew"), onStop: () => done.push("stop"),
  }));
  for (const label of ["Interrupt", "Renew", "Stop"]) button(tree, label).props.onClick();
  assert.deepEqual(done, ["interrupt", "renew", "stop"]);
});

const start = (changes = {}) => ({
  setup: { graph: 5, devices: [{ id: "77", name: "Synthetic microphone" }] }, device: "77", loading: false,
  pending: false, settings, onDevice() {}, onRefresh() {}, onReview() {}, ...changes,
});

test("before a session the panel offers a review, never an immediate start", () => {
  const tree = CloudStartControls(start());
  assert.deepEqual(buttons(tree).map(text), ["Review and start…"]);
  const shown = markup(createElement(CloudStartControls, start()));
  assert.match(shown, /Sends microphone audio to voice\.example\.test/);
  assert.match(shown, /Headphones/);
  assert.match(shown, /Synthetic microphone/);
  assert.equal(button(CloudStartControls(start({ settings: null })), "Review and start…").props.disabled, true);
  assert.equal(button(CloudStartControls(start({ device: "" })), "Review and start…").props.disabled, true);
  assert.equal(calls.length, 0);
});

test("local voice says why it can't start during a cloud session", () => {
  const reason = "A cloud voice session is using the microphone. Stop it first.";
  const shown = markup(createElement(LiveVoice, {
    conversationId: null, onSettled() {}, onOpen() {}, blocked: reason,
  }));
  assert.ok(shown.includes(reason));
  assert.match(shown, /<button[^>]*disabled=""[^>]*>Start<\/button>/);
  const free = markup(createElement(LiveVoice, { conversationId: null, onSettled() {}, onOpen() {} }));
  assert.ok(!free.includes(reason));
});

test("a screen question says why it can't be asked during a cloud session", () => {
  const status = {
    status: { id: 7, source: "portal_screen", remainingMs: 581_000, phase: { phase: "running" } },
    sourceReady: true, sourceReleased: false,
    screen: { lease: 7, model: { state: "ready" }, preload: null }, voiceActive: true,
  };
  const reason = "Not available during a cloud voice session.";
  assert.equal(screenToggleBlock({ status, dictated: false, cloud: true }), reason);
  assert.match(screenSendBlock({
    status, dictated: false, cloud: true, research: false, attachments: 0, documents: false,
  }), /^Not available during a cloud voice session\./);
  assert.equal(screenToggleBlock({ status, dictated: false }), "Not available during a voice conversation or reply.");
});

test("the history lists what each session sent and received, and nothing said", () => {
  const shown = markup(createElement(CloudReceipts, { receipts: [
    receipt(),
    receipt({ id: 5, stopReason: "error", error: "missing_key", connected: false, transmission: "unsent",
      audioSentMs: 0, bytesSent: 0 }),
  ] }));
  assert.match(shown, /Cloud voice history \(2\)/);
  assert.match(shown, /voice\.example\.test · synthetic-realtime-1/);
  assert.match(shown, /user stopped · 1:02/);
  assert.match(shown, /8 s of audio sent \(50 KiB\) · 3 s received/);
  assert.match(shown, /error: missing key/);
  assert.match(shown, /Nothing left this computer/);
  assert.match(shown, /Kept until the app closes\. No audio or text is stored\./);
  assert.equal(markup(createElement(CloudReceipts, { receipts: [] })), "");
});
