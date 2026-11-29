import { invoke } from "@tauri-apps/api/core";
import { useEffect, useState } from "react";
import { PauseIcon, PlayIcon, SpeakerIcon, Spinner, StopIcon } from "./icons";
import { errorMessage } from "./inference";
import { activeSpeech, speechPreferences, type SpeechSettingsView, type SpeechTarget } from "./speech";
import { IconButton } from "./ui";
import type { SpeechPlayback } from "./useSpeechPlayback";

export function ReadAloud({
  target, speech, disabled, onSettings,
}: {
  target: SpeechTarget;
  speech: SpeechPlayback;
  disabled: boolean;
  onSettings: () => void;
}) {
  const matches = speech.playback?.target?.messageId === target.messageId
    && speech.playback.target.conversationId === target.conversationId;
  const own = matches ? speech.playback : null;
  return (
    <>
      <IconButton label="Read aloud" className="small" disabled={disabled || !!own && activeSpeech(own.state)}
        onClick={() => void speech.play(target)}>
        <SpeakerIcon size={15} />
      </IconButton>
      {own && <PlaybackControls playback={own} control={speech.control} onSetup={onSettings} />}
    </>
  );
}

export function PlaybackControls({
  playback, control, onSetup,
}: {
  playback: NonNullable<SpeechPlayback["playback"]>;
  control: SpeechPlayback["control"];
  onSetup?: () => void;
}) {
  const { state, pending, problem } = playback;
  const label = pending === "stop" ? "Stopping…"
    : state === "preparing" ? "Preparing speech…"
      : state === "playing" ? "Playing"
        : state === "paused" ? "Paused"
          : state === "completed" ? "Playback finished"
            : state === "stopped" ? "Playback stopped"
              : state === "setup" ? "Install Kokoro to read aloud." : null;
  return (
    <span className="speech-playback" role="group" aria-label="Speech playback" data-speech-state={state}>
      {label && <span className="speech-status" role="status">
        {state === "preparing" && <Spinner size={12} />}{label}
      </span>}
      {activeSpeech(state) && <>
        {(state === "playing" || state === "paused") && (
          <IconButton label={state === "paused" ? "Resume playback" : "Pause playback"} className="small"
            disabled={pending !== null} onClick={() => void control(state === "paused" ? "resume" : "pause")}>
            {state === "paused" ? <PlayIcon size={14} /> : <PauseIcon size={14} />}
          </IconButton>
        )}
        <IconButton label="Stop playback" className="small" disabled={pending === "stop"} onClick={() => void control("stop")}>
          <StopIcon size={14} />
        </IconButton>
      </>}
      {state === "setup" && playback.target && onSetup && (
        <button type="button" className="link-button" onClick={onSetup}>Open speech settings</button>
      )}
      {problem && <span className="speech-problem error-text" role="alert">{problem}</span>}
    </span>
  );
}

const languageNames = new Intl.DisplayNames(["en"], { type: "language" });

export function SpeechSettings({
  speech, modelState, disabled, downloadDisabled, downloadLabel, onDownload,
}: {
  speech: SpeechPlayback;
  modelState: string | undefined;
  disabled: boolean;
  downloadDisabled: boolean;
  downloadLabel: string;
  onDownload: () => void;
}) {
  const [settings, setSettings] = useState<SpeechSettingsView | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const { cancelPreview } = speech;
  useEffect(() => () => cancelPreview(), [cancelPreview]);
  useEffect(() => {
    let alive = true;
    void invoke<SpeechSettingsView>("speech_settings").then(
      (value) => {
        if (!alive) return;
        setSettings(value);
        setProblem(null);
      },
      (failure: unknown) => {
        if (!alive) return;
        setSettings(null);
        setProblem(errorMessage(failure));
      },
    );
    return () => { alive = false; };
  }, [modelState]);

  const selection = speechPreferences(speech.preferences, settings?.offer);
  const rates = Array.from(new Set([0.75, 1, 1.25, 1.5, selection.rate]))
    .filter((rate) => settings?.offer.rate && rate >= settings.offer.rate.min && rate <= settings.offer.rate.max)
    .sort((left, right) => left - right);
  const playback = speech.playback?.target === null ? speech.playback : null;

  return (
    <section className="speech-settings" aria-labelledby="speech-settings-heading">
      <h4 id="speech-settings-heading"><SpeakerIcon size={16} /> Speech settings</h4>
      {problem && <p className="error-text" role="alert">{problem}</p>}
      {!settings && !problem && <p className="hint inline-status" role="status"><Spinner size={14} />Loading speech settings…</p>}
      {settings && !settings.available && <p className="hint">Speech synthesis is unavailable in this build.</p>}
      {settings?.available && <>
        <p className="hint">On-device provider · Kokoro</p>
        <div className="form-grid">
          <label className="field"><span>Voice</span>
            <select value={selection.voice} onChange={(event) => speech.updatePreferences({ ...selection, voice: event.currentTarget.value })}>
              {settings.offer.voices.map((voice) => (
                <option key={voice.id} value={voice.id}>{voice.name} · {languageNames.of(voice.language)}</option>
              ))}
            </select>
          </label>
          {rates.length > 0 && <label className="field"><span>Speech rate</span>
            <select value={selection.rate} onChange={(event) => speech.updatePreferences({ ...selection, rate: Number(event.currentTarget.value) })}>
              {rates.map((rate) => <option key={rate} value={rate}>{rate === 1 ? "1× (normal)" : `${rate}×`}</option>)}
            </select>
          </label>}
        </div>
        <div className="speech-settings-actions">
          {settings.installed ? (
            <button type="button" className="secondary-button small" disabled={disabled || speech.busy}
              onClick={() => void speech.play(null)}><PlayIcon size={14} />Preview voice</button>
          ) : (
            <button type="button" className="primary-button small" disabled={downloadDisabled} onClick={onDownload}>{downloadLabel}</button>
          )}
          {playback && <PlaybackControls playback={playback} control={speech.control} onSetup={onDownload} />}
        </div>
      </>}
    </section>
  );
}
