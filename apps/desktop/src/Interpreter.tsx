import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import { errorMessage } from "./inference";
import { PlaybackControls } from "./SpeechPlayback";
import type { SpeechSettingsView } from "./speech";
import {
  indicatorVisible, LanguageOptions, TranslationProvider, useTranslationOffers,
  type Language, type TranslationView,
} from "./translation";
import { useSpeechPlayback } from "./useSpeechPlayback";

type Setup = { modelAvailable: boolean; devices: { id: string; name: string }[] };
type Phase = "connecting" | "recording" | "transcribing" | "translating" | "translation_delayed" | "cancelling";
type Turn = {
  id: number; source: Language; target: Language; original: string;
  translation: TranslationView | null; error: { message: string } | null;
};
type Snapshot = {
  id: number | null; phase: Phase | null; seconds: number; turns: Turn[] | null;
  notice: { message: string } | null; revision: number;
};

const states: Record<Phase, string> = {
  connecting: "Connecting to microphone",
  recording: "Recording",
  transcribing: "Transcribing",
  translating: "Translating",
  translation_delayed: "Waiting to translate",
  cancelling: "Cancelling",
};

export default function Interpreter() {
  const { offers, refresh, loading, problem: offerProblem } = useTranslationOffers();
  const speech = useSpeechPlayback("interpreter");
  const [setup, setSetup] = useState<Setup | null>(null);
  const [settings, setSettings] = useState<SpeechSettingsView | null>(null);
  const [model, setModel] = useState<number | null>(null);
  const [left, setLeft] = useState("en");
  const [right, setRight] = useState("es");
  const [device, setDevice] = useState("");
  const [voice, setVoice] = useState("");
  const [view, setView] = useState<Snapshot | null>(null);
  const [turns, setTurns] = useState<Turn[]>([]);
  const [pending, setPending] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const [direction, setDirection] = useState("");
  const indicator = useRef<HTMLSpanElement>(null);
  const revision = useRef<number | undefined>(undefined);
  const activeId = useRef<number | null>(null);
  const offer = model === null ? offers[0] : offers.find((offer) => offer.modelId === model);
  const languages = offer?.languages ?? [];
  const source = languages.find(({ code }) => code === left);
  const target = languages.find(({ code }) => code === right);
  const active = view?.id != null || activeId.current !== null;
  const busy = active || pending || speech.busy;
  const phase = view?.phase ?? (active || pending ? "connecting" : null);
  const recording = phase === "connecting" || phase === "recording";
  const voices = settings?.offer.voices ?? [];

  async function discover(refreshOffers = true) {
    setProblem(null);
    if (refreshOffers) void refresh();
    const [microphones, voices] = await Promise.allSettled([
      invoke<Setup>("interpreter_setup"), invoke<SpeechSettingsView>("speech_settings"),
    ]);
    if (microphones.status === "fulfilled") {
      const result = microphones.value;
      setSetup(result);
      setDevice((old) => result.devices.some(({ id }) => id === old) ? old : "");
    } else {
      setSetup(null);
      setProblem(errorMessage(microphones.reason));
    }
    if (voices.status === "fulfilled") {
      setSettings(voices.value);
      setVoice((old) => voices.value.offer.voices.some(({ id }) => id === old) ? old
        : voices.value.offer.voices[0]?.id ?? "");
    } else {
      setSettings(null);
    }
  }

  useEffect(() => { void discover(false); }, []);
  useEffect(() => {
    let alive = true;
    let timer: number;
    async function poll() {
      try {
        const next = await invoke<Snapshot>("interpreter_update", {
          indicator: indicatorVisible(indicator.current), after: revision.current,
        });
        if (!alive) return;
        activeId.current = next.id;
        setView(next);
        if (next.turns) {
          revision.current = next.revision;
          setTurns(next.turns);
        }
      } catch (failure) {
        if (alive) setProblem(errorMessage(failure));
      } finally {
        if (alive) timer = window.setTimeout(() => { void poll(); }, 100);
      }
    }
    void poll();
    return () => { alive = false; window.clearTimeout(timer); };
  }, []);

  async function start(from: Language, to: Language) {
    if (!offer || busy) return;
    setPending(true);
    setDirection(`${from.name} → ${to.name}`);
    setProblem(null);
    try {
      activeId.current = await invoke<number>("interpreter_start", {
        request: { device, sourceLanguage: from.code, selection: { modelId: offer.modelId, targetLanguage: to.code } },
      });
    } catch (failure) {
      setProblem(errorMessage(failure));
    } finally {
      setPending(false);
    }
  }

  async function control(action: "finish" | "cancel") {
    if (activeId.current === null) return;
    try {
      await invoke("interpreter_control", { id: activeId.current, control: action });
    } catch (failure) {
      setProblem(errorMessage(failure));
    }
  }

  const canSpeak = !!device && !!setup?.modelAvailable && source && target && left !== right && !busy;
  return <main className="caption-window interpreter-window">
    <header className="caption-header">
      <div><p className="caption-provider">Whisper Base Multilingual · On device</p><h1>Interpreter</h1></div>
    </header>

    <section className="caption-setup" aria-label="Interpreter settings">
      <div className="caption-selects">
        <label>Language A<select value={left} disabled={busy || !languages.length}
          onChange={(event) => setLeft(event.currentTarget.value)}>
          <LanguageOptions languages={languages} exclude={right} />
        </select></label>
        <label>Language B<select value={right} disabled={busy || !languages.length}
          onChange={(event) => setRight(event.currentTarget.value)}>
          <LanguageOptions languages={languages} exclude={left} />
        </select></label>
        <label>Microphone<select value={device} disabled={busy} onChange={(event) => setDevice(event.currentTarget.value)}>
          <option value="">{setup?.devices.length ? "Select a microphone" : "No microphone available"}</option>
          {setup?.devices.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
        </select></label>
        <TranslationProvider offers={offers} modelId={offer?.modelId ?? null} disabled={busy}
          onChange={(id) => {
            const next = offers.find((item) => item.modelId === id);
            if (!next) return;
            const a = next.languages.find(({ code }) => code === left) ?? next.languages[0];
            const b = next.languages.find(({ code }) => code === right && code !== a.code)
              ?? next.languages.find(({ code }) => code !== a.code);
            setLeft(a.code);
            if (b) setRight(b.code);
            setModel(id);
          }} />
      </div>
      <div className="caption-controls interpreter-settings-actions">
        <button type="button" className="caption-button" disabled={busy || !source || !target}
          onClick={() => { setLeft(right); setRight(left); }}>Swap languages</button>
        <button type="button" className="caption-button" disabled={busy || loading}
          onClick={() => void discover()}>Refresh devices and models</button>
      </div>
      {setup && !setup.modelAvailable && <p className="hint">Install Whisper Base under Models to record a turn.</p>}
      {!loading && !offers.length && <p className="hint">Install or import LFM2.5 or Qwen3.5 under Models to translate.</p>}
      {offers.length > 0 && (!source || !target || left === right)
        && <p className="hint">Choose two different languages supported by the selected model.</p>}
    </section>

    <div className="interpreter-turn-controls">
      {!active && !pending ? <>
        <button type="button" className="caption-button caption-primary" disabled={!canSpeak}
          onClick={() => { if (source && target) void start(source, target); }}>Speak {source?.name ?? "A"}</button>
        <button type="button" className="caption-button caption-primary" disabled={!canSpeak}
          onClick={() => { if (source && target) void start(target, source); }}>Speak {target?.name ?? "B"}</button>
      </> : <>
        <span ref={recording ? indicator : undefined} className={recording ? "caption-status caption-marked" : "caption-status"}
          role="status" data-interpreter-phase={phase ?? "ready"}><i aria-hidden="true" />{direction} · {phase && states[phase]}
          {phase === "recording" && ` · ${Math.floor(view?.seconds ?? 0)} s`}</span>
        <div className="caption-controls">
          {recording && <button type="button" className="caption-button caption-primary" disabled={phase !== "recording"}
            onClick={() => void control("finish")}>Finish recording</button>}
          <button type="button" className="caption-button" disabled={pending || phase === "cancelling"}
            onClick={() => void control("cancel")}>Cancel turn</button>
        </div>
      </>}
    </div>

    {(problem || offerProblem || view?.notice) && <p className="error-text caption-notice" role="alert">
      {problem ?? offerProblem ?? view?.notice?.message}
    </p>}
    <div className="caption-transcript interpreter-turns" role="log" aria-label="Interpreter turns" tabIndex={0}>
      {turns.length === 0 ? <p className="caption-empty">Choose a speaking turn. Recording ends when you finish or reach the time limit.</p>
        : <ol>{[...turns].reverse().map((turn) => {
          const eligible = voices.find((item) => item.id === voice && item.language === turn.target.code);
          const ownPlayback = speech.playback?.turnId === turn.id ? speech.playback : null;
          return <li key={turn.id} className="interpreter-turn" data-turn-id={turn.id}>
            <div><span className="caption-line-status">Original · {turn.source.name}</span>
              <p lang={turn.source.code} dir="auto">{turn.original}</p></div>
            {turn.translation && <div><span className="caption-line-status">Translation · {turn.target.name}</span>
              <p className="caption-translated" lang={turn.target.code} dir="auto">{turn.translation.text}</p></div>}
            {turn.error && <span className="error-text" role="alert">{turn.error.message}</span>}
            {turn.translation && <div className="caption-controls interpreter-play-actions">
              {eligible && settings?.installed && settings.available
                ? <button type="button" className="caption-button" disabled={busy}
                  onClick={() => void speech.play({ turnId: turn.id, voice: eligible.id })}>Play translation</button>
                : <span className="caption-line-status">{eligible && settings?.available
                  ? "Install Kokoro in Models for English playback." : `Voice unavailable for ${turn.target.name}.`}</span>}
              {ownPlayback && <PlaybackControls playback={ownPlayback} control={speech.control} />}
            </div>}
          </li>;
        })}</ol>}
    </div>
    <footer className="caption-footer interpreter-footer">
      <p>Turns clear after two minutes or when you close this window.</p>
      {settings?.available && settings.installed && voices.length > 1 && <label>English voice
        <select value={voice} disabled={busy} onChange={(event) => setVoice(event.currentTarget.value)}>
          {voices.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
        </select>
      </label>}
    </footer>
  </main>;
}
