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
import { invalidateContextReportForTurnEnd } from './contextReport';
import {
  cancelAcpElicitationRequests,
  pendingAcpElicitationRequestIds,
} from './elicitationRequests';
import {
  acpErrorMessage,
  formatAcpError,
  isAcpPromptRejectedError,
  parseAcpCreditsExhaustedError,
  type AcpCreditsExhaustedError,
} from './errors';
import { cancelAcpPermissionRequests, pendingAcpPermissionRequestIds } from './permissionRequests';
import {
  acquireAcpPromptClient,
  acpCancelPrompt,
  acpPromptSession,
  acpSteerSession,
} from './prompt';
import {
  acpForkSession,
  acpGetSessionListItem,
  acpLoadEarlierMessages,
  acpLoadMessagesAround,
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
  leaveWindow?: boolean;
}

export interface AcpSnapshotOptions {
  getCurrentSnapshot(): AcpChatSessionSnapshot | undefined;
}

export type PromptOutcome = { status: 'completed' } | { status: 'failed'; message?: string };

export interface AcpSubmitMessageOptions extends AcpSnapshotOptions {
  onFinish(outcome: PromptOutcome): void | Promise<void>;
  /** Keep a newly inserted optimistic message across replays until it dispatches. */
  preserveOptimisticMessage?: boolean;
  /** Runs once after the replay barrier and client acquisition, before the prompt dispatches. */
  preparePromptDispatch?: () => Promise<void>;
  /** Reapplies the prepared local transcript after a replay completes while dispatch is pending. */
  syncPromptTranscript?: () => void;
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
  loadMessageAround(sessionId: string, messageId: string, isCurrent?: () => boolean): Promise<void>;
  loadLatest(sessionId: string): Promise<void>;
  submitMessage(
    sessionId: string,
    userMessage: Message,
    options: AcpSubmitMessageOptions
  ): Promise<boolean>;
  stop(sessionId: string): void;
  retryStop(sessionId: string): void;
  updateMessage(
    sessionId: string,
    messageId: string,
    newContent: string,
    editType: 'fork' | 'edit',
    retainedImages: ImageData[],
    options: AcpSubmitMessageOptions
  ): Promise<boolean>;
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

const PROMPT_CANCEL_TIMEOUT_MS = 10_000;
const cancelRequestTimers = new Map<string, ReturnType<typeof setTimeout>>();

function hasPendingPromptCancellation(snapshot: AcpChatSessionSnapshot | undefined): boolean {
  return snapshot?.promptCancellation != null || snapshot?.pendingCancelPromptAttemptId != null;
}

function assertNoPendingPromptCancellation(sessionId: string): void {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  if (hasPendingPromptCancellation(snapshot)) {
    throw new Error('Cannot submit while prompt cancellation is pending');
  }
}

function clearCancelRequestTimer(sessionId: string): void {
  const timer = cancelRequestTimers.get(sessionId);
  if (timer !== undefined) {
    clearTimeout(timer);
    cancelRequestTimers.delete(sessionId);
  }
}

function clearCancelRequestTimerIfFinished(
  sessionId: string,
  snapshot: AcpChatSessionSnapshot
): void {
  const cancellation = snapshot.promptCancellation;
  if (cancellation && cancellation.phase !== 'cancelStalled') {
    return;
  }
  clearCancelRequestTimer(sessionId);
}

function sendPromptCancelRequest(
  sessionId: string,
  requestId: string,
  activeRunId: string | null
): void {
  clearCancelRequestTimer(sessionId);
  const timer = setTimeout(() => {
    if (cancelRequestTimers.get(sessionId) !== timer) {
      return;
    }
    cancelRequestTimers.delete(sessionId);
    acpChatSessionActions.reportPromptCancelRequest(sessionId, requestId, 'stalled');
  }, PROMPT_CANCEL_TIMEOUT_MS);
  cancelRequestTimers.set(sessionId, timer);

  const finishRequest = (outcome: 'sent' | 'failed') => {
    const result = acpChatSessionActions.reportPromptCancelRequest(sessionId, requestId, outcome);
    if (
      result &&
      (!result.promptCancellation || result.promptCancellation.phase === 'cancelStalled')
    ) {
      clearCancelRequestTimer(sessionId);
    }
  };

  acpCancelPrompt(sessionId, activeRunId).then(
    () => finishRequest('sent'),
    (error) => {
      console.warn('Failed to cancel ACP prompt:', error);
      finishRequest('failed');
    }
  );
}

function waitForPromptCancellationOutcome(
  sessionId: string,
  promptAttemptId: string
): Promise<'settled' | 'stalled'> {
  const check = (snapshot: AcpChatSessionSnapshot | undefined): 'settled' | 'stalled' | null => {
    const cancellation = snapshot?.promptCancellation;
    if (!cancellation || cancellation.attemptId !== promptAttemptId) {
      return 'settled';
    }
    return cancellation.phase === 'cancelStalled' ? 'stalled' : null;
  };
  return new Promise((resolve) => {
    const immediate = check(acpChatSessionStore.getSnapshot(sessionId));
    if (immediate) {
      resolve(immediate);
      return;
    }
    const unsubscribe = acpChatSessionStore.subscribe(sessionId, (next) => {
      const outcome = check(next);
      if (outcome) {
        unsubscribe();
        resolve(outcome);
      }
    });
  });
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
// Only session loads that replay the transcript. Message window loads share the queue for
// serialization but do not block a prompt.
const replayLoadQueues = new Map<string, Promise<void>>();

async function enqueueSessionLoad(
  sessionId: string,
  options: AcpLoadSessionOptions = {}
): Promise<void> {
  await enqueueSessionTask(sessionId, () => loadSessionFromServer(sessionId, options), true);
}
async function enqueueSessionTask(
  sessionId: string,
  task: () => Promise<void>,
  replay = false
): Promise<void> {
  const previous = sessionLoadQueues.get(sessionId) ?? Promise.resolve();
  const current = previous.catch(() => undefined).then(task);
  sessionLoadQueues.set(sessionId, current);
  if (replay) {
    replayLoadQueues.set(sessionId, current);
  }
  try {
    await current;
  } finally {
    if (sessionLoadQueues.get(sessionId) === current) {
      sessionLoadQueues.delete(sessionId);
    }
    if (replay && replayLoadQueues.get(sessionId) === current) {
      replayLoadQueues.delete(sessionId);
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
  await enqueueSessionLoad(sessionId, { background: true, leaveWindow: true });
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

async function loadMessageAround(
  sessionId: string,
  messageId: string,
  isCurrent?: () => boolean
): Promise<void> {
  await enqueueSessionTask(sessionId, async () => {
    if (isCurrent && !isCurrent()) return;
    const { notifications, ...meta } = await acpLoadMessagesAround(sessionId, messageId);
    if (isCurrent && !isCurrent()) return;
    acpChatSessionActions.applyMessageWindow(sessionId, notifications, meta);
  });
}
const loadLatest = (sessionId: string) => {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  if (
    snapshot &&
    (snapshot.chatState !== ChatState.Idle ||
      snapshot.activeRunId != null ||
      snapshot.pendingCancelPromptAttemptId != null ||
      snapshot.replaying)
  )
    return Promise.resolve();
  return loadSession(sessionId, { force: true, background: true, leaveWindow: true });
};
async function loadSessionFromServer(
  sessionId: string,
  options: AcpLoadSessionOptions = {}
): Promise<void> {
  const windowed = acpChatSessionStore.getSnapshot(sessionId)?.windowed;
  if (options.background && !options.fullHistory && !options.leaveWindow && windowed) return;
  const fullHistory =
    options.fullHistory === true ||
    acpChatSessionStore.getSnapshot(sessionId)?.fullHistory === true;
  if (fullHistory) acpChatSessionActions.startSessionLoad(sessionId, { fullHistory: true });
  else if (!isAcpSessionLoadInFlight(sessionId)) acpChatSessionActions.startSessionLoad(sessionId);

  try {
    const { sessionInfo, meta, replayMessageCount } = fullHistory
      ? await acpLoadSession(sessionId, { fullHistory: true })
      : await acpLoadSession(sessionId);

    showExtensionLoadResults(meta.extensionResults);
    window.dispatchEvent(
      new CustomEvent(AppEvents.SESSION_EXTENSIONS_LOADED, { detail: { sessionId } })
    );
    const session = sessionInfoToSession(sessionInfo, meta);
    // The mirror poll compares the live message count with session.message_count;
    // baseline it on the count from before the replay snapshot was taken.
    if (replayMessageCount !== undefined) {
      session.message_count = replayMessageCount;
    }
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
    invalidateContextReportForTurnEnd(sessionId);
    if (meta.activeRunId === null) {
      acpChatSessionActions.confirmNoActiveRun(sessionId);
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

function waitForSessionReplayFlagToClear(
  sessionId: string,
  cancelPromise: Promise<void>
): Promise<void> {
  if (!acpChatSessionStore.getSnapshot(sessionId)?.replaying) {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    let settled = false;
    const unsubscribe = acpChatSessionStore.subscribe(sessionId, (next) => {
      if (next.replaying || settled) {
        return;
      }
      settled = true;
      unsubscribe();
      resolve();
    });
    void cancelPromise.then(() => {
      if (settled) {
        return;
      }
      settled = true;
      unsubscribe();
      resolve();
    });
  });
}

interface ReplayWaitHandle {
  cancelled: boolean;
  cancelPromise: Promise<void>;
  cancel: () => void;
}

const replayWaitHandles = new Map<string, Set<ReplayWaitHandle>>();
const pendingPromptDispatches = new Set<string>();

function createReplayWaitHandle(sessionId: string): ReplayWaitHandle {
  let resolveCancel!: () => void;
  const cancelPromise = new Promise<void>((resolve) => {
    resolveCancel = resolve;
  });
  const handle: ReplayWaitHandle = {
    cancelled: false,
    cancelPromise,
    cancel: () => {
      if (handle.cancelled) {
        return;
      }
      handle.cancelled = true;
      resolveCancel();
    },
  };
  let handles = replayWaitHandles.get(sessionId);
  if (!handles) {
    handles = new Set();
    replayWaitHandles.set(sessionId, handles);
  }
  handles.add(handle);
  return handle;
}

function releaseReplayWaitHandle(sessionId: string, handle: ReplayWaitHandle): void {
  const handles = replayWaitHandles.get(sessionId);
  if (!handles) {
    return;
  }
  handles.delete(handle);
  if (handles.size === 0) {
    replayWaitHandles.delete(sessionId);
  }
}

function cancelReplayWaits(sessionId: string): void {
  const handles = replayWaitHandles.get(sessionId);
  if (!handles) {
    return;
  }
  for (const handle of handles) {
    handle.cancel();
  }
}

async function waitForSessionReplay(
  sessionId: string,
  handle: ReplayWaitHandle
): Promise<boolean> {
  while (
    !handle.cancelled &&
    (acpChatSessionStore.getSnapshot(sessionId)?.replaying ||
      replayLoadQueues.has(sessionId))
  ) {
    const pendingLoad = replayLoadQueues.get(sessionId);
    if (!pendingLoad) {
      await waitForSessionReplayFlagToClear(sessionId, handle.cancelPromise);
      continue;
    }
    await Promise.race([pendingLoad.catch(() => undefined), handle.cancelPromise]);
  }
  return !handle.cancelled;
}

async function submitMessage(
  sessionId: string,
  userMessage: Message,
  options: AcpSubmitMessageOptions
): Promise<boolean> {
  // While the replay wait or client acquisition is pending the optimistic user message is
  // kept in the store strictly by its client id across replay completions. It is cleared just
  // before the prompt dispatches, after which the server transcript owns the message.
  assertNoPendingPromptCancellation(sessionId);
  const initialSnapshot = acpChatSessionStore.getSnapshot(sessionId);
  if (initialSnapshot?.activePromptAttemptId || pendingPromptDispatches.has(sessionId)) {
    return false;
  }
  pendingPromptDispatches.add(sessionId);
  const preserveOptimistic =
    options.preserveOptimisticMessage !== false &&
    Boolean(userMessage.id) &&
    Boolean(initialSnapshot?.messages.some((message) => message.id === userMessage.id));
  let pendingCleared = false;
  const clearPendingPrompt = () => {
    if (!preserveOptimistic || pendingCleared) {
      return;
    }
    pendingCleared = true;
    acpChatSessionActions.clearPendingLocalPromptMessage(sessionId, userMessage.id ?? '');
  };

  const replayWait = createReplayWaitHandle(sessionId);
  let attemptStarted = false;
  try {
    acpChatSessionActions.setChatState(sessionId, ChatState.Thinking);
    if (preserveOptimistic) {
      acpChatSessionActions.markPendingLocalPromptMessage(sessionId, userMessage);
    }
    // Keep the replay wait open across client acquisition: a recovery or background replay
    // may be enqueued during either wait, and the prompt must never dispatch during a replay.
    let clientAcquired = false;
    let prepared = false;
    while (true) {
      const awaitingReplay =
        acpChatSessionStore.getSnapshot(sessionId)?.replaying || replayLoadQueues.has(sessionId);
      const replayed = await waitForSessionReplay(sessionId, replayWait);
      if (!replayed) {
        return false;
      }
      if (prepared && awaitingReplay) {
        options.syncPromptTranscript?.();
      }
      if (!clientAcquired) {
        let acquired: boolean;
        try {
          acquired = await Promise.race([
            acquireAcpPromptClient().then(() => true),
            replayWait.cancelPromise.then(() => false),
          ]);
        } catch (error) {
          if (replayWait.cancelled) {
            return false;
          }
          const message = formatAcpError(error);
          void options.onFinish({ status: 'failed', message });
          return !isAcpPromptRejectedError(error);
        }
        if (!acquired) {
          return false;
        }
        clientAcquired = true;
      }
      if (!prepared && options.preparePromptDispatch) {
        if (replayWait.cancelled) {
          return false;
        }
        await options.preparePromptDispatch();
        prepared = true;
        continue;
      }
      if (
        !replayWait.cancelled &&
        !acpChatSessionStore.getSnapshot(sessionId)?.replaying &&
        !replayLoadQueues.has(sessionId)
      ) {
        break;
      }
    }
    releaseReplayWaitHandle(sessionId, replayWait);
    clearPendingPrompt();

    assertNoPendingPromptCancellation(sessionId);
    const snapshot = acpChatSessionStore.getSnapshot(sessionId);
    if (snapshot?.activePromptAttemptId) {
      return false;
    }

    const promptAttemptId = uuidv7();
    attemptStarted = true;
    acpChatSessionActions.startPromptAttempt(sessionId, promptAttemptId);

    try {
      const outcome = await promptOrSteer(sessionId, userMessage);
    const settledCancellation = acpChatSessionActions.settlePromptCancellation(
      sessionId,
      promptAttemptId
    );
    if (settledCancellation) {
      clearCancelRequestTimerIfFinished(sessionId, settledCancellation);
      invalidateContextReportForTurnEnd(sessionId);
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
      invalidateContextReportForTurnEnd(sessionId);
      return true;
    }
    const finished = acpChatSessionActions.finishPromptAttemptIfCurrent(sessionId, promptAttemptId);
    if (finished) {
      void options.onFinish({ status: 'completed' });
      invalidateContextReportForTurnEnd(sessionId);
    }
    return true;
  } catch (error) {
    const settledCancellation = acpChatSessionActions.settlePromptCancellation(
      sessionId,
      promptAttemptId
    );
    if (settledCancellation) {
      clearCancelRequestTimerIfFinished(sessionId, settledCancellation);
      invalidateContextReportForTurnEnd(sessionId);
      return true;
    }

    const creditsExhaustedError = parseAcpCreditsExhaustedError(error);
    if (creditsExhaustedError) {
      if (!acpChatSessionActions.isCurrentPromptAttempt(sessionId, promptAttemptId)) {
        return false;
      }

      acpChatSessionActions.appendLocalTranscriptMessage(
        sessionId,
        createAcpCreditsExhaustedMessage(creditsExhaustedError)
      );
      if (acpChatSessionActions.finishPromptAttemptIfCurrent(sessionId, promptAttemptId)) {
        void options.onFinish({ status: 'failed' });
        invalidateContextReportForTurnEnd(sessionId);
      }
      return true;
    }

    const message = formatAcpError(error);
    if (acpChatSessionActions.finishPromptAttemptIfCurrent(sessionId, promptAttemptId)) {
      void options.onFinish({ status: 'failed', message });
      invalidateContextReportForTurnEnd(sessionId);
    }
    return !isAcpPromptRejectedError(error);
  }
  } finally {
    pendingPromptDispatches.delete(sessionId);
    releaseReplayWaitHandle(sessionId, replayWait);
    clearPendingPrompt();
    if (!attemptStarted && !acpChatSessionStore.getSnapshot(sessionId)?.activePromptAttemptId) {
      acpChatSessionActions.setChatState(sessionId, ChatState.Idle);
    }
  }
}

function cancelSnapshotPendingRequests(sessionId: string): void {
  const permissionIds = pendingAcpPermissionRequestIds(sessionId);
  const elicitationIds = pendingAcpElicitationRequestIds(sessionId);
  cancelAcpPermissionRequests(sessionId, permissionIds);
  cancelAcpElicitationRequests(sessionId, elicitationIds);
}

function beginCancellation(
  sessionId: string,
  requestId: string,
  started: AcpChatSessionSnapshot | undefined
): void {
  if (!started?.promptCancellation) {
    return;
  }
  cancelSnapshotPendingRequests(sessionId);
  sendPromptCancelRequest(sessionId, requestId, started.promptCancellation.runId);
}

function retryStop(sessionId: string): void {
  const requestId = uuidv7();
  beginCancellation(
    sessionId,
    requestId,
    acpChatSessionActions.retryPromptCancellation(sessionId, requestId)
  );
}

function stop(sessionId: string): void {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  // A prompt still waiting for the transcript replay has no server request yet; abort the
  // wait so a deferred submit does not fire after the user pressed Stop.
  cancelReplayWaits(sessionId);
  if (snapshot?.promptCancellation) {
    retryStop(sessionId);
    return;
  }
  const storedPromptAttemptId = snapshot?.activePromptAttemptId;
  const requestId = uuidv7();

  if (storedPromptAttemptId != null) {
    const started = acpChatSessionActions.startPromptCancellation(
      sessionId,
      storedPromptAttemptId,
      requestId
    );
    beginCancellation(sessionId, requestId, started);
    return;
  }

  // A tracked steer has no local prompt request; cancel its external run under
  // the same barrier and let run status updates settle it.
  if (snapshot?.activeRunId) {
    beginCancellation(
      sessionId,
      requestId,
      acpChatSessionActions.startActiveRunCancellation(sessionId, snapshot.activeRunId, requestId)
    );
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
): Promise<boolean> {
  assertNoPendingPromptCancellation(sessionId);

  const currentSnapshot = options.getCurrentSnapshot();
  const storedSnapshot = acpChatSessionStore.getSnapshot(sessionId);
  const activePromptAttemptId = storedSnapshot?.activePromptAttemptId;
  const currentMessages = currentSnapshot?.messages ?? [];
  const message = currentMessages.find((m) => m.id === messageId);

  if (currentSnapshot?.replaying || storedSnapshot?.replaying) {
    throw new Error('Cannot update message while the transcript is replaying');
  }
  if (currentSnapshot?.windowed || storedSnapshot?.windowed) {
    throw new Error('Load the latest messages before editing this message');
  }

  if (!message) {
    throw new Error(`Message with id ${messageId} not found in current messages`);
  }

  if (editType === 'fork') {
    await forkSessionWithEditedMessage(sessionId, message, newContent, retainedImages);
    return true;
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
    throw new Error('Cannot update message while prompt is active');
  }

  if (pendingToolPermissionPromptAttemptId != null) {
    const requestId = uuidv7();
    const cancellation = acpChatSessionActions.startPromptCancellation(
      sessionId,
      pendingToolPermissionPromptAttemptId,
      requestId
    );
    if (!cancellation?.promptCancellation) {
      throw new Error('Cannot update message while prompt is active');
    }

    const outcome = waitForPromptCancellationOutcome(
      sessionId,
      pendingToolPermissionPromptAttemptId
    );
    cancelSnapshotPendingRequests(sessionId);
    sendPromptCancelRequest(sessionId, requestId, cancellation.promptCancellation.runId);
    const cancellationOutcome = await outcome;
    clearCancelRequestTimer(sessionId);
    if (cancellationOutcome === 'stalled') {
      throw new Error('Cannot update message because the active prompt could not be cancelled');
    }
  }

  const updatedUserMessage = createUserMessage(newContent, retainedImages);
  const truncatedMessages = currentMessages.filter((m) => m.created < message.created);
  const messagesForUI = [...truncatedMessages, updatedUserMessage];
  acpChatSessionActions.setChatState(sessionId, ChatState.Thinking);
  acpChatSessionActions.setMessages(sessionId, messagesForUI);

  let truncated = false;
  try {
    const sent = await submitMessage(sessionId, updatedUserMessage, {
      ...options,
      preserveOptimisticMessage: true,
      preparePromptDispatch: async () => {
        await acpTruncateSessionConversation(sessionId, message.created);
        truncated = true;
        acpChatSessionActions.setMessages(sessionId, messagesForUI);
      },
      syncPromptTranscript: () => acpChatSessionActions.setMessages(sessionId, messagesForUI),
    });
    if (!sent) {
      acpChatSessionActions.setMessages(sessionId, truncated ? truncatedMessages : currentMessages);
      acpChatSessionActions.setChatState(sessionId, ChatState.Idle);
    }
    return sent;
  } catch (error) {
    acpChatSessionActions.setMessages(sessionId, truncated ? truncatedMessages : currentMessages);
    acpChatSessionActions.setChatState(sessionId, ChatState.Idle);
    throw error;
  }
}

export const acpChatSessionController: AcpChatSessionController = {
  createSession,
  loadSession,
  restoreSession,
  loadEarlierMessages,
  loadMessageAround,
  loadLatest,
  submitMessage,
  stop,
  retryStop,
  updateMessage,
};
