export type SpeechTarget = { conversationId: number; messageId: number };
export type SpeechVoice = { id: string; name: string; language: string };
export type SpeechPreferences = { voice: string; rate: number };
export type SpeechSettingsView = {
  installed: boolean;
  available: boolean;
  offer: {
    voices: SpeechVoice[];
    rate: { min: number; max: number } | null;
  };
};

export type SpeechAction = "pause" | "resume" | "stop";
export type SpeechPhase = "preparing" | "playing" | "paused" | "completed" | "stopped";
export type SpeechEvent = { state: SpeechPhase };
export type SpeechPlaybackState = {
  id: string;
  scope: string;
  target: SpeechTarget | null;
  turnId?: number;
  state: SpeechPhase | "error" | "setup";
  pending: SpeechAction | null;
  problem: string | null;
};

export function activeSpeech(state: SpeechPlaybackState["state"]): boolean {
  return state === "preparing" || state === "playing" || state === "paused";
}

export function updateSpeechPlayback(
  playback: SpeechPlaybackState | null,
  id: string,
  state: SpeechPlaybackState["state"],
  problem: string | null = null,
): SpeechPlaybackState | null {
  if (playback?.id !== id || !activeSpeech(playback.state)) return playback;
  const pending = activeSpeech(state) && (playback.pending === "stop"
    || playback.pending === "pause" && state !== "paused"
    || playback.pending === "resume" && state !== "playing") ? playback.pending : null;
  return { ...playback, state, problem, pending };
}

export function speechScope(target: SpeechTarget | null): string {
  return target ? `chat:${target.conversationId}` : "preview";
}

export function speechPreferences(value: unknown, offer?: SpeechSettingsView["offer"]): SpeechPreferences {
  const fields = value && typeof value === "object" ? value as Partial<SpeechPreferences> : {};
  const voice = typeof fields.voice === "string" ? fields.voice : "";
  const rate = typeof fields.rate === "number" && Number.isFinite(fields.rate) ? fields.rate : 1;
  return {
    voice: offer && !offer.voices.some((item) => item.id === voice) ? offer.voices[0]?.id ?? "" : voice,
    rate: offer?.rate ? Math.max(offer.rate.min, Math.min(offer.rate.max, rate)) : offer ? 1 : rate,
  };
}

export const recognitionLanguages = [
  ["", "Detect language"], ["en", "English"], ["es", "Spanish"], ["fr", "French"], ["de", "German"],
  ["it", "Italian"], ["pt", "Portuguese"], ["ar", "Arabic"], ["hi", "Hindi"], ["ta", "Tamil"],
  ["si", "Sinhala"], ["ja", "Japanese"], ["ko", "Korean"], ["zh", "Chinese"],
];
