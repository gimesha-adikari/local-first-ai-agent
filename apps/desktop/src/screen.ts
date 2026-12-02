// What the window knows about screen watching and the questions asked of it.
// The host decides everything; these only say it in words. Questions and
// answers are held here, in memory, and never saved.

export type ScreenModelState =
  | { state: "awaiting_screen" }
  | { state: "waiting_for_voice" }
  | { state: "loading" }
  | { state: "ready" }
  | { state: "failed"; code: string; message: string }
  | { state: "ended" };

export type ScreenLiveStatus = {
  status: {
    id: number;
    source: "synthetic" | "portal_screen" | "microphone";
    remainingMs: number;
    phase:
      | { phase: "running" }
      | { phase: "closing"; reason: string }
      | { phase: "closed"; receipt: { reason: string } };
  };
  sourceReady: boolean;
  sourceReleased: boolean;
  screen: { lease: number; model: ScreenModelState; preload: { totalMs: number } | null } | null;
  voiceActive: boolean;
};

export type ScreenReply = {
  receipt: {
    outcome: string;
    refusal: string | null;
    cancelReason?: "voice_started" | null;
    frame: "settled" | "changing" | null;
  };
  answer: { text: string; cut: boolean; imageOnly: boolean } | null;
  error: { code: string; message: string } | null;
};

export type WatchView =
  | { kind: "off" }
  | { kind: "choosing"; id: number }
  | { kind: "watching"; id: number; remainingMs: number }
  | { kind: "stopping"; id: number }
  | { kind: "ended"; reason: string };

export const screenCopy = {
  sends: "Include my screen sends your typed question, one current picture of the shared screen and the text read from it to the screen model on this computer, not the selected chat provider. Earlier messages, attached files, documents and web search are left out.",
  // Screen content is never persisted, so neither is anything asked about it.
  notSaved: "Screen questions and answers are not saved.",
  cleared: "They are cleared when watching ends.",
  accuracy: "Exact on-screen text is reliable. Highlights, counts and layout on dense screens are best-effort.",
  limit: "Watching lasts at most 10 minutes. Only you can renew it, with Allow 10 more minutes. Fullscreen apps can hide GNOME's top-bar sharing indicator.",
  excluded: "The microphone and camera are not part of this.",
};

const endings: Record<string, string> = {
  user_stopped: "You stopped screen watching.",
  lease_expired: "The 10 minutes ran out. Start again to keep watching.",
  revoked: "Screen sharing was ended outside the app.",
  source_ended: "The shared screen stopped.",
  provider_error: "Screen watching failed.",
};

export const endedText = (reason: string) => endings[reason] ?? "Screen watching ended.";

export function watchView(live: ScreenLiveStatus | null): WatchView {
  if (!live || live.status.source !== "portal_screen") return { kind: "off" };
  const { id, phase, remainingMs } = live.status;
  if (phase.phase === "running") {
    return live.sourceReady ? { kind: "watching", id, remainingMs } : { kind: "choosing", id };
  }
  if (phase.phase === "closed" && live.sourceReleased) return { kind: "ended", reason: phase.receipt.reason };
  return { kind: "stopping", id };
}

/** The watch whose answers may still be shown. */
export function watchLease(live: ScreenLiveStatus | null) {
  const view = watchView(live);
  return view.kind === "watching" ? view.id : null;
}

type Availability = {
  status: ScreenLiveStatus | null; dictated: boolean;
  /** A cloud voice session is what holds screen questions back. */
  cloud?: boolean;
};

/** Why the watched screen can't be asked about, whoever is asking, or `null`. */
function watchBlock(status: ScreenLiveStatus | null): string | null {
  const view = watchView(status);
  if (view.kind === "choosing") return "Choose a screen to share first.";
  if (view.kind !== "watching") return "Start screen watching to use this.";
  const model = status!.screen?.model;
  if (model?.state === "failed") return `The screen model couldn't load. ${model.message}`;
  if (!model || model.state === "ended") return "Start screen watching to use this.";
  return null;
}

/** Why Include my screen can't be used in Chat now, or `null` when it can. */
export function screenToggleBlock({ status, dictated, cloud }: Availability): string | null {
  if (watchView(status).kind === "watching" && status!.voiceActive) {
    return cloud ? "Not available during a cloud voice session." : "Not available during a voice conversation or reply.";
  }
  return watchBlock(status) ?? (dictated ? "Only a typed question can include your screen." : null);
}

/**
 * Why a local voice conversation can't include the screen now, or `null` when
 * it can. The conversation being voice is no reason.
 */
export const voiceScreenBlock = (status: ScreenLiveStatus | null) => watchBlock(status);

/** Why a message with the toggle on can't be sent as it stands. */
export function screenSendBlock({ research, attachments, documents, ...availability }: Availability & {
  research: boolean; attachments: number; documents: boolean;
}): string | null {
  const unavailable = screenToggleBlock(availability);
  if (unavailable) return `${unavailable} Turn off Include my screen to send this as ordinary Chat.`;
  const extra = research ? "Search" : attachments ? "attached files" : documents ? "documents" : null;
  return extra ? `A screen question can't use ${extra}. Turn off ${extra === "Search" ? "Search" : `the ${extra}`} or Include my screen.` : null;
}

/**
 * Whether the composer may send a screen question. A blocked one is never sent,
 * and never turned into ordinary Chat. `idle` is that nothing else is running.
 */
export function screenCanSend({ idle, draft, blocked, threadOpen }: {
  idle: boolean; draft: string; blocked: string | null; threadOpen: boolean;
}) {
  return idle && !!draft.trim() && !blocked && threadOpen;
}

/** What the composer says while a screen question is in play, if anything. */
export function screenComposerStatus({ asking, stopping, included, busy, blocked }: {
  asking: boolean; stopping: boolean; included: boolean; busy: boolean; blocked: string | null;
}) {
  if (asking) return stopping ? "Stopping…" : "Answering a screen question. Stop ends only this question.";
  if (!included || busy) return null;
  return blocked ?? `Your question and the current screen go to the local screen model. ${screenCopy.notSaved}`;
}

export function modelText(model: ScreenModelState, preload: { totalMs: number } | null) {
  switch (model.state) {
    case "awaiting_screen": return "The screen model loads once your screen is shared.";
    case "waiting_for_voice": return "Waiting for voice: the screen model loads when voice finishes.";
    case "loading": return "Loading the screen model… A question sent now waits for it.";
    case "ready": return preload ? `Screen model ready (loaded in ${(preload.totalMs / 1000).toFixed(1)} s)` : "Screen model ready";
    case "failed": return `The screen model couldn't load. ${model.message}`;
    case "ended": return "The screen model is unloaded.";
  }
}

export function remainingText(milliseconds: number) {
  const seconds = Math.ceil(Math.max(0, milliseconds) / 1000);
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")} left`;
}

export type ScreenTurn = {
  key: number;
  lease: number;
  /** The thread it was asked in, and how many saved turns preceded it. */
  scope: string;
  after: number;
  question: string;
  text: string;
  state: "asking" | "answered" | "failed";
  cut: boolean;
  imageOnly: boolean;
  changing: boolean;
  note: string | null;
};

export function startTurn(asked: Pick<ScreenTurn, "key" | "lease" | "scope" | "after" | "question">): ScreenTurn {
  return { ...asked, text: "", state: "asking", cut: false, imageOnly: false, changing: false, note: null };
}

const update = (turns: ScreenTurn[], key: number, change: (turn: ScreenTurn) => Partial<ScreenTurn>) =>
  turns.map((turn) => (turn.key === key ? { ...turn, ...change(turn) } : turn));

export const appendPiece = (turns: ScreenTurn[], key: number, piece: string) =>
  update(turns, key, (turn) => (turn.state === "asking" ? { text: turn.text + piece } : {}));

/** A refused question was never taken up: its turn goes and the reason is returned. */
export function settleTurn(turns: ScreenTurn[], key: number, { receipt, answer, error }: ScreenReply) {
  const message = error?.message ?? "The screen question failed.";
  if (receipt.outcome === "refused") return { turns: turns.filter((turn) => turn.key !== key), refusal: message };
  const changing = receipt.frame === "changing";
  const next = update(turns, key, () => answer
    ? { state: "answered", text: answer.text, cut: answer.cut, imageOnly: answer.imageOnly, changing }
    : {
      state: "failed", changing,
      // The host says why when it wasn't the person who stopped it.
      note: receipt.outcome === "cancelled" && !receipt.cancelReason ? "Stopped. The answer is incomplete." : message,
    });
  return { turns: next, refusal: null };
}

/** What showing a screen question and its answer needs, typed or spoken. */
export type ShownScreenTurn = Pick<ScreenTurn,
  "key" | "question" | "text" | "state" | "cut" | "imageOnly" | "changing" | "note">;

export function answerMarkers(turn: ShownScreenTurn) {
  if (turn.state !== "answered") return [];
  return [
    "From your screen",
    turn.cut && "Cut off at the length limit",
    turn.imageOnly && "Picture only: the screen's text wasn't used",
    turn.changing && "The screen was still changing",
  ].filter((marker): marker is string => !!marker);
}

export function keepLease(turns: ScreenTurn[], lease: number | null) {
  return turns.every((turn) => turn.lease === lease) ? turns : turns.filter((turn) => turn.lease === lease);
}

export const rescope = (turns: ScreenTurn[], from: string, to: string) =>
  turns.map((turn) => (turn.scope === from ? { ...turn, scope: to } : turn));

/** Slot `n` holds the answers that follow the first `n` saved turns of a thread. */
export function placeTurns(turns: ScreenTurn[], scope: string, saved: number) {
  const slots: ScreenTurn[][] = Array.from({ length: saved + 1 }, () => []);
  for (const turn of turns) {
    if (turn.scope === scope) slots[Math.min(turn.after, saved)].push(turn);
  }
  return slots;
}
