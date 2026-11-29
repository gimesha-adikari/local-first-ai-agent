import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import { errorMessage } from "./inference";
import { recognitionLanguages } from "./speech";

type Source = "microphone" | "system_audio";
type Phase = "starting" | "listening" | "pausing" | "paused" | "stopping" | "stopped";
type Device = { id: string; name: string; kind: Source };
type Setup = { graph: number; devices: Device[]; modelAvailable: boolean; canPin: boolean };
type Segment = { id: number; startMs: number; text: string; language: string; finalized: boolean };
type Receipt = {
  sourceName: string | null; durationMs: number; capturedMs: number; processedMs: number;
  skippedMs: number; discardedMs: number; interruptions: number;
};
type Snapshot = {
  phase: Phase; delayed: boolean; segments: Segment[]; notice: string | null; receipt: Receipt;
  retentionMs: number | null;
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

function indicatorVisible(indicator: HTMLElement | null) {
  if (!indicator || document.visibilityState !== "visible") return false;
  const { left, right, top, bottom, width, height } = indicator.getBoundingClientRect();
  const style = getComputedStyle(indicator);
  return width > 0 && height > 0 && left >= 0 && top >= 0 && right <= window.innerWidth
    && bottom <= window.innerHeight && style.visibility === "visible" && Number(style.opacity) > 0
    && indicator.contains(document.elementFromPoint(left + width / 2, top + height / 2));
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
      let delay = 65;
      try {
        const next = await invoke<Snapshot | null>("captions_update", {
          id: session, epoch: epoch.current, after: cursor.current, indicator: indicatorVisible(indicator.current),
        });
        if (ended || request !== generation.current) return;
        if (!next) {
          setId(null);
          setView(null);
          setSegments([]);
          return;
        }
        setView(next);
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
  }, [segments]);

  async function start() {
    if (pending || !device || !setup) return;
    setPending("start");
    setProblem(null);
    try {
      const started = await invoke<number>("captions_start", { request: { graph: setup.graph, kind, device, language: language || null } });
      ++generation.current;
      epoch.current = 1;
      cursor.current = 0;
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
    } catch (error) {
      setProblem(errorMessage(error));
    } finally {
      setPending(null);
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
  const setupFields = !active;
  return <main className="caption-window">
    <header className="caption-header">
      <div>
        <p className="caption-provider">Whisper Base Multilingual · On device</p>
        <h1>Live captions</h1>
      </div>
      {setup?.canPin && <button type="button" className="caption-button" aria-pressed={pinned}
        onClick={() => void pin()}>Keep above</button>}
    </header>

    {setupFields && <section className="caption-setup" aria-label="Caption settings">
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
          onClick={() => void discover()}>Refresh devices</button>
      </div>
      {kind === "system_audio" && <p className="hint">Captions can include sound from any app playing through this output.</p>}
      {setup && !setup.modelAvailable && <p className="hint">Install Whisper Base under Models to start captions.</p>}
    </section>}

    <div className="caption-transport">
      <span ref={marking ? indicator : undefined} className={marking ? "caption-status caption-marked" : "caption-status"}
        role="status" data-caption-phase={phase ?? "ready"}>
        <i aria-hidden="true" />{status}
      </span>
      <div className="caption-controls">
        {!active && <button type="button" className="caption-button caption-primary" onClick={() => void start()}
          disabled={!device || discovering || !setup?.modelAvailable || pending !== null}>Start</button>}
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

    {(view?.delayed || skippedMs > 0) && <p className="caption-warning" role="status">
      {view?.delayed && "Recognition is running behind. "}
      {skippedMs > 0 && `${(skippedMs / 1000).toFixed(1)} seconds of audio were skipped.`}
    </p>}
    {(problem || view?.notice) && <p className="error-text caption-notice" role="alert">{problem ?? view?.notice}</p>}
    <div ref={scroll} className="caption-transcript" role="log" aria-label="Original-language transcript"
      tabIndex={0} onScroll={(event) => {
        const pane = event.currentTarget;
        atBottom.current = pane.scrollHeight - pane.scrollTop - pane.clientHeight < 26;
      }}>
      {segments.length === 0 ? <p className="caption-empty">
        {active ? "Finalized speech will appear here." : "Choose a source and start listening."}
      </p> : <ol>
        {segments.map((segment) => <li key={segment.id}>
          <span className="caption-time">{clock(segment.startMs)}</span>
          <p dir="auto" lang={segment.language}>{segment.text}</p>
        </li>)}
      </ol>}
    </div>
    <footer className="caption-footer">
      {view ? <details>
        <summary>Session details{view.receipt.sourceName ? ` · ${view.receipt.sourceName}` : ""}</summary>
        <p>{clock(view.receipt.durationMs)} elapsed · {clock(view.receipt.capturedMs)} captured · {clock(view.receipt.processedMs)} processed</p>
        <p>{view.receipt.interruptions} interruptions · {(view.receipt.discardedMs / 1000).toFixed(1)} seconds discarded</p>
        <p>{phase === "stopped" ? "Captions clear after two minutes or when closed." : "Captions are temporary. Session limit 30 minutes."}</p>
      </details> : <p>{setup?.canPin ? "Keep this window visible while listening." : "Keep this window focused while listening."}</p>}
    </footer>
  </main>;
}
