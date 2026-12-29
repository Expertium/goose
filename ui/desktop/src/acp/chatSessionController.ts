import { v7 as uuidv7 } from 'uuid';
import type { GooseExtension } from '@aaif/goose-acp-client';
import { AppEvents } from '../constants/events';
import { ChatState } from '../types/chatState';
import type { Session } from '../types/session';
import { showExtensionLoadResults } from '../utils/extensionErrorUtils';
import {
  createUserMessage,
  getPendingToolConfirmationIds,
  type ImageData,
  type Message,
} from '../types/message';
import {
  acpChatSessionActions,
  acpChatSessionStore,
  type AcpChatSessionSnapshot,
} from './chatSessionStore';
import { cancelAcpElicitationRequestsForSession } from './elicitationRequests';
import {
  acpErrorMessage,
  formatAcpError,
  isAcpPromptRejectedError,
  parseAcpCreditsExhaustedError,
  type AcpCreditsExhaustedError,
} from './errors';
import { cancelAcpPermissionRequestsForSession } from './permissionRequests';
import { acpCancelPrompt, acpPromptSession, acpSteerSession } from './prompt';
import {
  acpForkSession,
  acpGetSessionListItem,
  acpLoadEarlierMessages,
  acpLoadSession,
  acpNewSession,
  acpTruncateSessionConversation,
  isAcpSessionLoadInFlight,
  sessionInfoToSession,
  type AcpRecipeOptions,
} from './sessions';

export interface AcpLoadSessionOptions {
  onSessionLoaded?: () => void;
  /** Replay the transcript from the server even when a snapshot is cached. */
  force?: boolean;
  /** Keep a failed refresh from replacing an already visible chat. */
  background?: boolean;
  /** Ask for the complete transcript instead of the bounded replay tail. */
  fullHistory?: boolean;
}

export interface AcpSnapshotOptions {
  getCurrentSnapshot(): AcpChatSessionSnapshot | undefined;
}

export type PromptOutcome = { status: 'completed' } | { status: 'failed'; message?: string };

export interface AcpSubmitMessageOptions extends AcpSnapshotOptions {
  onFinish(outcome: PromptOutcome): void | Promise<void>;
}

export interface AcpChatSessionController {
  createSession(
    cwd: string,
    gooseExtensions: GooseExtension[] | undefined,
    recipe?: AcpRecipeOptions
  ): Promise<Session>;
  loadSession(sessionId: string, options?: AcpLoadSessionOptions): Promise<void>;
  restoreSession(sessionId: string): Promise<void>;
  loadEarlierMessages(sessionId: string): Promise<void>;
  submitMessage(
    sessionId: string,
    userMessage: Message,
    options: AcpSubmitMessageOptions
  ): Promise<boolean>;
  stop(sessionId: string): void;
  updateMessage(
    sessionId: string,
    messageId: string,
    newContent: string,
    editType: 'fork' | 'edit',
    retainedImages: ImageData[],
    options: AcpSubmitMessageOptions
  ): Promise<void>;
}

function createAcpCreditsExhaustedMessage(error: AcpCreditsExhaustedError): Message {
  return {
    id: uuidv7(),
    role: 'assistant',
    created: Math.floor(Date.now() / 1000),
    content: [
      {
        type: 'systemNotification',
        notificationType: 'creditsExhausted',
        msg: error.message,
        ...(error.url ? { data: { top_up_url: error.url } } : {}),
      },
    ],
    metadata: { userVisible: true, agentVisible: false },
  };
}

function assertNoPendingPromptCancellation(sessionId: string): void {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  if (snapshot?.pendingCancelPromptAttemptId) {
    throw new Error('Cannot submit while prompt cancellation is pending');
  }
}

async function forkSessionWithEditedMessage(
  sessionId: string,
  message: Message,
  editedMessage: string,
  editedImages: ImageData[]
): Promise<void> {
  const targetSessionId = await acpForkSession(sessionId, message.created);

  const event = new CustomEvent(AppEvents.SESSION_FORKED, {
    detail: {
      newSessionId: targetSessionId,
      shouldStartAgent: true,
      editedMessage,
      editedImages,
    },
  });
  window.dispatchEvent(event);
}

async function createSession(
  cwd: string,
  gooseExtensions: GooseExtension[] | undefined,
  recipe?: AcpRecipeOptions
): Promise<Session> {
  const { sessionId, sessionInfo, meta } = await acpNewSession(cwd, gooseExtensions, recipe);
  const session = sessionInfoToSession(sessionInfo, meta);

  showExtensionLoadResults(meta.extensionResults);
  window.dispatchEvent(
    new CustomEvent(AppEvents.SESSION_EXTENSIONS_LOADED, { detail: { sessionId } })
  );
  acpChatSessionActions.finishSessionLoad(sessionId, session);

  return session;
}

const sessionLoadQueues = new Map<string, Promise<void>>();

async function enqueueSessionLoad(
  sessionId: string,
  options: AcpLoadSessionOptions = {}
): Promise<void> {
  const previous = sessionLoadQueues.get(sessionId) ?? Promise.resolve();
  const current = previous
    .catch(() => undefined)
    .then(() => loadSessionFromServer(sessionId, options));
  sessionLoadQueues.set(sessionId, current);
  try {
    await current;
  } finally {
    if (sessionLoadQueues.get(sessionId) === current) {
      sessionLoadQueues.delete(sessionId);
    }
  }
}

async function loadSession(sessionId: string, options: AcpLoadSessionOptions = {}): Promise<void> {
  // A cached snapshot is only good for the moment it was taken: another client
  // (the phone bridge, another window) may have added to the transcript since.
  // `force` is how the chat view asks for the transcript as it is now.
  if (!options.force && !options.fullHistory) {
    const cached = acpChatSessionStore.getSnapshot(sessionId);
    if (cached?.session && !cached.sessionLoadError) {
      window.dispatchEvent(
        new CustomEvent(AppEvents.SESSION_EXTENSIONS_LOADED, { detail: { sessionId } })
      );
      options.onSessionLoaded?.();
      void syncSessionActiveRun(sessionId);
      return;
    }
  }

  await enqueueSessionLoad(sessionId, options);
}

async function restoreSession(sessionId: string): Promise<void> {
  await enqueueSessionLoad(sessionId, { background: true });
}

const earlierHistoryLoads = new Map<string, Promise<void>>();

async function loadEarlierMessages(sessionId: string): Promise<void> {
  const inFlight = earlierHistoryLoads.get(sessionId);
  if (inFlight) {
    return inFlight;
  }
  const current = loadEarlierMessagesFromServer(sessionId);
  earlierHistoryLoads.set(sessionId, current);
  try {
    await current;
  } finally {
    if (earlierHistoryLoads.get(sessionId) === current) {
      earlierHistoryLoads.delete(sessionId);
    }
  }
}

async function loadEarlierMessagesFromServer(sessionId: string): Promise<void> {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  const cursor = snapshot?.earlierCursor;
  if (!cursor || snapshot.replaying) {
    return;
  }
  acpChatSessionActions.setEarlierHistoryError(sessionId, undefined);
  try {
    const result = await acpLoadEarlierMessages(sessionId, cursor);
    const latest = acpChatSessionStore.getSnapshot(sessionId);
    if (!latest || latest.earlierCursor !== cursor) {
      return;
    }
    acpChatSessionActions.prependEarlierMessages(
      sessionId,
      result.notifications,
      result.hasEarlier,
      result.earlierCursor,
      cursor
    );
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    acpChatSessionActions.setEarlierHistoryError(sessionId, message);
  }
}

async function loadSessionFromServer(
  sessionId: string,
  options: AcpLoadSessionOptions = {}
): Promise<void> {
  if (!isAcpSessionLoadInFlight(sessionId)) {
    acpChatSessionActions.startSessionLoad(sessionId);
  }

  try {
    const fullHistory =
      options.fullHistory === true ||
      acpChatSessionStore.getSnapshot(sessionId)?.fullHistory === true;
    const { sessionInfo, meta } = fullHistory
      ? await acpLoadSession(sessionId, { fullHistory: true })
      : await acpLoadSession(sessionId);

    showExtensionLoadResults(meta.extensionResults);
    window.dispatchEvent(
      new CustomEvent(AppEvents.SESSION_EXTENSIONS_LOADED, { detail: { sessionId } })
    );
    const session = sessionInfoToSession(sessionInfo, meta);
    if (meta.earliestCursor) {
      acpChatSessionActions.finishSessionLoad(
        sessionId,
        session,
        meta.hasEarlier ?? false,
        fullHistory,
        meta.earliestCursor
      );
    } else {
      acpChatSessionActions.finishSessionLoad(
        sessionId,
        session,
        meta.hasEarlier ?? false,
        fullHistory
      );
    }
    options.onSessionLoaded?.();
    void syncSessionActiveRun(sessionId);
  } catch (error) {
    console.error('Failed to load ACP session:', error);
    const message = formatAcpError(error);
    const hasVisibleSession = Boolean(acpChatSessionStore.getSnapshot(sessionId)?.session);
    if (options.background && hasVisibleSession) {
      acpChatSessionActions.failSessionRefresh(sessionId, message);
    } else {
      acpChatSessionActions.failSessionLoad(sessionId, message);
    }
  }
}

async function syncSessionActiveRun(sessionId: string): Promise<void> {
  const before = acpChatSessionStore.getSnapshot(sessionId);
  if (
    !before ||
    before.replaying ||
    before.activePromptAttemptId ||
    before.pendingCancelPromptAttemptId
  ) {
    return;
  }
  try {
    const item = await acpGetSessionListItem(sessionId);
    if (typeof item.activeRunId === 'undefined') {
      return;
    }
    const snapshot = acpChatSessionStore.getSnapshot(sessionId);
    if (
      !snapshot ||
      snapshot.replaying ||
      snapshot.activePromptAttemptId ||
      snapshot.pendingCancelPromptAttemptId
    ) {
      return;
    }
    if (
      snapshot.stateVersion !== before.stateVersion ||
      snapshot.activeRunId !== before.activeRunId ||
      snapshot.chatState !== before.chatState
    ) {
      return;
    }
    if (snapshot.activeRunId !== item.activeRunId && acpChatSessionStore.getSnapshot(sessionId)) {
      acpChatSessionActions.setSessionActiveRunId(sessionId, item.activeRunId);
    }
  } catch {
    // Best effort.
  }
}
const RUN_ID_PATTERN = '(?:run|resume)_[A-Za-z0-9_-]+';
const ACTIVE_RUN_IN_ERROR = new RegExp(`active run \`(${RUN_ID_PATTERN})\``);
const ACTIVE_RUN_ID_FIELD = new RegExp(`"actualRunId"\\s*:\\s*"(${RUN_ID_PATTERN})"`);
const NO_ACTIVE_RUN = /no active run/i;

/**
 * Every text an ACP error carries. JSON-RPC keeps the useful detail in `data` and leaves
 * `message` as the category ("Invalid params"), so the message alone is not enough.
 */
function errorTexts(error: unknown): string[] {
  const texts: string[] = [];
  const detail = acpErrorMessage(error);
  if (detail) {
    texts.push(detail);
  }
  if (error instanceof Error) {
    texts.push(error.message);
  } else if (typeof error === 'string') {
    texts.push(error);
  }
  const data = (error as { data?: unknown } | null | undefined)?.data;
  if (typeof data === 'string') {
    texts.push(data);
  } else if (data && typeof data === 'object') {
    try {
      texts.push(JSON.stringify(data));
    } catch {
      // A payload that cannot be serialized has no text to offer.
    }
  }
  return texts;
}

export function activeRunIdFromError(error: unknown): string | null {
  for (const text of errorTexts(error)) {
    const match = ACTIVE_RUN_IN_ERROR.exec(text) ?? ACTIVE_RUN_ID_FIELD.exec(text);
    if (match) {
      return match[1];
    }
  }
  return null;
}

type PromptOrSteerOutcome =
  { kind: 'completed' } | { kind: 'steered'; runId: string; messageId: string };

/**
 * The phone bridge (or another window) can hold the session. The server then
 * refuses the prompt but names the run to steer, so the message goes into that
 * run instead of failing: one conversation, two devices.
 */
async function promptOrSteer(
  sessionId: string,
  userMessage: Message
): Promise<PromptOrSteerOutcome> {
  try {
    await acpPromptSession(sessionId, userMessage);
    return { kind: 'completed' };
  } catch (error) {
    const runId = activeRunIdFromError(error);
    if (!runId) {
      throw error;
    }
    try {
      const response = await acpSteerSession(sessionId, userMessage, runId);
      return { kind: 'steered', runId: response.runId || runId, messageId: response.messageId };
    } catch (steerError) {
      if (!errorTexts(steerError).some((text) => NO_ACTIVE_RUN.test(text))) {
        throw steerError;
      }
      await acpPromptSession(sessionId, userMessage);
      return { kind: 'completed' };
    }
  }
}

function waitForActiveRunEnd(sessionId: string, runId: string): Promise<void> {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  if (!snapshot || snapshot.activeRunId !== runId) {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    const unsubscribe = acpChatSessionStore.subscribe(sessionId, (next) => {
      if (next.activeRunId !== runId) {
        unsubscribe();
        resolve();
      }
    });
  });
}

async function submitMessage(
  sessionId: string,
  userMessage: Message,
  options: AcpSubmitMessageOptions
): Promise<boolean> {
  assertNoPendingPromptCancellation(sessionId);

  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  if (snapshot?.activePromptAttemptId) {
    return false;
  }

  const promptAttemptId = uuidv7();
  acpChatSessionActions.startPromptAttempt(sessionId, promptAttemptId);

  try {
    const outcome = await promptOrSteer(sessionId, userMessage);
    if (acpChatSessionActions.clearPromptCancellation(sessionId, promptAttemptId)) {
      cancelSessionRequestsIfSafe(sessionId, promptAttemptId);
      return true;
    }
    if (outcome.kind === 'steered') {
      const steeredMessage: Message = {
        ...userMessage,
        id: outcome.messageId,
        metadata: { ...userMessage.metadata, steer: true },
      };
      const accepted = acpChatSessionActions.acceptSteeredPromptAttempt(
        sessionId,
        promptAttemptId,
        outcome.runId,
        userMessage.id,
        steeredMessage
      );
      if (!accepted) {
        return true;
      }
      await waitForActiveRunEnd(sessionId, outcome.runId);
      acpChatSessionActions.finishTrackedSteer(sessionId, outcome.runId);
      void options.onFinish({ status: 'completed' });
      return true;
    }
    cancelSessionRequestsIfSafe(sessionId, promptAttemptId);
    const finished = acpChatSessionActions.finishPromptAttemptIfCurrent(sessionId, promptAttemptId);
    if (finished) {
      void options.onFinish({ status: 'completed' });
    }
    return true;
  } catch (error) {
    if (acpChatSessionActions.clearPromptCancellation(sessionId, promptAttemptId)) {
      cancelSessionRequestsIfSafe(sessionId, promptAttemptId);
      return true;
    }

    const creditsExhaustedError = parseAcpCreditsExhaustedError(error);
    if (creditsExhaustedError) {
      if (!acpChatSessionActions.isCurrentPromptAttempt(sessionId, promptAttemptId)) {
        return false;
      }

      const messages = [
        ...(options.getCurrentSnapshot()?.messages ?? []),
        createAcpCreditsExhaustedMessage(creditsExhaustedError),
      ];
      acpChatSessionActions.setMessages(sessionId, messages);
      cancelSessionRequestsIfSafe(sessionId, promptAttemptId);
      if (acpChatSessionActions.finishPromptAttemptIfCurrent(sessionId, promptAttemptId)) {
        void options.onFinish({ status: 'failed' });
      }
      return true;
    }

    const message = formatAcpError(error);
    cancelSessionRequestsIfSafe(sessionId, promptAttemptId);
    if (acpChatSessionActions.finishPromptAttemptIfCurrent(sessionId, promptAttemptId)) {
      void options.onFinish({ status: 'failed', message });
    }
    return !isAcpPromptRejectedError(error);
  }
}

const PROMPT_CANCEL_SETTLE_TIMEOUT_MS = 10_000;

function cancelSessionRequestsIfSafe(sessionId: string, promptAttemptId: string): void {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  if (!snapshot) {
    return;
  }
  if (snapshot.activePromptAttemptId && snapshot.activePromptAttemptId !== promptAttemptId) {
    return;
  }
  if (
    snapshot.pendingCancelPromptAttemptId &&
    snapshot.pendingCancelPromptAttemptId !== promptAttemptId
  ) {
    return;
  }
  cancelAcpPermissionRequestsForSession(sessionId, promptAttemptId);
  cancelAcpElicitationRequestsForSession(sessionId, promptAttemptId);
}

function schedulePromptCancellationTimeout(
  sessionId: string,
  promptAttemptId: string,
  onTimeout?: () => void
): number {
  return window.setTimeout(() => {
    acpChatSessionActions.restorePromptCancellation(sessionId, promptAttemptId);
    onTimeout?.();
  }, PROMPT_CANCEL_SETTLE_TIMEOUT_MS);
}

function waitForPromptCancellationToSettle(
  sessionId: string,
  promptAttemptId: string,
  settled: Promise<void>
): { promise: Promise<boolean>; cancel: () => void } {
  let resolveSettled: (settled: boolean) => void = () => {};
  const promise = new Promise<boolean>((resolve) => {
    resolveSettled = resolve;
  });
  const settleTimer = schedulePromptCancellationTimeout(sessionId, promptAttemptId, () =>
    resolveSettled(false)
  );
  void settled.then(() => {
    window.clearTimeout(settleTimer);
    resolveSettled(true);
  });
  return { promise, cancel: () => window.clearTimeout(settleTimer) };
}

function stop(sessionId: string): void {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  const storedPromptAttemptId = snapshot?.activePromptAttemptId;
  const hasStoredAcpPrompt = storedPromptAttemptId !== null && storedPromptAttemptId !== undefined;

  if (hasStoredAcpPrompt) {
    acpChatSessionActions.startPromptCancellation(sessionId, storedPromptAttemptId);
    const settleTimer = schedulePromptCancellationTimeout(sessionId, storedPromptAttemptId);
    void acpCancelPrompt(sessionId).then(
      () => cancelSessionRequestsIfSafe(sessionId, storedPromptAttemptId),
      (error) => {
        window.clearTimeout(settleTimer);
        console.warn('Failed to cancel ACP prompt:', error);
        acpChatSessionActions.restorePromptCancellation(sessionId, storedPromptAttemptId);
      }
    );
    return;
  }

  // A tracked steer has no local prompt request; cancel its external run and
  // let the poll observer clear the active run when the server confirms it stopped.
  if (snapshot?.activeRunId) {
    cancelAcpPermissionRequestsForSession(sessionId);
    cancelAcpElicitationRequestsForSession(sessionId);
    acpCancelPrompt(sessionId).catch((error) => {
      console.warn('Failed to cancel ACP run:', error);
    });
    return;
  }

  // A session load has nothing to cancel; ending it here would leave the replay fast path.
  if (snapshot?.chatState === ChatState.LoadingConversation) {
    return;
  }

  acpChatSessionActions.setChatState(sessionId, ChatState.Idle);
}

async function updateMessage(
  sessionId: string,
  messageId: string,
  newContent: string,
  editType: 'fork' | 'edit',
  retainedImages: ImageData[],
  options: AcpSubmitMessageOptions
): Promise<void> {
  assertNoPendingPromptCancellation(sessionId);

  const currentSnapshot = options.getCurrentSnapshot();
  const storedSnapshot = acpChatSessionStore.getSnapshot(sessionId);
  const activePromptAttemptId = storedSnapshot?.activePromptAttemptId;
  const currentMessages = currentSnapshot?.messages ?? [];
  const message = currentMessages.find((m) => m.id === messageId);

  if (currentSnapshot?.replaying || storedSnapshot?.replaying) {
    return;
  }

  if (!message) {
    throw new Error(`Message with id ${messageId} not found in current messages`);
  }

  if (editType === 'fork') {
    await forkSessionWithEditedMessage(sessionId, message, newContent, retainedImages);
    return;
  }

  const editSnapshot = currentSnapshot ?? storedSnapshot;
  const isPendingToolPermission =
    editSnapshot?.chatState === ChatState.WaitingForUserInput &&
    getPendingToolConfirmationIds(editSnapshot?.messages ?? []).size > 0;
  const isIdle = editSnapshot?.chatState === ChatState.Idle;
  const pendingToolPermissionPromptAttemptId = isPendingToolPermission
    ? activePromptAttemptId
    : undefined;
  const canEditInPlace = isIdle || pendingToolPermissionPromptAttemptId != null;

  if (!canEditInPlace) {
    return;
  }

  if (pendingToolPermissionPromptAttemptId != null) {
    const cancellation = acpChatSessionActions.startPromptCancellation(
      sessionId,
      pendingToolPermissionPromptAttemptId
    );
    if (!cancellation) {
      throw new Error('Cannot update message while prompt is active');
    }

    const promptCancellationSettled = acpChatSessionActions.waitForPromptCancellation(
      sessionId,
      pendingToolPermissionPromptAttemptId
    );
    const cancelSettle = waitForPromptCancellationToSettle(
      sessionId,
      pendingToolPermissionPromptAttemptId,
      promptCancellationSettled
    );
    const cancelRequest = acpCancelPrompt(sessionId).then(
      () => {
        cancelSessionRequestsIfSafe(sessionId, pendingToolPermissionPromptAttemptId);
        return 'sent' as const;
      },
      () => 'failed' as const
    );
    const first = await Promise.race([
      cancelRequest,
      cancelSettle.promise.then((didSettle) =>
        didSettle ? ('settled' as const) : ('timeout' as const)
      ),
    ]);
    if (first === 'failed') {
      cancelSettle.cancel();
      acpChatSessionActions.restorePromptCancellation(
        sessionId,
        pendingToolPermissionPromptAttemptId
      );
      throw new Error('Cannot update message because the active prompt could not be cancelled');
    }
    if (first === 'settled') {
      let cancelTimer: ReturnType<typeof setTimeout> | undefined;
      const cancelOutcome = await Promise.race([
        cancelRequest,
        new Promise<'timeout'>((resolve) => {
          cancelTimer = setTimeout(
            () => resolve('timeout'),
            PROMPT_CANCEL_SETTLE_TIMEOUT_MS
          );
        }),
      ]);
      if (cancelTimer !== undefined) {
        clearTimeout(cancelTimer);
      }
      if (cancelOutcome === 'timeout') {
        throw new Error('Cannot update message because the cancel request did not finish in time');
      }
    }
    if (first === 'sent' || first === 'settled') {
      cancelSessionRequestsIfSafe(sessionId, pendingToolPermissionPromptAttemptId);
    }
    const settled = await cancelSettle.promise;
    if (!settled) {
      throw new Error('Cannot update message because the active prompt did not stop in time');
    }
  }

  acpChatSessionActions.setChatState(sessionId, ChatState.Thinking);

  try {
    await acpTruncateSessionConversation(sessionId, message.created);

    const truncatedMessages = currentMessages.filter((m) => m.created < message.created);
    const updatedUserMessage = createUserMessage(newContent, retainedImages);

    const messagesForUI = [...truncatedMessages, updatedUserMessage];
    acpChatSessionActions.setMessages(sessionId, messagesForUI);

    await submitMessage(sessionId, updatedUserMessage, options);
  } catch (error) {
    acpChatSessionActions.setChatState(sessionId, ChatState.Idle);
    throw error;
  }
}

export const acpChatSessionController: AcpChatSessionController = {
  createSession,
  loadSession,
  restoreSession,
  loadEarlierMessages,
  submitMessage,
  stop,
  updateMessage,
};
