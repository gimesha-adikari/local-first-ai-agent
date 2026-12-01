import { invoke } from "@tauri-apps/api/core";
import { useEffect, useRef, useState, type RefObject } from "react";
import {
  approveAndStart, clock, configFrom, draftFrom, indicatorText, keyActions, span, timeLeft,
  type CloudConfig, type CloudDraft, type CloudPhase, type CloudReceipt, type CloudSettings, type CloudSnapshot,
  type Disclosure, type Microphones,
} from "./cloud-voice";
import { CloudIcon } from "./icons";
import { errorMessage } from "./inference";
import { indicatorVisible } from "./translation";
import { Callout, Dialog, Switch } from "./ui";

const phaseLabel: Record<CloudPhase, string> = {
  connecting: "Connecting", listening: "Listening", thinking: "Waiting for a reply", speaking: "Speaking",
  stopped: "Stopped",
};

export function CloudSettingsForm({
  enabled, draft, saving, loading = false, problem, saved, onEnabled, onDraft, onSave,
}: {
  /** The saved settings are not here yet, so nothing may be changed. */
  loading?: boolean;
  enabled: boolean;
  draft: CloudDraft;
  saving: boolean;
  problem: string | null;
  saved: boolean;
  onEnabled: (enabled: boolean) => void;
  onDraft: (draft: CloudDraft) => void;
  onSave: () => void;
}) {
  const change = (changes: Partial<CloudDraft>) => onDraft({ ...draft, ...changes });
  const locked = saving || loading;
  return (
    <section className="settings-section">
      <p className="hint">
        A cloud voice session sends your microphone audio, which may include other people's voices, to the server you
        choose. Optional and off unless you turn it on. Voice conversation on this computer is separate, and neither ever
        takes the other's place.
      </p>
      <Switch label="Allow cloud voice sessions" checked={enabled} disabled={locked}
        description="Adds Cloud voice to Chat. Every session still asks before it starts." onChange={onEnabled} />
      <div className="fields-grid">
        <label className="field field-wide"><span>Server address</span>
          <input type="text" value={draft.url} disabled={locked} placeholder="wss://" spellCheck={false}
            autoComplete="off" onChange={(event) => change({ url: event.target.value })} />
        </label>
        <label className="field"><span>Model identifier <small>as the server names it</small></span>
          <input type="text" value={draft.model} disabled={locked} spellCheck={false} autoComplete="off"
            onChange={(event) => change({ model: event.target.value })} />
        </label>
        <label className="field"><span>What the server keeps <small>declared by you</small></span>
          <select value={draft.retention} disabled={locked}
            onChange={(event) => change({ retention: event.target.value as CloudDraft["retention"] })}>
            <option value="">Choose…</option>
            <option value="none">Nothing</option>
            <option value="provider_policy">Data under its own policy</option>
          </select>
        </label>
        <label className="field"><span>Audio mode</span>
          <select value={draft.mode} disabled={locked}
            onChange={(event) => change({ mode: event.target.value as CloudDraft["mode"] })}>
            <option value="speakers">Speakers</option>
            <option value="headphones">Headphones</option>
          </select>
        </label>
        <label className="field"><span>Session length <small>minutes, up to 30</small></span>
          <input type="number" min={1} max={30} step={1} value={draft.minutes} disabled={locked}
            onChange={(event) => change({ minutes: event.target.value })} />
        </label>
      </div>
      <p className="hint">This app can't check what you declare about the server.</p>
      {problem && <p className="error-text" role="alert">{problem}</p>}
      <div className="setting-row">
        <p className="hint" role="status">{saved ? "Saved." : ""}</p>
        <button type="button" className="primary-button small" disabled={locked} onClick={onSave}>
          {saving ? "Saving…" : "Save cloud voice settings"}
        </button>
      </div>
    </section>
  );
}

export function CloudKeySection({ host, present, busy, changed, problem, onAdd, onDelete }: {
  /** The saved server, or null while none is saved. */
  host: string | null;
  present: boolean | null;
  busy: boolean;
  /** The address in the form differs from the saved one. */
  changed: boolean;
  problem: string | null;
  onAdd: () => void;
  onDelete: () => void;
}) {
  return (
    <section className="settings-section">
      <h4>API key</h4>
      <p className="hint">
        The key is typed into a separate system dialog and kept in your system keyring. It is never shown in this window.
      </p>
      {host === null ? <p className="hint">Save the server address first.</p> : (
        <>
          <p className="hint" role="status">{present === null ? `Key for ${host}: not checked.`
            : present ? `A key is saved in your keyring for ${host}.` : `No key is saved for ${host}.`}</p>
          {changed && <p className="hint">Save the new server address to manage its key.</p>}
          <div className="dialog-actions">
            <button type="button" className="secondary-button small" disabled={busy || changed} onClick={onAdd}>
              {present ? "Replace key…" : "Add key…"}
            </button>
            {present && (
              <button type="button" className="ghost-button small" disabled={busy || changed} onClick={onDelete}>
                Delete key
              </button>
            )}
          </div>
        </>
      )}
      {problem && <p className="error-text" role="alert">{problem}</p>}
    </section>
  );
}

function hostOf(url: string) {
  try {
    return new URL(url).host || url;
  } catch {
    return url;
  }
}

/** The Cloud voice category of Settings. */
export function CloudVoiceSettings() {
  const [saved, setSaved] = useState<CloudConfig | null>(null);
  const [enabled, setEnabled] = useState(false);
  const [draft, setDraft] = useState(() => draftFrom(null));
  const [saving, setSaving] = useState(false);
  const [done, setDone] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);
  const [present, setPresent] = useState<boolean | null>(null);
  const [keyBusy, setKeyBusy] = useState(false);
  const [keyProblem, setKeyProblem] = useState<string | null>(null);
  const url = saved?.settings?.url ?? null;

  useEffect(() => {
    let mounted = true;
    invoke<CloudConfig>("cloud_voice_settings").then((config) => {
      if (!mounted) return;
      setSaved(config);
      setEnabled(config.enabled);
      setDraft(draftFrom(config.settings));
    }).catch((failure: unknown) => { if (mounted) setProblem(errorMessage(failure)); });
    return () => { mounted = false; };
  }, []);

  useEffect(() => {
    setPresent(null);
    setKeyProblem(null);
    if (url === null) return;
    let mounted = true;
    keyActions(url).present().then((value) => { if (mounted) setPresent(value); })
      .catch((failure: unknown) => { if (mounted) setKeyProblem(errorMessage(failure)); });
    return () => { mounted = false; };
  }, [url]);

  async function save() {
    setSaving(true);
    setDone(false);
    setProblem(null);
    const config = configFrom(enabled, draft);
    try {
      await invoke("cloud_voice_settings_save", { config });
      setSaved(config);
      setDraft(draftFrom(config.settings));
      setDone(true);
    } catch (failure) {
      setProblem(errorMessage(failure));
    } finally {
      setSaving(false);
    }
  }

  async function key(action: "add" | "remove") {
    if (url === null) return;
    setKeyBusy(true);
    setKeyProblem(null);
    const actions = keyActions(url);
    try {
      await actions[action]();
      setPresent(await actions.present());
    } catch (failure) {
      setKeyProblem(errorMessage(failure));
    } finally {
      setKeyBusy(false);
    }
  }

  return (
    <div className="settings-stack">
      <CloudSettingsForm enabled={enabled} draft={draft} saving={saving} loading={saved === null} problem={problem}
        saved={done} onSave={() => void save()}
        onEnabled={(value) => { setEnabled(value); setDone(false); }}
        onDraft={(value) => { setDraft(value); setDone(false); }} />
      <CloudKeySection host={url === null ? null : hostOf(url)} present={present} busy={keyBusy}
        changed={url !== null && draft.url.trim() !== url} problem={keyProblem}
        onAdd={() => void key("add")} onDelete={() => void key("remove")} />
    </div>
  );
}

/** What the person reads before the system confirmation. */
export function CloudGrantDialog({ disclosure, pending, onStart, onCancel }: {
  disclosure: Disclosure;
  pending: boolean;
  onStart: () => void;
  onCancel: () => void;
}) {
  return (
    <Dialog title="Start cloud voice session?" onClose={onCancel} busy={pending}>
      <dl className="cloud-disclosure">
        <dt>Destination</dt><dd>{disclosure.destination}</dd>
        <dt>Data sent</dt><dd>{disclosure.data}</dd>
        <dt>Model</dt><dd>{disclosure.model}</dd>
        <dt>Retention</dt><dd>{disclosure.retentionNotice}</dd>
        <dt>Time limits</dt>
        <dd>{`Ends after ${span(disclosure.capSeconds)}, or after ${span(disclosure.idleSeconds)} without speech. `
          + `Only you can renew it, up to ${span(disclosure.maxTotalSeconds)} in all.`}</dd>
      </dl>
      <p className="hint">A system confirmation follows. Nothing is sent before you accept it.</p>
      <div className="dialog-actions">
        <button type="button" className="ghost-button" data-autofocus disabled={pending} onClick={onCancel}>Cancel</button>
        <button type="button" className="primary-button" disabled={pending} onClick={onStart}>
          {pending ? "Waiting for confirmation…" : "Start"}
        </button>
      </div>
    </Dialog>
  );
}

export function CloudStartControls({ setup, device, loading, pending, settings, onDevice, onRefresh, onReview }: {
  setup: Microphones | null;
  device: string;
  loading: boolean;
  pending: boolean;
  settings: CloudSettings | null;
  onDevice: (device: string) => void;
  onRefresh: () => void;
  onReview: () => void;
}) {
  return (
    <>
      <div className="live-voice-controls">
        <label>Microphone
          <select value={device} disabled={loading || pending} onChange={(event) => onDevice(event.target.value)}>
            {!device && <option value="">{loading ? "Checking devices…" : "No microphone available"}</option>}
            {setup?.devices.map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
          </select>
        </label>
        {!device && !loading && <button type="button" className="ghost-button small" onClick={onRefresh}>Refresh</button>}
        <button type="button" className="primary-button small" disabled={loading || pending || !device || !settings}
          onClick={onReview}>Review and start…</button>
      </div>
      {settings && <p className="hint">
        Sends microphone audio to {hostOf(settings.url)}.{" "}
        {settings.mode === "speakers" ? "Speakers: interrupt with the button or Alt+Shift+I."
          : "Headphones: speak to interrupt. Use this mode only with headphones."}
        {" "}Keep this window focused.
      </p>}
    </>
  );
}

export function CloudSessionView({ view, indicator, pending, onInterrupt, onRenew, onStop }: {
  view: CloudSnapshot | null;
  indicator: RefObject<HTMLSpanElement | null> | null;
  pending: "stop" | "renew" | null;
  onInterrupt: () => void;
  onRenew: () => void;
  onStop: () => void;
}) {
  const interruptible = view?.phase === "thinking" || view?.phase === "speaking";
  return (
    <>
      <div className="live-voice-controls">
        <span ref={indicator} className="cloud-indicator" role="status">
          <CloudIcon size={14} />{indicatorText(view)}
        </span>
        <span className="hint">{pending === "stop" ? "Stopping" : phaseLabel[view?.phase ?? "connecting"]}</span>
        {view && <span className="hint">{timeLeft(view.remainingMs)}</span>}
        <button type="button" className="secondary-button small" disabled={!interruptible || pending !== null}
          title="Alt+Shift+I" aria-keyshortcuts="Alt+Shift+I" onClick={onInterrupt}>Interrupt</button>
        <button type="button" className="secondary-button small" disabled={!view?.connected || pending !== null}
          title="Asks you to confirm more time" onClick={onRenew}>Renew</button>
        <button type="button" className="secondary-button small" disabled={pending === "stop"} onClick={onStop}>Stop</button>
      </div>
      {view?.reply && (
        <div className="live-voice-turn">
          <p><strong>Reply</strong> {view.reply.text}{view.reply.interrupted && " (interrupted)"}</p>
          <p className="hint">Not saved. It is cleared when the session ends.</p>
        </div>
      )}
    </>
  );
}

/** Metadata about past sessions. It holds no audio and no text of either side. */
export function CloudReceipts({ receipts }: { receipts: CloudReceipt[] }) {
  if (!receipts.length) return null;
  const words = (value: string) => value.replaceAll("_", " ");
  return (
    <details className="hint cloud-receipts">
      <summary>Cloud voice history ({receipts.length})</summary>
      <p>Kept until the app closes. No audio or text is stored.</p>
      <ul>
        {[...receipts].reverse().map((receipt) => (
          <li key={receipt.id}>
            <p>{receipt.destinationHost} · {receipt.model}</p>
            <p>{words(receipt.stopReason)} · {clock(receipt.durationMs)}
              {receipt.error && ` · error: ${words(receipt.error)}`}</p>
            <p>{receipt.transmission === "unsent" ? "Nothing left this computer."
              : receipt.transmission === "unknown" ? "Whether data was sent could not be confirmed."
                : `${Math.round(receipt.audioSentMs / 1000)} s of audio sent (${Math.round(receipt.bytesSent / 1024)} KiB) · `
                  + `${Math.round(receipt.audioReceivedMs / 1000)} s received`}</p>
            <p>{receipt.turns} turns · {receipt.interruptions} interruptions · {receipt.renewals} renewals</p>
            <p>{receipt.retentionNotice}</p>
          </li>
        ))}
      </ul>
    </details>
  );
}

/** The Cloud voice panel of the main window. */
export default function CloudVoice({ settings, onActive }: {
  /** The saved settings, as last read. Each review reads the engine's own. */
  settings: CloudSettings;
  onActive: (active: boolean) => void;
}) {
  const [setup, setSetup] = useState<Microphones | null>(null);
  const [loading, setLoading] = useState(true);
  const [device, setDevice] = useState("");
  const [proposal, setProposal] = useState<{ id: number; disclosure: Disclosure } | null>(null);
  const [session, setSession] = useState<number | null>(null);
  const [view, setView] = useState<CloudSnapshot | null>(null);
  const [pending, setPending] = useState<"review" | "start" | "stop" | "renew" | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [receipts, setReceipts] = useState<CloudReceipt[]>([]);
  const indicator = useRef<HTMLSpanElement>(null);
  const activeSession = useRef<number | null>(null);
  const mounted = useRef(false);
  const activeHandler = useRef(onActive);
  useEffect(() => { activeHandler.current = onActive; }, [onActive]);

  const active = session !== null && view?.phase !== "stopped";
  const interruptible = view?.phase === "thinking" || view?.phase === "speaking";
  useEffect(() => { activeHandler.current(active); }, [active]);

  function refreshReceipts() {
    invoke<CloudReceipt[]>("cloud_voice_receipts")
      .then((list) => { if (mounted.current) setReceipts(list); })
      .catch(() => {});
  }

  async function discover() {
    setLoading(true);
    setProblem(null);
    try {
      // The same microphones as local voice. Listing them opens none.
      const next = await invoke<Microphones>("voice_conversation_setup");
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

  const stop = (id: number) => invoke("cloud_voice_control", { id, control: "stop" });

  useEffect(() => {
    mounted.current = true;
    void discover();
    refreshReceipts();
    return () => {
      mounted.current = false;
      const id = activeSession.current;
      if (id !== null) void stop(id).catch(() => {});
      activeHandler.current(false);
    };
  }, []);

  useEffect(() => {
    if (session === null) return;
    let disposed = false;
    let timer: number;
    async function poll() {
      try {
        const next = await invoke<CloudSnapshot | null>("cloud_voice_update", {
          id: session, indicator: indicatorVisible(indicator.current),
        });
        if (disposed) return;
        if (!next) throw new Error("The cloud voice session ended.");
        setView(next);
        if (next.phase === "stopped") {
          activeSession.current = null;
          setPending(null);
          refreshReceipts();
          return;
        }
        timer = window.setTimeout(() => void poll(), 50);
      } catch (error) {
        if (disposed) return;
        void stop(session!).catch(() => {});
        activeSession.current = null;
        setSession(null);
        setView(null);
        setPending(null);
        setProblem(errorMessage(error));
        refreshReceipts();
      }
    }
    void poll();
    return () => { disposed = true; window.clearTimeout(timer); };
  }, [session]);

  async function control(action: "stop" | "interrupt") {
    if (session === null) return;
    if (action === "stop") setPending("stop");
    try {
      await invoke("cloud_voice_control", { id: session, control: action });
    } catch (error) {
      setProblem(errorMessage(error));
      setPending(null);
    }
  }

  useEffect(() => {
    if (!interruptible || session === null) return;
    const interrupt = (event: KeyboardEvent) => {
      if (!event.altKey || !event.shiftKey || event.ctrlKey || event.metaKey || event.code !== "KeyI" || event.repeat) return;
      event.preventDefault();
      void control("interrupt");
    };
    window.addEventListener("keydown", interrupt);
    return () => window.removeEventListener("keydown", interrupt);
  }, [interruptible, session]);

  async function renew() {
    if (session === null) return;
    setPending("renew");
    setProblem(null);
    try {
      await invoke("cloud_voice_renew", { id: session });
    } catch (error) {
      if (mounted.current) setProblem(errorMessage(error));
    } finally {
      if (mounted.current) setPending((current) => current === "renew" ? null : current);
    }
  }

  async function review() {
    setPending("review");
    setProblem(null);
    try {
      const next = await invoke<{ id: number; disclosure: Disclosure }>("cloud_voice_propose");
      if (mounted.current) setProposal(next);
    } catch (error) {
      if (mounted.current) setProblem(errorMessage(error));
    } finally {
      if (mounted.current) setPending(null);
    }
  }

  function cancel() {
    if (proposal) void invoke("cloud_voice_discard", { id: proposal.id }).catch(() => {});
    setProposal(null);
  }

  async function start() {
    if (!proposal || !setup || !device) return;
    setPending("start");
    setProblem(null);
    try {
      const id = await approveAndStart(proposal.id, { graph: setup.graph, device }, () => mounted.current);
      if (id === null) return;
      if (!mounted.current) {
        await stop(id);
        return;
      }
      activeSession.current = id;
      setView(null);
      setSession(id);
    } catch (error) {
      if (mounted.current) setProblem(errorMessage(error));
    } finally {
      // The dialog has to be gone for the indicator to be seen.
      if (mounted.current) {
        setProposal(null);
        setPending(null);
      }
    }
  }

  return (
    <section className="live-voice cloud-voice" aria-label="Cloud voice">
      {active ? (
        <CloudSessionView view={view} indicator={indicator}
          pending={pending === "stop" || pending === "renew" ? pending : null}
          onInterrupt={() => void control("interrupt")} onRenew={() => void renew()}
          onStop={() => void control("stop")} />
      ) : (
        <CloudStartControls setup={setup} device={device} loading={loading} pending={pending !== null}
          settings={settings} onDevice={setDevice} onRefresh={() => void discover()} onReview={() => void review()} />
      )}
      {problem && <p className="error-text" role="alert">{problem}</p>}
      {view?.notice && <Callout tone="warning" role="alert">{view.notice}</Callout>}
      <CloudReceipts receipts={receipts} />
      {proposal && (
        <CloudGrantDialog disclosure={proposal.disclosure} pending={pending === "start"}
          onStart={() => void start()} onCancel={cancel} />
      )}
    </section>
  );
}
