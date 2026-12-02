import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import { errorMessage } from "./inference";
import { screenCopy, voiceScreenBlock, type ScreenLiveStatus, type ShownScreenTurn } from "./screen";
import { ScreenTurnView } from "./ScreenWatch";
import { indicatorVisible } from "./translation";

type Mode = "speakers" | "headphones";
type Phase = "starting" | "listening" | "thinking" | "speaking" | "interrupting" | "finishing" | "stopped";
type Setup = { graph: number; devices: { id: string; name: string }[] };
type Receipt = {
  mode: Mode; startReason: "user_gesture"; stopReason: string; turns: number; interruptions: number;
  skippedSegments: number; elapsedMs: number; onDevice: boolean; transmittedGroups: number;
};
type Snapshot = {
  phase: Phase; microphoneOpen: boolean; listening: boolean; conversationId: number | null;
  transcript: string; answer: string; settled: number; notice: string | null;
  readingNotice: string | null; receipt: Receipt | null;
} & ScreenView;
/** The screen part of a conversation. The host holds it, in memory only. */
type ScreenView = {
  includeScreen: boolean; turnIncludesScreen: boolean;
  screenTurns: ShownScreenTurn[]; screenNotice: string | null;
};
type Control = "stop" | "interrupt" | "include_screen" | "exclude_screen";

const phaseLabel: Record<Phase, string> = {
  starting: "Connecting", listening: "Listening", thinking: "Preparing answer", speaking: "Speaking",
  interrupting: "Interrupting", finishing: "Saving turn", stopped: "Stopped",
};

/** Include my screen in a running local conversation. Cloud voice has none. */
export function VoiceScreen({ status, view, onInclude }: {
  status: ScreenLiveStatus | null; view: ScreenView; onInclude: (include: boolean) => void;
}) {
  const unavailable = voiceScreenBlock(status);
  const { includeScreen, turnIncludesScreen, screenTurns, screenNotice } = view;
  return (
    <div className="live-voice-screen">
      <label>
        {/* Left on when the screen can't be asked about, it can still be turned off. */}
        <input type="checkbox" role="switch" checked={includeScreen} disabled={!includeScreen && !!unavailable}
          onChange={(event) => onInclude(event.target.checked)} />
        Include my screen
      </label>
      <p className="hint">{screenCopy.notSaved}</p>
      {unavailable && <p className="hint">{unavailable}{includeScreen && " Turn off Include my screen to talk to the chat model."}</p>}
      {turnIncludesScreen
        ? <p className="hint" role="status">This turn includes your screen.</p>
        : includeScreen && !unavailable && <p className="hint" role="status">Your spoken questions are answered from your screen.</p>}
      {screenNotice && <p className="hint" role="status">{screenNotice}</p>}
      {screenTurns.length > 0 && (
        <div className="live-voice-screen-turns">
          {screenTurns.map((turn) => (
            <ScreenTurnView key={turn.key} turn={turn} loading={status?.screen?.model.state === "loading"} />
          ))}
        </div>
      )}
    </div>
  );
}

export default function LiveVoice({ conversationId, onSettled, onOpen, blocked = null, screen = null }: {
  /** Why a conversation can't start now, such as another use of the microphone. */
  blocked?: string | null;
  /** What the host last said about screen watching. */
  screen?: ScreenLiveStatus | null;
  conversationId: number | null;
  onSettled: (id: number) => void;
  onOpen: (id: number) => void;
}) {
  const [setup, setSetup] = useState<Setup | null>(null);
  const [loading, setLoading] = useState(true);
  const [device, setDevice] = useState("");
  const [mode, setMode] = useState<Mode>("speakers");
  const [session, setSession] = useState<number | null>(null);
  const [view, setView] = useState<Snapshot | null>(null);
  const [pending, setPending] = useState<"start" | "stop" | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const indicator = useRef<HTMLSpanElement>(null);
  const settled = useRef(0);
  const activeSession = useRef<number | null>(null);
  const mounted = useRef(false);
  const settledHandler = useRef(onSettled);
  useEffect(() => { settledHandler.current = onSettled; }, [onSettled]);

  const phase = view?.phase ?? (session === null ? "stopped" : "starting");
  const active = session !== null && phase !== "stopped";
  const interruptible = phase === "thinking" || phase === "speaking";

  async function discover() {
    setLoading(true);
    setProblem(null);
    try {
      const next = await invoke<Setup>("voice_conversation_setup");
      if (!mounted.current) return;
      setSetup(next);
      setDevice((previous) => next.devices.some((item) => item.id === previous)
        ? previous : next.devices[0]?.id ?? "");
    } catch (error) {
      if (mounted.current) setProblem(errorMessage(error));
    } finally {
      if (mounted.current) setLoading(false);
    }
  }

  useEffect(() => {
    mounted.current = true;
    void discover();
    return () => {
      mounted.current = false;
      const id = activeSession.current;
      if (id !== null) void invoke("voice_conversation_control", { id, control: "stop" }).catch(() => {});
    };
  }, []);

  useEffect(() => {
    if (session === null) return;
    let disposed = false;
    let timer: number;
    async function poll() {
      try {
        const next = await invoke<Snapshot | null>("voice_conversation_update", {
          id: session, indicator: indicatorVisible(indicator.current),
        });
        if (disposed) return;
        if (!next) throw new Error("The voice session ended. Press Start to listen again.");
        setView(next);
        if (next.conversationId !== null && next.settled !== settled.current) {
          settled.current = next.settled;
          settledHandler.current(next.conversationId);
        }
        if (next.phase === "stopped") {
          activeSession.current = null;
          setMode("speakers");
          setPending(null);
          return;
        }
        timer = window.setTimeout(() => void poll(), 50);
      } catch (error) {
        if (disposed) return;
        void invoke("voice_conversation_control", { id: session, control: "stop" }).catch(() => {});
        activeSession.current = null;
        setSession(null);
        setView(null);
        setPending(null);
        setProblem(errorMessage(error));
      }
    }
    void poll();
    return () => { disposed = true; window.clearTimeout(timer); };
  }, [session]);

  useEffect(() => {
    if (!interruptible || session === null) return;
    const interrupt = (event: KeyboardEvent) => {
      if (!event.altKey || !event.shiftKey || event.ctrlKey || event.metaKey || event.code !== "KeyI" || event.repeat) return;
      event.preventDefault();
      void invoke("voice_conversation_control", { id: session, control: "interrupt" })
        .catch((error: unknown) => setProblem(errorMessage(error)));
    };
    window.addEventListener("keydown", interrupt);
    return () => window.removeEventListener("keydown", interrupt);
  }, [interruptible, session]);

  async function start() {
    if (!setup || !device) return;
    setPending("start");
    setProblem(null);
    try {
      const id = await invoke<number>("voice_conversation_start", {
        request: { graph: setup.graph, device, mode, conversationId },
      });
      if (!mounted.current) {
        await invoke("voice_conversation_control", { id, control: "stop" });
        return;
      }
      activeSession.current = id;
      settled.current = 0;
      setView(null);
      setSession(id);
    } catch (error) {
      if (mounted.current) setProblem(errorMessage(error));
    } finally {
      if (mounted.current) setPending(null);
    }
  }

  async function control(action: Control) {
    if (session === null) return;
    if (action === "stop") setPending("stop");
    try {
      await invoke("voice_conversation_control", { id: session, control: action });
    } catch (error) {
      setProblem(errorMessage(error));
      setPending(null);
    }
  }

  return (
    <section className="live-voice" aria-label="Voice conversation">
      <div className="live-voice-controls">
        {active ? (
          <>
            <span ref={indicator} className="caption-status caption-marked" role="status">
              <i aria-hidden="true" />
              {!view?.microphoneOpen ? "Connecting microphone" : view.listening ? "Microphone on" : "Microphone input paused"}
            </span>
            <span className="hint">{pending === "stop" ? "Stopping" : phaseLabel[phase]}</span>
            <button type="button" className="secondary-button small" disabled={!interruptible || pending === "stop"}
              title="Alt+Shift+I" aria-keyshortcuts="Alt+Shift+I" onClick={() => void control("interrupt")}>Interrupt</button>
            <button type="button" className="secondary-button small" disabled={pending === "stop"}
              onClick={() => void control("stop")}>Stop</button>
          </>
        ) : (
          <>
            <label>Microphone
              <select value={device} disabled={loading || !!pending} onChange={(event) => setDevice(event.target.value)}>
                {!device && <option value="">{loading ? "Checking devices…" : "No microphone available"}</option>}
                {setup?.devices.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
              </select>
            </label>
            {(!device || view?.notice) && !loading && <button type="button" className="ghost-button small" onClick={() => void discover()}>Refresh</button>}
            <label>Mode
              <select value={mode} disabled={!!pending} onChange={(event) => setMode(event.target.value as Mode)}>
                <option value="speakers">Speakers</option>
                <option value="headphones">Headphones</option>
              </select>
            </label>
            <button type="button" className="primary-button small" disabled={loading || !device || !!pending || !!blocked}
              title={blocked ?? undefined} onClick={() => void start()}>{pending === "start" ? "Starting…" : "Start"}</button>
          </>
        )}
      </div>
      {!active && blocked && <p className="hint" role="status">{blocked}</p>}
      {!active && !view?.receipt && <p className="hint">
        {mode === "speakers" ? "Interrupt with the button or Alt+Shift+I." : "Speak to interrupt. Use this mode only with headphones."}
        {" "}Voice output uses an English voice. Keep this window focused.
      </p>}
      {(problem || view?.notice) && <p className="error-text" role="alert">{problem ?? view?.notice}</p>}
      {(view?.transcript || view?.answer) && (
        <div className="live-voice-turn">
          {view.transcript && <p><strong>You</strong> {view.transcript}</p>}
          {view.answer && <p><strong>Assistant</strong> {view.answer}</p>}
        </div>
      )}
      {view?.readingNotice && <p className="hint" role="status">{view.readingNotice}</p>}
      {active && view && <VoiceScreen status={screen} view={view}
        onInclude={(include) => { setProblem(null); void control(include ? "include_screen" : "exclude_screen"); }} />}
      {view?.conversationId != null && view.settled > 0 && view.conversationId !== conversationId && (
        <button type="button" className="link-button" onClick={() => onOpen(view.conversationId!)}>Open saved chat</button>
      )}
      {view?.receipt && <details className="hint">
        <summary>Session receipt</summary>
        <p>{view.receipt.mode === "speakers" ? "Speakers" : "Headphones"} · {view.receipt.turns} turns · {view.receipt.interruptions} interruptions
          {view.receipt.skippedSegments > 0 && ` · Parts not read aloud: ${view.receipt.skippedSegments}`}</p>
        <p>Started by you · {view.receipt.stopReason.replaceAll("_", " ")} · On device · {view.receipt.transmittedGroups} sent</p>
      </details>}
    </section>
  );
}
