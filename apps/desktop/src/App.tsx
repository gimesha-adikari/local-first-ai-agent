import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { defaultTaskTimeoutSeconds, validTimeout } from "./agent";
import { LegacyRecord } from "./AgentView";
import {
  chatRequestOptions, commandError, continuationCandidate, continuationErrorCopy, latestChatAttempt, lowOutputLimit,
  validModelSettings,
  type Bootstrap, type BundledModel, type ChatEvent, type ContinuationStatus, type Conversation, type ConversationSummary, type Message,
  type ModelReference, type ModelSettings, type RecommendedChatSettings,
} from "./chat";
import { type KnowledgeContext, type RegenerateRequest } from "./ChatView";
import ConversationView from "./ConversationView";
import Composer, { modelLabel, type ComposerMode } from "./Composer";
import DetailsDrawer from "./DetailsDrawer";
import {
  AccessDialog, EditConversationDialog, type ModelAction,
} from "./Dialogs";
import { SettingsDialog, type SettingsCategory } from "./Settings";
import {
  AgentIcon, ArrowDownIcon, ChatIcon, CloudIcon, EditIcon, MoreIcon, NoteIcon, PanelRightIcon, Spinner, TrashIcon,
} from "./icons";
import { errorMessage, type ModelInfo, type Status } from "./inference";
import {
  defaultSelection, isContextual, knowledgeErrorCopy, knowledgeOption, knowledgeReadiness, preparationLabel, pruneSelection,
  selectionIndexCoverage, type KnowledgeCoverage, type KnowledgeSelection,
} from "./knowledge";
import KnowledgeControl from "./KnowledgeControl";
import KnowledgeView from "./KnowledgeView";
import MemoryView from "./MemoryView";
import {
  advancedModelName, agentUnavailableText, builtInModelName, capabilityGuidance, referenceProfile,
} from "./models";
import Sidebar, { type RecentItem, type RecordItem } from "./Sidebar";
import { Callout, IconButton, Menu, MenuItem } from "./ui";
import {
  agentTurnTaskIds, applyChatEventToTurns, canRegenerateLatest,
  type AgentTurnIdentity, type UnifiedConversation,
} from "./unified";
import { useAgent } from "./useAgent";
import { useKnowledge } from "./useKnowledge";
import {
  type IntelligenceSettings, type ProviderView, activeRemote, listProviders, localityLabel, readinessCopy,
} from "./providers";
import { Onboarding } from "./RemoteViews";
import { ResearchBar, SearchControl } from "./ResearchControl";
import { AttachButton, AttachmentTray, type VisualActions } from "./AttachmentControl";
import { useChatCamera } from "./ChatCamera";
import LiveVoice from "./LiveVoice";
import CloudVoice from "./CloudVoice";
import type { CloudConfig, CloudSettings } from "./cloud-voice";
import { VoiceInput } from "./VoiceInput";
import { useSpeechPlayback } from "./useSpeechPlayback";
import { suggestQuery } from "./visual";
import {
  attachmentRequest, emptyShare, pendingAttachments, preparing, readyAttachments, recordedAttachments, sendProblem, sharePlan,
  type AttachmentView, type Chosen, type RemoteTarget, type ShareDraft,
} from "./attachments";
import {
  emptyResearch, researchOptions, researchPlan,
  type ResearchDraft, type ResearchStage, type WebResearchView,
} from "./research";
import { placeTurns, screenCanSend, screenComposerStatus, screenSendBlock, screenToggleBlock } from "./screen";
import { ScreenToggle, ScreenTurnView, ScreenWatchPanel, useScreenWatch } from "./ScreenWatch";

type Modal = "settings" | "access" | "rename" | "delete" | "instructions";
type Operation = "opening" | "creating" | "saving" | "generating";
type View = { kind: "empty" } | { kind: "conversation"; id: number } | { kind: "record"; taskId: string }
  | { kind: "knowledge" } | { kind: "memory" };
type PendingChat = { conversationId: number; prompt: string | null; label: string };
type ChatNotice = { tone: "error" | "neutral" | "warning"; title: string; detail: string; fix?: "model" | "index" | "select" };

const preparationCodes = new Set(["embedding_unavailable", "embedding_index_unavailable", "embedding_incompatible"]);

const toUnified = (conversation: Conversation): UnifiedConversation => ({
  id: conversation.id, title: conversation.title, systemPrompt: conversation.systemPrompt,
  createdAt: conversation.createdAt, updatedAt: conversation.updatedAt, turns: [],
});

const narrowQuery = "(max-width: 860px)";

const chatSuggestions = [
  "Explain Rust ownership with a short example",
  "Write a four-line poem about rain",
  "Summarize the pros and cons of local AI models",
];
const agentSuggestions = [
  "What is 137 × 89? Use the calculator.",
  "How much memory and storage does this device have?",
  "Find the text files in my selected folder.",
  "Which desktop applications are installed?",
];

function useMediaQuery(query: string) {
  const [matches, setMatches] = useState(() => window.matchMedia(query).matches);
  useEffect(() => {
    const media = window.matchMedia(query);
    const update = () => setMatches(media.matches);
    media.addEventListener("change", update);
    return () => media.removeEventListener("change", update);
  }, [query]);
  return matches;
}

const recordTitle = (createdAt: number) =>
  `Agent task · ${new Date(createdAt).toLocaleDateString(undefined, { month: "short", day: "numeric" })}`;

const shorten = (text: string, length = 60) => (text.length > length ? `${text.slice(0, length)}…` : text);

export default function App() {
  const [snapshot, setSnapshot] = useState<Bootstrap | null>(null);
  const [summaries, setSummaries] = useState<ConversationSummary[]>([]);
  const [conversation, setConversation] = useState<UnifiedConversation | null>(null);
  const [loadedAt, setLoadedAt] = useState(0);
  const [drawerTurnId, setDrawerTurnId] = useState<string | null>(null);
  const [pendingAgent, setPendingAgent] = useState<{ conversationId: number; prompt: string } | null>(null);
  const [view, setView] = useState<View>({ kind: "empty" });
  const [mode, setMode] = useState<ComposerMode>("chat");
  const [plainDraft, setPlainDraft] = useState("");
  const [voiceDraft, setVoiceDraft] = useState<{ scope: string; token: string; text: string } | null>(null);
  const currentVoiceDraft = useRef<typeof voiceDraft>(null);
  const [voiceBusy, setVoiceBusy] = useState(false);
  const [newDraftNumber, setNewDraftNumber] = useState(0);
  const draftRevision = useRef(0);
  const voiceScope = view.kind === "conversation" ? `chat:${view.id}`
    : view.kind === "empty" ? `new:${newDraftNumber}` : view.kind;
  const dictation = voiceDraft?.scope === voiceScope ? voiceDraft.token : null;
  const draft = dictation && voiceDraft ? voiceDraft.text : plainDraft;

  function updateVoiceDraft(next: typeof voiceDraft) {
    currentVoiceDraft.current = next;
    setVoiceDraft(next);
  }

  function setDraft(change: string | ((previous: string) => string)) {
    if (!dictation) {
      draftRevision.current++;
      setPlainDraft(change);
      return;
    }
    const current = currentVoiceDraft.current;
    if (current?.token !== dictation) return;
    const next = typeof change === "string" ? change : change(current.text);
    if (next === current.text) return;
    draftRevision.current++;
    if (next) {
      updateVoiceDraft({ ...current, text: next });
    } else {
      updateVoiceDraft(null);
      setPlainDraft("");
      void invoke("voice_cancel", { id: dictation }).catch(() => undefined);
    }
  }

  function replaceDraft(text: string) {
    draftRevision.current++;
    if (dictation) {
      updateVoiceDraft(null);
      void invoke("voice_cancel", { id: dictation }).catch(() => undefined);
    }
    setPlainDraft(text);
  }
  const [thinking, setThinking] = useState(false);
  const [outputOverride, setOutputOverride] = useState("");
  const [taskTimeout, setTaskTimeout] = useState(String(defaultTaskTimeoutSeconds));
  const [query, setQuery] = useState("");
  const [searching, setSearching] = useState(false);
  const [searchError, setSearchError] = useState<string | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [liveVoiceOpen, setLiveVoiceOpen] = useState(false);
  /** The saved cloud voice settings, only while it is turned on. */
  const [cloudSettings, setCloudSettings] = useState<CloudSettings | null>(null);
  const [cloudVoiceOpen, setCloudVoiceOpen] = useState(false);
  const [cloudVoiceActive, setCloudVoiceActive] = useState(false);
  const [modal, setModal] = useState<Modal | null>(null);
  const [settingsCategory, setSettingsCategory] = useState<SettingsCategory>("general");
  const [initialSpeechSettings, setInitialSpeechSettings] = useState(false);
  /**
   * Coverage of routed turns that saved none, such as ordinary Chat with
   * documents selected. Kept for this session only, keyed by assistant message.
   */
  const [liveCoverage, setLiveCoverage] = useState<ReadonlyMap<number, KnowledgeCoverage>>(() => new Map());
  const [drawerOpen, setDrawerOpen] = useState(false);
  const narrow = useMediaQuery(narrowQuery);
  const [sidebarCollapsed, setSidebarCollapsed] = useState(() => window.matchMedia(narrowQuery).matches);
  const [error, setError] = useState<string | null>(null);
  const [startupError, setStartupError] = useState<string | null>(null);
  const [operation, setOperation] = useState<Operation | null>(null);
  const platformSpeech = navigator.userAgent.includes("Linux");
  const speech = useSpeechPlayback(platformSpeech
    ? modal === "settings" && settingsCategory === "models" ? "preview"
      : !modal && view.kind === "conversation" && operation !== "opening" ? `chat:${view.id}` : null
    : null);
  // Read again whenever Settings, where it is turned on, has closed.
  useEffect(() => {
    if (!platformSpeech || modal === "settings") return;
    let mounted = true;
    invoke<CloudConfig>("cloud_voice_settings")
      .then((config) => { if (mounted) setCloudSettings(config?.enabled ? config.settings : null); })
      .catch(() => { if (mounted) setCloudSettings(null); });
    return () => { mounted = false; };
  }, [platformSpeech, modal]);
  const screen = useScreenWatch(platformSpeech);
  const operationRef = useRef<Operation | null>(null);
  const [stopping, setStopping] = useState(false);
  const [modelAction, setModelAction] = useState<ModelAction | null>(null);
  const [modelError, setModelError] = useState<string | null>(null);
  const [modelNotice, setModelNotice] = useState<string | null>(null);
  const [selectedModelId, setSelectedModelId] = useState<number | null>(null);
  const [dismissedLimit, setDismissedLimit] = useState<number | null>(null);
  const [editError, setEditError] = useState<string | null>(null);
  const [continuation, setContinuation] = useState<ContinuationStatus | null>(null);
  const [continueFailure, setContinueFailure] = useState<{ messageId: number; title: string; detail: string } | null>(null);
  const [recommended, setRecommended] = useState<RecommendedChatSettings | null>(null);
  const [autoLoad, setAutoLoad] = useState<ModelReference | null>(null);
  /** Bundled model verification: hashing the resource on first launch takes a few seconds. */
  const [bundled, setBundled] = useState<BundledModel["state"] | "checking" | "unavailable">("checking");
  const [selection, setSelection] = useState<KnowledgeSelection>(defaultSelection);
  const [memoryEnabled, setMemoryEnabled] = useState<boolean | null>(null);
  const [pendingChat, setPendingChat] = useState<PendingChat | null>(null);
  const [chatNotice, setChatNotice] = useState<ChatNotice | null>(null);
  const [providers, setProviders] = useState<ProviderView[]>([]);
  const providerRefresh = useRef(0);
  const [research, setResearch] = useState<ResearchDraft>(emptyResearch);
  const [draftImageSources, setDraftImageSources] = useState<string[]>([]);
  useEffect(() => {
    if (!draft) setDraftImageSources((sources) => sources.length ? [] : sources);
  }, [draft]);
  const [webResearch, setWebResearch] = useState<WebResearchView | null>(null);
  const [researchStages, setResearchStages] = useState<ReadonlyMap<number, ResearchStage>>(() => new Map());
  const [researching, setResearching] = useState(false);
  const [providersBusy, setProvidersBusy] = useState(false);
  // Both the open conversation’s files and the composer’s pending draft.
  const [attachments, setAttachments] = useState<AttachmentView[]>([]);
  const [pausedAttachments, setPausedAttachments] = useState<ReadonlySet<string>>(() => new Set());
  const [share, setShare] = useState<ShareDraft>(emptyShare);
  const [confirmedAttachmentSelection, setConfirmedAttachmentSelection] = useState<string | null>(null);
  const [usePreviousFiles, setUsePreviousFiles] = useState(true);
  const [reviewRegeneration, setReviewRegeneration] = useState(false);
  const attachmentRefresh = useRef(0);
  const [attaching, setAttaching] = useState(false);
  const [attachmentError, setAttachmentError] = useState<string | null>(null);
  const [rejectedFiles, setRejectedFiles] = useState<Chosen["rejected"]>([]);
  const attachmentScope = useRef<number | null>(null);
  const viewRef = useRef<View>({ kind: "empty" });
  const agent = useAgent({ onTurnSettled: (identity) => settleTurn(identity) });
  viewRef.current = view;
  const request = useRef(0);
  const scroll = useRef<HTMLDivElement>(null);
  const follow = useRef(true);
  const [showJump, setShowJump] = useState(false);
  const composer = useRef<HTMLTextAreaElement>(null);
  const initialized = snapshot !== null;
  const appearance = snapshot?.preferences.appearance ?? "system";
  const knowledge = useKnowledge({ enabled: initialized });

  useEffect(() => {
    if (!initialized) return;
    void invoke<boolean>("memory_retrieval_enabled").then(setMemoryEnabled).catch(() => setMemoryEnabled(false));
  }, [initialized]);

  const scopeId = view.kind === "conversation" ? view.id : null;

  async function refreshAttachments(scope: number | null) {
    const sequence = ++attachmentRefresh.current;
    const isCurrent = () => attachmentScope.current === scope && attachmentRefresh.current === sequence;
    try {
      const [pending, bound] = await Promise.all([
        invoke<AttachmentView[]>("attachment_list", { conversationId: null }),
        scope === null ? [] : invoke<AttachmentView[]>("attachment_list", { conversationId: scope }),
      ]);
      if (isCurrent()) setAttachments([...new Map([...pending, ...bound].map((file) => [file.id, file])).values()]);
    } catch (failure) {
      if (isCurrent()) setAttachmentError(errorMessage(failure));
    }
  }

  useEffect(() => {
    attachmentScope.current = scopeId;
    setAttachments((current) => current.filter((file) => file.draft));
    if (operationRef.current !== "generating") {
      setUsePreviousFiles(true);
      setShare(emptyShare);
      setReviewRegeneration(false);
      setAttachmentError(null);
      setRejectedFiles([]);
    }
    if (initialized) void refreshAttachments(scopeId);
  }, [scopeId, initialized]);

  const composerAttachments = pendingAttachments(attachments, conversation?.turns ?? []);
  const attachmentsPreparing = composerAttachments.some(preparing);
  useEffect(() => {
    if (!attachmentsPreparing) return;
    const timer = window.setInterval(() => void refreshAttachments(attachmentScope.current), 400);
    return () => window.clearInterval(timer);
  }, [attachmentsPreparing]);

  async function attachFiles() {
    setAttaching(true);
    setAttachmentError(null);
    setRejectedFiles([]);
    try {
      const chosen = await invoke<Chosen>("attachment_choose", { conversationId: null, retention: "temporary" });
      setRejectedFiles(chosen.rejected);
      if (chosen.attachments.length) {
        setShare(emptyShare);
        setReviewRegeneration(false);
      }
      await refreshAttachments(attachmentScope.current);
    } catch (failure) {
      setAttachmentError(errorMessage(failure));
    } finally {
      setAttaching(false);
    }
  }

  async function changeAttachment(action: "cancel" | "remove" | "keep" | "temporary", id: string) {
    const scope = attachmentScope.current;
    const conversationId = attachments.find((file) => file.id === id)?.draft ? null : scope;
    setAttachmentError(null);
    try {
      if (action === "cancel") await invoke("attachment_cancel", { conversationId, id });
      else if (action === "remove") await invoke("attachment_remove", { conversationId, id });
      else await invoke("attachment_set_retention", { conversationId, id, retention: action === "keep" ? "conversation" : "temporary" });
      if (action === "remove") setShare((current) => ({ confirmed: false, images: current.images.filter((item) => item !== id) }));
    } catch (failure) {
      setAttachmentError(errorMessage(failure));
    }
    await refreshAttachments(scope);
  }

  async function changeMemoryEnabled(value: boolean) {
    await invoke("memory_set_retrieval_enabled", { enabled: value });
    setMemoryEnabled(value);
  }

  // Deleted documents leave the selection; nothing is ever added implicitly.
  useEffect(() => {
    if (!knowledge.loaded) return;
    setSelection((current) => {
      const documentIds = pruneSelection(current.documentIds, knowledge.documents);
      return documentIds === current.documentIds ? current : { ...current, documentIds };
    });
  }, [knowledge.loaded, knowledge.documents]);

  const selectionCoverage = useMemo(() => knowledge.loaded
    ? selectionIndexCoverage(selection.documentIds, knowledge.indexStates) : null,
  [knowledge.loaded, knowledge.indexStates, selection.documentIds]);
  const readiness = knowledgeReadiness({ selection, embedding: knowledge.embedding, coverage: selectionCoverage });

  useEffect(() => {
    let active = true;
    void Promise.all([
      invoke<Bootstrap>("bootstrap"),
      invoke<ConversationSummary[]>("list_conversations", { query: "" }),
    ]).then(([initial, list]) => {
      if (!active) return;
      setSnapshot(initial);
      setSelectedModelId(initial.activeModelId ?? initial.models[0]?.id ?? null);
      setSummaries(list);
      void listProviders().then((list) => { if (active) setProviders(list); }).catch(() => undefined);
      // Verify and register the bundled model. Existing models, their order
      // and settings are unchanged; it loads only when it is the only model.
      void invoke<BundledModel>("prepare_bundled_model").then((bundled) => {
        if (!active) return;
        setBundled(bundled.state);
        const model = bundled.model;
        if (model) {
          setSnapshot((current) => current && (current.models.some(({ id }) => id === model.id) ? current
            : { ...current, models: [...current.models, model] }));
          setSelectedModelId((current) => current ?? model.id);
          if (bundled.autoLoad && initial.activeModelId === null) setAutoLoad(model);
        }
        // Restore the last Chat model that loaded successfully.
        const restore = bundled.restore;
        if (restore && initial.activeModelId === null) {
          if (restore.available) setAutoLoad(restore.model);
          else setChatNotice({
            tone: "warning", title: `${modelLabel(restore.model.fileName)} wasn't found`,
            detail: "The last model's file isn't readable now, so nothing was loaded. Reconnect its drive, or choose a model in Models.",
          });
        }
        // A corrupted resource is explained in the new-thread view and in Models.
      }).catch(() => {
        // Without a resource folder the app works with imported models only.
        if (active) setBundled("unavailable");
      });
    }).catch((failure: unknown) => {
      if (active) setStartupError(errorMessage(failure));
    });
    return () => { active = false; };
  }, []);

  useEffect(() => {
    if (!initialized) return;
    let active = true;
    const timer = window.setTimeout(() => {
      void invoke<ConversationSummary[]>("list_conversations", { query: query.trim() })
        .then((list) => {
          if (!active) return;
          setSummaries(list);
          setSearchError(null);
        })
        .catch((failure: unknown) => { if (active) setSearchError(errorMessage(failure)); });
    }, query ? 160 : 0);
    return () => { active = false; window.clearTimeout(timer); };
  }, [initialized, query, refresh]);

  useEffect(() => {
    document.documentElement.dataset.appearance = appearance;
  }, [appearance]);

  useEffect(() => {
    if (narrow) setSidebarCollapsed(true);
  }, [narrow]);

  // Escape closes the topmost non-modal panel. Modal dialogs handle Escape themselves.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented || document.querySelector("dialog[open]")) return;
      if (drawerOpen) setDrawerOpen(false);
      else if (narrow && !sidebarCollapsed) setSidebarCollapsed(true);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [drawerOpen, narrow, sidebarCollapsed]);

  // Keep the newest content in view unless the person scrolled up to read.
  const viewKey = view.kind === "conversation" ? `conversation-${view.id}` : view.kind === "record" ? `record-${view.taskId}` : view.kind;
  useLayoutEffect(() => {
    follow.current = true;
    setShowJump(false);
  }, [viewKey]);
  useLayoutEffect(() => {
    const node = scroll.current;
    if (node && follow.current) node.scrollTop = node.scrollHeight;
  }, [conversation?.turns, agent.turns, pendingAgent, pendingChat, viewKey, operation]);

  // Late content (journal details, native results) can grow the thread after the
  // first scroll; keep following it while the person hasn't scrolled up.
  useEffect(() => {
    const node = scroll.current;
    const content = node?.firstElementChild;
    if (!node || !content || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => {
      if (follow.current) node.scrollTop = node.scrollHeight;
    });
    observer.observe(content);
    return () => observer.disconnect();
  }, []);

  function onScroll() {
    const node = scroll.current;
    if (!node) return;
    follow.current = node.scrollHeight - node.scrollTop - node.clientHeight < 64;
    setShowJump(!follow.current);
  }

  function jumpToLatest() {
    follow.current = true;
    setShowJump(false);
    scroll.current?.scrollTo({ top: scroll.current.scrollHeight });
  }

  const agentBusy = agent.running || agent.starting;
  const chatBusy = operation !== null;
  const busy = chatBusy || agentBusy || modelAction !== null || knowledge.holdsLease;
  const generating = operation === "generating";
  const phase = snapshot?.inference.phase ?? "empty";
  const modelInfo = snapshot?.inference.model ?? null;
  const modelReady = phase === "ready";
  const remote = activeRemote(snapshot?.intelligence ?? null, providers);
  const remoteReady = remote?.readiness === "ready";
  /** Chat can answer with the loaded local model or the selected provider. */
  const remoteSelected = snapshot?.intelligence.activeProvider != null;
  const chatReady = remoteSelected ? remoteReady : modelReady;
  const searchDraft = research.query === null && draftImageSources.length
    ? { ...research, queryAttachments: draftImageSources }
    : research;
  const plan = researchPlan({
    draft: searchDraft, message: draft, view: webResearch,
    remoteName: remote && remoteReady ? remote.settings.name : null, modelReady: !remoteSelected && modelReady,
  });
  const researchProblem = research.enabled && selection.enabled
    ? "Web search can't be combined with selected documents yet. Turn off Knowledge or Search."
    : research.enabled ? plan.problem : null;
  const researchReady = research.enabled && plan.canSend && !researchProblem;
  const includedAttachment = (id: string) => !pausedAttachments.has(id);
  const previousRecord = latestChatAttempt(conversation?.turns ?? [])?.context?.attachments;
  const previousAttachments = recordedAttachments(attachments, previousRecord);
  const previousAvailable = mode === "chat" && composerAttachments.length === 0
    && !research.enabled && !selection.enabled && previousAttachments.length > 0;
  const draftReady = readyAttachments(composerAttachments, includedAttachment);
  const readyForNext = mode !== "chat" ? []
    : previousAvailable && usePreviousFiles ? previousAttachments : draftReady;
  const remoteTarget: RemoteTarget = remote && remoteReady
    ? { id: remote.id, name: remote.settings.name, imageInput: remote.settings.imageInput } : null;
  const sharingFiles = reviewRegeneration ? previousAttachments : readyForNext;
  const sharingSelection = JSON.stringify([remoteTarget?.id, sharingFiles.map((file) => file.id)]);
  const effectiveShare = confirmedAttachmentSelection === sharingSelection ? share : { ...share, confirmed: false };
  const attachmentPlan = sharePlan(sharingFiles, remoteTarget, effectiveShare);
  const attachmentProblem = mode !== "chat" ? null
    : sendProblem(composerAttachments, includedAttachment)
      ?? (draftReady.length && research.enabled ? "Web search can't be combined with attachments yet. Turn off Search, or pause the attachments."
        : draftReady.length && selection.enabled ? "Library documents can't be combined with attachments yet. Turn off Knowledge, or pause the attachments."
          : !reviewRegeneration && attachmentPlan.needed && !attachmentPlan.canSend && draft.trim() ? `Review what will be sent to ${remoteTarget?.name ?? "the provider"} and confirm it below the attachments.`
            : null);
  const activeReference = snapshot?.models.find((model) => model.id === snapshot.activeModelId) ?? null;
  const supportsThinking = !research.enabled && !remote && !!modelInfo?.supportsThinking;
  const supportsAgent = !!modelInfo?.supportsAgent;
  const agentUnavailable = !agent.eventReady ? "Connecting to Agent events…"
    : !modelReady ? "Load a model to use Agent mode"
      : !supportsAgent ? agentUnavailableText(modelInfo)
        : null;
  const agentAvailable = agentUnavailable === null;

  // Ask the backend whether the newest Chat reply can continue. It owns the
  // replay seed, model fingerprint and request caps; the UI only offers the action.
  const candidate = conversation && !generating ? latestChatAttempt(conversation.turns) : null;
  const candidateId = continuationCandidate(candidate) ? candidate!.id : null;
  const candidateContextual = isContextual(candidate);
  const conversationId = conversation?.id ?? null;
  const activeModelId = snapshot?.activeModelId ?? null;
  useEffect(() => {
    if (candidateId === null || conversationId === null) {
      setContinuation(null);
      return;
    }
    // Answers that used documents or memory have no continuation seed: offer Regenerate.
    if (candidateContextual) {
      setContinuation({
        messageId: candidateId, remaining: null, checking: false,
        blocked: continuationErrorCopy({ code: "contextual", message: "" }),
      });
      return;
    }
    if (!modelReady) {
      setContinuation({
        messageId: candidateId, remaining: null, checking: false,
        blocked: continuationErrorCopy({ code: "no_model", message: "" }),
      });
      return;
    }
    let active = true;
    setContinuation({ messageId: candidateId, remaining: null, checking: true, blocked: null });
    invoke<number>("chat_continuation_remaining", { id: conversationId, messageId: candidateId })
      .then((remaining) => {
        if (active) setContinuation({ messageId: candidateId, remaining, checking: false, blocked: null });
      })
      .catch((failure: unknown) => {
        if (active) {
          setContinuation({
            messageId: candidateId, remaining: null, checking: false, blocked: continuationErrorCopy(commandError(failure)),
          });
        }
      });
    return () => { active = false; };
  }, [conversationId, candidateId, candidateContextual, modelReady, activeModelId, loadedAt]);
  const continuationView: ContinuationStatus | null = continuation && continueFailure?.messageId === continuation.messageId
    ? { ...continuation, blocked: continueFailure } : continuation;

  function begin(next: Operation) {
    if (operationRef.current !== null || (agentBusy && next !== "opening")) return false;
    operationRef.current = next;
    setOperation(next);
    setError(null);
    return true;
  }

  function finish() {
    operationRef.current = null;
    setOperation(null);
  }

  const focusComposer = useCallback(() => {
    composer.current?.focus();
    window.requestAnimationFrame(() => composer.current?.focus());
  }, []);

  const camera = useChatCamera({
    scope: () => null,
    count: composerAttachments.length,
    disabled: !!agent.activeApproval || !snapshot || generating,
    onAttached: () => {
      setShare(emptyShare);
      setReviewRegeneration(false);
      void refreshAttachments(attachmentScope.current);
    },
  });

  // The panel's visual operations, carried out by Chat's own pipelines:
  // recognized text, a translation or question request through attachments,
  // and a reviewed, editable search query through web research.
  const includeAttachment = (id: string) => setPausedAttachments((current) => {
    if (!current.has(id)) return current;
    const next = new Set(current);
    next.delete(id);
    return next;
  });
  const visualActions: VisualActions = {
    loadText: (id) => invoke<string>("attachment_text", {
      conversationId: attachments.find((file) => file.id === id)?.draft ? null : attachmentScope.current, id,
    }),
    useText: (view, text) => {
      setDraft((current) => current.trim() ? `${current}\n\n${text}` : text);
      setDraftImageSources((current) => [...new Set([...current, view.id])]);
      setResearch((current) => ({ ...current, reviewedQuery: null }));
      focusComposer();
    },
    translate: (view, target) => {
      includeAttachment(view.id);
      setResearch((current) => ({ ...current, enabled: false }));
      setDraftImageSources([]);
      replaceDraft(`Translate the text recognized in “${view.name}” into ${target}. Keep the original line breaks, and say if any part is unclear.`);
      if (camera.visual) void camera.save({ ...camera.visual.settings, translationTarget: target });
      setChatNotice(null);
      focusComposer();
    },
    ask: (view) => {
      includeAttachment(view.id);
      setResearch((current) => ({ ...current, enabled: false }));
      setDraft((current) => current.trim() ? current : `About “${view.name}”: `);
      focusComposer();
    },
    search: (view, text) => {
      // The image stays out of the message; only the reviewed query is sent.
      setPausedAttachments((current) => new Set(current).add(view.id));
      setResearch({ ...emptyResearch, enabled: true, mode: "search", query: suggestQuery(text), queryAttachments: [view.id] });
      setDraft((current) => current.trim() ? current : "What do web sources say about this?");
      setChatNotice(null);
      focusComposer();
    },
    target: camera.visual?.settings.translationTarget ?? "",
  };

  /** Read the saved unified thread. Never triggers a native operation. */
  async function loadConversation(id: number) {
    const next = await invoke<UnifiedConversation>("get_unified_conversation", { id });
    const current = viewRef.current;
    if (current.kind !== "conversation" || current.id !== id) return next;
    setConversation(next);
    setLoadedAt(Date.now());
    // Saved status, errors and omission counts come with the turn summary. Fetch a
    // journal only when the session still holds native results to show for it;
    // other journals load when their details are opened.
    for (const taskId of agentTurnTaskIds(next, { withNativeResults: true })) {
      if (!agent.details[taskId] || !agent.details[taskId].task.finalized) void agent.loadDetail(taskId);
    }
    return next;
  }

  function settleTurn(identity: AgentTurnIdentity) {
    setRefresh((tick) => tick + 1);
    const current = viewRef.current;
    if (current.kind === "conversation" && current.id === identity.conversationId) {
      void loadConversation(identity.conversationId).catch((failure: unknown) => setError(errorMessage(failure)));
    }
  }

  function openDestination(kind: "knowledge" | "memory") {
    if (operationRef.current !== null || agent.starting) return;
    if (narrow) setSidebarCollapsed(true);
    draftRevision.current++;
    const target: View = { kind };
    viewRef.current = target;
    setView(target);
    setConversation(null);
    setDrawerTurnId(null);
    setDrawerOpen(false);
    setError(null);
  }

  function newThread() {
    if (operationRef.current !== null || agent.starting) return;
    draftRevision.current++;
    setNewDraftNumber((number) => number + 1);
    setView({ kind: "empty" });
    setConversation(null);
    setDrawerTurnId(null);
    setError(null);
    setChatNotice(null);
    agent.setError(null);
    if (narrow) setSidebarCollapsed(true);
    focusComposer();
  }

  async function openConversation(id: number) {
    if (operationRef.current !== null || agent.starting) return;
    if (narrow) setSidebarCollapsed(true);
    setError(null);
    setChatNotice(null);
    if (view.kind === "conversation" && view.id === id) return;
    if (!begin("opening")) return;
    draftRevision.current++;
    const target: View = { kind: "conversation", id };
    viewRef.current = target;
    setView(target);
    setConversation(null);
    setDrawerTurnId(null);
    try {
      await loadConversation(id);
      focusComposer();
    } catch (failure) {
      setError(errorMessage(failure));
      setView({ kind: "empty" });
    } finally {
      finish();
    }
  }

  function openRecord(record: RecordItem) {
    if (operationRef.current !== null || agent.starting) return;
    if (narrow) setSidebarCollapsed(true);
    setError(null);
    setConversation(null);
    setDrawerTurnId(null);
    setView({ kind: "record", taskId: record.id });
    void agent.loadDetail(record.id);
  }

  const parsedOverride = (() => {
    if (!outputOverride.trim()) return null;
    const value = Number(outputOverride);
    const limit = modelInfo?.config.contextLength ?? 4097;
    return Number.isInteger(value) && value >= 1 && value <= 4096 && value < limit ? value : NaN;
  })();

  /** Use the open conversation, or create one for the first message of a new thread. */
  async function ensureConversation(token?: string): Promise<{ conversation: UnifiedConversation; created: boolean } | null> {
    if (conversation) return { conversation, created: false };
    try {
      const created = toUnified(await invoke<Conversation>("create_conversation", token ? { dictation: token } : undefined));
      const current = currentVoiceDraft.current;
      if (token && current?.token === token) updateVoiceDraft({ ...current, scope: `chat:${created.id}` });
      const target: View = { kind: "conversation", id: created.id };
      viewRef.current = target;
      setView(target);
      setConversation(created);
      setLoadedAt(Date.now());
      setRefresh((tick) => tick + 1);
      screen.move(voiceScope, `chat:${created.id}`);
      return { conversation: created, created: true };
    } catch (failure) {
      setError(errorMessage(failure));
      return null;
    }
  }

  async function generate(kind: "send" | "regenerate" | "continue", regenerate: RegenerateRequest = {}, messageId?: number) {
    if (!snapshot || knowledge.holdsLease || voiceBusy || speech.busy || screen.asking) return;
    if (kind === "send" && dictation && (remoteSelected || research.enabled)) return;
    const regenerateAttachments = kind === "regenerate" && previousRecord;
    const wantsResearch = kind !== "continue" && !regenerateAttachments && research.enabled;
    if (wantsResearch && !researchReady) return;
    if (kind === "continue" ? !modelReady : !(chatReady || wantsResearch)) return;
    const content = draft;
    if (kind === "send" && (!content.trim() || reviewRegeneration)) return;
    if (kind === "regenerate" && !canRegenerateLatest(conversation)) return;
    if (kind === "continue" && (!conversation || messageId === undefined
      || latestChatAttempt(conversation.turns)?.id !== messageId
      || isContextual(latestChatAttempt(conversation.turns)))) return;
    if (Number.isNaN(parsedOverride)) return;
    if (regenerateAttachments && previousAttachments.length !== previousRecord.attachments.length) {
      setError("Some files from this answer are no longer available. Attach them again to ask a new question.");
      return;
    }
    if (regenerateAttachments && remoteTarget && (!reviewRegeneration || !effectiveShare.confirmed)) {
      if (!reviewRegeneration) setShare(emptyShare);
      setReviewRegeneration(true);
      return;
    }
    const selectedAttachments = regenerateAttachments ? previousAttachments : kind === "regenerate" ? draftReady : readyForNext;
    const knowledgeRequest = kind === "continue" || regenerateAttachments ? null : knowledgeOption(selection);
    if (kind !== "continue" && !regenerateAttachments && selection.enabled && readiness.blocked) {
      setChatNotice({ tone: "warning", title: readiness.blocked.title, detail: readiness.blocked.detail, fix: readiness.blocked.fix });
      return;
    }
    if (!begin("generating")) return;
    setContinueFailure(null);
    setChatNotice(null);

    const submittedDictation = kind === "send" ? dictation : null;
    const ensured = await ensureConversation(submittedDictation ?? undefined);
    if (!ensured) {
      finish();
      return;
    }
    const id = ensured.conversation.id;
    const before = new Set(ensured.conversation.turns.map((turn) => turn.id));
    const modelName = remote ? `${remote.settings.name} · ${remote.settings.model}` : activeReference?.fileName ?? null;
    const options = chatRequestOptions({
      thinking, supportsThinking,
      maxTokens: regenerate.maxTokens ?? (parsedOverride === null ? null : parsedOverride),
      knowledge: knowledgeRequest,
    });
    if (kind !== "continue") options.expectedTarget = { providerId: snapshot.intelligence.activeProvider };
    const researchRequest = wantsResearch ? researchOptions(searchDraft, webResearch, content) : undefined;
    if (researchRequest) options.research = researchRequest;
    const attachmentOption = kind === "continue" ? undefined : attachmentRequest(selectedAttachments, remoteTarget, effectiveShare);
    if (attachmentOption) options.attachments = attachmentOption;
    setResearching(!!researchRequest);
    const generation = ++request.current;
    follow.current = true;
    const count = knowledgeRequest?.documentIds.length ?? 0;
    if (researchRequest) {
      setPendingChat({ conversationId: id, prompt: kind === "send" ? content : null, label: researchRequest.mode === "search" ? "Understanding your question…" : "Reading the page…" });
    } else if (attachmentOption) {
      const n = attachmentOption.ids.length;
      setPendingChat({ conversationId: id, prompt: kind === "send" ? content : null, label: `Reading ${n} ${n === 1 ? "attachment" : "attachments"}…` });
    } else if (knowledgeRequest || (memoryEnabled && kind !== "continue")) {
      setPendingChat({
        conversationId: id, prompt: kind === "send" ? content : null,
        label: knowledgeRequest ? `Searching ${count} selected ${count === 1 ? "document" : "documents"}…` : "Preparing…",
      });
    }
    let started = false;
    let routed: KnowledgeCoverage | null = null;
    const events = new Channel<ChatEvent>((event) => {
      if (request.current !== generation) return;
      if (event.kind === "research") {
        setResearchStages((current) => new Map(current).set(event.id, event.stage));
        return;
      }
      if (event.kind === "knowledge") {
        routed = event.coverage;
        const label = preparationLabel(event.coverage);
        setPendingChat((current) => current && current.conversationId === id ? { ...current, label } : current);
        return;
      }
      if (event.kind === "started") {
        started = true;
        const coverage = routed;
        if (coverage && !event.assistant.context?.coverage) {
          setLiveCoverage((current) => new Map(current).set(event.assistant.id, coverage));
        }
        // Keep edits made while the request was preparing.
        if (event.user && kind === "send") setDraft((current) => (current === content ? "" : current));
        // Search applies to one message; the next one is ordinary Chat again.
        if (researchRequest) setResearch(emptyResearch);
        // Sharing is authorized for one message at a time.
        if (attachmentOption) {
          setShare(emptyShare);
          setReviewRegeneration(false);
          void refreshAttachments(id);
        }
        setOutputOverride("");
        setPendingChat(null);
      }
      setConversation((current) => current?.id === id
        ? { ...current, turns: applyChatEventToTurns(current.turns, event, modelName) }
        : current);
    });
    let failureMessage: string | null = null;
    let sent = false;
    try {
      if (kind === "continue") {
        // Appends to the same assistant message. Sampling and Thinking come from the
        // original attempt; an optional ceiling applies to new tokens only.
        await invoke<Message>("continue_chat", {
          id, messageId, events, ...(parsedOverride === null ? {} : { maxTokens: parsedOverride }),
        });
      } else {
        await invoke<Message>(kind === "send" ? "send_message" : "regenerate", kind === "send"
          ? { id, content, options, events, ...(submittedDictation ? { dictation: submittedDictation } : {}) }
          : { id, options, events });
      }
      sent = kind === "send";
    } catch (failure) {
      const typed = commandError(failure);
      if (kind === "continue" && messageId !== undefined) {
        setContinueFailure({ messageId, ...continuationErrorCopy(typed) });
      } else if (!started && typed.code === "cancelled") {
        setChatNotice({
          tone: "neutral", title: "Stopped before the answer started",
          detail: kind === "send" ? "Nothing was saved. Your message is still in the composer." : "Nothing was saved.",
        });
      } else if (!started && preparationCodes.has(typed.code)) {
        const copy = knowledgeErrorCopy(typed);
        setChatNotice({
          tone: "warning", title: copy.title,
          detail: `${copy.detail}${kind === "send" ? " Nothing was saved; your message is still in the composer." : ""}`,
          fix: typed.code === "embedding_unavailable" ? "model" : "index",
        });
        void knowledge.refreshEmbedding();
      } else {
        failureMessage = errorMessage(failure);
      }
    } finally {
      request.current++;
      setPendingChat(null);
      setResearching(false);
      // A rejected request may still have saved the user message and a partial reply.
      try {
        const saved = await loadConversation(id);
        if (kind === "send" && (sent || saved.turns.some((turn) =>
          turn.user.content === content && !before.has(turn.id)))) {
          setDraft((current) => (current === content ? "" : current));
        }
        if (attachmentOption && (started || sent || saved.turns.some((turn) => !before.has(turn.id)))) {
          await refreshAttachments(id);
        }
        // A first message that never started leaves no empty conversation behind.
        if (ensured.created && !submittedDictation && !started && saved.turns.length === 0) {
          try {
            await invoke("delete_conversation", { id });
            if (viewRef.current.kind === "conversation" && viewRef.current.id === id) {
              viewRef.current = { kind: "empty" };
              setView({ kind: "empty" });
              setConversation(null);
            }
          } catch {
            // The empty conversation stays; it can be deleted from its menu.
          }
        }
      } catch (failure) {
        if (!failureMessage) failureMessage = errorMessage(failure);
      }
      if (failureMessage) setError(failureMessage);
      setRefresh((tick) => tick + 1);
      setStopping(false);
      finish();
      focusComposer();
    }
  }

  async function stopChat() {
    setStopping(true);
    try {
      if (!await invoke<boolean>("stop_generation")) setStopping(false);
    } catch (failure) {
      setError(errorMessage(failure));
      setStopping(false);
    }
  }

  /** Start a linked Agent turn in the open conversation (or a new one). */
  async function startAgentTurn() {
    const text = draft.trim();
    const seconds = Number(taskTimeout);
    if (!text || !agentAvailable || busy || voiceBusy || speech.busy || dictation || !validTimeout(seconds)) return;
    agent.setError(null);
    setError(null);
    if (!begin("creating")) return;
    const ensured = await ensureConversation();
    finish();
    if (!ensured) return;
    const conversationId = ensured.conversation.id;
    follow.current = true;
    setPendingAgent({ conversationId, prompt: text });
    const identity = await agent.start(conversationId, text, seconds);
    setPendingAgent(null);
    if (identity) {
      setDraft((current) => (current.trim() === text ? "" : current));
      setRefresh((tick) => tick + 1);
      try {
        await loadConversation(identity.conversationId);
      } catch (failure) {
        setError(errorMessage(failure));
      }
    } else if (ensured.created) {
      // Don't leave an empty conversation behind when the first turn couldn't start.
      try {
        await invoke("delete_conversation", { id: conversationId });
      } catch {
        // The empty conversation stays; it can be deleted from its menu.
      }
      setConversation(null);
      setView({ kind: "empty" });
      setRefresh((tick) => tick + 1);
    }
    focusComposer();
  }

  /** A typed question about the watched screen. Nothing of it is saved. */
  async function askScreen() {
    if (!canSend) return;
    const question = draft.trim();
    setError(null);
    setChatNotice(null);
    follow.current = true;
    replaceDraft("");
    const setback = await screen.ask({
      question, dictation, scope: voiceScope,
      after: view.kind === "conversation" ? conversation?.turns.length ?? 0 : 0,
    });
    if (setback) {
      setPlainDraft((current) => current || question);
      setChatNotice({ tone: "warning", ...setback });
    }
  }

  function submit() {
    if (mode === "agent") void startAgentTurn();
    else if (screenIncluded) void askScreen();
    else void generate("send");
  }

  async function revokeScope(scope: Parameters<typeof agent.revoke>[0]) {
    if (await agent.revoke(scope) && conversation) {
      // Revocation can remove session results tied to that resource.
      void loadConversation(conversation.id).catch(() => {});
    }
  }

  async function refreshStatus() {
    try {
      const status = await invoke<Status>("inference_status");
      setSnapshot((current) => current && { ...current, inference: status, activeModelId: status.model ? current.activeModelId : null });
    } catch {
      // Keep the last known state; the action's own error is shown.
    }
  }

  async function modelOperation(kind: ModelAction, work: () => Promise<void>) {
    if (busy || speech.busy) return false;
    setModelAction(kind);
    setModelError(null);
    setModelNotice(null);
    try {
      await work();
      return true;
    } catch (failure) {
      const message = errorMessage(failure);
      setModelError(message);
      if (!(modal === "settings" && settingsCategory === "models")) setError(message);
      return false;
    } finally {
      setModelAction(null);
    }
  }

  async function loadModel(reference: ModelReference, settings: ModelSettings) {
    if (!snapshot || !validModelSettings(settings)) return;
    const switching = snapshot.activeModelId !== null && snapshot.activeModelId !== reference.id && phase === "ready";
    setSelectedModelId(reference.id);
    await modelOperation(switching ? "switch" : "load", async () => {
      try {
        if (switching) {
          await invoke("unload_model");
          setSnapshot((current) => current && { ...current, activeModelId: null, inference: { phase: "empty", model: null } });
        }
        setSnapshot((current) => current && { ...current, inference: { phase: "loading", model: null } });
        const model = await invoke<ModelInfo>("load_model", { modelId: reference.id, settings });
        // Automatic models load with the current recommendation, so read back
        // the saved settings instead of assuming the requested ones.
        const models = await invoke<ModelReference[]>("list_models").catch(() => null);
        setSnapshot((current) => current && {
          ...current,
          models: models ?? [{ ...reference, settings }, ...current.models.filter(({ id }) => id !== reference.id)],
          activeModelId: reference.id,
          inference: { phase: "ready", model },
        });
        setSelectedModelId(reference.id);
        setModelNotice(`${modelLabel(reference.fileName)} is ready.`);
      } catch (failure) {
        await refreshStatus();
        throw failure;
      }
    });
  }

  // First-launch default: load the verified bundled model when it is the only one.
  useEffect(() => {
    if (!autoLoad || !snapshot || busy) return;
    setAutoLoad(null);
    if (snapshot.activeModelId === null && phase === "empty") void loadModel(autoLoad, autoLoad.settings);
    // loadModel reads current state; this effect only reacts to a new request.
  },[autoLoad, snapshot, busy, phase]);

  function selectModelFromComposer(id: number) {
    const reference = snapshot?.models.find((model) => model.id === id);
    if (reference) void loadModel(reference, reference.settings);
  }

  async function unloadModel() {
    await modelOperation("unload", async () => {
      try {
        await invoke("unload_model");
        setSnapshot((current) => current && { ...current, activeModelId: null, inference: { phase: "empty", model: null } });
        setModelNotice("Model unloaded.");
      } catch (failure) {
        await refreshStatus();
        throw failure;
      }
    });
  }

  async function importModel() {
    await modelOperation("import", async () => {
      const reference = await invoke<ModelReference | null>("choose_model");
      if (reference) {
        // A copy of a listed model reuses that entry instead of adding a duplicate.
        const models = await invoke<ModelReference[]>("list_models").catch(() => null);
        setSnapshot((current) => current && {
          ...current,
          models: models ?? [reference, ...current.models.filter(({ id }) => id !== reference.id)],
        });
        setSelectedModelId(reference.id);
        setModelNotice(`Imported ${modelLabel(reference.fileName)}.`);
      }
    });
  }

  async function saveModelSettings(reference: ModelReference, settings: ModelSettings) {
    return modelOperation("save", async () => {
      await invoke("save_model_settings", { modelId: reference.id, settings });
      const changed = JSON.stringify(settings) !== JSON.stringify(reference.settings);
      setSnapshot((current) => current && {
        ...current,
        models: current.models.map((model) => (model.id === reference.id
          ? { ...model, settings, automaticSettings: model.automaticSettings && !changed } : model)),
      });
      setModelNotice("Settings saved.");
    });
  }

  /** Refresh the library from the host: deduplicated rows with their saved settings and modes. */
  const refreshModels = useCallback(async () => {
    const models = await invoke<ModelReference[]>("list_models").catch(() => null);
    if (models) setSnapshot((current) => current && { ...current, models });
  }, []);

  useEffect(() => {
    const subscription = listen("model-library-changed", () => void refreshModels());
    return () => { void subscription.then((unlisten) => unlisten()).catch(() => undefined); };
  }, [refreshModels]);

  /**
   * Return a model to automatic settings. With `reload`, the loaded model is
   * reloaded so the recommended context and threads apply now.
   */
  async function resetModelSettings(reference: ModelReference, reload: boolean) {
    return modelOperation("reset", async () => {
      const updated = await invoke<ModelReference>("reset_model_settings", { modelId: reference.id });
      setSnapshot((current) => current && {
        ...current,
        models: current.models.map((model) => (model.id === updated.id ? updated : model)),
      });
      const active = snapshot?.activeModelId === reference.id;
      if (reload && active) {
        try {
          await invoke("unload_model");
          setSnapshot((current) => current && { ...current, activeModelId: null, inference: { phase: "loading", model: null } });
          // The saved settings are passed back unchanged, so the host applies the current recommendation.
          const model = await invoke<ModelInfo>("load_model", { modelId: reference.id, settings: updated.settings });
          setSnapshot((current) => current && { ...current, activeModelId: reference.id, inference: { phase: "ready", model } });
        } catch (failure) {
          await refreshStatus();
          throw failure;
        } finally {
          await refreshModels();
        }
        setModelNotice(`Automatic settings restored. ${modelLabel(reference.fileName)} reloaded with the recommended configuration.`);
        return;
      }
      await refreshModels();
      setModelNotice(active
        ? "Automatic settings restored. Context and threads apply the next time the model loads."
        : "Automatic settings restored. They apply when the model loads.");
    });
  }

  /**
   * Reload the active model with new settings. The host only accepts context and
   * thread changes for an unloaded model, so unload, save, then load.
   */
  async function reloadWithSettings(reference: ModelReference, settings: ModelSettings) {
    if (!validModelSettings(settings) || snapshot?.activeModelId !== reference.id) return;
    await modelOperation("switch", async () => {
      try {
        await invoke("unload_model");
        setSnapshot((current) => current && { ...current, activeModelId: null, inference: { phase: "empty", model: null } });
        await invoke("save_model_settings", { modelId: reference.id, settings });
        setSnapshot((current) => current && {
          ...current,
          models: current.models.map((model) => (model.id === reference.id ? { ...model, settings } : model)),
          inference: { phase: "loading", model: null },
        });
        const model = await invoke<ModelInfo>("load_model", { modelId: reference.id, settings });
        setSnapshot((current) => current && {
          ...current,
          models: current.models.map((item) => (item.id === reference.id ? { ...item, settings } : item)),
          activeModelId: reference.id,
          inference: { phase: "ready", model },
        });
        await refreshModels();
        setModelNotice(`Custom settings saved. ${modelLabel(reference.fileName)} reloaded with ${model.config.contextLength.toLocaleString()} tokens of context.`);
      } catch (failure) {
        await refreshStatus();
        throw failure;
      }
    });
  }

  async function checkRecommended() {
    try {
      setRecommended(await invoke<RecommendedChatSettings>("recommended_chat_settings"));
    } catch {
      setRecommended(null);
    }
  }

  async function editConversation(value: string) {
    if (!conversation || !modal || !begin("saving")) return;
    const id = conversation.id;
    setEditError(null);
    try {
      if (modal === "delete") {
        await invoke("delete_conversation", { id });
        agent.forgetConversation(id);
        setConversation(null);
        setDrawerTurnId(null);
        setView({ kind: "empty" });
        void agent.refreshTasks();
      } else {
        if (modal === "rename") await invoke("rename_conversation", { id, title: value.trim() });
        if (modal === "instructions") await invoke("set_system_prompt", { id, systemPrompt: value });
        await loadConversation(id);
      }
      setModal(null);
      setRefresh((tick) => tick + 1);
    } catch (failure) {
      setEditError(errorMessage(failure));
    } finally {
      finish();
    }
  }

  /** `reselect` points the library at the loaded model, as when Models is opened from elsewhere. */
  function prepareModels(reselect = true) {
    if (reselect) setSelectedModelId(snapshot?.activeModelId ?? selectedModelId ?? snapshot?.models[0]?.id ?? null);
    void checkRecommended();
    void refreshModels();
  }

  /** Models and Settings share one categorized dialog; "models" opens its Models category. */
  async function refreshWebResearch() {
    try {
      setWebResearch(await invoke<WebResearchView>("web_research_settings"));
    } catch {
      setWebResearch(null);
    }
  }

  useEffect(() => {
    if (snapshot) void refreshWebResearch();
  }, [!!snapshot]);

  async function refreshProviders() {
    const sequence = ++providerRefresh.current;
    setProvidersBusy(true);
    try {
      const intelligence = await invoke<IntelligenceSettings>("intelligence_settings");
      if (sequence !== providerRefresh.current) return;
      setSnapshot((current) => current && { ...current, intelligence });
      setResearch((current) => current.share ? { ...current, share: false } : current);
      setShare(emptyShare);
      setReviewRegeneration(false);
      const list = await listProviders();
      if (sequence === providerRefresh.current) setProviders(list);
    } finally {
      if (sequence === providerRefresh.current) setProvidersBusy(false);
    }
  }

  function openModal(next: Modal | "models", category?: SettingsCategory, speechSettings = false) {
    setModelError(null);
    setModelNotice(null);
    setEditError(null);
    setInitialSpeechSettings(speechSettings);
    if (next === "models" || next === "settings") {
      const target = next === "models" ? "models" : category ?? settingsCategory;
      if (target === "models") prepareModels();
      setSettingsCategory(target);
      setModal("settings");
      return;
    }
    setModal(next);
  }

  // One sidebar entry per conversation; journal records stay in their own section.
  const recent = useMemo<RecentItem[]>(() => summaries.map((summary) => ({
    key: `conversation-${summary.id}`, id: summary.id, title: summary.title, updatedAt: summary.updatedAt,
    running: agent.active?.conversationId === summary.id,
  })), [summaries, agent.active]);

  const records = useMemo<RecordItem[]>(() => agent.tasks
    .filter((task) => task.conversationId === null)
    .map((task) => ({ key: `record-${task.id}`, id: task.id, title: recordTitle(task.createdAt), updatedAt: task.updatedAt, state: task.state })),
  [agent.tasks]);

  const currentKey = view.kind === "conversation" ? `conversation-${view.id}` : view.kind === "record" ? `record-${view.taskId}`
    : view.kind === "knowledge" || view.kind === "memory" ? view.kind : null;
  const destination = view.kind === "knowledge" || view.kind === "memory";
  const activeHere = !!agent.active && view.kind === "conversation" && view.id === agent.active.conversationId;
  const returnToAgent = !!agent.active && !activeHere;
  const activeTitle = agent.active ? summaries.find((item) => item.id === agent.active?.conversationId)?.title ?? "another conversation" : null;
  const editing = modal === "rename" || modal === "delete" || modal === "instructions";
  const contextLength = modelInfo?.config.contextLength ?? null;

  const title = view.kind === "conversation" ? conversation?.title ?? "Conversation"
    : view.kind === "record" ? recordTitle(agent.tasks.find((task) => task.id === view.taskId)?.createdAt ?? Date.now())
      : view.kind === "knowledge" ? "Knowledge" : view.kind === "memory" ? "Memory" : "New thread";

  // Details drawer: the chosen Agent turn, or the latest one in this conversation.
  const drawerTurn = view.kind === "conversation" && conversation
    ? conversation.turns.find((turn) => turn.id === drawerTurnId && turn.kind === "agent")
      ?? [...conversation.turns].reverse().find((turn) => turn.kind === "agent")
    : undefined;
  const drawerTask = view.kind === "record"
    ? { live: null, summary: agent.tasks.find((task) => task.id === view.taskId) ?? null, detail: agent.details[view.taskId] ?? null, label: "Execution record" }
    : drawerTurn?.taskId
      ? { live: agent.turns[drawerTurn.id] ?? null, summary: null, detail: agent.details[drawerTurn.taskId] ?? null, label: `Agent turn · ${shorten(drawerTurn.user.content, 48)}` }
      : null;

  // Detailed journals load on demand when their details are opened.
  const drawerTaskId = drawerOpen && view.kind === "conversation" ? drawerTurn?.taskId ?? null : null;
  const drawerDetailLoaded = !!drawerTaskId && !!agent.details[drawerTaskId];
  useEffect(() => {
    if (drawerTaskId && !drawerDetailLoaded) void agent.loadDetail(drawerTaskId);
  }, [drawerTaskId, drawerDetailLoaded]);

  const statusText = modelAction === "load" || modelAction === "switch" || phase === "loading" ? "Loading model…"
    : modelAction === "unload" || phase === "unloading" ? "Unloading…"
      : modelInfo ? modelLabel(modelInfo.fileName) : "No model loaded";

  const showLimitBanner = mode === "chat" && modelReady && !!activeReference && lowOutputLimit(activeReference.settings)
    && dismissedLimit !== activeReference.id && view.kind !== "record";
  const knowledgeBlocked = mode === "chat" && selection.enabled && !!readiness.blocked;
  const leaseText = knowledge.indexing ? "Building a semantic index. Chat and Agent are available when it finishes."
    : knowledge.modelAction === "choosing" ? "Loading the semantic search model…"
      : knowledge.modelAction === "unloading" ? "Unloading the semantic search model…" : null;
  const lockReason = generating ? "Wait for the current answer to finish"
    : agentBusy ? "Wait for the Agent turn to finish"
      : modelAction || phase === "loading" ? "Wait for the chat model to finish loading"
        : speech.busy ? "Stop playback or wait for it to finish" : null;
  const knowledgeContext = useMemo<KnowledgeContext>(() => {
    const names = new Map(knowledge.documents.map((document) => [document.id, document.name]));
    return {
      revision: knowledge.sourceRevision,
      documentName: (id) => names.get(id) ?? null,
      liveCoverage: (id) => liveCoverage.get(id) ?? null,
      researchStage: (id) => researchStages.get(id) ?? null,
      attachmentAvailable: (id) => attachments.some((item) => item.id === id && item.phase === "ready"),
    };
  }, [knowledge.sourceRevision, knowledge.documents, liveCoverage, researchStages, attachments]);

  const dictateBlocked = dictation && (mode === "agent" || remoteSelected || research.enabled);
  const screenIncluded = platformSpeech && mode === "chat" && screen.included;
  const screenUnavailable = screenToggleBlock({ status: screen.status, dictated: !!dictation, cloud: cloudVoiceActive });
  const screenBlocked = screenSendBlock({
    status: screen.status, dictated: !!dictation, cloud: cloudVoiceActive, research: research.enabled,
    attachments: composerAttachments.length, documents: selection.enabled,
  });
  const idle = !busy && !voiceBusy && !speech.busy && !screen.asking;
  const canSend = screenIncluded
    ? screenCanSend({
      idle, draft, blocked: screenBlocked, threadOpen: view.kind === "empty" || view.kind === "conversation",
    })
    : idle && !!draft.trim() && !dictateBlocked && (mode === "agent"
      ? agentAvailable && validTimeout(Number(taskTimeout))
      : !!snapshot && !reviewRegeneration && !Number.isNaN(parsedOverride) && !attachmentProblem && (research.enabled
        ? researchReady
        : chatReady && !knowledgeBlocked));

  const composerStatus = screenComposerStatus({
    asking: screen.asking, stopping: screen.stopping, included: screenIncluded, busy, blocked: screenBlocked,
  }) ?? (dictateBlocked ? "To send this dictation, use local Chat with Search off."
    : !snapshot ? (startupError ? "The app couldn't start." : "Starting…")
    : generating ? (stopping ? "Stopping…" : pendingChat ? pendingChat.label
      : researching ? "Web research in progress. Stop ends all searching and page reading."
        : remote ? `Waiting for ${remote.settings.name}…` : "Generating locally…")
      : agent.running ? (activeHere
        ? (agent.activeApproval ? "Waiting for your approval. Approve, deny or cancel above." : "Agent is working. You can cancel at any time.")
        : `An Agent turn is running in “${shorten(activeTitle ?? "another conversation", 40)}”.`)
        : modelAction ? statusText
          : speech.busy ? "Read aloud is active."
          : leaseText ? leaseText
          : attachmentProblem ? attachmentProblem
          : mode === "chat" && research.enabled ? ""
          : mode === "chat" && remoteSelected ? (remote ? (remoteReady ? ""
            : `${remote.settings.name} isn’t ready. Open Providers in Settings.`) : "Loading the selected provider…")
          : !modelReady ? (bundled === "checking" && !snapshot.models.length ? "Checking the built-in assistant…"
            : phase === "loading" ? "Loading model…" : "Load a local model, or select a provider in Settings, to start")
            : mode === "agent" ? (agentUnavailable ?? (composerAttachments.length
              ? "Agent doesn't read Chat attachments. Switch to Chat to ask about them."
              : "Agent runs on this device with the tools and files you allow"))
              : knowledgeBlocked ? `${readiness.blocked!.title}. ${readiness.blocked!.detail}`
              : `Local inference · ${snapshot.preferences.enterToSend ? "Enter to send, Shift+Enter for a new line" : "Use the send button to send"}`);

  const inThread = view.kind === "conversation" && !!conversation?.turns.length;
  const placeholder = mode === "agent"
    ? (inThread ? "Ask the agent a follow-up…" : "Describe a task for the agent…")
    : research.enabled
      ? (research.mode === "page" ? "What should be done with this page?" : "Ask a question to research on the web…")
      : (inThread ? "Reply…" : "Ask anything…");

  const loadingReference = snapshot?.models.find((model) => model.id === selectedModelId) ?? null;
  const loadingBuiltIn = !!(autoLoad || loadingReference?.bundled);
  const chatGuidance = modelInfo && activeReference && referenceProfile(activeReference)?.builtIn && !supportsAgent
    ? `You're using ${builtInModelName}, the built-in lightweight assistant, for Chat. For Agent tasks and Thinking, select or import ${advancedModelName}.`
    : null;

  const screenSlots = placeTurns(screen.turns, voiceScope,
    view.kind === "conversation" ? conversation?.turns.length ?? 0 : 0);
  const screenSlot = (after: number) => screenSlots[after]?.map((turn) => (
    <ScreenTurnView key={`screen-${turn.key}`} turn={turn} loading={screen.status?.screen?.model.state === "loading"} />
  ));
  const hasScreenTurns = screenSlots.some((slot) => slot.length > 0);

  const emptyState = (
    <section className="empty-workspace" aria-label="New thread">
      <h2>{mode === "agent" ? "What should the agent do?" : "What can I help with?"}</h2>
      <p>
        {mode === "agent"
          ? "The agent can calculate, describe this device, search and read files you select, and find or open applications after you approve."
          : research.enabled ? (research.mode === "page" ? "Ask a question about a public webpage." : "Look up information in public sources.")
          : remote ? `Chat sends your requests to ${remote.settings.name} (${localityLabel(remote).toLowerCase()}). Agent mode stays on this computer.`
            : snapshot && !snapshot.models.length ? "Chat needs a local model or a provider you connect."
            : "Chat runs entirely on this computer with your local model."}
      </p>
      {!snapshot && !startupError && <p className="hint" role="status">Starting…</p>}
      {startupError && <Callout tone="error" title="The app couldn't start" role="alert">{startupError}</Callout>}
      {snapshot && (phase === "loading" || modelAction === "load" || modelAction === "switch") && (
        <p className="hint inline-status" role="status">
          <Spinner size={13} />{loadingBuiltIn ? `Starting ${builtInModelName}, the built-in assistant…` : "Loading the model…"}
        </p>
      )}
      {snapshot && mode === "chat" && remote && !remoteReady && (
        <Callout tone="warning" title={`${remote.settings.name} isn't ready`}
          actions={<button type="button" className="primary-button small" onClick={() => openModal("settings", "providers")}>Open Providers</button>}>
          {readinessCopy(remote).detail ?? readinessCopy(remote).label}
        </Callout>
      )}
      {snapshot && !modelReady && !(mode === "chat" && remote) && phase !== "loading" && !modelAction && (bundled === "checking" && !snapshot.models.length ? (
        <p className="hint inline-status" role="status"><Spinner size={13} />Checking the built-in assistant…</p>
      ) : bundled === "corrupted" ? (
        <Callout tone="error" role="alert" title="The built-in assistant couldn't be verified"
          actions={<button type="button" className="primary-button small" onClick={() => openModal("models")}>
            {snapshot.models.length ? "Choose a model" : "Discover models"}
          </button>}>
          Its model file is damaged or was changed, so it wasn't loaded. Reinstall the app to restore it
          {snapshot.models.length ? ", or choose one of your models." : ", or discover a model to use on this computer."}
        </Callout>
      ) : snapshot.models.length ? (
        <Callout tone="accent" title="Choose a model to begin"
          actions={<>
            <button type="button" className="primary-button small" onClick={() => openModal("models")}>Choose a model</button>
            <button type="button" className="secondary-button small" onClick={() => openModal("settings", "providers")}>Use a provider</button>
          </>}>
          {`Your models are listed in Models. ${builtInModelName} handles everyday Chat; ${advancedModelName} adds Agent tasks and Thinking. You can also connect a cloud or self-hosted provider for Chat.`}
        </Callout>
      ) : (
        <Onboarding onLocal={() => openModal("models")} onProviders={() => openModal("settings", "providers")} />
      ))}
      {snapshot && modelReady && mode === "agent" && !supportsAgent && (
        <Callout tone="accent" title={`Agent needs ${advancedModelName}`}
          actions={<button type="button" className="secondary-button small" onClick={() => openModal("models")}>Open Models</button>}>
          {capabilityGuidance(modelInfo)}
        </Callout>
      )}
      {snapshot && (mode === "chat" ? chatReady : modelReady && supportsAgent) && (
        <ul className="suggestions" aria-label="Suggestions">
          {(mode === "agent" ? agentSuggestions : chatSuggestions).map((text) => (
            <li key={text}>
              <button type="button" className="suggestion" onClick={() => { replaceDraft(text); setDraftImageSources([]); focusComposer(); }}>
                {mode === "agent" ? <AgentIcon size={14} /> : <ChatIcon size={14} />}<span>{text}</span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {snapshot && modelReady && mode === "chat" && chatGuidance && (
        <p className="hint capability-note">
          {chatGuidance}{" "}
          <button type="button" className="link-button" onClick={() => openModal("models")}>Models</button>
        </p>
      )}
    </section>
  );

  const overlay = (narrow && !sidebarCollapsed) || drawerOpen;

  return (
    <div className={`app${sidebarCollapsed ? " app-sidebar-collapsed" : ""}${drawerOpen ? " app-drawer-open" : ""}${narrow ? " app-narrow" : ""}`}>
      <Sidebar collapsed={sidebarCollapsed} onToggle={() => setSidebarCollapsed((value) => !value)}
        onNewThread={newThread} newDisabled={generating} searching={searching} onSearching={setSearching}
        query={query} onQuery={setQuery} searchError={searchError} items={recent} records={records} currentKey={currentKey}
        navigationDisabled={generating || operation === "opening"} onOpen={(item) => void openConversation(item.id)}
        onOpenRecord={openRecord}
        onInterpreter={() => { void invoke("interpreter_open").catch((error: unknown) => setError(errorMessage(error))); }}
        onCaptions={() => { void invoke("captions_open").catch((error: unknown) => setError(errorMessage(error))); }}
        onGlance={() => { void invoke("glance_show").catch((error: unknown) => setError(errorMessage(error))); }}
        onKnowledge={() => openDestination("knowledge")} onMemory={() => openDestination("memory")}
        onModels={() => openModal("models")} onSettings={() => openModal("settings")} loading={!snapshot} />

      {overlay && (
        <button type="button" className={`scrim${drawerOpen && !(narrow && !sidebarCollapsed) ? " scrim-drawer" : ""}`}
          aria-label="Close panel" tabIndex={-1}
          onClick={() => { if (narrow) setSidebarCollapsed(true); setDrawerOpen(false); }} />
      )}

      <main className="workspace" aria-label={title}>
        <header className="topbar">
          <h1 className="topbar-title" title={title}>{title}</h1>
          <span className="spacer" />
          {mode === "chat" && remoteSelected ? (
            <button type="button" className="status-pill" onClick={() => openModal("settings", "providers")}
              title="Providers" aria-label={remote ? `Chat uses ${remote.settings.name}. ${localityLabel(remote)}. Open providers.` : "Open the selected provider"}>
              <span className={`status-dot status-${remoteReady ? "ready" : "empty"}`} aria-hidden="true" />
              <span className="status-pill-label">{remote ? (remote.settings.locality === "cloud" ? "Cloud" : "Self-hosted") : "Provider"}</span>
              <span className="status-pill-model">{remote ? `${remote.settings.name} · ${remote.settings.model}` : "Loading…"}</span>
            </button>
          ) : (
            <button type="button" className="status-pill" onClick={() => openModal("models")}
              title="Models" aria-label={`Model status: ${statusText}. Open models.`}>
              <span className={`status-dot status-${modelAction ? "loading" : phase}`} aria-hidden="true" />
              <span className="status-pill-label">Local</span>
              <span className="status-pill-model">{statusText}</span>
            </button>
          )}
          {platformSpeech && (liveVoiceOpen || mode === "chat" && (view.kind === "empty" || view.kind === "conversation")) && (
            <button type="button" className="ghost-button small" aria-expanded={liveVoiceOpen}
              onClick={() => setLiveVoiceOpen((open) => !open)}>Voice conversation</button>
          )}
          {cloudSettings && (cloudVoiceOpen || mode === "chat" && (view.kind === "empty" || view.kind === "conversation")) && (
            <button type="button" className="ghost-button small" aria-expanded={cloudVoiceOpen}
              title={cloudVoiceActive ? "Closing the panel stops the session" : undefined}
              onClick={() => setCloudVoiceOpen((open) => !open)}><CloudIcon size={14} />Cloud voice</button>
          )}
          {platformSpeech && (screen.visible || mode === "chat" && (view.kind === "empty" || view.kind === "conversation")) && (
            <button type="button" className="ghost-button small" aria-expanded={screen.visible}
              title={screen.active ? "The panel stays open while watching" : undefined}
              onClick={() => screen.setOpen(!screen.visible)}>Screen watching</button>
          )}
          {view.kind === "conversation" && conversation && (
            <Menu label="Conversation options" align="end" trigger={<MoreIcon size={18} />} className="topbar-menu" disabled={busy}>
              {(close) => (
                <>
                  <MenuItem icon={<EditIcon size={15} />} onSelect={() => { close(); openModal("rename"); }}>Rename</MenuItem>
                  <MenuItem icon={<NoteIcon size={15} />} onSelect={() => { close(); openModal("instructions"); }}>Instructions</MenuItem>
                  <MenuItem danger icon={<TrashIcon size={15} />} onSelect={() => { close(); openModal("delete"); }}>Delete</MenuItem>
                </>
              )}
            </Menu>
          )}
          {!destination && (
            <IconButton label={drawerOpen ? "Hide details" : "Show details"} aria-pressed={drawerOpen}
              onClick={() => setDrawerOpen((value) => !value)}><PanelRightIcon size={18} /></IconButton>
          )}
        </header>

        {cloudSettings && cloudVoiceOpen
          && <CloudVoice settings={cloudSettings} onActive={setCloudVoiceActive} />}
        {liveVoiceOpen && <LiveVoice
          screen={screen.status}
          blocked={cloudVoiceActive ? "A cloud voice session is using the microphone. Stop it first." : null}
          conversationId={view.kind === "conversation" ? view.id : null}
          onOpen={(id) => void openConversation(id)}
          onSettled={(id) => {
            setRefresh((tick) => tick + 1);
            if (viewRef.current.kind === "conversation" && viewRef.current.id === id) {
              void loadConversation(id).catch((failure: unknown) => setError(errorMessage(failure)));
            }
          }}
        />}
        {screen.visible && <ScreenWatchPanel screen={screen} unavailable={screenUnavailable} />}
        {view.kind === "knowledge" ? (
          <div className="thread-scroll"><KnowledgeView knowledge={knowledge} lockReason={lockReason} /></div>
        ) : view.kind === "memory" ? (
          <div className="thread-scroll"><MemoryView enabled={memoryEnabled} onEnabledChange={changeMemoryEnabled} /></div>
        ) : (<>
        <div className="thread-scroll" ref={scroll} onScroll={onScroll} tabIndex={-1}>
          <div className="thread" aria-live={view.kind === "empty" ? undefined : "polite"} aria-busy={generating || agent.running}>
            {operation === "opening" ? <p className="empty-line" role="status">Opening conversation…</p>
              : view.kind === "empty" ? (hasScreenTurns ? screenSlot(0) : emptyState)
                : view.kind === "record" ? (
                  <LegacyRecord summary={agent.tasks.find((task) => task.id === view.taskId) ?? null}
                    detail={agent.details[view.taskId] ?? null} onDetails={() => setDrawerOpen(true)} />
                ) : conversation && conversation.turns.length === 0 && !hasScreenTurns && !pendingAgent && pendingChat?.conversationId !== conversation.id ? emptyState
                  : conversation && (
                    <ConversationView conversation={conversation} loadedAt={loadedAt} agent={agent}
                      busy={busy || speech.busy || screen.asking || !modelReady} generating={generating} contextLength={contextLength}
                      screenSlot={screenSlot}
                      pendingAgentPrompt={pendingAgent?.conversationId === conversation.id ? pendingAgent.prompt : null}
                      chatActions={{
                        onRegenerate: (regenerate) => void generate("regenerate", regenerate),
                        onContinue: (messageId) => void generate("continue", {}, messageId),
                        onOpenLimits: () => openModal("models"),
                      }}
                      continuation={continuationView} knowledge={knowledgeContext}
                      speech={platformSpeech ? {
                        playback: speech,
                        disabled: busy || voiceBusy || !!modal,
                        onSettings: () => openModal("models", undefined, true),
                      } : null}
                      pendingChat={pendingChat?.conversationId === conversation.id ? pendingChat : null}
                      onDetails={(turnId) => { setDrawerTurnId(turnId); setDrawerOpen(true); }} />
                  )}
          </div>
        </div>

        <div className="composer-dock">
          {returnToAgent && agent.active && (
            <Callout tone={agent.activeApproval ? "warning" : "neutral"}
              title={agent.activeApproval ? "An Agent turn is waiting for your approval" : "An Agent turn is running"}
              actions={<>
                <button type="button" className="link-button" disabled={operation !== null}
                  onClick={() => { follow.current = true; void openConversation(agent.active!.conversationId); }}>
                  Return to “{shorten(activeTitle ?? "conversation", 32)}”
                </button>
                <button type="button" className="link-button danger-text" disabled={agent.cancelling}
                  onClick={() => void agent.cancel()}>{agent.cancelling ? "Cancelling…" : "Cancel turn"}</button>
              </>} />
          )}
          {showJump && (
            <button type="button" className="jump-button" onClick={jumpToLatest}>
              <ArrowDownIcon size={14} />Jump to latest
            </button>
          )}
          {error && !editing && (
            <Callout tone="error" role="alert" title="Something went wrong"
              actions={<button type="button" className="link-button" onClick={() => setError(null)}>Dismiss</button>}>
              {error}
            </Callout>
          )}
          {chatNotice && mode === "chat" && (
            <Callout tone={chatNotice.tone} role={chatNotice.tone === "neutral" ? "status" : "alert"} title={chatNotice.title}
              actions={<>
                {(chatNotice.fix === "model" || chatNotice.fix === "index") && (
                  <button type="button" className="secondary-button small" onClick={() => { setChatNotice(null); openDestination("knowledge"); }}>
                    Open Knowledge
                  </button>
                )}
                {chatNotice.fix && selection.mode !== "keyword" && (
                  <button type="button" className="secondary-button small"
                    onClick={() => { setSelection((current) => ({ ...current, mode: "keyword" })); setChatNotice(null); }}>
                    Use Keyword instead
                  </button>
                )}
                <button type="button" className="link-button" onClick={() => setChatNotice(null)}>Dismiss</button>
              </>}>
              {chatNotice.detail}
            </Callout>
          )}
          {mode === "agent" && agent.error && !agent.activeApproval && (
            <Callout tone="error" role="alert" title="Agent"
              actions={<button type="button" className="link-button" onClick={() => agent.setError(null)}>Dismiss</button>}>
              {agent.error}
            </Callout>
          )}
          {showLimitBanner && activeReference && (
            <Callout tone="warning" title={`Replies are limited to ${activeReference.settings.maxTokens} tokens`}
              actions={<>
                <button type="button" className="secondary-button small" disabled={busy}
                  onClick={() => openModal("models")}>Review recommended settings</button>
                <button type="button" className="link-button" onClick={() => setDismissedLimit(activeReference.id)}>
                  Keep {activeReference.settings.maxTokens}
                </button>
              </>}>
              This model's saved output limit is low, so longer answers, and answers with Thinking, may be cut off.
              Models shows the recommended settings, which you can review before applying.
            </Callout>
          )}
          <Composer inputRef={composer} mode={mode} onModeChange={setMode}
            agentAvailable={agentAvailable} agentUnavailable={agentUnavailable}
            draft={draft} onDraftChange={setDraft} onSubmit={submit}
            onStop={() => (agent.running ? void agent.cancel() : screen.asking ? void screen.cancel() : void stopChat())}
            canSend={canSend} inputDisabled={!snapshot}
            showStop={generating || agent.running || screen.asking}
            stopLabel={agent.running ? "Cancel Agent turn" : screen.asking ? "Stop screen question" : "Stop generating"}
            canStop={agent.running ? !agent.cancelling
              : screen.asking ? !screen.stopping
              : generating && !stopping && (pendingChat !== null
                || conversation?.turns.at(-1)?.assistants.at(-1)?.message.state === "streaming")}
            stopping={agent.running ? agent.cancelling : screen.asking ? screen.stopping : stopping}
            enterToSend={snapshot?.preferences.enterToSend ?? true}
            models={(snapshot?.models ?? []).filter((model) => model.available !== false)} activeModelId={modelReady || phase === "generating" ? snapshot?.activeModelId ?? null : null}
            modelBusy={modelAction === "load" || modelAction === "switch" ? "Loading…" : modelAction === "unload" ? "Unloading…" : null}
            modelLocked={chatBusy || agentBusy || voiceBusy || speech.busy}
            onSelectModel={selectModelFromComposer} onManageModels={() => openModal("models")}
            thinkingSupported={supportsThinking} thinking={thinking} onThinkingChange={setThinking}
            savedMaxTokens={activeReference?.settings.maxTokens ?? null}
            outputOverride={outputOverride} onOutputOverride={setOutputOverride} contextLength={contextLength}
            onOpenModelSettings={() => openModal("models")}
            timeout={taskTimeout} onTimeoutChange={setTaskTimeout}
            scopes={agent.scopes} scopeRemaining={agent.scopeRemaining} scopeAction={agent.scopeAction}
            scopeError={agent.scopeError} onGrant={(kind) => void agent.grant(kind)}
            onRevoke={(scope) => void revokeScope(scope)} onManageAccess={() => openModal("access")}
            grantDisabled={busy} lockMenus={!!agent.activeApproval} status={composerStatus}
            placeholder={screenIncluded ? "Ask about your screen…" : placeholder}
            voiceControl={<VoiceInput
              conversationId={view.kind === "conversation" ? view.id : null}
              scope={voiceScope} revision={() => draftRevision.current}
              disabled={busy || speech.busy || !snapshot || !!modal || !!agent.activeApproval}
              onBusy={setVoiceBusy} onModels={() => openModal("models")}
              onTranscript={(token, speech) => {
                const combined = draft.trim() ? `${draft}

${speech.text}` : speech.text;
                if (new TextEncoder().encode(combined).length > 65_536) {
                  void invoke("voice_cancel", { id: token }).catch(() => undefined);
                  setError("The dictation would exceed the Chat draft limit.");
                  return;
                }
                const previous = currentVoiceDraft.current;
                if (previous) void invoke("voice_cancel", { id: previous.token }).catch(() => undefined);
                updateVoiceDraft({ scope: voiceScope, token, text: combined });
                setResearch((current) => ({ ...current, reviewedQuery: null }));
                focusComposer();
              }}
            />}
            screenControl={platformSpeech && <ScreenToggle screen={screen} unavailable={screenUnavailable} />}
            knowledgeControl={(
              <KnowledgeControl selection={selection} onChange={(next) => { setSelection(next); setChatNotice(null); }}
                documents={knowledge.documents} loaded={knowledge.loaded} indexStates={knowledge.indexStates}
                readiness={readiness} memoryEnabled={memoryEnabled} disabled={!!agent.activeApproval || !snapshot}
                onOpenKnowledge={() => openDestination("knowledge")} onOpenMemory={() => openDestination("memory")} />
            )}
            researchControl={(
              <SearchControl draft={research} disabled={!!agent.activeApproval || !snapshot || generating}
                onChange={(next) => { setResearch(next); setChatNotice(null); }} />
            )}
            attachmentControl={(
              <>
                <AttachButton disabled={!!agent.activeApproval || !snapshot || generating} busy={attaching}
                  count={composerAttachments.length} onAttach={() => void attachFiles()} />
                {camera.button}
                {previousAvailable && (
                  <button type="button" className="composer-pill" aria-pressed={usePreviousFiles}
                    disabled={generating || reviewRegeneration} title={previousAttachments.map((file) => file.name).join(", ")}
                    onClick={() => { setUsePreviousFiles(!usePreviousFiles); setShare(emptyShare); }}>
                    Previous files
                  </button>
                )}
              </>
            )}
            attachmentTray={(
              <>
              {camera.panel}
              <AttachmentTray views={composerAttachments} included={includedAttachment} disabled={generating} visual={visualActions}
                error={attachmentError} rejected={rejectedFiles} plan={attachmentPlan} share={effectiveShare}
                showSharing={reviewRegeneration || !!draft.trim() || composerAttachments.length > 0}
                onCancelReview={reviewRegeneration ? () => { setReviewRegeneration(false); setShare(emptyShare); } : undefined}
                remoteName={remoteTarget?.name ?? null} onShareChange={(next) => {
                  setShare(next);
                  setConfirmedAttachmentSelection(next.confirmed ? sharingSelection : null);
                }}
                onToggle={(id) => {
                  setShare(emptyShare);
                  setPausedAttachments((current) => {
                    const next = new Set(current);
                    if (next.has(id)) next.delete(id); else next.add(id);
                    return next;
                  });
                }}
                onCancel={(id) => void changeAttachment("cancel", id)}
                onRemove={(id) => void changeAttachment("remove", id)}
                onRetention={(id, keep) => void changeAttachment(keep ? "keep" : "temporary", id)}
                onDismissError={() => { setAttachmentError(null); setRejectedFiles([]); }} />
              </>
            )}
            researchPanel={research.enabled ? (
              <ResearchBar draft={searchDraft} onChange={setResearch} plan={{ ...plan, problem: researchProblem }} view={webResearch}
                remoteName={remote && remoteReady ? remote.settings.name : null} remoteLocality={remote ? localityLabel(remote) : null}
                message={draft} disabled={generating}
                onOpenSettings={() => openModal("settings", "web")} />
            ) : null} />
        </div>
        </>)}
      </main>

      <DetailsDrawer open={drawerOpen && !destination} onClose={() => setDrawerOpen(false)}
        view={view.kind === "knowledge" || view.kind === "memory" ? "empty" : view.kind} conversation={view.kind === "conversation" ? conversation : null} model={modelInfo}
        onEditConversation={(kind) => openModal(kind)} agentTask={drawerTask}
        scopes={agent.scopes} scopeRemaining={agent.scopeRemaining} onManageAccess={() => openModal("access")} />

      {snapshot && modal === "settings" && (
        <SettingsDialog snapshot={snapshot} category={settingsCategory} onCategory={(next) => {
          // Switching categories keeps the library selection and its drafts.
          if (next === "models") prepareModels(false);
          setInitialSpeechSettings(false);
          setSettingsCategory(next);
        }}
          onSavePreferences={(preferences) => setSnapshot({ ...snapshot, preferences })}
          onClose={() => setModal(null)} modelAction={modelAction}
          speech={platformSpeech ? speech : null} initialSpeechSettings={initialSpeechSettings}
          models={{
            snapshot, selectedId: selectedModelId, action: modelAction,
            onSelect: (id) => { setSelectedModelId(id); setModelNotice(null); setModelError(null); },
            operationLocked: chatBusy || agentBusy || voiceBusy || speech.busy, error: modelError, notice: modelNotice,
            onImport: () => void importModel(), onLoad: (reference, settings) => void loadModel(reference, settings),
            onUnload: () => void unloadModel(), onSaveSettings: (reference, settings) => void saveModelSettings(reference, settings),
            recommended, onReload: (reference, settings) => void reloadWithSettings(reference, settings), bundled,
            onResetSettings: (reference, reload) => void resetModelSettings(reference, reload),
          }}
          knowledge={knowledge} knowledgeLock={lockReason} memoryEnabled={memoryEnabled} onMemoryEnabledChange={changeMemoryEnabled}
          onOpenKnowledge={() => { setModal(null); openDestination("knowledge"); }}
          onOpenMemory={() => { setModal(null); openDestination("memory"); }}
          onManageAccess={() => openModal("access")}
          providers={{ list: providers, intelligence: snapshot.intelligence, busy: providersBusy || chatBusy, onChanged: refreshProviders }}
          webResearch={{ view: webResearch, busy: chatBusy, onChanged: (view) => {
            setWebResearch(view);
            setResearch((current) => current.reviewedQuery ? { ...current, reviewedQuery: null } : current);
          } }} />
      )}
      {modal === "access" && (
        <AccessDialog scopes={agent.scopes} remaining={agent.scopeRemaining} action={agent.scopeAction}
          error={agent.scopeError} disabled={busy} onGrant={(kind) => void agent.grant(kind)}
          onRevoke={(scope) => void revokeScope(scope)} onClose={() => setModal(null)} />
      )}
      {conversation && editing && (
        <EditConversationDialog kind={modal} conversation={conversation} error={editError} busy={chatBusy}
          onSubmit={(value) => void editConversation(value)} onClose={() => { setEditError(null); setModal(null); }} />
      )}
    </div>
  );
}
