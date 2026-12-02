import { Channel, invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";
import { MonitorIcon, Spinner } from "./icons";
import { errorMessage } from "./inference";
import {
  answerMarkers, appendPiece, endedText, keepLease, modelText, remainingText, rescope, screenCopy, settleTurn,
  startTurn, watchLease, watchView, type ScreenLiveStatus, type ScreenReply, type ScreenTurn, type ShownScreenTurn,
} from "./screen";

type Control = "start" | "renew" | "stop";

/** Why a question came back without being answered, for the composer to report. */
export type ScreenSetback = { title: string; detail: string };

/**
 * The window's view of screen watching. The host owns the watch; this polls it
 * and keeps the questions asked of it in memory until the watch ends.
 */
export function useScreenWatch(supported: boolean, known: ScreenLiveStatus | null = null) {
  // `known` is what the host last said, until the first poll answers.
  const [status, setStatus] = useState<ScreenLiveStatus | null>(known);
  const [open, setOpen] = useState(false);
  const [pending, setPending] = useState<Control | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [included, setIncluded] = useState(false);
  const [turns, setTurns] = useState<ScreenTurn[]>([]);
  const [asking, setAsking] = useState(false);
  const [stopping, setStopping] = useState(false);
  const inFlight = useRef(false);
  const keys = useRef(0);

  const view = watchView(status);
  const lease = watchLease(status);
  const active = view.kind === "choosing" || view.kind === "watching" || view.kind === "stopping";
  const polling = active || asking || pending !== null;

  useEffect(() => {
    if (!supported) return;
    let disposed = false;
    let timer: number | undefined;
    async function poll() {
      try {
        const next = await invoke<ScreenLiveStatus | null>("live_session_status");
        if (disposed) return;
        setStatus(next);
      } catch (error) {
        // The last known state stays shown: watching is never reported as off on a guess.
        if (!disposed) setProblem(errorMessage(error));
      }
      if (polling && !disposed) timer = window.setTimeout(() => void poll(), 500);
    }
    void poll();
    return () => { disposed = true; window.clearTimeout(timer); };
  }, [supported, polling]);

  useEffect(() => { setTurns((current) => keepLease(current, lease)); }, [lease]);

  async function control(action: Control) {
    const id = status?.status.id;
    if (action !== "start" && id === undefined) return;
    setPending(action);
    setProblem(null);
    try {
      setStatus(await (action === "start" ? invoke<ScreenLiveStatus>("live_session_open", { kind: "screen" })
        : invoke<ScreenLiveStatus>(action === "renew" ? "live_session_renew_screen" : "live_session_close", { id })));
    } catch (error) {
      setProblem(errorMessage(error));
    } finally {
      setPending(null);
    }
  }

  async function ask({ question, dictation, scope, after }: {
    question: string; dictation: string | null; scope: string; after: number;
  }): Promise<ScreenSetback | null> {
    if (lease === null || inFlight.current) {
      return { title: "Screen question not sent", detail: "The screen can't be asked about now." };
    }
    inFlight.current = true;
    setAsking(true);
    setStopping(false);
    const key = ++keys.current;
    setTurns((current) => [...current, startTurn({ key, lease, scope, after, question })]);
    const events = new Channel<{ text: string }>((piece) => {
      setTurns((current) => appendPiece(current, key, piece.text));
    });
    try {
      const reply = await invoke<ScreenReply>("screen_ask", {
        question, dictation: dictation ?? undefined, events,
      });
      setTurns((current) => settleTurn(current, key, reply).turns);
      const { refusal } = settleTurn([], key, reply);
      if (refusal) return { title: "Screen question not sent", detail: refusal };
      if (reply.answer) return null;
      const now = await invoke<ScreenLiveStatus | null>("live_session_status");
      setStatus(now);
      return watchLease(now) === lease ? null
        : { title: "Screen watching ended", detail: "The question wasn't answered." };
    } catch (error) {
      setTurns((current) => current.filter((turn) => turn.key !== key));
      return { title: "Screen question not sent", detail: errorMessage(error) };
    } finally {
      inFlight.current = false;
      setAsking(false);
    }
  }

  async function cancel() {
    setStopping(true);
    try {
      await invoke("screen_ask_cancel");
    } catch (error) {
      setProblem(errorMessage(error));
      setStopping(false);
    }
  }

  const move = useCallback((from: string, to: string) => setTurns((current) => rescope(current, from, to)), []);

  return {
    status, active, visible: open || active, setOpen, pending, problem, control,
    included, setIncluded, turns, asking, stopping, ask, cancel, move,
  };
}

export type ScreenWatchController = ReturnType<typeof useScreenWatch>;

export function ScreenWatchPanel({ screen, unavailable }: {
  screen: ScreenWatchController;
  /** Why Include my screen can't be used now. */
  unavailable: string | null;
}) {
  const view = watchView(screen.status);
  const model = screen.status?.screen?.model;
  const busy = screen.pending !== null;
  return (
    <section className="live-voice" aria-label="Screen watching">
      <div className="live-voice-controls">
        {view.kind === "choosing" || view.kind === "watching" || view.kind === "stopping" ? (
          <>
            <span className={`caption-status${view.kind === "choosing" ? "" : " caption-marked"}`} role="status">
              {view.kind !== "choosing" && <i aria-hidden="true" />}
              {view.kind === "choosing" ? "Waiting for your screen choice"
                : view.kind === "watching" ? "Screen watching on" : "Stopping screen watching"}
            </span>
            {view.kind === "watching" && <span className="hint">{remainingText(view.remainingMs)}</span>}
            {view.kind === "watching" && (
              <button type="button" className="secondary-button small" disabled={busy}
                onClick={() => void screen.control("renew")}>Allow 10 more minutes</button>
            )}
            {view.kind !== "stopping" && (
              <button type="button" className="secondary-button small" disabled={screen.pending === "stop"}
                onClick={() => void screen.control("stop")}>Stop watching</button>
            )}
          </>
        ) : (
          <>
            <button type="button" className="primary-button small" disabled={busy}
              onClick={() => void screen.control("start")}>
              {screen.pending === "start" ? "Starting…" : "Start watching"}
            </button>
            <button type="button" className="ghost-button small" disabled={busy}
              onClick={() => screen.setOpen(false)}>Close</button>
          </>
        )}
      </div>
      {view.kind === "watching" && model && <p className="hint" role="status">{modelText(model, screen.status!.screen!.preload)}</p>}
      {view.kind === "ended" && <p className="hint" role="status">{endedText(view.reason)}</p>}
      {unavailable && <p className="hint">Include my screen: {unavailable}</p>}
      <p className="hint">{screenCopy.sends}</p>
      <p className="hint">{screenCopy.notSaved} {screenCopy.cleared}</p>
      <p className="hint">{screenCopy.accuracy} {screenCopy.limit} {screenCopy.excluded}</p>
      {screen.problem && <p className="error-text" role="alert">{screen.problem}</p>}
    </section>
  );
}

export function ScreenToggle({ screen, unavailable }: { screen: ScreenWatchController; unavailable: string | null }) {
  const blocked = !screen.included && !!unavailable;
  return (
    <button type="button" className="composer-pill" aria-pressed={screen.included} aria-disabled={blocked}
      title={unavailable ?? screenCopy.sends}
      // A blocked toggle opens the panel, which says why and how to start.
      onClick={() => {
        if (blocked) screen.setOpen(true);
        else screen.setIncluded(!screen.included);
      }}>
      <MonitorIcon size={14} /><span>Include my screen</span>
    </button>
  );
}

export function ScreenTurnView({ turn, loading }: { turn: ShownScreenTurn; loading: boolean }) {
  const markers = answerMarkers(turn);
  return (
    <div className="turn-group">
      <div className="user-turn" aria-label="You"><p>{turn.question}</p></div>
      <div className="assistant-turn" aria-label="Assistant">
        {markers.length > 0 && (
          <ul className="screen-markers">{markers.map((marker) => <li key={marker}>{marker}</li>)}</ul>
        )}
        {/* Plain text: the answer comes from whatever was on the screen. */}
        {turn.text && <p className="screen-answer">{turn.text}</p>}
        {turn.state === "asking" && !turn.text && (
          <p className="activity-live" role="status"><Spinner size={13} />
            {loading ? "Waiting for the screen model to load…" : "Looking at your screen…"}
          </p>
        )}
        {turn.note && <p className="error-text">{turn.note}</p>}
      </div>
    </div>
  );
}
