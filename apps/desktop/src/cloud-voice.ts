// What the window knows about cloud voice. The engine validates settings and
// writes every disclosure and error message; the key never reaches the window.
import { invoke } from "@tauri-apps/api/core";

export type Retention = "none" | "provider_policy" | "unknown";
export type Mode = "speakers" | "headphones";
export type CloudSettings = {
  url: string; model: string; retention: Retention; mode: Mode; capSeconds: number;
};
export type CloudConfig = { enabled: boolean; settings: CloudSettings | null };
/** The form as typed. An empty retention is one not declared yet. */
export type CloudDraft = {
  url: string; model: string; retention: "" | "none" | "provider_policy"; mode: Mode; minutes: string;
};
export type Disclosure = {
  destination: string; host: string; model: string; data: string; retentionNotice: string;
  capSeconds: number; maxTotalSeconds: number; idleSeconds: number;
};
export type CloudPhase = "connecting" | "listening" | "thinking" | "speaking" | "stopped";
export type CloudReceipt = {
  id: number; destinationHost: string; model: string; stopReason: string; error: string | null;
  durationMs: number; transmission: "unsent" | "sent" | "unknown"; bytesSent: number; audioSentMs: number;
  audioReceivedMs: number; turns: number; interruptions: number; renewals: number; retentionNotice: string;
};
export type CloudSnapshot = {
  id: number; processing: "cloud"; phase: CloudPhase; sending: boolean; paused: boolean; connected: boolean;
  remainingMs: number; host: string; model: string; reply: { text: string; interrupted: boolean } | null;
  notice: string | null; receipt: CloudReceipt | null;
};
export type Microphones = { graph: number; devices: { id: string; name: string }[] };

const DEFAULT_MINUTES = "10";

export function draftFrom(settings: CloudSettings | null): CloudDraft {
  if (!settings) return { url: "", model: "", retention: "", mode: "speakers", minutes: DEFAULT_MINUTES };
  const { url, model, retention, mode, capSeconds } = settings;
  return {
    url, model, mode, retention: retention === "unknown" ? "" : retention,
    minutes: String(Math.round(capSeconds / 60)),
  };
}

/**
 * What to save. Anything unusable is passed on as a value the engine refuses,
 * so that its message is the one shown.
 */
export function configFrom(enabled: boolean, draft: CloudDraft): CloudConfig {
  const url = draft.url.trim();
  const model = draft.model.trim();
  if (!enabled && !url && !model) return { enabled, settings: null };
  const minutes = /^\d{1,4}$/.test(draft.minutes.trim()) ? Number(draft.minutes) : 0;
  return {
    enabled,
    settings: {
      url, model, retention: draft.retention || "unknown", mode: draft.mode, capSeconds: minutes * 60,
    },
  };
}

/** The calls about one server's key. None carries or returns the key. */
export function keyActions(url: string) {
  return {
    present: async () => (await invoke<{ present: boolean }>("cloud_voice_key_status", { url })).present,
    /** Opens the system dialog in which the key is typed. */
    add: async () => { await invoke("cloud_voice_key_enter", { url }); },
    remove: async () => { await invoke("cloud_voice_key_delete", { url }); },
  };
}

/**
 * The native question about one proposal, then the start its answer allows.
 * Nothing starts, and `null` is returned, if the panel is no longer `wanted`
 * once the answer is in.
 */
export async function approveAndStart(
  proposal: number, microphone: { graph: number; device: string }, wanted: () => boolean = () => true,
) {
  const grant = await invoke<number>("cloud_voice_approve", { id: proposal });
  if (!wanted()) {
    await invoke("cloud_voice_discard", { id: grant });
    return null;
  }
  return invoke<number>("cloud_voice_start", { request: { grant, ...microphone } });
}

export function indicatorText(view: CloudSnapshot | null) {
  if (!view?.connected) return "Cloud voice · connecting";
  if (view.paused) return "Cloud voice · microphone paused";
  return view.sending ? `Cloud voice · sending audio to ${view.host}` : "Cloud voice · not sending now";
}

export function clock(ms: number) {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

export const timeLeft = (ms: number) => `${clock(ms)} left`;

export function span(seconds: number) {
  const [count, unit] = seconds >= 60 && seconds % 60 === 0 ? [seconds / 60, "minute"] : [seconds, "second"];
  return `${count} ${unit}${count === 1 ? "" : "s"}`;
}
