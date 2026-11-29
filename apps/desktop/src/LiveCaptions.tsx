import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import { captionMessages } from "./caption-messages";
import { errorMessage } from "./inference";
import { recognitionLanguages } from "./speech";
import {
  indicatorVisible, LanguageOptions, TranslationProvider, useTranslationOffers,
  type TranslationOffer, type TranslationSelection, type TranslationView,
} from "./translation";

type Source = "microphone" | "system_audio";
type Phase = "starting" | "listening" | "pausing" | "paused" | "stopping" | "stopped";
type Device = { id: string; name: string; kind: Source };
type Setup = { graph: number; devices: Device[]; modelAvailable: boolean; canBackground: boolean; canPin: boolean };
type Segment = { id: number; startMs: number; text: string; language: string; finalized: boolean };
type Receipt = {
  sourceName: string | null; durationMs: number; capturedMs: number; processedMs: number;
  skippedMs: number; discardedMs: number; interruptions: number;
};
type TranslationRow = { state: "cancelled" | "skipped" | "already_in_target" }
  | { state: "translated"; result: TranslationView }
  | { state: "failed"; error: { message: string } };
type TranslationStatus = {
  revision: number; activeId: number | null; waitingId: number | null; delayed: boolean; skipped: number;
  rows: Record<number, TranslationRow> | null; lastError: { message: string } | null;
};
type Display = "original" | "translated" | "bilingual";

type Snapshot = {
  phase: Phase; delayed: boolean; segments: Segment[]; provisional: Pick<Segment, "startMs" | "text" | "language"> | null; notice: string | null; receipt: Receipt;
  retentionMs: number | null; translation: TranslationStatus;
};

const labels: Record<Phase, string> = {
  starting: "Connecting to audio",
  listening: "Listening",
  pausing: "Pausing",
  paused: "Paused",
  stopping: "Stopping",
  stopped: "Stopped",
};
const limit = 160;

function clock(milliseconds: number) {
  const seconds = Math.floor(milliseconds / 1000);
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

export default function LiveCaptions() {
  const [setup, setSetup] = useState<Setup | null>(null);
  const [discovering, setDiscovering] = useState(true);
  const [kind, setKind] = useState<Source>("microphone");
  const [device, setDevice] = useState("");
  const [language, setLanguage] = useState("");
  const [pinned, setPinned] = useState(false);
  const [id, setId] = useState<number | null>(null);
  const [view, setView] = useState<Snapshot | null>(null);
  const [segments, setSegments] = useState<Segment[]>([]);
  const [pending, setPending] = useState<string | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const translationOffers = useTranslationOffers();
  const [selection, setSelection] = useState<TranslationSelection | null>(null);
  const [changingTranslation, setChangingTranslation] = useState(false);
  const [display, setDisplay] = useState<Display>("original");
  const [translations, setTranslations] = useState<Record<number, TranslationRow>>({});
  const selectedOffer = translationOffers.offers.find((offer) => offer.modelId === selection?.modelId);
  const translationRevision = useRef<number | undefined>(undefined);
  const translationChange = useRef(0);
  const statusTranslation = view?.translation;
  const sourceEligible = !selection || !!selectedOffer?.languages.some(
    ({ code }) => code === selection.targetLanguage && code !== language,
  ) && (!language || selectedOffer.languages.some(({ code }) => code === language));
  const provisional = view?.phase === "listening" && !pending
    && !(selection && sourceEligible && display === "translated") ? view.provisional : null;
  const skippedMs = view?.receipt.skippedMs ?? 0;
  const phase = view?.phase ?? (id !== null ? "starting" : null);
  const active = phase !== null && phase !== "stopped";
  const marking = phase === "starting" || phase === "listening" || phase === "pausing" || phase === "stopping"
    || pending === "start" || pending === "resume";
  const devices = setup?.devices.filter((item) => item.kind === kind) ?? [];
  const indicator = useRef<HTMLSpanElement>(null);
  const scroll = useRef<HTMLDivElement>(null);
  const atBottom = useRef(true);
  const cursor = useRef(0);
  const generation = useRef(0);
  const epoch = useRef(1);

  async function discover() {
    setDiscovering(true);
    setProblem(null);
    try {
      const result = await invoke<Setup>("captions_setup");
      setSetup(result);
      setDevice((old) => result.devices.some((item) => item.id === old) ? old : "");
    } catch (error) {
      setSetup(null);
      setProblem(errorMessage(error));
    } finally {
      setDiscovering(false);
    }
  }

  useEffect(() => { void discover(); }, []);
  useEffect(() => {
    if (id === null) return;
    const session = id;
    let ended = false;
    let timer: number;
    async function poll() {
      const request = generation.current;
      const translateRequest = translationChange.current;
      let delay = 65;
      try {
        const next = await invoke<Snapshot | null>("captions_update", {
          id: session, epoch: epoch.current, after: cursor.current, indicator: indicatorVisible(indicator.current),
          translationRevision: translationRevision.current,
        });
        if (ended || request !== generation.current) return;
        if (!next) {
          setId(null);
          setView(null);
          setSegments([]);
          setTranslations({});
          return;
        }
        setView(next);
        if (translateRequest === translationChange.current && next.translation.rows) {
          translationRevision.current = next.translation.revision;
          setTranslations(next.translation.rows);
        }
        if (next.segments.length > 0) {
          cursor.current = next.segments.at(-1)?.id ?? cursor.current;
          setSegments((previous) => [...previous, ...next.segments].slice(-limit));
        }
        if (next.phase === "stopped") delay = Math.min(950, Math.max(65, next.retentionMs ?? 65));
        if (next.phase === "paused") delay = 160;
      } catch (error) {
        if (ended || request !== generation.current) return;
        setProblem(errorMessage(error));
      } finally {
        if (!ended) timer = window.setTimeout(() => { void poll(); }, delay);
      }
    }
    timer = window.setTimeout(() => { void poll(); }, 0);
    return () => { ended = true; window.clearTimeout(timer); };
  }, [id]);

  useEffect(() => {
    if (atBottom.current && scroll.current) scroll.current.scrollTop = scroll.current.scrollHeight;
  }, [segments, translations, view?.provisional?.text]);

  async function start() {
    if (pending || !device || !setup) return;
    setPending("start");
    setProblem(null);
    try {
      const started = await invoke<number>("captions_start", {
        request: { graph: setup.graph, kind, device, language: language || null, translation: selection },
      });
      setSettingsOpen(false);
      ++generation.current;
      epoch.current = 1;
      cursor.current = 0;
      translationRevision.current = undefined;
      setTranslations({});
      atBottom.current = true;
      setSegments([]);
      setView(null);
      setId(started);
    } catch (error) {
      setProblem(errorMessage(error));
    } finally {
      setPending(null);
    }
  }

  async function control(action: "pause" | "resume" | "stop") {
    if (id === null || pending) return;
    setPending(action);
    setProblem(null);
    try {
      ++generation.current;
      epoch.current = await invoke<number>("captions_control", { id, control: action });
      ++generation.current;
      if (action === "resume") setSettingsOpen(false);
    } catch (error) {
      setProblem(errorMessage(error));
    } finally {
      setPending(null);
    }
  }

  function choice(offer: TranslationOffer | undefined) {
    if (!offer || language && !offer.languages.some(({ code }) => code === language)) return null;
    const target = offer.languages.find(({ code }) => code === selection?.targetLanguage && code !== language)
      ?? offer.languages.find(({ code }) => code === (language === "en" ? "es" : "en"))
      ?? offer.languages.find(({ code }) => code !== language);
    return target ? { modelId: offer.modelId, targetLanguage: target.code } : null;
  }

  async function selectTranslation(next: TranslationSelection | null) {
    setChangingTranslation(true);
    setProblem(null);
    ++translationChange.current;
    try {
      if (id !== null) await invoke("captions_translation", { id, selection: next });
      ++translationChange.current;
      translationRevision.current = undefined;
      setTranslations({});
      setSelection(next);
      if (!next) setDisplay("original");
      else if (!selection) setDisplay("bilingual");
    } catch (error) {
      setProblem(errorMessage(error));
    } finally {
      setChangingTranslation(false);
    }
  }

  async function pin() {
    try {
      setPinned(await invoke<boolean>("captions_pin", { pinned: !pinned }));
    } catch (error) {
      setProblem(errorMessage(error));
    }
  }

  const status = phase ? labels[phase] : pending === "start" ? labels.starting : "Ready";
  const { focusHint, alert } = captionMessages(setup?.canBackground, problem, view?.notice);
  // Keep listening settings inside the WebView. GTK opens single-row selects
  // in separate native popup windows that can cover the caption surface.
  const settingsRows = active ? 3 : undefined;
  const translationToggle = <button type="button" className="caption-button" aria-pressed={selection !== null}
    disabled={changingTranslation || !!pending || (!selection && !translationOffers.offers.some((offer) => choice(offer)))}
    onClick={() => void selectTranslation(selection ? null : translationOffers.offers.map(choice).find(Boolean) ?? null)}>
    Translate captions
  </button>;
  return <main className="caption-window live-captions-window" data-active={active}>
    <header className="caption-header">
      <div>
        {!active && <p className="caption-provider">Whisper Base Multilingual · On device</p>}
        <h1>Live captions</h1>
      </div>
      {setup?.canPin && <button type="button" className="caption-button" aria-pressed={pinned}
        onClick={() => void pin()}>Keep above</button>}
    </header>

    {!active && <section className="caption-setup" aria-label="Caption settings">
      <div className="caption-selects">
        <label>Source type<select value={kind} onChange={(event) => {
          setKind(event.currentTarget.value as Source); setDevice("");
        }}>
          <option value="microphone">Microphone</option><option value="system_audio">System audio</option>
        </select></label>
        <label>Audio device<select value={device} disabled={discovering} onChange={(event) => setDevice(event.currentTarget.value)}>
          <option value="">{discovering ? "Finding devices…" : devices.length ? "Select a device" : "No devices available"}</option>
          {devices.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
        </select></label>
        <label>Spoken language<select value={language} onChange={(event) => setLanguage(event.currentTarget.value)}>
          {recognitionLanguages.map(([code, name]) => <option key={code} value={code}>{name}</option>)}
        </select></label>
        <button type="button" className="caption-button" disabled={discovering || pending !== null}
          onClick={() => { void discover(); void translationOffers.refresh(); }}>Refresh devices</button>
      </div>
      {kind === "system_audio" && <p className="hint">Captions can include sound from any app playing through this output.</p>}
      {setup && !setup.modelAvailable && <p className="hint">Install Whisper Base under Models to start captions.</p>}
      {focusHint && <p className="hint">{focusHint}</p>}
    </section>}

    <div className="caption-transport">
      <span ref={marking ? indicator : undefined} className={marking ? "caption-status caption-marked" : "caption-status"}
        role="status" data-caption-phase={phase ?? "ready"}>
        <i aria-hidden="true" />{status}
      </span>
      <div className="caption-controls">
        {!active && <button type="button" className="caption-button caption-primary" onClick={() => void start()}
          disabled={!device || discovering || !setup?.modelAvailable || changingTranslation || pending !== null}>Start</button>}
        {active && <>
          {phase === "paused"
            ? <button type="button" className="caption-button" disabled={pending !== null} onClick={() => void control("resume")}>Resume</button>
            : <button type="button" className="caption-button" disabled={pending !== null || phase === "pausing" || phase === "stopping"}
              onClick={() => void control("pause")}>Pause</button>}
          <button type="button" className="caption-button" disabled={pending !== null || phase === "stopping"}
            onClick={() => void control("stop")}>Stop</button>
        </>}
      </div>
    </div>

    <section className="caption-translation" aria-label="Caption translation">
      <div className="caption-translation-heading">
        {active && <button type="button" className="caption-button" aria-expanded={settingsOpen}
          aria-controls="caption-translation-settings" onClick={() => setSettingsOpen(!settingsOpen)}>
          Settings
        </button>}
        {!active && translationToggle}
        {selection && <span role="status">On device · {!sourceEligible ? "Unsupported direction"
          : statusTranslation?.delayed ? "Translation delayed"
          : statusTranslation?.activeId ? "Translating…" : "Translation on"}</span>}
      </div>
      <div className="caption-translation-settings" id="caption-translation-settings" hidden={active && !settingsOpen}>
        {active && translationToggle}
        {selection && <div className="caption-selects caption-translation-fields">
          <TranslationProvider offers={translationOffers.offers.filter((offer) => choice(offer))}
            modelId={selection.modelId} disabled={changingTranslation || !!pending} size={settingsRows}
            onChange={(id) => void selectTranslation(choice(translationOffers.offers.find((offer) => offer.modelId === id)))} />
          <label>Translate to<select value={selection.targetLanguage} disabled={changingTranslation || !!pending} size={settingsRows}
            onChange={(event) => void selectTranslation({ ...selection, targetLanguage: event.currentTarget.value })}>
            <LanguageOptions languages={selectedOffer?.languages ?? []} exclude={language} />
          </select></label>
          <label>Display<select value={display} size={settingsRows} onChange={(event) => setDisplay(event.currentTarget.value as Display)}>
            <option value="original">Original only</option><option value="translated">Translated only</option>
            <option value="bilingual">Bilingual</option>
          </select></label>
        </div>}
        {translationOffers.problem && <p className="hint" role="alert">{translationOffers.problem}</p>}
        {!translationOffers.loading && !translationOffers.offers.length && <p className="hint">Install or import LFM2.5 or Qwen3.5 in Models to translate captions.</p>}
        {translationOffers.offers.length > 0 && (!sourceEligible || !translationOffers.offers.some((offer) => choice(offer)))
          && <p className="hint">The selected spoken language has no compatible translation direction.</p>}
      </div>
      {selection && !changingTranslation && statusTranslation?.lastError && <p className="error-text caption-notice" role="alert">
        {statusTranslation.lastError.message}
      </p>}
      {selection && !!statusTranslation?.skipped && <p className="caption-warning" role="status">
        {statusTranslation.skipped} {statusTranslation.skipped === 1 ? "translation skipped" : "translations skipped"} while keeping captions current.
      </p>}
    </section>

    {(view?.delayed || skippedMs > 0) && <p className="caption-warning" role="status">
      {view?.delayed && "Recognition is running behind. "}
      {skippedMs > 0 && `${(skippedMs / 1000).toFixed(1)} seconds of audio were skipped.`}
    </p>}
    {alert && <p className="error-text caption-notice" role="alert">{alert}</p>}
    <div ref={scroll} className="caption-transcript" role="log" aria-label="Caption transcript"
      tabIndex={0} onScroll={(event) => {
        const pane = event.currentTarget;
        atBottom.current = pane.scrollHeight - pane.scrollTop - pane.clientHeight < 26;
      }}>
      {segments.length === 0 && !provisional && <p className="caption-empty">
        {active ? "Listening for speech…" : "Choose a source and start listening."}
      </p>}
      {segments.length > 0 && <ol>
        {segments.map((segment) => {
          const row = changingTranslation ? undefined : translations[segment.id];
          const visibleTranslation = selection && sourceEligible && display !== "original";
          const message = row?.state === "failed" ? row.error.message
            : row?.state === "skipped" ? "Translation skipped"
              : row?.state === "cancelled" ? "Translation cancelled"
                : !changingTranslation && statusTranslation?.activeId === segment.id ? "Translating…"
                  : !changingTranslation && statusTranslation?.waitingId === segment.id ? "Translation queued" : null;
          return <li key={segment.id} data-caption-id={segment.id}>
            <span className="caption-time">{clock(segment.startMs)}</span>
            <div className="caption-lines">
              {(!visibleTranslation || display === "bilingual" || row?.state === "already_in_target")
                && <p dir="auto" lang={segment.language}>{segment.text}</p>}
              {visibleTranslation && row?.state === "translated" && <p className="caption-translated"
                dir="auto" lang={row.result.receipt.targetLanguage.code}>{row.result.text}</p>}
              {visibleTranslation && row?.state !== "translated" && row?.state !== "already_in_target"
                && <span className="caption-line-status">{message ?? "Translation unavailable for this caption"}</span>}
            </div>
          </li>;
        })}
      </ol>}
      {provisional && <div className="caption-provisional" aria-live="off" aria-label="Provisional caption">
        <span className="caption-time">{clock(provisional.startMs)}</span>
        <p dir="auto" lang={provisional.language}>{provisional.text}</p>
      </div>}
    </div>
    <footer className="caption-footer">
      {view ? <details>
        <summary>Session details{view.receipt.sourceName ? ` · ${view.receipt.sourceName}` : ""}</summary>
        <p>{clock(view.receipt.durationMs)} elapsed · {clock(view.receipt.capturedMs)} captured · {clock(view.receipt.processedMs)} processed</p>
        <p>{view.receipt.interruptions} interruptions · {(view.receipt.discardedMs / 1000).toFixed(1)} seconds discarded</p>
        <p>{phase === "stopped" ? "Captions clear after two minutes or when closed." : "Captions are temporary. Session limit 30 minutes."}</p>
      </details> : setup?.canBackground && <p>Keep this window visible while listening.</p>}
    </footer>
  </main>;
}
