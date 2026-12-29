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
  activePromptAttemptId: string | null;
  activeRunId: string | null;
  pendingCancelPromptAttemptId: string | null;
  stateVersion?: number;
}

type SnapshotListener = (snapshot: AcpChatSessionSnapshot) => void;

interface StoreEntry extends AcpChatSessionSnapshot {
  adapter: AcpSessionNotificationAdapter;
  promptCancellationRestoreState: {
    activeRunId: string | null;
    chatState: ChatState;
    pendingUserInputRequestIds: Set<string>;
  } | null;
  pendingUserInputRequestIds: Set<string>;
  pendingLocalSteerMessages: Map<string, Message>;
  replayFallback: {
    tokenState: TokenState;
    notifications: NotificationEvent[];
    progressMessage: string | undefined;
    activeRunId: string | null;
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
  addPendingLocalSteerMessage(sessionId: string, message: Message): AcpChatSessionSnapshot;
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
    promptAttemptId: string
  ): AcpChatSessionSnapshot | undefined;
  clearPromptCancellation(
    sessionId: string,
    promptAttemptId: string
  ): AcpChatSessionSnapshot | undefined;
  restorePromptCancellation(
    sessionId: string,
    promptAttemptId: string
  ): AcpChatSessionSnapshot | undefined;
  waitForPromptCancellation(sessionId: string, promptAttemptId: string): Promise<void>;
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
      promptCancellationRestoreState: null,
      pendingUserInputRequestIds: new Set(),
      pendingLocalSteerMessages: new Map(),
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
    };
    if (visibleMessages.length > 0) {
      entry.messages = visibleMessages;
      entry.chatState =
        visibleChatState === ChatState.LoadingConversation ? ChatState.Idle : visibleChatState;
      entry.tokenState = visibleTokenState;
      entry.notifications = visibleNotifications;
      entry.progressMessage = visibleProgressMessage;
      entry.activeRunId = visibleActiveRunId;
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
    if (!fullHistory && previousHistoryExtended) {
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
    mergePendingLocalSteerMessages(entry);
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
      const existingText = existingMessage.content.map((part) => (part.type === 'text' ? part.text : '')).join('');
      const replayedText = replayedMessage.content
        .map((part) => (part.type === 'text' ? part.text : ''))
        .join('');
      return (
        existingText.length > 0 &&
        replayedText.length > 0 &&
        (existingText.startsWith(replayedText) || replayedText.startsWith(existingText))
      );
    };
    const existingIdlessIndexes = new Map<string, number[]>();
    const existingIdlessTimestamps = new Map<string, number[]>();
    const consumedIdless = new Set<number>();
    existing.forEach((message, index) => {
      if (message.id) return;
      const key = idlessKey(message);
      const indexes = existingIdlessIndexes.get(key);
      if (indexes) indexes.push(index);
      else existingIdlessIndexes.set(key, [index]);
      const created = orderKey(message);
      if (created !== undefined) {
        const timestampKey = `${message.role}\u0000${created}`;
        const timestampIndexes = existingIdlessTimestamps.get(timestampKey);
        if (timestampIndexes) timestampIndexes.push(index);
        else existingIdlessTimestamps.set(timestampKey, [index]);
      }
    });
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
    const isOlderThanAnchor = (
      message: Message,
      anchor: Message | undefined,
      fullHistory: boolean
    ) => {
      if (!anchor) return false;
      const created = orderKey(message);
      const anchorCreated = orderKey(anchor);
      if (created !== undefined && anchorCreated !== undefined) {
        return fullHistory ? created <= anchorCreated : created < anchorCreated;
      }
      if (created === undefined) return false;
      return message.created < anchor.created;
    };
    const flush = (nextAnchor?: number) => {
      if (!pending.length) return;
      if (nextAnchor !== undefined) {
        const anchor = existing[nextAnchor];
        const anchorCreated = anchor ? orderKey(anchor) : undefined;
        const beforeAnchor: Message[] = [];
        const afterTail: Message[] = [];
        for (const message of pending) {
          const created =
            orderKey(message) === undefined ? undefined : message.created;
          if (
            created !== undefined &&
            anchor &&
            created <= (anchorCreated ?? anchor.created)
          ) {
            beforeAnchor.push(message);
          } else {
            afterTail.push(message);
          }
        }
        if (beforeAnchor.length) {
          if (nextAnchor === 0) prepended = true;
          insert(nextAnchor, beforeAnchor);
        }
        if (afterTail.length) insert(existing.length, afterTail);
      } else if (previousAnchor !== undefined) {
        const anchor = existing[previousAnchor + 1];
        const older: Message[] = [];
        const newer: Message[] = [];
        for (const message of pending) {
          if (isOlderThanAnchor(message, anchor, fullHistory)) older.push(message);
          else newer.push(message);
        }
        if (older.length) {
          const olderAnchor = previousAnchor + 1;
          if (olderAnchor === 0) prepended = true;
          insert(olderAnchor, older);
        }
        if (newer.length) insert(existing.length, newer);
      } else {
        // No message id is shared with the visible transcript. Order trusted timestamps
        // against the visible tail; fallback timestamps stay after it so live messages that
        // arrive during a replay are never prepended as history.
        for (const message of pending) {
          const created = orderKey(message);
          let index = existing.length;
          if (created !== undefined) {
            const found = existing.findIndex((item) =>
              isOlderThanAnchor(message, item, fullHistory)
            );
            if (found >= 0) index = found;
          }
          if (index === 0) prepended = true;
          insert(index, [message]);
        }
      }
      pending = [];
    };
    for (const message of replayed) {
      const messageKey = messageKeyById(message);
      let anchor = messageKey ? existingIndexById.get(messageKey) : undefined;
      if (anchor === undefined && !message.id) {
        const replayedCreated = orderKey(message);
        const candidates =
          existingIdlessIndexes
            .get(idlessKey(message))
            ?.filter((index) => !consumedIdless.has(index)) ?? [];
        let matched =
          replayedCreated === undefined
            ? candidates[0]
            : candidates.find((index) => {
                const existingCreated = orderKey(existing[index]);
                return existingCreated === undefined || existingCreated === replayedCreated;
              });
        if (matched === undefined && replayedCreated !== undefined) {
          const timestampKey = `${message.role}\u0000${replayedCreated}`;
          matched = existingIdlessTimestamps
            .get(timestampKey)
            ?.find(
              (index) =>
                !consumedIdless.has(index) && idlessContentAgrees(existing[index], message)
            );
        }
        if (matched !== undefined) {
          consumedIdless.add(matched);
          anchor = matched;
        }
      }
      if (anchor === undefined) pending.push(message);
      else {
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

  const preservePendingRequestMessages = (entry: StoreEntry) => {
    if (!entry.pendingUserInputRequestIds.size) return;
    const knownIds = new Set(entry.messages.map((message) => message.id));
    const additions = entry.adapter
      .getMessages()
      .filter(
        (message) =>
          !knownIds.has(message.id) &&
          message.content.some((part) => part.type === 'actionRequired')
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
    mergePendingLocalSteerMessages(entry);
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
    mergePendingLocalSteerMessages(entry);
    entry.adapter = createAdapterForEntry(entry);
    entry.sessionRefreshError = sessionRefreshError;
    return notify(sessionId, entry);
  };

  const setMessages: AcpChatSessionActions['setMessages'] = (sessionId, messages) => {
    const entry = getOrCreateEntry(sessionId);
    entry.messages = cloneMessages(messages);
    mergePendingLocalSteerMessages(entry);
    entry.adapter = createAdapterForEntry(entry);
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
    entry.promptCancellationRestoreState = null;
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
    entry.promptCancellationRestoreState = null;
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
    promptAttemptId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry || entry.activePromptAttemptId !== promptAttemptId) {
      return undefined;
    }

    entry.promptCancellationRestoreState = {
      activeRunId: entry.activeRunId,
      chatState: entry.chatState,
      pendingUserInputRequestIds: new Set(entry.pendingUserInputRequestIds),
    };
    entry.activePromptAttemptId = null;
    entry.activeRunId = null;
    entry.pendingCancelPromptAttemptId = promptAttemptId;
    entry.pendingUserInputRequestIds.clear();
    discardPendingLocalSteerMessages(entry);
    entry.progressMessage = undefined;
    entry.chatState = ChatState.Idle;
    return notify(sessionId, entry);
  };

  const clearPromptCancellation: AcpChatSessionActions['clearPromptCancellation'] = (
    sessionId,
    promptAttemptId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry || entry.pendingCancelPromptAttemptId !== promptAttemptId) {
      return undefined;
    }

    entry.pendingCancelPromptAttemptId = null;
    entry.promptCancellationRestoreState = null;
    return notify(sessionId, entry);
  };

  const restorePromptCancellation: AcpChatSessionActions['restorePromptCancellation'] = (
    sessionId,
    promptAttemptId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (
      !entry ||
      entry.pendingCancelPromptAttemptId !== promptAttemptId ||
      !entry.promptCancellationRestoreState
    ) {
      return undefined;
    }

    const restoreState = entry.promptCancellationRestoreState;
    entry.activePromptAttemptId = promptAttemptId;
    entry.activeRunId = restoreState.activeRunId;
    entry.pendingCancelPromptAttemptId = null;
    entry.promptCancellationRestoreState = null;
    entry.pendingUserInputRequestIds = new Set(restoreState.pendingUserInputRequestIds);
    entry.chatState = restoreState.chatState;
    return notify(sessionId, entry);
  };

  const waitForPromptCancellation: AcpChatSessionActions['waitForPromptCancellation'] = (
    sessionId,
    promptAttemptId
  ) => {
    const entry = sessionsById.get(sessionId);
    if (!entry || entry.pendingCancelPromptAttemptId !== promptAttemptId) {
      return Promise.resolve();
    }

    return new Promise((resolve) => {
      const unsubscribe = subscribe(sessionId, (snapshot) => {
        if (snapshot.pendingCancelPromptAttemptId !== promptAttemptId) {
          unsubscribe();
          resolve();
        }
      });
    });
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
    entry.promptCancellationRestoreState = null;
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
    if (shouldClearProgressMessage(notification)) {
      entry.progressMessage = undefined;
    }
    const changes = entry.adapter.apply(notification);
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
    applyChatStateChanges(entry, changes);
    return notify(notification.sessionId, entry);
  };

  const applyAcpGooseSessionNotification: AcpChatSessionActions['applyAcpGooseSessionNotification'] =
    (notification) => {
      const entry = getOrCreateEntry(notification.sessionId);
      const changes = entry.adapter.applyGoose(notification);
      // Same session-load replay fast path as applyAcpSessionNotification.
      if (entry.replaying && entry.lastSnapshot) {
        applyChatStateChanges(
          entry,
          changes.filter((change) => change.type !== 'messages')
        );
        return entry.lastSnapshot;
      }
      applyChatStateChanges(entry, changes);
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
    setEarlierHistoryError,
    failSessionLoad,
    failSessionRefresh,
    setSessionLoadError,
    setMessages,
    addPendingLocalSteerMessage,
    setChatState,
    setSessionActiveRunId,
    resolveUserInputRequest,
    startPromptAttempt,
    acceptSteeredPromptAttempt,
    finishTrackedSteer,
    startPromptCancellation,
    clearPromptCancellation,
    restorePromptCancellation,
    waitForPromptCancellation,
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
    setEarlierHistoryError: store.setEarlierHistoryError,
    failSessionLoad: store.failSessionLoad,
    failSessionRefresh: store.failSessionRefresh,
    setSessionLoadError: store.setSessionLoadError,
    setMessages: store.setMessages,
    addPendingLocalSteerMessage: store.addPendingLocalSteerMessage,
    setChatState: store.setChatState,
    setSessionActiveRunId: store.setSessionActiveRunId,
    resolveUserInputRequest: store.resolveUserInputRequest,
    startPromptAttempt: store.startPromptAttempt,
    acceptSteeredPromptAttempt: store.acceptSteeredPromptAttempt,
    finishTrackedSteer: store.finishTrackedSteer,
    startPromptCancellation: store.startPromptCancellation,
    clearPromptCancellation: store.clearPromptCancellation,
    restorePromptCancellation: store.restorePromptCancellation,
    waitForPromptCancellation: store.waitForPromptCancellation,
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

function resetReplayState(entry: StoreEntry): void {
  entry.messages = [];
  entry.tokenState = { ...initialTokenState };
  entry.notifications = [];
  entry.progressMessage = undefined;
  entry.activeRunId = null;
  entry.pendingEarlierPages = [];
  entry.pendingCancelPromptAttemptId = null;
  entry.promptCancellationRestoreState = null;
  entry.adapter = createAcpSessionNotificationAdapter();
}

export function acpPermissionUserInputRequestId(toolCallId: string): string {
  return `permission:${toolCallId}`;
}

export function acpElicitationUserInputRequestId(elicitationId: string): string {
  return `elicitation:${elicitationId}`;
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
  return entry.activePromptAttemptId || entry.activeRunId ? ChatState.Streaming : ChatState.Idle;
}
function snapshotFromEntry(entry: StoreEntry): AcpChatSessionSnapshot {
  return {
    session: entry.session,
    // Each mutation replaces entry.messages with a fresh array, so snapshots can share it.
    messages: entry.messages,
    tokenState: { ...entry.tokenState },
    notifications: [...entry.notifications],
    progressMessage: entry.progressMessage,
    chatState: entry.chatState,
    sessionLoadError: entry.sessionLoadError,
    sessionRefreshError: entry.sessionRefreshError,
    earlierHistoryError: entry.earlierHistoryError,
    replaying: entry.replaying,
    hasEarlier: entry.hasEarlier ?? false,
    earlierCursor: entry.earlierCursor,
    fullHistory: entry.fullHistory ?? false,
    activePromptAttemptId: entry.activePromptAttemptId,
    activeRunId: entry.activeRunId,
    pendingCancelPromptAttemptId: entry.pendingCancelPromptAttemptId,
    stateVersion: entry.stateVersion ?? 0,
  };
}

function cloneMessages(messages: Message[]): Message[] {
  return messages.map(cloneMessage);
}
