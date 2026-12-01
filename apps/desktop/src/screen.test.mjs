import assert from "node:assert/strict";
import test from "node:test";
import {
  answerMarkers, appendPiece, keepLease, modelText, placeTurns, remainingText, rescope, screenCopy,
  screenComposerStatus, screenSendBlock, screenToggleBlock, settleTurn, startTurn, watchView,
} from "./screen.ts";

const live = (changes = {}) => ({
  status: { id: 7, source: "portal_screen", remainingMs: 581_000, phase: { phase: "running" } },
  sourceReady: true,
  sourceReleased: false,
  screen: { lease: 7, model: { state: "ready" }, preload: { openMs: 900, loadMs: 2100, totalMs: 3000 }, frames: 4 },
  voiceActive: false,
  ...changes,
});
const closed = (reason) => live({
  status: { id: 7, source: "portal_screen", remainingMs: 0, phase: { phase: "closed", receipt: { reason } } },
  sourceReady: false,
  sourceReleased: true,
});
const typed = { status: live(), dictated: false };
const plain = { dictated: false, research: false, attachments: 0, documents: false };

test("watching is shown only for a running screen share with a source", () => {
  assert.deepEqual(watchView(null), { kind: "off" });
  assert.deepEqual(watchView(live({ status: { ...live().status, source: "synthetic" } })), { kind: "off" });
  assert.deepEqual(watchView(live({ sourceReady: false })), { kind: "choosing", id: 7 });
  assert.deepEqual(watchView(live()), { kind: "watching", id: 7, remainingMs: 581_000 });
  const closing = live({ status: { ...live().status, phase: { phase: "closing", reason: "revoked" } } });
  assert.deepEqual(watchView(closing), { kind: "stopping", id: 7 });
  assert.deepEqual(watchView(closed("revoked")), { kind: "ended", reason: "revoked" });
});

test("a closed share keeps saying it is stopping until the source is released", () => {
  assert.deepEqual(watchView({ ...closed("user_stopped"), sourceReleased: false }), { kind: "stopping", id: 7 });
});

test("the toggle explains why it cannot be used", () => {
  assert.equal(screenToggleBlock(typed), null);
  assert.match(screenToggleBlock({ status: null, dictated: false }), /Start screen watching/);
  assert.match(screenToggleBlock({ status: closed("lease_expired"), dictated: false }), /Start screen watching/);
  assert.match(screenToggleBlock({ status: live({ sourceReady: false }), dictated: false }), /Choose a screen/);
  assert.match(screenToggleBlock({ status: live({ voiceActive: true }), dictated: false }), /voice conversation/);
  assert.match(screenToggleBlock({ status: live(), dictated: true }), /typed/);
  const failed = live();
  failed.screen.model = { state: "failed", code: "load_failed", message: "The model isn't installed." };
  assert.match(screenToggleBlock({ status: failed, dictated: false }), /The model isn't installed\./);
});

test("a question can be asked while the model is still loading", () => {
  const loading = live();
  loading.screen.model = { state: "loading" };
  assert.equal(screenToggleBlock({ status: loading, dictated: false }), null);
});

test("a screen question is not sent with anything it would silently leave out", () => {
  assert.equal(screenSendBlock({ ...typed, ...plain }), null);
  assert.match(screenSendBlock({ ...typed, ...plain, research: true }), /Search/);
  assert.match(screenSendBlock({ ...typed, ...plain, attachments: 1 }), /attached files/);
  assert.match(screenSendBlock({ ...typed, ...plain, documents: true }), /documents/);
});

test("losing the watch blocks the send instead of sending ordinary Chat", () => {
  const blocked = screenSendBlock({ ...plain, status: closed("revoked") });
  assert.match(blocked, /Turn off Include my screen/);
});

test("model state and remaining time are said in words", () => {
  assert.match(modelText({ state: "loading" }, null), /Loading the screen model/);
  assert.equal(modelText({ state: "ready" }, { totalMs: 3040 }), "Screen model ready (loaded in 3.0 s)");
  assert.equal(modelText({ state: "ready" }, null), "Screen model ready");
  assert.equal(modelText({ state: "awaiting_screen" }, null), "The screen model loads once your screen is shared.");
  assert.equal(modelText({ state: "waiting_for_voice" }, null),
    "Waiting for voice: the screen model loads when the voice turn ends.");
  assert.match(modelText({ state: "failed", code: "load_failed", message: "No model." }, null), /No model\./);
  assert.equal(remainingText(581_000), "9:41 left");
  assert.equal(remainingText(999), "0:01 left");
  assert.equal(remainingText(0), "0:00 left");
});

test("the copy states the limits and what is sent", () => {
  const text = Object.values(screenCopy).join(" ");
  for (const phrase of [
    /typed question/, /one current picture/, /on this computer/, /not the selected chat provider/,
    /Screen questions and answers are not saved\./, /Exact on-screen text is reliable/, /highlights, counts and layout on dense screens are best-effort/i,
    /10 minutes/, /Only you can renew/, /Fullscreen apps can hide/, /microphone and camera are not part of this/i,
  ]) assert.match(text, phrase);
});

test("the composer says a screen question is not saved", () => {
  const idle = { asking: false, stopping: false, included: true, busy: false, blocked: null };
  assert.equal(screenComposerStatus(idle),
    "Your question and the current screen go to the local screen model. Screen questions and answers are not saved.");
  assert.equal(screenComposerStatus({ ...idle, blocked: "No." }), "No.");
  assert.match(screenComposerStatus({ ...idle, asking: true }), /Answering a screen question/);
  assert.equal(screenComposerStatus({ ...idle, asking: true, stopping: true }), "Stopping…");
  // Otherwise the composer has other things to say.
  assert.equal(screenComposerStatus({ ...idle, included: false }), null);
  assert.equal(screenComposerStatus({ ...idle, busy: true }), null);
});

const ask = (key = 1, changes = {}) =>
  startTurn({ key, lease: 7, scope: "chat:3", after: 2, question: "What is the total?", ...changes });
const receipt = (changes = {}) => ({ outcome: "answered", refusal: null, frame: "settled", ...changes });

test("pieces build the answer of their own question only", () => {
  const turns = [ask(1), ask(2)];
  const next = appendPiece(appendPiece(turns, 2, "Forty "), 2, "two");
  assert.equal(next[1].text, "Forty two");
  assert.equal(next[0].text, "");
});

test("a late piece cannot change a finished answer", () => {
  const settled = settleTurn([ask()], 1, {
    receipt: receipt(), answer: { text: "Forty two", cut: false, imageOnly: false }, error: null,
  });
  assert.equal(appendPiece(settled.turns, 1, "two")[0].text, "Forty two");
});

test("the finished answer replaces the streamed text and carries its markers", () => {
  const turns = appendPiece([ask()], 1, "Fort");
  const settled = settleTurn(turns, 1, {
    receipt: receipt({ frame: "changing" }), answer: { text: "Forty two", cut: true, imageOnly: true }, error: null,
  });
  assert.equal(settled.refusal, null);
  assert.equal(settled.turns[0].text, "Forty two");
  assert.equal(settled.turns[0].state, "answered");
  assert.deepEqual(answerMarkers(settled.turns[0]), [
    "From your screen", "Cut off at the length limit", "Picture only: the screen's text wasn't used",
    "The screen was still changing",
  ]);
});

test("an unfinished question carries no from-your-screen marker", () => {
  assert.deepEqual(answerMarkers(ask()), []);
});

test("a refusal leaves no turn and is reported", () => {
  const settled = settleTurn([ask()], 1, {
    receipt: receipt({ outcome: "refused", refusal: "voice_active", frame: null }),
    answer: null, error: { code: "busy", message: "A voice reply is in progress." },
  });
  assert.deepEqual(settled.turns, []);
  assert.equal(settled.refusal, "A voice reply is in progress.");
});

test("a question stopped by a voice turn says so and to ask again", () => {
  const message = "Stopped because a voice turn started. Ask again when it ends.";
  const stopped = settleTurn(appendPiece([ask()], 1, "Part"), 1, {
    receipt: receipt({ outcome: "cancelled", cancelReason: "voice_started" }),
    answer: null, error: { code: "cancelled", message },
  });
  assert.equal(stopped.turns[0].note, message);
  assert.equal(stopped.turns[0].state, "failed");
  assert.equal(stopped.refusal, null);
});

test("failures and stops stay visible without a screen marker", () => {
  const failed = settleTurn([ask()], 1, {
    receipt: receipt({ outcome: "timed_out" }), answer: null, error: { code: "timed_out", message: "No picture arrived." },
  });
  assert.equal(failed.turns[0].state, "failed");
  assert.equal(failed.turns[0].note, "No picture arrived.");
  assert.deepEqual(answerMarkers(failed.turns[0]), []);
  const stopped = settleTurn(appendPiece([ask()], 1, "Part"), 1, {
    receipt: receipt({ outcome: "cancelled" }), answer: null, error: { code: "cancelled", message: "Cancelled." },
  });
  assert.equal(stopped.turns[0].note, "Stopped. The answer is incomplete.");
});

test("answers are cleared when their watch ends", () => {
  const turns = [ask(1), ask(2, { lease: 8 })];
  assert.deepEqual(keepLease(turns, 8).map((turn) => turn.key), [2]);
  assert.deepEqual(keepLease(turns, null), []);
  assert.equal(keepLease(turns.slice(1), 8).length, 1);
  const same = turns.slice(1);
  assert.equal(keepLease(same, 8), same);
});

test("answers follow a new thread into its saved conversation", () => {
  const turns = [ask(1, { scope: "new:0", after: 0 }), ask(2)];
  const moved = rescope(turns, "new:0", "chat:9");
  assert.deepEqual(moved.map((turn) => turn.scope), ["chat:9", "chat:3"]);
});

test("answers sit after the saved turn they followed, in their own thread", () => {
  const turns = [ask(1, { after: 1 }), ask(2), ask(3, { scope: "chat:4" }), ask(4, { after: 9 })];
  const placed = placeTurns(turns, "chat:3", 2);
  assert.deepEqual(placed.map((slot) => slot.map((turn) => turn.key)), [[], [1], [2, 4]]);
});
