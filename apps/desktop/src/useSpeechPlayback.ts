import { Channel, invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { commandError } from "./chat";
import { errorMessage } from "./inference";
import {
  activeSpeech, speechPreferences, speechScope, updateSpeechPlayback,
  type SpeechAction, type SpeechEvent, type SpeechPlaybackState, type SpeechPreferences, type SpeechSettingsView, type SpeechTarget,
} from "./speech";

const preferenceKey = "speech.preferences.v1";

type Job = {
  id: string;
  scope: string;
  native: Promise<unknown> | null;
};

type SpeechReceipt = { state: "completed" | "cancelled" | "failed" };

function operationId(): string {
  // getRandomValues also works in WebViews that do not expose randomUUID.
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

function restoredPreferences(): SpeechPreferences {
  try {
    return speechPreferences(JSON.parse(localStorage.getItem(preferenceKey) ?? "null"));
  } catch {
    return speechPreferences(null);
  }
}

export function useSpeechPlayback(scope: string | null) {
  const [preferences, setPreferences] = useState(restoredPreferences);
  const [playback, setPlayback] = useState<SpeechPlaybackState | null>(null);
  const [nativeBusy, setNativeBusy] = useState(false);
  const current = useRef<Job | null>(null);
  const retiring = useRef<Promise<unknown>>(Promise.resolve());

  const retire = useCallback(() => {
    const job = current.current;
    if (!job) return;
    current.current = null;
    if (job.native) {
      const stop = invoke("speech_control", { id: job.id, action: "stop" });
      retiring.current = Promise.allSettled([stop, job.native]);
    }
  }, []);

  useLayoutEffect(() => {
    setPlayback(null);
    return retire;
  }, [scope, retire]);

  useEffect(() => {
    if (playback?.state !== "completed" && playback?.state !== "stopped") return;
    const timer = window.setTimeout(() => {
      setPlayback((value) => value === playback ? null : value);
    }, 3000);
    return () => window.clearTimeout(timer);
  }, [playback]);

  const cancelPreview = useCallback(() => {
    if (current.current?.scope === "preview") retire();
    setPlayback((value) => value?.scope === "preview" ? null : value);
  }, [retire]);

  function updatePreferences(value: SpeechPreferences) {
    setPreferences(value);
    try {
      localStorage.setItem(preferenceKey, JSON.stringify(value));
    } catch {
      // Voice and rate are still applied for this session.
    }
  }

  async function play(target: SpeechTarget | { turnId: number; voice: string } | null) {
    const turn = target && "turnId" in target ? target : null;
    const chat = target && "conversationId" in target ? target : null;
    const targetScope = turn ? "interpreter" : speechScope(chat);
    if (scope !== targetScope) return;
    retire();
    const job: Job = { id: operationId(), scope, native: null };
    current.current = job;
    setPlayback({ id: job.id, scope, target: chat, turnId: turn?.turnId, state: "preparing", pending: null, problem: null });
    function report(state: SpeechPlaybackState["state"], problem: string | null = null) {
      if (current.current !== job) return;
      setPlayback((value) => updateSpeechPlayback(value, job.id, state, problem));
    }
    try {
      const [settings] = await Promise.all([invoke<SpeechSettingsView>("speech_settings"), retiring.current]);
      if (current.current !== job) return;
      if (!settings.available) {
        report("error", "Speech synthesis is unavailable in this build.");
        return;
      }
      if (!settings.installed) {
        report("setup");
        return;
      }
      const selected = speechPreferences(preferences, settings.offer);
      if (!selected.voice) {
        report("error", "No speech voice is available.");
        return;
      }

      const events = new Channel<SpeechEvent>(({ state }) => report(state));
      const native = turn
        ? invoke<SpeechReceipt>("interpreter_play", { request: { id: job.id, ...turn }, events })
        : invoke<SpeechReceipt>("speech_play", { request: { id: job.id, ...chat, ...selected }, events });
      job.native = native;
      setNativeBusy(true);
      switch ((await native).state) {
        case "completed": report("completed"); break;
        case "cancelled": report("stopped"); break;
        case "failed": report("error", "Speech playback failed."); break;
      }
    } catch (failure) {
      if (current.current !== job) return;
      switch (commandError(failure).code) {
        case "cancelled": report("stopped"); break;
        case "no_model": report("setup"); break;
        default: report("error", errorMessage(failure));
      }
    } finally {
      if (job.native) setNativeBusy(false);
      if (current.current === job) current.current = null;
    }
  }

  async function control(action: SpeechAction) {
    const job = current.current;
    if (!job || playback?.id !== job.id || !activeSpeech(playback.state)) return;
    if (!job.native) {
      if (action !== "stop") return;
      retire();
      setPlayback({ ...playback, state: "stopped", pending: null, problem: null });
      return;
    }
    if (playback.pending === "stop" || (playback.pending && action !== "stop")) return;
    setPlayback((value) => value?.id === job.id ? { ...value, pending: action, problem: null } : value);
    try {
      const accepted = await invoke<boolean>("speech_control", { id: job.id, action });
      // An accepted control stays pending until the host reports its effect.
      if (!accepted && current.current === job) {
        setPlayback((value) => value?.id === job.id && value.pending === action ? { ...value, pending: null } : value);
      }
    } catch (failure) {
      if (current.current === job) {
        setPlayback((value) => value?.id === job.id && value.pending === action
          ? { ...value, pending: null, problem: errorMessage(failure) } : value);
      }
    }
  }

  const visible = playback?.scope === scope ? playback : null;
  return {
    playback: visible,
    busy: nativeBusy || !!visible && activeSpeech(visible.state),
    preferences,
    updatePreferences,
    play,
    control,
    cancelPreview,
  };
}

export type SpeechPlayback = ReturnType<typeof useSpeechPlayback>;
