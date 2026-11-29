import assert from "node:assert/strict";
import test from "node:test";
import { activeSpeech, speechPreferences, speechScope, updateSpeechPlayback } from "./speech.ts";

const offer = {
  voices: [
    { id: "af_maple", name: "Maple", language: "en" },
    { id: "af_sol", name: "Sol", language: "en" },
  ],
  rate: { min: 0.75, max: 1.5 },
};

const playback = {
  id: "new",
  scope: "chat:9",
  target: { conversationId: 9, messageId: 18 },
  state: "preparing",
  pending: null,
  problem: null,
};

test("speech preferences select an offered voice and clamp to the available rate", () => {
  assert.deepEqual(speechPreferences(null, offer), { voice: "af_maple", rate: 1 });
  assert.deepEqual(speechPreferences({ voice: "af_sol", rate: 2 }, offer), { voice: "af_sol", rate: 1.5 });
  assert.deepEqual(speechPreferences({ voice: "removed", rate: NaN }, offer), { voice: "af_maple", rate: 1 });
  assert.equal(speechPreferences({ voice: "af_maple", rate: 0.75 }, { ...offer, rate: null }).rate, 1);
});

test("late events cannot change the new answer or revive finished playback", () => {
  assert.equal(updateSpeechPlayback(playback, "old", "playing"), playback);
  const playing = updateSpeechPlayback(playback, "new", "playing");
  assert.equal(activeSpeech(playing.state), true);
  const stopped = updateSpeechPlayback(playing, "new", "stopped");
  assert.equal(activeSpeech(stopped.state), false);
  assert.equal(updateSpeechPlayback(stopped, "new", "completed"), stopped);
  assert.equal(updateSpeechPlayback(stopped, "new", "playing"), stopped);
});

test("controls reflect native state and Stop stays pending until playback terminates", () => {
  const pendingPause = { ...playback, state: "playing", pending: "pause" };
  assert.equal(updateSpeechPlayback(pendingPause, "new", "playing").pending, "pause");
  const paused = updateSpeechPlayback(pendingPause, "new", "paused");
  assert.equal(paused.state, "paused");
  assert.equal(paused.pending, null);
  const pendingStop = { ...paused, pending: "stop" };
  assert.equal(updateSpeechPlayback(pendingStop, "new", "playing").pending, "stop");
  assert.equal(updateSpeechPlayback(pendingStop, "new", "stopped").pending, null);
  assert.equal(speechScope(null), "preview");
  assert.equal(speechScope(playback.target), playback.scope);
});
