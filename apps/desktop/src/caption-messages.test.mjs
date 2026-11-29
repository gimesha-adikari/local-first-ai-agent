import assert from "node:assert/strict";
import test from "node:test";
import { captionMessages } from "./caption-messages.ts";

test("caption setup gives a focus hint only when the desktop requires focus", () => {
  assert.equal(captionMessages(false, null, null).focusHint,
    "On this desktop, captions only run while this window has focus.");
  assert.equal(captionMessages(true, null, null).focusHint, null);
  assert.equal(captionMessages(undefined, null, null).focusHint, null);
});

test("caption alerts display the native focus-loss recovery message", () => {
  const notice = "Listening stopped because this window lost focus. Press Start to begin a new session.";
  assert.deepEqual(captionMessages(false, null, notice), {
    focusHint: "On this desktop, captions only run while this window has focus.",
    alert: notice,
  });
});

test("caption alerts preserve other notices and prioritize action errors", () => {
  const notice = "Listening ended because the caption indicator was unavailable.";
  const problem = "Caption observation was not authorized.";
  assert.equal(captionMessages(false, null, notice).alert, notice);
  assert.equal(captionMessages(false, problem, notice).alert, problem);
});
