import { useCallback, useEffect, useMemo, useRef } from 'react';
import { defineMessages, useIntl } from '../i18n';
import { AppEvents } from '../constants/events';
import { toastError } from '../toasts';
import { ChatState } from '../types/chatState';

import type { TokenState } from '../types/chat';
import type { Session } from '../types/session';

import {
  createUserMessage,
  type ImageData,
  type Message,
  type NotificationEvent,
  type UserInput,
} from '../types/message';
import { errorMessage } from '../utils/conversionUtils';
import type { UseChatSessionParams, UseChatSessionResult } from './useChatSessionTypes';
import { resolveAcpElicitationRequest } from '../acp/elicitationRequests';
import { acpChatSessionController, type PromptOutcome } from '../acp/chatSessionController';
import {
  acpChatSessionActions,
  acpChatSessionStore,
  useAcpChatSessionSnapshot,
  type AcpChatSessionSnapshot,
} from '../acp/chatSessionStore';
import { acpSteerSession } from '../acp/prompt';
import { acpGetSessionListItem } from '../acp/sessions';
import { isAcpRecovering } from '../acp/acpConnection';

// A window focus reloads an idle chat at most this often.
const FOCUS_RELOAD_MIN_INTERVAL_MS = 3000;
// Another device can add to the transcript at any moment, so an idle chat watches
// the server's message count and re-fetches when it grows. A reload no longer blanks the
// view, so the poll can be short without a visible cost.
const MIRROR_POLL_INTERVAL_MS = 1500;

const initialTokenState: TokenState = {
  inputTokens: 0,
  outputTokens: 0,
  totalTokens: 0,
  accumulatedInputTokens: 0,
  accumulatedOutputTokens: 0,
  accumulatedTotalTokens: 0,
};

function isClearCommand(message: string): boolean {
  return message.trim() === '/clear';
}

function isSlashCommand(message: string): boolean {
  return message.trim().startsWith('/');
}

const i18n = defineMessages({
  notificationTitle: {
    id: 'chat.notification.taskComplete.title',
    defaultMessage: 'Goose finished the task.',
  },
  notificationBody: {
    id: 'chat.notification.taskComplete.body',
    defaultMessage: 'Click here to bring Goose back into focus.',
  },
});

export function useChatSession({
  sessionId,
  onStreamFinish,
  onSessionLoaded,
  isActive = true,
}: UseChatSessionParams): UseChatSessionResult {
  const intl = useIntl();
  const acpSnapshot = useAcpChatSessionSnapshot(sessionId);
  const messages = acpSnapshot?.messages ?? [];
  const session = acpSnapshot?.session;
  const chatState = acpSnapshot?.chatState ?? ChatState.LoadingConversation;
  const progressMessage = acpSnapshot?.progressMessage;
  const sessionLoadError = acpSnapshot?.sessionLoadError;
  const sessionRefreshError = acpSnapshot?.sessionRefreshError;
  const hasEarlier = acpSnapshot?.hasEarlier ?? false;
  const hasLater = acpSnapshot?.hasLater ?? false;
  const windowed = acpSnapshot?.windowed ?? false;
  const earlierCursor = acpSnapshot?.earlierCursor;
  const earlierHistoryError = acpSnapshot?.earlierHistoryError;
  const tokenState = acpSnapshot?.tokenState ?? initialTokenState;
  const hasPendingPromptCancellation =
    acpSnapshot?.promptCancellation != null || acpSnapshot?.pendingCancelPromptAttemptId != null;
  const promptCancellationStalled = acpSnapshot?.promptCancellation?.phase === 'cancelStalled';
  const queueProcessingBlocked = !session || acpSnapshot?.replaying || hasPendingPromptCancellation;
  const hasActiveRun = acpSnapshot?.activeRunId != null;

  const snapshotRef = useRef(acpSnapshot);
  snapshotRef.current = acpSnapshot;

  const getCurrentSnapshot = useCallback(
    () => acpChatSessionStore.getSnapshot(sessionId) ?? snapshotRef.current,
    [sessionId]
  );

  useEffect(() => {
    const handleSessionRenamed = (event: Event) => {
      const {
        sessionId: renamedSessionId,
        newName,
        userInitiated,
      } = (event as CustomEvent<{ sessionId: string; newName: string; userInitiated?: boolean }>)
        .detail;

      if (renamedSessionId !== sessionId) {
        return;
      }

      const currentSession = getCurrentSnapshot()?.session;
      if (!currentSession || (currentSession.name === newName && !userInitiated)) {
        return;
      }

      const updatedSession = {
        ...currentSession,
        name: newName,
        ...(userInitiated && { user_set_name: true }),
      };
      acpChatSessionActions.setSessionMetadata(sessionId, updatedSession);
    };

    window.addEventListener(AppEvents.SESSION_RENAMED, handleSessionRenamed);
    return () => window.removeEventListener(AppEvents.SESSION_RENAMED, handleSessionRenamed);
  }, [getCurrentSnapshot, sessionId]);

  const onFinish = useCallback(
    async (outcome: PromptOutcome): Promise<void> => {
      if (outcome.status === 'failed') {
        if (outcome.message) {
          toastError({ title: "Couldn't send message", msg: outcome.message });
        }
      } else {
        try {
          const [notificationsEnabled, anyWindowFocused] = await Promise.all([
            window.electron.getSetting('enableNotifications'),
            window.electron.isAnyWindowFocused(),
          ]);
          if (notificationsEnabled === true && !anyWindowFocused) {
            window.electron.showNotification({
              title: intl.formatMessage(i18n.notificationTitle),
              body: intl.formatMessage(i18n.notificationBody),
            });
          }
        } catch (notifyError) {
          console.warn('Failed to show task completion notification:', notifyError);
        }
      }

      onStreamFinish();
    },
    [intl, onStreamFinish]
  );

  const submitToAcpSession = useCallback(
    async (targetSessionId: string, userMessage: Message, preserveOptimisticMessage: boolean) =>
      acpChatSessionController.submitMessage(targetSessionId, userMessage, {
        getCurrentSnapshot: () =>
          targetSessionId === sessionId
            ? getCurrentSnapshot()
            : acpChatSessionStore.getSnapshot(targetSessionId),
        onFinish,
        preserveOptimisticMessage,
      }),
    [getCurrentSnapshot, onFinish, sessionId]
  );

  const retrySessionLoad = useCallback(
    () => acpChatSessionController.loadSession(sessionId, { onSessionLoaded }),
    [sessionId, onSessionLoaded]
  );

  const loadFullHistory = useCallback(
    () =>
      acpChatSessionController.loadSession(sessionId, {
        onSessionLoaded,
        force: true,
        background: true,
        fullHistory: true,
      }),
    [sessionId, onSessionLoaded]
  );

  const loadEarlierMessages = useCallback(
    () => acpChatSessionController.loadEarlierMessages(sessionId),
    [sessionId]
  );

  // The transcript can grow while this window is in the background (the phone
  // talks to the same session), so opening or refocusing a chat re-fetches it.
  // Refresh failures are background failures: they keep the visible chat and
  // surface a retry instead of replacing the transcript with an error page.
  const reloadSession = useCallback(
    () =>
      acpChatSessionController.loadSession(sessionId, {
        onSessionLoaded,
        force: true,
        background: true,
      }),
    [sessionId, onSessionLoaded]
  );
  const lastReloadAt = useRef(0);

  const refreshSession = useCallback(
    () => acpChatSessionController.restoreSession(sessionId),
    [sessionId]
  );

  // Load session on mount or sessionId change, always from the server. A turn
  // that is still running is already live in this window, so it keeps its snapshot.
  useEffect(() => {
    lastReloadAt.current = Date.now();
    const snapshot = getCurrentSnapshot();
    const turnInFlight =
      snapshot?.chatState !== undefined &&
      snapshot.chatState !== ChatState.Idle &&
      snapshot.chatState !== ChatState.LoadingConversation;
    void (turnInFlight ? retrySessionLoad() : reloadSession());
  }, [getCurrentSnapshot, reloadSession, retrySessionLoad]);

  // Coming back to the window: refresh an idle chat, never one mid-turn, and
  // not more often than once every few seconds (a replay of a long session is
  // not free).
  useEffect(() => {
    const handleFocus = () => {
      if (!isActive) {
        return;
      }
      const snapshot = getCurrentSnapshot();
      if (!snapshot?.session || snapshot.sessionLoadError) {
        return;
      }
      if (snapshot.replaying || snapshot.chatState !== ChatState.Idle) {
        return;
      }
      if (
        snapshot.activePromptAttemptId ||
        snapshot.pendingCancelPromptAttemptId ||
        snapshot.promptCancellation
      ) {
        return;
      }
      if (snapshot.activeRunId) {
        return;
      }
      if (Date.now() - lastReloadAt.current < FOCUS_RELOAD_MIN_INTERVAL_MS) {
        return;
      }
      lastReloadAt.current = Date.now();
      void reloadSession();
    };

    window.addEventListener('focus', handleFocus);
    return () => window.removeEventListener('focus', handleFocus);
  }, [getCurrentSnapshot, isActive, reloadSession]);

  // Keep an idle chat in step with turns another client runs (the phone), and
  // watch a tracked external run until it ends. The message count and run id
  // come from one session-info lookup; the baseline is the message count of the
  // transcript this window actually replayed, not a high-water mark.
  useEffect(() => {
    if (!isActive) return;
    let stopped = false;
    let timer: number | undefined;

    const canPoll = (snapshot: AcpChatSessionSnapshot | undefined): boolean =>
      Boolean(
        snapshot?.session &&
        !snapshot.replaying &&
        !snapshot.activePromptAttemptId &&
        !snapshot.pendingCancelPromptAttemptId
      );

    const poll = async () => {
      const snapshot = getCurrentSnapshot();
      if (canPoll(snapshot) && !isAcpRecovering()) {
        try {
          const mine = await acpGetSessionListItem(sessionId);
          if (stopped) {
            return;
          }
          let latest = getCurrentSnapshot();
          if (canPoll(latest) && latest?.session) {
            if (
              typeof mine.activeRunId !== 'undefined' &&
              latest.activeRunId !== mine.activeRunId
            ) {
              latest = acpChatSessionActions.setSessionActiveRunId(sessionId, mine.activeRunId);
            }
            const idleForReload = Boolean(
              latest?.session &&
              !latest.replaying &&
              !latest.activePromptAttemptId &&
              !latest.pendingCancelPromptAttemptId &&
              latest.activeRunId === null &&
              !latest.windowed &&
              latest.chatState === ChatState.Idle
            );
            if (
              idleForReload &&
              mine.messageCount !== latest?.session?.message_count &&
              Date.now() - lastReloadAt.current >= FOCUS_RELOAD_MIN_INTERVAL_MS
            ) {
              lastReloadAt.current = Date.now();
              void reloadSession();
            }
          }
        } catch {
          // A poll that fails is retried on the next tick.
        }
      }
      if (!stopped) {
        timer = window.setTimeout(poll, MIRROR_POLL_INTERVAL_MS);
      }
    };

    timer = window.setTimeout(poll, MIRROR_POLL_INTERVAL_MS);
    return () => {
      stopped = true;
      if (timer !== undefined) {
        window.clearTimeout(timer);
      }
    };
  }, [getCurrentSnapshot, isActive, reloadSession, sessionId]);

  const jump = useCallback(() => acpChatSessionController.loadLatest(sessionId), [sessionId]);
  const handleSubmit = useCallback(
    async (input: UserInput, resolvedSnapshot?: AcpChatSessionSnapshot): Promise<boolean> => {
      const refuse = (msg: string) => (toastError({ title: "Couldn't send message", msg }), false);
      if (isAcpRecovering()) return refuse('Your message was not sent and was kept.');

      const { msg: userMessage, images } = input;
      const currentSnapshot = resolvedSnapshot ?? getCurrentSnapshot();
      if (
        !currentSnapshot?.session ||
        currentSnapshot.replaying ||
        currentSnapshot.chatState === ChatState.LoadingConversation ||
        currentSnapshot.chatState === ChatState.Streaming ||
        currentSnapshot.chatState === ChatState.Thinking ||
        currentSnapshot.chatState === ChatState.Compacting ||
        currentSnapshot.pendingCancelPromptAttemptId !== null ||
        currentSnapshot.promptCancellation != null
      ) {
        const { chatState, replaying } = currentSnapshot ?? {};
        if (currentSnapshot?.session && !replaying && chatState !== ChatState.LoadingConversation)
          return refuse('The session is busy; your message was not sent.');
        return false;
      }
      if (currentSnapshot.windowed) {
        try {
          await acpChatSessionController.loadLatest(sessionId);
        } catch (error) {
          return refuse(errorMessage(error));
        }
        const latest = acpChatSessionStore.getSnapshot(sessionId) ?? getCurrentSnapshot();
        if (latest?.windowed) {
          return refuse('Latest messages did not load.');
        }
        return handleSubmit(input, latest);
      }

      const currentMessages = currentSnapshot.messages;
      const hasExistingMessages = currentMessages.length > 0;
      const hasNewMessage = userMessage.trim().length > 0 || images.length > 0;
      const clearsConversation = hasNewMessage && isClearCommand(userMessage);

      if (!hasNewMessage && !hasExistingMessages) {
        return false;
      }

      // Emit session-created event for first message in a new session
      if (!hasExistingMessages && hasNewMessage) {
        window.dispatchEvent(new CustomEvent(AppEvents.SESSION_CREATED));
      }

      const lastMessage = currentMessages[currentMessages.length - 1];
      // An empty submit sends the last message again as the prompt; an assistant
      // reply sent that way reaches the model as if the user had pasted it.
      if (!hasNewMessage && lastMessage.role !== 'user') {
        return false;
      }

      const newMessage = hasNewMessage ? createUserMessage(userMessage, images) : lastMessage;
      const messagesForStore = clearsConversation ? [] : [...currentMessages, newMessage];
      if (clearsConversation || hasNewMessage) {
        acpChatSessionActions.setMessages(sessionId, messagesForStore);
      }

      const rollbackOptimistic = () => {
        if (!clearsConversation && !hasNewMessage) return;
        const latest = acpChatSessionStore.getSnapshot(sessionId)?.messages ?? currentMessages;
        const knownIds = new Set(currentMessages.map((message) => message.id));
        const rollback = clearsConversation
          ? [...currentMessages, ...latest.filter((message) => !knownIds.has(message.id))]
          : latest.filter((message) => message.id !== newMessage.id);
        acpChatSessionActions.setMessages(sessionId, rollback);
      };
      try {
        if (
          await submitToAcpSession(sessionId, newMessage, hasNewMessage && !clearsConversation)
        )
          return true;
        rollbackOptimistic();
      } catch (error) {
        rollbackOptimistic();
        toastError({ title: "Couldn't send message", msg: errorMessage(error) });
      }
      return false;
    },
    [getCurrentSnapshot, sessionId, submitToAcpSession]
  );

  const onSteerQueuedMessage = useCallback(
    async (input: UserInput): Promise<boolean> => {
      const { msg: userMessage, images } = input;
      const hasTextContent = userMessage.trim().length > 0;
      const hasNewMessage = hasTextContent || images.length > 0;
      if (!hasNewMessage) {
        return false;
      }

      // ACP confirms picked-up steers with user text chunks; image-only steers cannot confirm pickup.
      if (!hasTextContent) {
        return false;
      }

      if (isSlashCommand(userMessage)) {
        return false;
      }

      const activeRunId =
        acpChatSessionStore.getSnapshot(sessionId)?.activeRunId ??
        getCurrentSnapshot()?.activeRunId;
      if (!activeRunId) {
        return false;
      }

      try {
        const steeredMessage = createUserMessage(userMessage, images);
        const response = await acpSteerSession(sessionId, steeredMessage, activeRunId);
        const localSteerMessage: Message = {
          ...steeredMessage,
          id: response.messageId,
          metadata: { ...steeredMessage.metadata, steer: true },
        };
        const latestSnapshot = acpChatSessionStore.getSnapshot(sessionId) ?? getCurrentSnapshot();
        if (latestSnapshot?.activeRunId !== activeRunId) {
          return false;
        }

        const currentMessages = latestSnapshot.messages;

        if (!currentMessages.some((message) => message.id === response.messageId)) {
          acpChatSessionActions.addPendingLocalSteerMessage(sessionId, localSteerMessage);
        }

        return true;
      } catch (error) {
        console.warn('Failed to steer ACP session:', error);
        return false;
      }
    },
    [getCurrentSnapshot, sessionId]
  );

  const submitElicitationResponse = useCallback(
    async (elicitationId: string, userData: Record<string, unknown>) => {
      const currentSnapshot = getCurrentSnapshot();

      if (
        !currentSnapshot?.session ||
        currentSnapshot.chatState === ChatState.LoadingConversation
      ) {
        return false;
      }

      if (!resolveAcpElicitationRequest(sessionId, elicitationId, userData)) {
        console.error('No pending ACP elicitation request found', { sessionId, elicitationId });
        return false;
      }

      return true;
    },
    [getCurrentSnapshot, sessionId]
  );

  const stopStreaming = useCallback(() => {
    acpChatSessionController.stop(sessionId);
  }, [sessionId]);

  const retryStopStreaming = useCallback(() => {
    acpChatSessionController.retryStop(sessionId);
  }, [sessionId]);

  const onMessageUpdate = useCallback(
    async (
      messageId: string,
      newContent: string,
      editType: 'fork' | 'edit',
      retainedImages: ImageData[]
    ): Promise<boolean> => {
      try {
        await acpChatSessionController.updateMessage(
          sessionId,
          messageId,
          newContent,
          editType,
          retainedImages,
          {
            getCurrentSnapshot,
            onFinish,
          }
        );
        return true;
      } catch (error) {
        const errorMsg = errorMessage(error);
        console.error('Failed to edit message:', error);
        toastError({
          title: 'Failed to edit message',
          msg: errorMsg,
        });
        return false;
      }
    },
    [getCurrentSnapshot, onFinish, sessionId]
  );

  const updateSession = useCallback(
    (updater: (session: Session) => Session) => {
      const currentSession = getCurrentSnapshot()?.session;
      if (!currentSession) return;

      const nextSession = updater(currentSession);
      acpChatSessionActions.setSessionMetadata(sessionId, nextSession);
    },
    [getCurrentSnapshot, sessionId]
  );
  const notificationsMap = useMemo(() => {
    return (acpSnapshot?.notifications ?? []).reduce((map, notification) => {
      const key = notification.request_id;
      if (!map.has(key)) {
        map.set(key, []);
      }
      map.get(key)!.push(notification);
      return map;
    }, new Map<string, NotificationEvent[]>());
  }, [acpSnapshot?.notifications]);

  return {
    sessionLoadError,
    sessionRefreshError,
    messages,
    session,
    chatState,
    progressMessage,
    updateSession,
    handleSubmit,
    onSteerQueuedMessage,
    submitElicitationResponse,
    stopStreaming,
    retryStopStreaming,
    promptCancellationPending: hasPendingPromptCancellation,
    promptCancellationStalled,
    retrySessionLoad,
    refreshSession,
    reloadSession,
    hasEarlier,
    hasLater,
    windowed,
    earlierCursor,
    earlierHistoryError,
    loadFullHistory,
    loadEarlierMessages,
    jumpToLatest: jump,
    tokenState,
    notifications: notificationsMap,
    pauseQueueOnStop: false,
    queueProcessingBlocked,
    hasActiveRun,
    onMessageUpdate,
  };
}
