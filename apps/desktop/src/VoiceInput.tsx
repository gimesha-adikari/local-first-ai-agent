import { Channel, invoke } from "@tauri-apps/api/core";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { ChevronDownIcon, MicIcon, Spinner, StopIcon } from "./icons";
import { errorMessage } from "./inference";
import { IconButton } from "./ui";

type Device = { id: string; name: string };
type Setup = { modelAvailable: boolean; devices: Device[] };
type Speech = { text: string; language: string };
type VoiceEvent = { stage: "recording"; seconds: number; level: number } | { stage: "recognizing" };
type Session = { id: string; timer: number; cancelled: boolean };
type Phase = "idle" | "loading" | "setup" | "starting" | "recording" | "stopping" | "recognizing";

const languages = [
  ["", "Detect language"], ["en", "English"], ["es", "Spanish"], ["fr", "French"], ["de", "German"],
  ["it", "Italian"], ["pt", "Portuguese"], ["ar", "Arabic"], ["hi", "Hindi"], ["ta", "Tamil"],
  ["si", "Sinhala"], ["ja", "Japanese"], ["ko", "Korean"], ["zh", "Chinese"],
];

export function VoiceInput(props: {
  conversationId: number | null;
  scope: string;
  revision: () => number;
  disabled: boolean;
  onBusy: (busy: boolean) => void;
  onModels: () => void;
  onTranscript: (token: string, speech: Speech) => void;
}) {
  const { scope, disabled, onBusy } = props;
  const [phase, setPhase] = useState<Phase>("idle");
  const [setup, setSetup] = useState<Setup | null>(null);
  const [device, setDevice] = useState("");
  const [language, setLanguage] = useState("");
  const [meter, setMeter] = useState({ seconds: 0, level: 0 });
  const [notice, setNotice] = useState<string | null>(null);
  const current = useRef<Session | null>(null);
  const latest = useRef(props);
  const query = useRef(0);
  const indicator = useRef<HTMLSpanElement>(null);
  const phaseRef = useRef<Phase>("idle");

  useLayoutEffect(() => { latest.current = props; }, [props]);

  useEffect(() => {
    setPhase("idle");
    setSetup(null);
    setNotice(null);
    return () => {
      ++query.current;
      const active = current.current;
      if (active) {
        current.current = null;
        window.clearInterval(active.timer);
        void invoke("voice_cancel", { id: active.id }).catch(() => undefined);
      }
      onBusy(false);
    };
  }, [scope, disabled, onBusy]);

  async function open(direct: boolean) {
    setNotice(null);
    setPhase("loading");
    const request = ++query.current;
    try {
      const result = await invoke<Setup>("voice_setup");
      if (query.current !== request) return;
      setSetup(result);
      const selected = result.devices.some((entry) => entry.id === device)
        ? device : result.devices.length === 1 ? result.devices[0].id : "";
      setDevice(selected);
      if (direct && selected && result.modelAvailable) {
        void record(selected);
      } else {
        setPhase("setup");
      }
    } catch (failure) {
      if (query.current !== request) return;
      setNotice(errorMessage(failure));
      setPhase("idle");
    }
  }

  function cancel() {
    ++query.current;
    const active = current.current;
    if (active) {
      active.cancelled = true;
      window.clearInterval(active.timer);
      phaseRef.current = "stopping";
      setPhase("stopping");
      void invoke("voice_cancel", { id: active.id }).catch(() => undefined);
      return;
    }
    onBusy(false);
    setPhase("idle");
  }

  async function record(deviceId: string) {
    if (!deviceId || current.current) return;
    const id = Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join("");
    const conversationId = props.conversationId;
    const revision = props.revision();
    const events = new Channel<VoiceEvent>();
    const session: Session = { id, timer: 0, cancelled: false };
    current.current = session;
    phaseRef.current = "starting";
    setPhase("starting");
    setMeter({ seconds: 0, level: 0 });
    onBusy(true);
    events.onmessage = (event) => {
      if (current.current !== session || session.cancelled) return;
      if (event.stage === "recording") {
        if (phaseRef.current === "stopping") return;
        setMeter(event);
        phaseRef.current = "recording";
        setPhase("recording");
      } else {
        phaseRef.current = "recognizing";
        setPhase("recognizing");
      }
    };
    const indicatorVisible = () => document.visibilityState === "visible"
      && !!indicator.current?.getClientRects().length;
    try {
      // Let the indicator paint before asking the native host to open the stream.
      await new Promise<void>((resolve) =>
        requestAnimationFrame(() => requestAnimationFrame(() => resolve())));
      if (current.current !== session || session.cancelled) return;
      if (!indicatorVisible()) {
        cancel();
        return;
      }
      session.timer = window.setInterval(() => {
        if (current.current !== session || session.cancelled) return;
        if (!indicatorVisible() || latest.current.revision() !== revision) {
          cancel();
          return;
        }
        if (phaseRef.current !== "recognizing") {
          void invoke("voice_heartbeat", { id }).catch(() => { if (current.current === session) cancel(); });
        }
      }, 150);
      const result = await invoke<Speech>("voice_start", {
        request: { id, conversationId, device: deviceId, language: language || null }, events,
      });
      if (current.current === session && !session.cancelled && latest.current.scope === scope && latest.current.revision() === revision) {
        latest.current.onTranscript(id, result);
      } else {
        void invoke("voice_cancel", { id }).catch(() => undefined);
      }
    } catch (failure) {
      if (current.current === session && !session.cancelled) setNotice(errorMessage(failure));
    } finally {
      if (current.current === session) {
        current.current = null;
        window.clearInterval(session.timer);
        onBusy(false);
        setPhase("idle");
      }
    }
  }

  function stop() {
    const active = current.current;
    if (!active) return;
    phaseRef.current = "stopping";
    setPhase("stopping");
    void invoke("voice_stop", { id: active.id }).catch((failure) => {
      if (current.current !== active) return;
      cancel();
      setNotice(errorMessage(failure));
    });
  }

  const active = phase === "starting" || phase === "recording" || phase === "stopping" || phase === "recognizing";
  if (!navigator.userAgent.includes("Linux")) return null;
  return (
    <div className="voice-control">
      <IconButton label="Voice input" disabled={disabled || active || phase === "loading"}
        aria-expanded={phase === "setup"} onClick={phase === "setup" ? cancel : () => void open(true)}>
        {phase === "loading" ? <Spinner size={15} /> : <MicIcon size={17} />}
      </IconButton>
      <IconButton label="Voice input settings" className="voice-settings-toggle"
        aria-expanded={phase === "setup"} disabled={disabled || active || phase === "loading"}
        onClick={phase === "setup" ? cancel : () => void open(false)}>
        <ChevronDownIcon size={11} />
      </IconButton>
      {phase === "setup" && setup && (
        <div className="voice-setup" role="group" aria-label="Voice input setup">
          {!setup.modelAvailable ? <>
            <p>Install Whisper Base to transcribe speech on this device.</p>
            <button type="button" className="secondary-button small" onClick={() => { cancel(); props.onModels(); }}>Open Models</button>
          </> : !setup.devices.length ? <p>No microphone is available in PipeWire.</p> : <>
            <label>Microphone <select value={device} onChange={(event) => setDevice(event.currentTarget.value)}>
              <option value="" disabled>Choose a microphone</option>
              {setup.devices.map((entry) => <option key={entry.id} value={entry.id}>{entry.name}</option>)}
            </select></label>
            <label>Language <select value={language} onChange={(event) => setLanguage(event.currentTarget.value)}>
              {languages.map(([id, label]) => <option key={id} value={id}>{label}</option>)}
            </select></label>
            <button type="button" className="primary-button small" disabled={!device} onClick={() => void record(device)}>Record</button>
          </>}
          <button type="button" className="ghost-button small" onClick={cancel}>Close</button>
        </div>
      )}
      {active && (
        <div className="voice-status" data-listening={phase !== "recognizing"}>
          <span ref={indicator} className="voice-indicator" role="status">
            {phase === "recognizing" ? "Transcribing locally…" : phase === "starting" ? "Opening microphone…"
              : phase === "stopping" ? "Stopping microphone…" : "Recording"}
          </span>
          {phase === "recording" && <>
            <time>{Math.floor(meter.seconds)} / 30 s</time>
            <meter min={0} max={1} value={meter.level} aria-label="Microphone level" />
            <IconButton label="Stop recording" onClick={stop}><StopIcon size={13} /></IconButton>
          </>}
          <button type="button" className="ghost-button small" onClick={cancel} disabled={current.current?.cancelled}>Cancel voice input</button>
        </div>
      )}
      {notice && !active && <div className="voice-setup" role="alert">
        <p>{notice}</p><button type="button" className="ghost-button small" onClick={() => setNotice(null)}>Dismiss</button>
      </div>}
    </div>
  );
}
