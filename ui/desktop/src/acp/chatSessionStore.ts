import { useEffect, useState } from 'react';
import type { GooseSessionNotification_unstable } from '@aaif/goose-acp-client';
import type { SessionNotification } from '@agentclientprotocol/sdk/unstable';
import type { TokenState } from '../types/chat';
import { ChatState } from '../types/chatState';
import { getToolConfirmationContent, type Message, type NotificationEvent } from '../types/message';
import type { Session } from '../types/session';
import {
  createAcpSessionNotificationAdapter,
  type AcpChatStateChange,
  type AcpSessionNotificationAdapter,
} from './sessionNotificationAdapter';
import type { ElicitationStatus } from './adapter/elicitations';
import { cloneMessage, isCreatedFallback, markCreatedFallback } from './adapter/shared';
import type { AcpElicitationRequest } from './elicitationRequests';
import type { AcpPermissionRequest } from './permissionRequestTypes';
import type { AcpReplayNotification } from './sessions';

export interface PromptCancellationState {
  attemptId: string | null;
  runId: string | null;
  phase: 'cancelling' | 'cancelStalled';
  requestId: string;
  cancelInFlight: boolean;
  promptSettled: boolean;
}

export interface AcpChatSessionSnapshot {
  session: Session | undefined;
  messages: Message[];
  tokenState: TokenState;
  notifications: NotificationEvent[];
  progressMessage: string | undefined;
  chatState: ChatState;
  sessionLoadError: string | undefined;
  sessionRefreshError: string | undefined;
  earlierHistoryError?: string;
  replaying: boolean;
  hasEarlier?: boolean;
  earlierCursor?: string;
  fullHistory?: boolean;
  hasLater?: boolean;
  latestCursor?: string;
  windowed?: boolean;
  activePromptAttemptId: string | null;
  activeRunId: string | null;
  pendingCancelPromptAttemptId: string | null;
  promptCancellation?: PromptCancellationState | null;
  stateVersion?: number;
}

type SnapshotListener = (snapshot: AcpChatSessionSnapshot) => void;

interface StoreEntry extends AcpChatSessionSnapshot {
  adapter: AcpSessionNotificationAdapter;
  windowNotificationAdapter?: AcpSessionNotificationAdapter;
  promptCancellation: PromptCancellationState | null;
  pendingUserInputRequestIds: Set<string>;
  pendingLocalSteerMessages: Map<string, Message>;
  // A prompt the user just sent, kept across a session load that finishes while the prompt
  // waits for replay: the replayed transcript does not contain it yet and has no matching id.
  pendingLocalPromptMessages: Map<string, Message>;
  // Local-only transcript messages (e.g. credits notice) kept across replay materialization.
  localTranscriptMessages: Map<string, Message>;
  // Set synchronously once a submit passes its initial checks until dispatch or refusal, so a
  // replay that finishes while the prompt is parked cannot clear the busy state.
  pendingPromptDispatch: boolean;
  replayFallback: {
    tokenState: TokenState;
    notifications: NotificationEvent[];
    progressMessage: string | undefined;
    activeRunId: string | null;
    hasLater: boolean;
    latestCursor?: string;
  } | null;
  // A session-load replay is streaming into the adapter: messages are materialized once in
  // finishSessionLoad instead of being copied per notification.
  replaying: boolean;
  // Cached result of the last notify(); reused while a session-load replay is
  // in flight so per-notification reads don't deep-clone the growing message
  // array (see applyAcpSessionNotification / getSnapshot).
  lastSnapshot?: AcpChatSessionSnapshot;
  historyExtended: boolean;
  loadingFullHistory: boolean;
  pendingEarlierPages: PendingEarlierPage[];
  tailStartMessageId?: string | null;
}
interface PendingEarlierPage {
  messages: Message[];
  hasEarlier: boolean;
  earlierCursor?: string;
  beforeMessageId: string;
}

const initialTokenState: TokenState = {
  inputTokens: 0,
  outputTokens: 0,
  totalTokens: 0,
  accumulatedInputTokens: 0,
  accumulatedOutputTokens: 0,
  accumulatedTotalTokens: 0,
};

export interface AcpChatSessionStore {
  getSnapshot(sessionId: string): AcpChatSessionSnapshot | undefined;
  subscribe(sessionId: string, listener: SnapshotListener): () => void;
}

export interface AcpChatSessionActions {
  deleteSnapshot(sessionId: string): void;

  applyAcpSessionNotification(notification: SessionNotification): AcpChatSessionSnapshot;
  applyAcpGooseSessionNotification(
    notification: GooseSessionNotification_unstable
  ): AcpChatSessionSnapshot;
  applyPermissionRequest(request: AcpPermissionRequest): AcpChatSessionSnapshot;
  cancelPermissionRequest(
    sessionId: string,
    toolCallId: string,
    generation: string
  ): AcpChatSessionSnapshot | undefined;
  applyElicitationRequest(request: AcpElicitationRequest): AcpChatSessionSnapshot;
  setElicitationStatus(
    sessionId: string,
    elicitationId: string,
    status: ElicitationStatus
  ): AcpChatSessionSnapshot | undefined;

  setSessionMetadata(sessionId: string, session: Session | undefined): AcpChatSessionSnapshot;
  startSessionLoad(sessionId: string, options?: { fullHistory?: boolean }): AcpChatSessionSnapshot;
  finishSessionLoad(
    sessionId: string,
    session: Session,
    hasEarlier?: boolean,
    fullHistory?: boolean,
    earlierCursor?: string
  ): AcpChatSessionSnapshot;
  prependEarlierMessages(
    sessionId: string,
    notifications: AcpReplayNotification[],
    hasEarlier: boolean,
    earlierCursor?: string,
    beforeMessageId?: string
  ): AcpChatSessionSnapshot;
  applyMessageWindow(
    sessionId: string,
    notifications: AcpReplayNotification[],
    meta: {
      hasEarlier: boolean;
      earliestCursor?: string;
      hasLater: boolean;
      latestCursor?: string;
    }
  ): AcpChatSessionSnapshot;
  setEarlierHistoryError(
    sessionId: string,
    earlierHistoryError: string | undefined
  ): AcpChatSessionSnapshot;
  failSessionLoad(sessionId: string, sessionLoadError: string): AcpChatSessionSnapshot;
  failSessionRefresh(sessionId: string, sessionRefreshError: string): AcpChatSessionSnapshot;
  setSessionLoadError(
    sessionId: string,
    sessionLoadError: string | undefined
  ): AcpChatSessionSnapshot;

  setMessages(sessionId: string, messages: Message[]): AcpChatSessionSnapshot;
  appendLocalTranscriptMessage(sessionId: string, message: Message): AcpChatSessionSnapshot;
  addPendingLocalSteerMessage(sessionId: string, message: Message): AcpChatSessionSnapshot;
  markPendingLocalPromptMessage(sessionId: string, message: Message): AcpChatSessionSnapshot;
  clearPendingLocalPromptMessage(sessionId: string, messageId: string): AcpChatSessionSnapshot;
  beginPendingPromptDispatch(sessionId: string): AcpChatSessionSnapshot;
  endPendingPromptDispatch(sessionId: string): AcpChatSessionSnapshot;
  setChatState(sessionId: string, chatState: ChatState): AcpChatSessionSnapshot;
  setSessionActiveRunId(sessionId: string, activeRunId: string | null): AcpChatSessionSnapshot;
  resolveUserInputRequest(
    sessionId: string,
    userInputRequestId: string
  ): AcpChatSessionSnapshot | undefined;

  startPromptAttempt(sessionId: string, promptAttemptId: string): AcpChatSessionSnapshot;
  acceptSteeredPromptAttempt(
    sessionId: string,
    promptAttemptId: string,
    runId: string,
    originalMessageId: string | null | undefined,
    steeredMessage: Message
  ): AcpChatSessionSnapshot | undefined;
  finishTrackedSteer(sessionId: string, runId: string): AcpChatSessionSnapshot;
  startPromptCancellation(
    sessionId: string,
    promptAttemptId: string,
    requestId: string
  ): AcpChatSessionSnapshot | undefined;
  startActiveRunCancellation(
    sessionId: string,
    runId: string,
    requestId: string
  ): AcpChatSessionSnapshot | undefined;
  retryPromptCancellation(sessionId: string, requestId: string): AcpChatSessionSnapshot | undefined;
  reportPromptCancelRequest(
    sessionId: string,
    requestId: string,
    outcome: 'sent' | 'failed' | 'stalled'
  ): AcpChatSessionSnapshot | undefined;
  settlePromptCancellation(
    sessionId: string,
    promptAttemptId: string
  ): AcpChatSessionSnapshot | undefined;
  confirmNoActiveRun(sessionId: string): AcpChatSessionSnapshot | undefined;
  finishPromptAttemptIfCurrent(sessionId: string, promptAttemptId: string): boolean;
  clearActivePromptAttempt(sessionId: string): AcpChatSessionSnapshot | undefined;
  isCurrentPromptAttempt(sessionId: string, promptAttemptId: string): boolean;
}

interface AcpChatSessionStoreInternal extends AcpChatSessionStore, AcpChatSessionActions {
  subscribe(sessionId: string, listener: (snapshot: AcpChatSessionSnapshot) => void): () => void;
}

function prependUniqueMessages(existing: Message[], earlier: Message[]): Message[] {
  if (earlier.length === 0) {
    return existing;
  }
  const existingIds = new Set(existing.map((message) => message.id).filter(Boolean));
  const uniqueEarlier = earlier.filter((message) => !message.id || !existingIds.has(message.id));
  return uniqueEarlier.length === 0 ? existing : [...uniqueEarlier, ...existing];
}
function settleWaitingForUserInput(entry: StoreEntry): boolean {
  if (
    entry.chatState !== ChatState.WaitingForUserInput ||
    entry.pendingUserInputRequestIds.size > 0
  ) {
    return false;
  }
  if (entry.activePromptAttemptId || entry.activeRunId) {
    entry.chatState = ChatState.Streaming;
  } else {
    entry.chatState = ChatState.Idle;
    entry.progressMessage = undefined;
  }
  return true;
}
function mergeEarlierHistory(
  previous: Message[],
  replayed: Message[],
  tailStartMessageId: string
): Message[] | null {
  if (replayed[0]?.id !== tailStartMessageId) {
    return null;
  }
  const overlapIndex = previous.findIndex((message) => message.id === tailStartMessageId);
  return overlapIndex < 0 ? null : [...previous.slice(0, overlapIndex), ...replayed];
}
function createAcpChatSessionStoreInternal(): AcpChatSessionStoreInternal {
  const sessionsById = new Map<string, StoreEntry>();
  const listenersBySessionId = new Map<string, Set<SnapshotListener>>();

  const getSnapshot: AcpChatSessionStore['getSnapshot'] = (sessionId) => {
    const entry = sessionsById.get(sessionId);
    if (!entry) {
      return undefined;
    }
    // While a session-load replay is streaming in, serve the snapshot cached
    // by the last notify() instead of deep-cloning the growing message array
    // on every read (getSnapshot is called per replay notification).
    if (entry.replaying && entry.lastSnapshot) {
      return entry.lastSnapshot;
    }
    return snapshotFromEntry(entry);
  };

  const subscribe: AcpChatSessionStoreInternal['subscribe'] = (sessionId, listener) => {
    const listeners = listenersBySessionId.get(sessionId) ?? new Set<SnapshotListener>();
    listeners.add(listener);
    listenersBySessionId.set(sessionId, listeners);

    let subscribed = true;
    return () => {
      if (!subscribed) {
        return;
      }

      subscribed = false;
      const currentListeners = listenersBySessionId.get(sessionId);
      if (!currentListeners) {
        return;
      }

      currentListeners.delete(listener);
      if (currentListeners.size === 0) {
        listenersBySessionId.delete(sessionId);
      }
    };
  };

  const deleteSnapshot: AcpChatSessionActions['deleteSnapshot'] = (sessionId) => {
    sessionsById.delete(sessionId);
  };

  const getOrCreateEntry = (sessionId: string): StoreEntry => {
    const existing = sessionsById.get(sessionId);
    if (existing) {
      return existing;
    }

    const entry: StoreEntry = {
      session: undefined,
      messages: [],
      tokenState: { ...initialTokenState },
      notifications: [],
      progressMessage: undefined,
      chatState: ChatState.Idle,
      sessionLoadError: undefined,
      sessionRefreshError: undefined,
      earlierHistoryError: undefined,
      activePromptAttemptId: null,
      activeRunId: null,
      pendingCancelPromptAttemptId: null,
      promptCancellation: null,
      pendingUserInputRequestIds: new Set(),
      pendingLocalSteerMessages: new Map(),
      pendingLocalPromptMessages: new Map(),
      localTranscriptMessages: new Map(),
      pendingPromptDispatch: false,
      replayFallback: null,
      replaying: false,
      hasEarlier: false,
      earlierCursor: undefined,
      fullHistory: false,
      historyExtended: false,
      loadingFullHistory: false,
      pendingEarlierPages: [],
      adapter: createAcpSessionNotificationAdapter(),
    };
    sessionsById.set(sessionId, entry);
    return entry;
  };

  const notify = (sessionId: string, entry: StoreEntry): AcpChatSessionSnapshot => {
    const previous = entry.lastSnapshot;
    if (
      !previous ||
      previous.activeRunId !== entry.activeRunId ||
      previous.chatState !== entry.chatState ||
      previous.activePromptAttemptId !== entry.activePromptAttemptId ||
      previous.pendingCancelPromptAttemptId !== entry.pendingCancelPromptAttemptId ||
      previous.replaying !== entry.replaying
    ) {
      entry.stateVersion = (entry.stateVersion ?? 0) + 1;
    }
    const snapshot = snapshotFromEntry(entry);
    entry.lastSnapshot = snapshot;
    const listeners = listenersBySessionId.get(sessionId);
    if (listeners) {
      for (const listener of listeners) {
        listener(snapshot);
      }
    }
    return snapshot;
  };

  const setSessionMetadata: AcpChatSessionActions['setSessionMetadata'] = (sessionId, session) => {
    const entry = getOrCreateEntry(sessionId);
    entry.session = session;
    return notify(sessionId, entry);
  };

  const startSessionLoad: AcpChatSessionActions['startSessionLoad'] = (sessionId, options) => {
    const entry = getOrCreateEntry(sessionId);
    if (entry.replaying && options?.fullHistory) {
      entry.loadingFullHistory = true;
      return entry.lastSnapshot ?? snapshotFromEntry(entry);
    }
    entry.loadingFullHistory = options?.fullHistory === true;
    // A chat that is already on screen keeps its messages and its chat state while the server
    // replays: blanking the view showed "loading conversation..." for a second or two every time
    // another device added a turn.
    const visibleMessages = entry.messages;
    const visibleChatState = entry.chatState;
    const visibleTokenState = entry.tokenState;
    const visibleNotifications = entry.notifications;
    const visibleProgressMessage = entry.progressMessage;
    const visibleActiveRunId = entry.activeRunId;
    const visibleHasLater = entry.hasLater ?? false;
    const visibleLatestCursor = entry.latestCursor;
    resetReplayState(entry);
    entry.sessionLoadError = undefined;
    entry.sessionRefreshError = undefined;
    entry.earlierHistoryError = undefined;
    entry.replaying = true;
    entry.replayFallback = {
      tokenState: visibleTokenState,
      notifications: visibleNotifications,
      progressMessage: visibleProgressMessage,
      activeRunId: visibleActiveRunId,
      hasLater: visibleHasLater,
      latestCursor: visibleLatestCursor,
    };
    if (visibleMessages.length > 0) {
      entry.messages = visibleMessages;
      entry.chatState =
        visibleChatState === ChatState.LoadingConversation ? ChatState.Idle : visibleChatState;
      entry.tokenState = visibleTokenState;
      entry.notifications = visibleNotifications;
      entry.progressMessage = visibleProgressMessage;
      entry.activeRunId = visibleActiveRunId;
      entry.hasLater = visibleHasLater;
      entry.latestCursor = visibleLatestCursor;
    } else {
      entry.chatState = ChatState.LoadingConversation;
    }
    return notify(sessionId, entry);
  };

  const finishSessionLoad: AcpChatSessionActions['finishSessionLoad'] = (
    sessionId,
    session,
    hasEarlier = false,
    fullHistory = false,
    earlierCursor
  ) => {
    const entry = getOrCreateEntry(sessionId);
    const previousMessages = entry.messages;
    const previousHasEarlier = entry.hasEarlier;
    const previousEarlierCursor = entry.earlierCursor;
    const previousHistoryExtended = entry.historyExtended;
    const previousTailStartMessageId = entry.tailStartMessageId;
    const pendingEarlierPages = entry.pendingEarlierPages;
    entry.pendingEarlierPages = [];
    entry.replaying = false;
    entry.replayFallback = null;
    entry.session = session;
    entry.sessionLoadError = undefined;
    entry.sessionRefreshError = undefined;
    entry.earlierHistoryError = undefined;
    entry.progressMessage = undefined;
    // Materialize the replayed conversation in one pass (the per-notification
    // fast path above skips message copies while loading).
    const replayedMessages = entry.adapter.getMessages();
    let nextMessages = replayedMessages;
    let nextHasEarlier = hasEarlier;
    let nextEarlierCursor = earlierCursor;
    let nextHistoryExtended = fullHistory;
    if (!fullHistory && previousHistoryExtended && !(entry.hasLater ?? false)) {
      const merged =
        hasEarlier && previousTailStartMessageId
          ? mergeEarlierHistory(previousMessages, replayedMessages, previousTailStartMessageId)
          : null;
      if (merged) {
        nextMessages = merged;
        nextHasEarlier = previousHasEarlier ?? false;
        nextEarlierCursor = previousEarlierCursor;
        nextHistoryExtended = true;
      }
    }
    for (const page of fullHistory ? [] : pendingEarlierPages) {
      if (page.beforeMessageId !== nextEarlierCursor) {
        continue;
      }
      nextMessages = prependUniqueMessages(nextMessages, page.messages);
      nextHasEarlier = page.hasEarlier;
      nextEarlierCursor = page.earlierCursor;
      nextHistoryExtended = true;
    }
    if (entry.pendingUserInputRequestIds.size > 0) {
      const knownIds = new Set(nextMessages.map((message) => message.id));
      const pendingIds = entry.pendingUserInputRequestIds;
      nextMessages = [
        ...nextMessages,
        ...previousMessages.filter(
          (message) =>
            !knownIds.has(message.id) &&
            message.content.some(
              (part) =>
                part.type === 'actionRequired' &&
                (pendingIds.has(acpPermissionUserInputRequestId(part.data.id)) ||
                  pendingIds.has(acpElicitationUserInputRequestId(part.data.id)))
            )
        ),
      ];
    }
    entry.messages = nextMessages;
    entry.hasEarlier = nextHasEarlier;
    entry.earlierCursor = nextEarlierCursor;
    entry.historyExtended = nextHistoryExtended;
    entry.fullHistory = fullHistory;
    entry.loadingFullHistory = false;
    entry.tailStartMessageId = fullHistory ? undefined : replayedMessages[0]?.id;
    entry.hasLater = false;
    entry.latestCursor = undefined;
    mergePendingLocalPromptMessages(entry);
    mergePendingLocalSteerMessages(entry);
    mergeLocalTranscriptMessages(entry);
    entry.adapter = createAdapterForEntry(entry);
    entry.chatState = pendingRequestChatState(entry);
    return notify(sessionId, entry);
  };

  const prependEarlierMessages: AcpChatSessionActions['prependEarlierMessages'] = (
    sessionId,
    notifications,
    hasEarlier,
    earlierCursor,
    beforeMessageId
  ) => {
    const entry = getOrCreateEntry(sessionId);
    const earlierAdapter = createAcpSessionNotificationAdapter();
    for (const notification of notifications) {
      if (isGooseReplayNotification(notification)) {
        earlierAdapter.applyGoose(notification);
      } else {
        earlierAdapter.apply(notification);
      }
    }
    const earlierMessages = earlierAdapter.getMessages();
    if (entry.replaying) {
      entry.pendingEarlierPages.push({
        messages: earlierMessages,
        hasEarlier,
        earlierCursor,
        beforeMessageId: beforeMessageId ?? entry.earlierCursor ?? '',
      });
      return notify(sessionId, entry);
    }
    entry.adapter.prependMessages(earlierMessages);
    entry.messages = entry.adapter.getMessages();
    entry.hasEarlier = hasEarlier;
    entry.earlierCursor = earlierCursor;
    entry.earlierHistoryError = undefined;
    entry.historyExtended = true;
    return notify(sessionId, entry);
  };

  const applyMessageWindow: AcpChatSessionActions['applyMessageWindow'] = (
    sessionId,
    notifications,
    meta
  ) => {
    const entry = getOrCreateEntry(sessionId);
    const windowAdapter = createAcpSessionNotificationAdapter();
    const windowNotifications = notifications.flatMap((notification) =>
      (isGooseReplayNotification(notification)
        ? windowAdapter.applyGoose(notification)
        : windowAdapter.apply(notification)
      ).flatMap((change) => (change.type === 'notification' ? [change.notification] : []))
    );
    entry.pendingEarlierPages = [];
    const previousMessages = entry.messages;
    entry.messages = windowAdapter.getMessages();
    entry.tailStartMessageId = entry.messages[0]?.id;
    preservePendingRequestMessages(entry, previousMessages);
    if (meta.hasLater) entry.pendingLocalSteerMessages.clear();
    mergePendingLocalPromptMessages(entry);
    mergePendingLocalSteerMessages(entry);
    entry.adapter = createAdapterForEntry(entry);
    entry.notifications = windowNotifications;
    entry.progressMessage = undefined;
    Object.assign(entry, { hasEarlier: meta.hasEarlier, earlierCursor: meta.earliestCursor });
    Object.assign(entry, { hasLater: meta.hasLater, latestCursor: meta.latestCursor });
    Object.assign(entry, { historyExtended: true, fullHistory: false, replaying: false });
    entry.earlierHistoryError = entry.sessionRefreshError = entry.sessionLoadError = undefined;
    entry.windowNotificationAdapter = undefined;
    return notify(sessionId, entry);
  };

  const setEarlierHistoryError: AcpChatSessionActions['setEarlierHistoryError'] = (
    sessionId,
    earlierHistoryError
  ) => {
    const entry = getOrCreateEntry(sessionId);
    entry.earlierHistoryError = earlierHistoryError;
    return notify(sessionId, entry);
  };

  const preserveReplayedMessages = (entry: StoreEntry, fullHistory: boolean) => {
    const replayed = entry.adapter.getMessages();
    if (!replayed.length) return false;
    if (!entry.messages.length) {
      entry.messages = replayed;
      return false;
    }
    const existing = entry.messages;
    const messageKeyById = (message: Message) =>
      message.id ? `${message.role}\u0000${message.id}` : undefined;
    const existingIndexById = new Map<string, number>();
    existing.forEach((message, index) => {
      const key = messageKeyById(message);
      if (key) existingIndexById.set(key, index);
    });
    const orderKey = (message: Message): number | undefined => {
      if (isCreatedFallback(message) || !Number.isFinite(message.created)) return undefined;
      return message.created;
    };
    const messageSize = (message: Message) => {
      let size = message.metadata.inference ? 1 : 0;
      for (const block of message.content) {
        if (block.type === 'text') size += block.text.length;
        else if (block.type === 'thinking') size += block.thinking.length;
        else size += 1;
      }
      return size;
    };
    const reconcileMessage = (existingMessage: Message, replayedMessage: Message) => {
      const pendingSteer = existingMessage.id
        ? entry.pendingLocalSteerMessages.get(existingMessage.id)
        : undefined;
      const hasLocalSteer = Boolean(pendingSteer || existingMessage.metadata.steer);
      const sizes = [messageSize(existingMessage), messageSize(replayedMessage)];
      const useReplayed = sizes[1] > sizes[0] || (!hasLocalSteer && sizes[1] === sizes[0]);
      const chosen = useReplayed ? replayedMessage : existingMessage;
      const other = useReplayed ? existingMessage : replayedMessage;
      const metadata = { ...chosen.metadata };
      if (metadata.inference == null && other.metadata.inference != null) {
        metadata.inference = other.metadata.inference;
      }
      if (metadata.operationLogs == null && other.metadata.operationLogs != null) {
        metadata.operationLogs = other.metadata.operationLogs;
      }
      if (metadata.usage == null && other.metadata.usage != null) {
        metadata.usage = other.metadata.usage;
      }
      if (hasLocalSteer && !metadata.steer) metadata.steer = true;
      const merged = { ...chosen, metadata };
      if (!merged.id) merged.id = existingMessage.id ?? replayedMessage.id;
      const trustedCreated = orderKey(chosen) ?? orderKey(other);
      if (trustedCreated !== undefined) merged.created = trustedCreated;
      else if (isCreatedFallback(chosen)) markCreatedFallback(merged);
      return merged;
    };
    const idlessKey = (message: Message) =>
      `${message.role}\u0000${JSON.stringify(message.content)}`;
    const idlessContentAgrees = (existingMessage: Message, replayedMessage: Message) => {
      if (!existingMessage.content.every((part) => part.type === 'text')) return false;
      if (!replayedMessage.content.every((part) => part.type === 'text')) return false;
      const existingText = existingMessage.content
        .map((part) => (part.type === 'text' ? part.text : ''))
        .join('');
      const replayedText = replayedMessage.content
        .map((part) => (part.type === 'text' ? part.text : ''))
        .join('');
      return (
        existingText.length > 0 &&
        replayedText.length > 0 &&
        (existingText.startsWith(replayedText) || replayedText.startsWith(existingText))
      );
    };
    const consumedExisting = new Set<number>();
    const findMatch = (
      message: Message,
      accepts: (candidate: Message) => boolean
    ): number | undefined => {
      const replayedCreated = orderKey(message);
      const contentKey = idlessKey(message);
      const candidates = existing
        .map((candidate, index) => ({ candidate, index }))
        .filter(
          ({ candidate, index }) =>
            !consumedExisting.has(index) && candidate.role === message.role && accepts(candidate)
        );
      const exact = candidates.filter(({ candidate }) => idlessKey(candidate) === contentKey);
      const preferTrusted = (items: typeof candidates) =>
        replayedCreated === undefined
          ? items[0]
          : (items.find(({ candidate }) => orderKey(candidate) === replayedCreated) ??
            items.find(({ candidate }) => orderKey(candidate) === undefined));
      const contentMatch = (items: typeof candidates) =>
        items
          .filter(({ candidate }) => idlessContentAgrees(candidate, message))
          .sort((a, b) => idlessKey(b.candidate).length - idlessKey(a.candidate).length)[0];
      const matched =
        preferTrusted(exact) ??
        (replayedCreated === undefined
          ? undefined
          : contentMatch(
              candidates.filter(({ candidate }) => orderKey(candidate) === replayedCreated)
            )) ??
        contentMatch(candidates.filter(({ candidate }) => orderKey(candidate) === undefined));
      return matched?.index;
    };
    const replacements = new Map<number, Message>();
    const buckets = new Map<number, Message[]>();
    const insert = (index: number, messages: Message[]) => {
      const bucket = buckets.get(index);
      if (bucket) bucket.push(...messages);
      else buckets.set(index, [...messages]);
    };
    let pending: Message[] = [];
    let previousAnchor: number | undefined;
    let prepended = false;
    const flush = (nextAnchor?: number) => {
      if (!pending.length) return;
      const start = previousAnchor === undefined ? 0 : previousAnchor + 1;
      const end = nextAnchor ?? existing.length;
      const anchor = nextAnchor === undefined ? undefined : existing[nextAnchor];
      const anchorCreated = anchor ? orderKey(anchor) : undefined;
      for (const message of pending) {
        const created = orderKey(message);
        let index = existing.length;
        if (
          created !== undefined &&
          (!anchor || anchorCreated === undefined || created <= anchorCreated)
        ) {
          index = end;
          for (let at = start; at < end; at++) {
            const itemCreated = orderKey(existing[at]);
            if (
              itemCreated === undefined ||
              (fullHistory ? created <= itemCreated : created < itemCreated)
            ) {
              index = at;
              break;
            }
          }
        }
        if (index === 0) prepended = true;
        insert(index, [message]);
      }
      pending = [];
    };
    for (const message of replayed) {
      const messageKey = messageKeyById(message);
      let anchor = messageKey ? existingIndexById.get(messageKey) : undefined;
      if (anchor === undefined) {
        anchor = findMatch(message, (candidate) => !candidate.id);
        if (anchor === undefined && !message.id) {
          anchor = findMatch(message, (candidate) => Boolean(candidate.id));
        }
      }
      if (anchor === undefined) pending.push(message);
      else {
        consumedExisting.add(anchor);
        flush(anchor);
        replacements.set(anchor, reconcileMessage(existing[anchor], message));
        previousAnchor = anchor;
      }
    }
    flush();
    if (!buckets.size && !replacements.size) return false;
    const merged: Message[] = [];
    for (let index = 0; index <= existing.length; index++) {
      const bucket = buckets.get(index);
      if (bucket) merged.push(...bucket);
      if (index < existing.length) merged.push(replacements.get(index) ?? existing[index]);
    }
    entry.messages = merged;
    return prepended;
  };

  const applyReplayFailureMetadata = (
    entry: StoreEntry,
    hadVisibleMessages: boolean,
    prependedReplay: boolean,
    previousFirstId: string | undefined
  ) => {
    if (!hadVisibleMessages) {
      const hasPreservedMessages = entry.messages.length > 0;
      entry.hasEarlier = hasPreservedMessages;
      entry.earlierCursor = undefined;
      entry.historyExtended = false;
      entry.fullHistory = false;
      entry.tailStartMessageId = hasPreservedMessages ? entry.messages[0]?.id : undefined;
      return;
    }
    if (!prependedReplay) return;
    entry.hasEarlier = true;
    entry.earlierCursor = undefined;
    entry.historyExtended = true;
    entry.fullHistory = false;
    if (!entry.tailStartMessageId && previousFirstId) {
      entry.tailStartMessageId = previousFirstId;
    }
  };

  const preservePendingRequestMessages = (
    entry: StoreEntry,
    sourceMessages: Message[] = entry.adapter.getMessages()
  ) => {
    if (!entry.pendingUserInputRequestIds.size) return;
    const knownIds = new Set(entry.messages.map((message) => message.id));
    const pendingIds = entry.pendingUserInputRequestIds;
    const additions = sourceMessages
      .filter(
        (message) =>
          !knownIds.has(message.id) &&
          message.content.some(
            (part) =>
              part.type === 'actionRequired' &&
              (pendingIds.has(acpPermissionUserInputRequestId(part.data.id)) ||
                pendingIds.has(acpElicitationUserInputRequestId(part.data.id)))
          )
      )
      .map(cloneMessage);
    if (additions.length) entry.messages = [...entry.messages, ...additions];
  };
  const failSessionLoad: AcpChatSessionActions['failSessionLoad'] = (
    sessionId,
    sessionLoadError
  ) => {
    const entry = getOrCreateEntry(sessionId);
    // Whatever was on screen before the reload stays on screen when the initial load fails.
    const fallback = entry.replayFallback;
    if (fallback) {
      entry.tokenState = fallback.tokenState;
      entry.notifications = fallback.notifications;
      entry.progressMessage = fallback.progressMessage;
      entry.activeRunId = fallback.activeRunId;
      entry.hasLater = fallback.hasLater;
      entry.latestCursor = fallback.latestCursor;
    }
    entry.replayFallback = null;
    entry.replaying = false;
    entry.pendingEarlierPages = [];
    entry.sessionLoadError = sessionLoadError;
    entry.sessionRefreshError = undefined;
    entry.earlierHistoryError = undefined;
    entry.progressMessage = undefined;
    entry.chatState = pendingRequestChatState(entry);
    const loadingFullHistory = entry.loadingFullHistory;
    const hadVisibleMessages = entry.messages.length > 0;
    const previousFirstId = entry.messages[0]?.id ?? undefined;
    const prependedReplay = preserveReplayedMessages(entry, loadingFullHistory);
    entry.loadingFullHistory = false;
    preservePendingRequestMessages(entry);
    applyReplayFailureMetadata(entry, hadVisibleMessages, prependedReplay, previousFirstId);
    mergePendingLocalPromptMessages(entry);
    mergePendingLocalSteerMessages(entry);
    mergeLocalTranscriptMessages(entry);
    entry.adapter = createAdapterForEntry(entry);
    return notify(sessionId, entry);
  };

  const failSessionRefresh: AcpChatSessionActions['failSessionRefresh'] = (
    sessionId,
    sessionRefreshError
  ) => {
    const entry = getOrCreateEntry(sessionId);
    const fallback = entry.replayFallback;
    if (fallback) {
      entry.tokenState = fallback.tokenState;
      entry.notifications = fallback.notifications;
      entry.progressMessage = fallback.progressMessage;
      entry.activeRunId = fallback.activeRunId;
      entry.hasLater = fallback.hasLater;
      entry.latestCursor = fallback.latestCursor;
    }
    entry.replayFallback = null;
    entry.replaying = false;
    entry.pendingEarlierPages = [];
    entry.chatState = pendingRequestChatState(entry);
    const loadingFullHistory = entry.loadingFullHistory;
    const hadVisibleMessages = entry.messages.length > 0;
    const previousFirstId = entry.messages[0]?.id ?? undefined;
    const prependedReplay = preserveReplayedMessages(entry, loadingFullHistory);
    entry.loadingFullHistory = false;
    preservePendingRequestMessages(entry);
    applyReplayFailureMetadata(entry, hadVisibleMessages, prependedReplay, previousFirstId);
    mergePendingLocalPromptMessages(entry);
    mergePendingLocalSteerMessages(entry);
    mergeLocalTranscriptMessages(entry);
    entry.adapter = createAdapterForEntry(entry);
    entry.sessionRefreshError = sessionRefreshError;
    return notify(sessionId, entry);
  };

  const setMessages: AcpChatSessionActions['setMessages'] = (sessionId, messages) => {
    const entry = getOrCreateEntry(sessionId);
    entry.messages = cloneMessages(messages);
    if (messages.length === 0) entry.localTranscriptMessages.clear();
    mergePendingLocalPromptMessages(entry);
    mergePendingLocalSteerMessages(entry);
    // While a replay is running the adapter accumulates server notifications that
    // finishSessionLoad materializes; replacing it would discard them and duplicate
    // or drop messages when the replay completes.
    if (!entry.replaying) {
      for (const id of entry.localTranscriptMessages.keys()) {
        if (!messages.some((m) => m.id === id)) entry.localTranscriptMessages.delete(id);
      }
      entry.hasLater = false;
      entry.latestCursor = undefined;
      entry.adapter = createAdapterForEntry(entry);
    }
    return notify(sessionId, entry);
  };

  const appendLocalTranscriptMessage: AcpChatSessionActions['appendLocalTranscriptMessage'] = (
    sessionId,
    message
  ) => {
    const entry = getOrCreateEntry(sessionId);
    const messageId = message.id;
    if (!messageId || entry.messages.some((existing) => existing.id === messageId)) {
      return notify(sessionId, entry);
    }
    if (entry.replaying) {
      entry.localTranscriptMessages.set(messageId, cloneMessage(message));
    }
    entry.messages = [...entry.messages, cloneMessage(message)];
    if (!entry.replaying) {
      entry.adapter = createAdapterForEntry(entry);
    }
    return notify(sessionId, entry);
  };

  const addPendingLocalSteerMessage: AcpChatSessionActions['addPendingLocalSteerMessage'] = (
    sessionId,
    message
  ) => {
    const entry = getOrCreateEntry(sessionId);
    if (!message.id || entry.messages.some((existing) => existing.id === message.id)) {
      return notify(sessionId, entry);
    }

    entry.messages = [...entry.messages, cloneMessage(message)];
    entry.pendingLocalSteerMessages.set(message.id, cloneMessage(message));
    entry.adapter = createAdapterForEntry(entry);
    return notify(sessionId, entry);
  };

  const markPendingLocalPromptMessage: AcpChatSessionActions['markPendingLocalPromptMessage'] = (
    sessionId,
    message
  ) => {
    const entry = getOrCreateEntry(sessionId);
    // Only preserve messages the transcript actually shows: a /clear submit stores no
    // message, so merging it back during a replay would resurrect the command bubble.
    if (!message.id || !entry.messages.some((existing) => existing.id === message.id)) {
      return snapshotFromEntry(entry);
    }
    entry.pendingLocalPromptMessages.set(message.id, cloneMessage(message));
    return snapshotFromEntry(entry);
  };

  const clearPendingLocalPromptMessage: AcpChatSessionActions['clearPendingLocalPromptMessage'] = (
    sessionId,
    messageId
  ) => {
    const entry = getOrCreateEntry(sessionId);
    if (messageId) {
      entry.pendingLocalPromptMessages.delete(messageId);
    }
    return snapshotFromEntry(entry);
  };

  const beginPendingPromptDispatch: AcpChatSessionActions['beginPendingPromptDispatch'] = (
    sessionId
  ) => {
    const entry = getOrCreateEntry(sessionId);
    entry.pendingPromptDispatch = true;
    entry.chatState = ChatState.Thinking;
    return notify(sessionId, entry);
  };

  const endPendingPromptDispatch: AcpChatSessionActions['endPendingPromptDispatch'] = (
    sessionId
  ) => {
    const entry = getOrCreateEntry(sessionId);
    if (!entry.pendingPromptDispatch) {
      return snapshotFromEntry(entry);
    }
    entry.pendingPromptDispatch = false;
    if (entry.chatState === ChatState.Thinking && !entry.activePromptAttemptId) {
      if (entry.pendingUserInputRequestIds.size > 0) {
        entry.chatState = ChatState.WaitingForUserInput;
      } else if (entry.activeRunId) {
        entry.chatState = ChatState.Streaming;
      } else if (!entry.pendingCancelPromptAttemptId && !entry.promptCancellation) {
        entry.chatState = ChatState.Idle;
        entry.progressMessage = undefined;
      }
    }
    return notify(sessionId, entry);
  };

  const setChatState: AcpChatSessionActions['setChatState'] = (sessionId, chatState) => {
    const entry = getOrCreateEntry(sessionId);
    if (chatState === ChatState.Idle) {
      entry.progressMessage = undefined;
    }
    entry.chatState = chatState;
    return notify(sessionId, entry);
  };

  const setSessionActiveRunId: AcpChatSessionActions['setSessionActiveRunId'] = (
    sessionId,
    activeRunId
  ) => {
    const entry = getOrCreateEntry(sessionId);
    const activeRunChanged = entry.activeRunId !== activeRunId;
    settleTrackedRunCancellation(entry, entry.activeRunId, activeRunId);
    entry.activeRunId = activeRunId;
    let chatStateChanged = false;
    if (!entry.activePromptAttemptId) {
      if (
        activeRunId !== null &&
        (entry.chatState === ChatState.Idle || entry.chatState === ChatState.LoadingConversation)
      ) {
        entry.chatState = ChatState.Streaming;
        entry.progressMessage = undefined;
        chatStateChanged = true;
      } else if (
        activeRunId === null &&
        (entry.chatState === ChatState.Streaming ||
          (entry.chatState === ChatState.WaitingForUserInput &&
            entry.pendingUserInputRequestIds.size === 0))
      ) {
        entry.chatState = ChatState.Idle;
        entry.progressMessage = undefined;
        chatStateChanged = true;
      }
    }
    if (!activeRunChanged && !chatStateChanged) {
      return snapshotFromEntry(entry);
    }
    return notify(sessionId, entry);
  };

  const resolveUserInputRequest: AcpChatSessionActions['resolveUserInputRequest'] = (
    sessionId,
    userInputRequestId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry) {
      return undefined;
    }

    entry.pendingUserInputRequestIds.delete(userInputRequestId);

    if (settleWaitingForUserInput(entry)) {
      return notify(sessionId, entry);
    }

    return snapshotFromEntry(entry);
  };

  const setSessionLoadError: AcpChatSessionActions['setSessionLoadError'] = (
    sessionId,
    sessionLoadError
  ) => {
    const entry = getOrCreateEntry(sessionId);
    entry.sessionLoadError = sessionLoadError;
    return notify(sessionId, entry);
  };

  const startPromptAttempt: AcpChatSessionActions['startPromptAttempt'] = (
    sessionId,
    promptAttemptId
  ) => {
    const entry = getOrCreateEntry(sessionId);
    discardPendingLocalSteerMessages(entry);
    entry.activePromptAttemptId = promptAttemptId;
    entry.activeRunId = null;
    entry.pendingCancelPromptAttemptId = null;
    entry.promptCancellation = null;
    entry.pendingUserInputRequestIds.clear();
    entry.chatState = ChatState.Streaming;
    entry.sessionLoadError = undefined;
    entry.sessionRefreshError = undefined;
    entry.notifications = [];
    entry.progressMessage = undefined;
    return notify(sessionId, entry);
  };

  const acceptSteeredPromptAttempt: AcpChatSessionActions['acceptSteeredPromptAttempt'] = (
    sessionId,
    promptAttemptId,
    runId,
    originalMessageId,
    steeredMessage
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry || entry.activePromptAttemptId !== promptAttemptId) {
      return undefined;
    }
    const cloned = cloneMessage(steeredMessage);
    const existingIndex = originalMessageId
      ? entry.messages.findIndex((message) => message.id === originalMessageId)
      : -1;
    if (existingIndex >= 0) {
      entry.messages = entry.messages.map((message, index) =>
        index === existingIndex ? cloned : message
      );
    } else if (!cloned.id || !entry.messages.some((message) => message.id === cloned.id)) {
      entry.messages = [...entry.messages, cloned];
    }
    if (cloned.id) {
      entry.pendingLocalSteerMessages.set(cloned.id, cloneMessage(cloned));
    }
    entry.activePromptAttemptId = null;
    entry.pendingCancelPromptAttemptId = null;
    entry.promptCancellation = null;
    entry.pendingUserInputRequestIds.clear();
    entry.progressMessage = undefined;
    entry.activeRunId = runId;
    entry.chatState = ChatState.Streaming;
    entry.adapter = createAdapterForEntry(entry);
    return notify(sessionId, entry);
  };

  const finishTrackedSteer: AcpChatSessionActions['finishTrackedSteer'] = (sessionId, runId) => {
    const entry = getOrCreateEntry(sessionId);
    if (entry.activeRunId === runId) {
      settleTrackedRunCancellation(entry, entry.activeRunId, null);
      entry.activeRunId = null;
    }
    if (!entry.activePromptAttemptId) {
      entry.chatState = ChatState.Idle;
      entry.progressMessage = undefined;
    }
    discardPendingLocalSteerMessages(entry);
    if (!entry.replaying) {
      mergePendingLocalSteerMessages(entry);
      entry.adapter = createAdapterForEntry(entry);
    }
    return notify(sessionId, entry);
  };

  const startPromptCancellation: AcpChatSessionActions['startPromptCancellation'] = (
    sessionId,
    promptAttemptId,
    requestId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry || entry.activePromptAttemptId !== promptAttemptId) {
      return undefined;
    }

    entry.promptCancellation = createPromptCancellation(
      promptAttemptId,
      entry.activeRunId,
      requestId
    );
    entry.activePromptAttemptId = null;
    entry.activeRunId = null;
    entry.pendingCancelPromptAttemptId = promptAttemptId;
    entry.pendingUserInputRequestIds.clear();
    discardPendingLocalSteerMessages(entry);
    entry.progressMessage = undefined;
    entry.chatState = ChatState.Idle;
    return notify(sessionId, entry);
  };

  const startActiveRunCancellation: AcpChatSessionActions['startActiveRunCancellation'] = (
    sessionId,
    runId,
    requestId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry || entry.activePromptAttemptId || entry.activeRunId !== runId) {
      return undefined;
    }

    entry.promptCancellation = createPromptCancellation(null, runId, requestId);
    entry.progressMessage = undefined;
    return notify(sessionId, entry);
  };

  const retryPromptCancellation: AcpChatSessionActions['retryPromptCancellation'] = (
    sessionId,
    requestId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry?.promptCancellation) {
      return undefined;
    }

    entry.promptCancellation = {
      ...entry.promptCancellation,
      phase: 'cancelling',
      requestId,
      cancelInFlight: true,
    };
    return notify(sessionId, entry);
  };

  const reportPromptCancelRequest: AcpChatSessionActions['reportPromptCancelRequest'] = (
    sessionId,
    requestId,
    outcome
  ) => {
    const entry = sessionsById.get(sessionId);
    const cancellation = entry?.promptCancellation;
    if (
      !entry ||
      !cancellation ||
      cancellation.requestId !== requestId ||
      (outcome === 'stalled' && cancellation.phase === 'cancelStalled')
    ) {
      return undefined;
    }

    const next: PromptCancellationState =
      outcome === 'stalled'
        ? { ...cancellation, phase: 'cancelStalled', cancelInFlight: false }
        : {
            ...cancellation,
            cancelInFlight: false,
            phase:
              outcome === 'failed' && !cancellation.promptSettled
                ? 'cancelStalled'
                : cancellation.phase,
          };
    entry.promptCancellation = next;
    if (next.promptSettled && !next.cancelInFlight) {
      clearFinishedPromptCancellation(entry);
    }
    return notify(sessionId, entry);
  };

  const settlePromptCancellation: AcpChatSessionActions['settlePromptCancellation'] = (
    sessionId,
    promptAttemptId
  ) => {
    const entry = sessionsById.get(sessionId);
    const cancellation = entry?.promptCancellation;
    if (!entry || !cancellation || cancellation.attemptId !== promptAttemptId) {
      return undefined;
    }

    entry.promptCancellation = { ...cancellation, promptSettled: true };
    if (!entry.promptCancellation.cancelInFlight) {
      clearFinishedPromptCancellation(entry);
    }
    return notify(sessionId, entry);
  };

  const confirmNoActiveRun: AcpChatSessionActions['confirmNoActiveRun'] = (sessionId) => {
    const entry = sessionsById.get(sessionId);
    const cancellation = entry?.promptCancellation;
    if (!entry || !cancellation) {
      return undefined;
    }
    const stalledLocalCancellation =
      cancellation.attemptId !== null &&
      cancellation.phase === 'cancelStalled' &&
      !cancellation.cancelInFlight;
    if (cancellation.attemptId !== null && !cancellation.promptSettled && !stalledLocalCancellation) {
      return undefined;
    }

    entry.activeRunId = null;
    clearFinishedPromptCancellation(entry);
    return notify(sessionId, entry);
  };

  const finishPromptAttemptIfCurrent: AcpChatSessionActions['finishPromptAttemptIfCurrent'] = (
    sessionId,
    promptAttemptId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry || entry.activePromptAttemptId !== promptAttemptId) {
      return false;
    }

    entry.activePromptAttemptId = null;
    entry.activeRunId = null;
    entry.pendingCancelPromptAttemptId = null;
    entry.promptCancellation = null;
    entry.pendingUserInputRequestIds.clear();
    discardPendingLocalSteerMessages(entry);
    entry.progressMessage = undefined;
    entry.chatState = ChatState.Idle;
    notify(sessionId, entry);
    return true;
  };

  const clearActivePromptAttempt: AcpChatSessionActions['clearActivePromptAttempt'] = (
    sessionId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry) {
      return undefined;
    }

    entry.activePromptAttemptId = null;
    entry.activeRunId = null;
    entry.pendingUserInputRequestIds.clear();
    discardPendingLocalSteerMessages(entry);
    entry.chatState = ChatState.Idle;
    return notify(sessionId, entry);
  };

  const isCurrentPromptAttempt: AcpChatSessionActions['isCurrentPromptAttempt'] = (
    sessionId,
    promptAttemptId
  ) => sessionsById.get(sessionId)?.activePromptAttemptId === promptAttemptId;

  const applyAcpSessionNotification: AcpChatSessionActions['applyAcpSessionNotification'] = (
    notification
  ) => {
    const entry = getOrCreateEntry(notification.sessionId);
    const clearedProgress =
      entry.progressMessage !== undefined && shouldClearProgressMessage(notification);
    if (clearedProgress) {
      entry.progressMessage = undefined;
    }
    const changes = notificationAdapter(entry).apply(notification);
    // Session-load replay fast path: messages accumulate inside the adapter
    // and are materialized once in finishSessionLoad. Copying them into the
    // entry and re-notifying per replayed message is O(n^2) over the whole
    // conversation and freezes the renderer on large sessions.
    if (entry.replaying && entry.lastSnapshot) {
      applyChatStateChanges(
        entry,
        changes.filter((change) => change.type !== 'messages')
      );
      return entry.lastSnapshot;
    }
    const visibleChanges = entry.hasLater
      ? changes.filter((change) => change.type !== 'messages')
      : changes;
    if (!visibleChanges.length && !clearedProgress) {
      return entry.lastSnapshot ?? snapshotFromEntry(entry);
    }
    applyChatStateChanges(entry, visibleChanges);
    return notify(notification.sessionId, entry);
  };

  const applyAcpGooseSessionNotification: AcpChatSessionActions['applyAcpGooseSessionNotification'] =
    (notification) => {
      const entry = getOrCreateEntry(notification.sessionId);
      const changes = notificationAdapter(entry).applyGoose(notification);
      // Same session-load replay fast path as applyAcpSessionNotification.
      if (entry.replaying && entry.lastSnapshot) {
        applyChatStateChanges(
          entry,
          changes.filter((change) => change.type !== 'messages')
        );
        return entry.lastSnapshot;
      }
      const visibleChanges = entry.hasLater
        ? changes.filter((change) => change.type !== 'messages')
        : changes;
      if (!visibleChanges.length) {
        return entry.lastSnapshot ?? snapshotFromEntry(entry);
      }
      applyChatStateChanges(entry, visibleChanges);
      return notify(notification.sessionId, entry);
    };

  const applyPermissionRequest: AcpChatSessionActions['applyPermissionRequest'] = (request) => {
    const entry = getOrCreateEntry(request.request.sessionId);
    const changes = entry.adapter.applyPermissionRequest(request);
    applyChatStateChanges(entry, changes);
    entry.pendingUserInputRequestIds.add(
      acpPermissionUserInputRequestId(request.request.toolCall.toolCallId)
    );
    entry.chatState = ChatState.WaitingForUserInput;
    return notify(request.request.sessionId, entry);
  };

  const cancelPermissionRequest: AcpChatSessionActions['cancelPermissionRequest'] = (
    sessionId,
    toolCallId,
    generation
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry) {
      return undefined;
    }

    const cardMessage = entry.messages.find(
      (message) => message.id === `acp_permission_${toolCallId}`
    );
    const adapterCard = entry.adapter
      .getMessages()
      .map(getToolConfirmationContent)
      .find((card) => card?.data.id === toolCallId);
    const card = adapterCard ?? (cardMessage ? getToolConfirmationContent(cardMessage) : undefined);
    if (card?.data.actionType === 'toolConfirmation' && card.data.generation !== generation) {
      return snapshotFromEntry(entry);
    }
    const changes = entry.adapter.cancelPermissionRequest(toolCallId, generation);
    applyChatStateChanges(entry, changes);
    if (cardMessage) {
      entry.messages = entry.messages.filter((message) => message.id !== cardMessage.id);
    }
    entry.pendingUserInputRequestIds.delete(acpPermissionUserInputRequestId(toolCallId));
    settleWaitingForUserInput(entry);
    return notify(sessionId, entry);
  };

  const applyElicitationRequest: AcpChatSessionActions['applyElicitationRequest'] = (request) => {
    const entry = getOrCreateEntry(request.sessionId);
    const changes = entry.adapter.applyElicitationRequest(request);
    applyChatStateChanges(entry, changes);
    entry.pendingUserInputRequestIds.add(acpElicitationUserInputRequestId(request.id));
    entry.chatState = ChatState.WaitingForUserInput;
    return notify(request.sessionId, entry);
  };

  const setElicitationStatus: AcpChatSessionActions['setElicitationStatus'] = (
    sessionId,
    elicitationId,
    status
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry) {
      return undefined;
    }

    const changes = entry.adapter.applyElicitationStatus(elicitationId, status);
    if (changes.length === 0) {
      return snapshotFromEntry(entry);
    }

    applyChatStateChanges(entry, changes);
    return notify(sessionId, entry);
  };

  return {
    getSnapshot,
    subscribe,
    deleteSnapshot,
    setSessionMetadata,
    startSessionLoad,
    finishSessionLoad,
    prependEarlierMessages,
    applyMessageWindow,
    setEarlierHistoryError,
    failSessionLoad,
    failSessionRefresh,
    setSessionLoadError,
    setMessages,
    appendLocalTranscriptMessage,
    addPendingLocalSteerMessage,
    markPendingLocalPromptMessage,
    clearPendingLocalPromptMessage,
    beginPendingPromptDispatch,
    endPendingPromptDispatch,
    setChatState,
    setSessionActiveRunId,
    resolveUserInputRequest,
    startPromptAttempt,
    acceptSteeredPromptAttempt,
    finishTrackedSteer,
    startPromptCancellation,
    startActiveRunCancellation,
    retryPromptCancellation,
    reportPromptCancelRequest,
    settlePromptCancellation,
    confirmNoActiveRun,
    finishPromptAttemptIfCurrent,
    clearActivePromptAttempt,
    isCurrentPromptAttempt,
    applyAcpSessionNotification,
    applyAcpGooseSessionNotification,
    applyPermissionRequest,
    cancelPermissionRequest,
    applyElicitationRequest,
    setElicitationStatus,
  };
}

const acpChatSessionStoreInternal = createAcpChatSessionStoreInternal();

export const acpChatSessionStore: AcpChatSessionStore = storeFromInternal(
  acpChatSessionStoreInternal
);

export const acpChatSessionActions: AcpChatSessionActions = actionsFromStore(
  acpChatSessionStoreInternal
);

interface AcpChatSessionSnapshotState {
  sessionId: string;
  snapshot: AcpChatSessionSnapshot | undefined;
}

export function useAcpChatSessionSnapshot(sessionId: string): AcpChatSessionSnapshot | undefined {
  const [snapshotState, setSnapshotState] = useState<AcpChatSessionSnapshotState>(() => ({
    sessionId,
    snapshot: acpChatSessionStoreInternal.getSnapshot(sessionId),
  }));

  useEffect(() => {
    setSnapshotState({
      sessionId,
      snapshot: acpChatSessionStoreInternal.getSnapshot(sessionId),
    });

    return acpChatSessionStoreInternal.subscribe(sessionId, (snapshot) => {
      setSnapshotState({ sessionId, snapshot });
    });
  }, [sessionId]);

  if (snapshotState.sessionId !== sessionId) {
    return acpChatSessionStoreInternal.getSnapshot(sessionId);
  }

  return snapshotState.snapshot;
}

function storeFromInternal(store: AcpChatSessionStoreInternal): AcpChatSessionStore {
  return {
    getSnapshot: store.getSnapshot,
    subscribe: store.subscribe,
  };
}

function actionsFromStore(store: AcpChatSessionStoreInternal): AcpChatSessionActions {
  return {
    deleteSnapshot: store.deleteSnapshot,
    applyAcpSessionNotification: store.applyAcpSessionNotification,
    applyAcpGooseSessionNotification: store.applyAcpGooseSessionNotification,
    applyPermissionRequest: store.applyPermissionRequest,
    cancelPermissionRequest: store.cancelPermissionRequest,
    applyElicitationRequest: store.applyElicitationRequest,
    setElicitationStatus: store.setElicitationStatus,
    setSessionMetadata: store.setSessionMetadata,
    startSessionLoad: store.startSessionLoad,
    finishSessionLoad: store.finishSessionLoad,
    prependEarlierMessages: store.prependEarlierMessages,
    applyMessageWindow: store.applyMessageWindow,
    setEarlierHistoryError: store.setEarlierHistoryError,
    failSessionLoad: store.failSessionLoad,
    failSessionRefresh: store.failSessionRefresh,
    setSessionLoadError: store.setSessionLoadError,
    setMessages: store.setMessages,
    appendLocalTranscriptMessage: store.appendLocalTranscriptMessage,
    addPendingLocalSteerMessage: store.addPendingLocalSteerMessage,
    markPendingLocalPromptMessage: store.markPendingLocalPromptMessage,
    clearPendingLocalPromptMessage: store.clearPendingLocalPromptMessage,
    beginPendingPromptDispatch: store.beginPendingPromptDispatch,
    endPendingPromptDispatch: store.endPendingPromptDispatch,
    setChatState: store.setChatState,
    setSessionActiveRunId: store.setSessionActiveRunId,
    resolveUserInputRequest: store.resolveUserInputRequest,
    startPromptAttempt: store.startPromptAttempt,
    acceptSteeredPromptAttempt: store.acceptSteeredPromptAttempt,
    finishTrackedSteer: store.finishTrackedSteer,
    startPromptCancellation: store.startPromptCancellation,
    startActiveRunCancellation: store.startActiveRunCancellation,
    retryPromptCancellation: store.retryPromptCancellation,
    reportPromptCancelRequest: store.reportPromptCancelRequest,
    settlePromptCancellation: store.settlePromptCancellation,
    confirmNoActiveRun: store.confirmNoActiveRun,
    finishPromptAttemptIfCurrent: store.finishPromptAttemptIfCurrent,
    clearActivePromptAttempt: store.clearActivePromptAttempt,
    isCurrentPromptAttempt: store.isCurrentPromptAttempt,
  };
}

function applyChatStateChanges(entry: StoreEntry, changes: AcpChatStateChange[]): void {
  for (const change of changes) {
    switch (change.type) {
      case 'messages':
        if (!entry.replaying) {
          entry.messages = cloneMessages(change.messages);
          mergePendingLocalPromptMessages(entry);
          mergePendingLocalSteerMessages(entry);
        }
        break;
      case 'tokenState':
        entry.tokenState = { ...entry.tokenState, ...change.tokenState };
        break;
      case 'progressMessage':
        entry.progressMessage = change.message;
        break;
      case 'sessionInfo':
        if (change.name && entry.session) {
          entry.session = { ...entry.session, name: change.name };
        }
        if (change.activeRunId !== undefined) {
          settleTrackedRunCancellation(entry, entry.activeRunId, change.activeRunId);
          entry.activeRunId = change.activeRunId;
          if (!entry.replaying && !entry.activePromptAttemptId) {
            if (
              change.activeRunId !== null &&
              (entry.chatState === ChatState.Idle ||
                entry.chatState === ChatState.LoadingConversation)
            ) {
              entry.chatState = ChatState.Streaming;
              entry.progressMessage = undefined;
            } else if (
              change.activeRunId === null &&
              (entry.chatState === ChatState.Streaming ||
                (entry.chatState === ChatState.WaitingForUserInput &&
                  entry.pendingUserInputRequestIds.size === 0))
            ) {
              entry.chatState = ChatState.Idle;
              entry.progressMessage = undefined;
            }
          }
        }
        break;
      case 'localSteerConfirmed':
        entry.pendingLocalSteerMessages.delete(change.messageId);
        break;
      case 'notification':
        entry.notifications = [...entry.notifications, change.notification];
        break;
    }
  }
}

function shouldClearProgressMessage(notification: SessionNotification): boolean {
  switch (notification.update.sessionUpdate) {
    case 'agent_message_chunk':
    case 'agent_thought_chunk':
    case 'tool_call':
      return true;
    default:
      return false;
  }
}

function createPromptCancellation(
  attemptId: string | null,
  runId: string | null,
  requestId: string
): PromptCancellationState {
  return {
    attemptId,
    runId,
    phase: 'cancelling',
    requestId,
    cancelInFlight: true,
    promptSettled: false,
  };
}

function clearFinishedPromptCancellation(entry: StoreEntry): void {
  entry.promptCancellation = null;
  entry.pendingCancelPromptAttemptId = null;
  if (
    !entry.activePromptAttemptId &&
    !entry.activeRunId &&
    entry.pendingUserInputRequestIds.size === 0
  ) {
    entry.chatState = ChatState.Idle;
    entry.progressMessage = undefined;
  }
}

function settleTrackedRunCancellation(
  entry: StoreEntry,
  previousActiveRunId: string | null,
  nextActiveRunId: string | null
): void {
  const cancellation = entry.promptCancellation;
  if (
    !cancellation ||
    cancellation.attemptId !== null ||
    cancellation.runId === null ||
    previousActiveRunId !== cancellation.runId ||
    nextActiveRunId === cancellation.runId
  ) {
    return;
  }
  entry.promptCancellation = { ...cancellation, promptSettled: true };
  if (!entry.promptCancellation.cancelInFlight) {
    clearFinishedPromptCancellation(entry);
  }
}

function resetReplayState(entry: StoreEntry): void {
  entry.messages = [];
  entry.tokenState = { ...initialTokenState };
  entry.notifications = [];
  entry.progressMessage = undefined;
  entry.activeRunId = null;
  entry.hasLater = false;
  entry.latestCursor = undefined;
  entry.pendingEarlierPages = [];
  // Prompt cancellation state survives replays; only an authoritative load confirms the run ended.
  entry.adapter = createAcpSessionNotificationAdapter();
}

export function acpPermissionUserInputRequestId(toolCallId: string): string {
  return `permission:${toolCallId}`;
}

export function acpElicitationUserInputRequestId(elicitationId: string): string {
  return `elicitation:${elicitationId}`;
}

function mergePendingLocalPromptMessages(entry: StoreEntry): void {
  if (entry.pendingLocalPromptMessages.size === 0) {
    return;
  }

  // Strictly by client id: entries stay until the controller clears them after dispatch.
  for (const [messageId, pending] of entry.pendingLocalPromptMessages) {
    if (entry.messages.some((message) => message.id === messageId)) {
      continue;
    }
    entry.messages = [...entry.messages, cloneMessage(pending)];
  }
}

function mergeLocalTranscriptMessages(entry: StoreEntry): void {
  if (entry.localTranscriptMessages.size === 0) return;
  const merged = [...entry.messages];
  for (const [messageId, local] of entry.localTranscriptMessages) {
    if (merged.some((message) => message.id === messageId)) continue;
    merged.push(cloneMessage(local));
  }
  // Materialized once: later reloads are authoritative and must not resurrect the notice.
  entry.messages = merged.sort((a, b) => a.created - b.created);
  entry.localTranscriptMessages.clear();
}

function mergePendingLocalSteerMessages(entry: StoreEntry): void {
  if (entry.pendingLocalSteerMessages.size === 0) {
    return;
  }

  const presentIds = new Set(
    entry.messages.map((message) => message.id).filter((id): id is string => Boolean(id))
  );
  for (const [messageId, pending] of [...entry.pendingLocalSteerMessages]) {
    if (presentIds.has(messageId)) {
      entry.pendingLocalSteerMessages.delete(messageId);
      continue;
    }
    entry.messages = [...entry.messages, cloneMessage(pending)];
    presentIds.add(messageId);
  }
}

function discardPendingLocalSteerMessages(entry: StoreEntry): void {
  if (entry.pendingLocalSteerMessages.size === 0) {
    return;
  }

  const pendingIds = new Set(entry.pendingLocalSteerMessages.keys());
  entry.messages = entry.messages.filter((message) => !message.id || !pendingIds.has(message.id));
  entry.pendingLocalSteerMessages.clear();
  if (!entry.replaying) {
    entry.adapter = createAdapterForEntry(entry);
  }
}

function createAdapterForEntry(entry: StoreEntry): AcpSessionNotificationAdapter {
  return createAcpSessionNotificationAdapter(
    entry.messages,
    confirmedLocalSteerTextByMessageId(entry)
  );
}

const notificationAdapter = (entry: StoreEntry): AcpSessionNotificationAdapter =>
  !entry.hasLater || entry.replaying
    ? entry.adapter
    : (entry.windowNotificationAdapter ??= createAcpSessionNotificationAdapter());

// Carries the streamed steer text into a rebuilt adapter, so a chunk that arrives after the
// rebuild still appends to what the server sent. Only steers the server has started to
// stream count: queuedSteer also confirms a steer, often before the client has drawn it,
// and seeding the local text of such a steer would show it twice once the server streams
// the same text.
function confirmedLocalSteerTextByMessageId(entry: StoreEntry): Map<string, string> {
  const textByMessageId = new Map<string, string>();
  const streamedSteerMessageIds = entry.adapter.getStreamedSteerMessageIds();

  for (const message of entry.messages) {
    if (
      !message.id ||
      !message.metadata.steer ||
      entry.pendingLocalSteerMessages.has(message.id) ||
      !streamedSteerMessageIds.has(message.id)
    ) {
      continue;
    }

    const firstContent = message.content[0];
    if (firstContent?.type === 'text') {
      textByMessageId.set(message.id, firstContent.text);
    }
  }

  return textByMessageId;
}

const isGooseReplayNotification = (
  notification: AcpReplayNotification
): notification is GooseSessionNotification_unstable =>
  (notification as { update?: { sessionUpdate?: string } }).update?.sessionUpdate ===
  'message_usage';

function pendingRequestChatState(entry: StoreEntry): ChatState {
  if (entry.pendingUserInputRequestIds.size > 0) return ChatState.WaitingForUserInput;
  if (entry.activePromptAttemptId || entry.activeRunId) return ChatState.Streaming;
  return entry.pendingPromptDispatch ? ChatState.Thinking : ChatState.Idle;
}
function snapshotFromEntry(entry: StoreEntry): AcpChatSessionSnapshot {
  return {
    session: entry.session,
    // Each mutation replaces these fields with fresh immutable values, so snapshots can share them.
    messages: entry.messages,
    tokenState: entry.tokenState,
    notifications: entry.notifications,
    progressMessage: entry.progressMessage,
    chatState: entry.chatState,
    sessionLoadError: entry.sessionLoadError,
    sessionRefreshError: entry.sessionRefreshError,
    earlierHistoryError: entry.earlierHistoryError,
    replaying: entry.replaying,
    hasEarlier: entry.hasEarlier ?? false,
    earlierCursor: entry.earlierCursor,
    fullHistory: entry.fullHistory ?? false,
    hasLater: entry.hasLater ?? false,
    latestCursor: entry.latestCursor,
    windowed: entry.hasLater ?? false,
    activePromptAttemptId: entry.activePromptAttemptId,
    activeRunId: entry.activeRunId,
    pendingCancelPromptAttemptId: entry.pendingCancelPromptAttemptId,
    promptCancellation: entry.promptCancellation,
    stateVersion: entry.stateVersion ?? 0,
  };
}

function cloneMessages(messages: Message[]): Message[] {
  return messages.map(cloneMessage);
}
