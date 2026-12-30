export type TurnPhase = 'idle' | 'submitting' | 'streaming' | 'cancelling' | 'error';
export type CancellationPhase = 'cancelling' | 'cancelStalled';

export interface QueuedTurnMessage {
  id: string;
  content: string;
  timestamp: number;
  images?: readonly unknown[];
}

export interface TurnDraftSnapshot {
  text: string;
  images?: readonly unknown[];
}

export interface TurnCancellation {
  requestId: string;
  attemptId: string | null;
  runId: string | null;
  submissionId: string | null;
  phase: CancellationPhase;
  cancelInFlight: boolean;
  promptSettled: boolean;
}

export interface DraftRestore {
  submissionId: string;
  revision: number;
  draft: TurnDraftSnapshot;
}

export interface TurnRefusal {
  submissionId: string;
  reason: string;
}

export interface InFlightSubmission {
  submissionId: string;
  revision: number;
  draft: TurnDraftSnapshot;
}

export interface TurnState {
  phase: TurnPhase;
  attemptId: string | null;
  runId: string | null;
  cancellation: TurnCancellation | null;
  needsUserInput: boolean;
  error: string | null;
  queued: readonly QueuedTurnMessage[];
  queuePaused: boolean;
  sendingQueueMessage: QueuedTurnMessage | null;
  sendAfterStopId: string | null;
  requeuedIds: readonly string[];
  fromSubmissionId: string | null;
  inFlightSubmission: InFlightSubmission | null;
  draftRestore: DraftRestore | null;
  lastRefusal: TurnRefusal | null;
}

export type TurnEvent =
  | { type: 'submitRequested'; submissionId: string; revision: number; draft: TurnDraftSnapshot }
  | { type: 'submitAccepted'; submissionId: string; attemptId: string }
  | { type: 'submitRejected'; submissionId: string; reason: string; fatal?: boolean }
  | { type: 'runStarted'; runId: string }
  | { type: 'needsInput'; needed: boolean }
  | { type: 'streamFinished'; attemptId?: string | null }
  | { type: 'cancelRequested'; requestId: string; attemptId?: string | null; runId?: string | null }
  | { type: 'cancelRetry'; requestId: string }
  | { type: 'cancelAcknowledged'; requestId: string }
  | { type: 'cancelRequestFailed'; requestId: string }
  | { type: 'cancelTimedOut'; requestId: string }
  | { type: 'promptSettled'; attemptId: string }
  | { type: 'runEnded'; runId: string }
  | { type: 'authoritativeNoActiveRun' }
  | { type: 'cancelRejectedByLoad' }
  | { type: 'error'; message: string }
  | { type: 'errorDismissed' }
  | { type: 'queueAdd'; message: QueuedTurnMessage }
  | { type: 'queueRemove'; id: string }
  | { type: 'queueReorder'; ids: readonly string[] }
  | { type: 'queuePause'; paused: boolean }
  | { type: 'queueDrain'; id: string }
  | { type: 'queueSendAccepted'; id: string }
  | { type: 'queueSendRefused'; id: string }
  | { type: 'queueSendFailed'; id: string }
  | { type: 'queueRequeueCleared' }
  | { type: 'sendAfterStopRequested'; id: string }
  | { type: 'draftRestoreHandled'; submissionId: string }
  | { type: 'resetSession' };

export function createInitialTurnState(): TurnState {
  return {
    phase: 'idle',
    attemptId: null,
    runId: null,
    cancellation: null,
    needsUserInput: false,
    error: null,
    queued: [],
    queuePaused: false,
    sendingQueueMessage: null,
    sendAfterStopId: null,
    requeuedIds: [],
    fromSubmissionId: null,
    inFlightSubmission: null,
    draftRestore: null,
    lastRefusal: null,
  };
}

function withoutRequeuedId(ids: readonly string[], id: string): readonly string[] {
  return ids.includes(id) ? ids.filter((item) => item !== id) : ids;
}

function finishCancellation(state: TurnState): TurnState {
  return {
    ...state,
    phase: 'idle',
    attemptId: null,
    runId: null,
    cancellation: null,
    needsUserInput: false,
    error: null,
    fromSubmissionId: null,
    inFlightSubmission: null,
  };
}

function finishStreaming(state: TurnState): TurnState {
  return {
    ...state,
    phase: 'idle',
    attemptId: null,
    runId: null,
    needsUserInput: false,
    error: null,
    fromSubmissionId: null,
    inFlightSubmission: null,
    draftRestore: null,
  };
}

function isIdleForPrompt(state: TurnState): boolean {
  return (
    (state.phase === 'idle' || state.phase === 'error') &&
    state.cancellation === null &&
    state.sendingQueueMessage === null
  );
}

function settleCancellation(
  state: TurnState,
  cancellation: TurnCancellation
): TurnState {
  return cancellation.promptSettled && !cancellation.cancelInFlight
    ? finishCancellation({ ...state, cancellation })
    : { ...state, cancellation };
}

export function turnStateReducer(state: TurnState, event: TurnEvent): TurnState {
  switch (event.type) {
    case 'submitRequested':
      if (!isIdleForPrompt(state)) {
        return { ...state, lastRefusal: { submissionId: event.submissionId, reason: 'busy' } };
      }
      return {
        ...state,
        phase: 'submitting',
        attemptId: null,
        runId: null,
        needsUserInput: false,
        error: null,
        fromSubmissionId: event.submissionId,
        inFlightSubmission: {
          submissionId: event.submissionId,
          revision: event.revision,
          draft: event.draft,
        },
        draftRestore: null,
        lastRefusal: null,
      };

    case 'submitAccepted': {
      if (state.fromSubmissionId !== event.submissionId || !state.inFlightSubmission) {
        return state;
      }
      if (state.phase === 'submitting') {
        return {
          ...state,
          phase: 'streaming',
          attemptId: event.attemptId,
          runId: null,
          error: null,
          fromSubmissionId: null,
          inFlightSubmission: null,
          draftRestore: null,
        };
      }
      if (state.phase === 'cancelling' && state.cancellation?.submissionId === event.submissionId) {
        const cancellation = state.cancellation;
        const requiresFreshRequest = !cancellation.cancelInFlight;
        return {
          ...state,
          fromSubmissionId: null,
          inFlightSubmission: null,
          cancellation: {
            ...cancellation,
            attemptId: cancellation.attemptId ?? event.attemptId,
            submissionId: null,
            phase: requiresFreshRequest ? 'cancelStalled' : cancellation.phase,
          },
        };
      }
      return state;
    }

    case 'submitRejected': {
      const submission = state.inFlightSubmission;
      if (
        state.fromSubmissionId !== event.submissionId ||
        !submission ||
        submission.submissionId !== event.submissionId
      ) {
        return state;
      }
      if (state.phase === 'cancelling' && state.cancellation?.submissionId === event.submissionId) {
        const base: TurnState = {
          ...state,
          fromSubmissionId: null,
          inFlightSubmission: null,
          draftRestore: {
            submissionId: submission.submissionId,
            revision: submission.revision,
            draft: submission.draft,
          },
          lastRefusal: { submissionId: event.submissionId, reason: event.reason },
        };
        return settleCancellation(base, { ...state.cancellation, promptSettled: true });
      }
      if (state.phase !== 'submitting') {
        return state;
      }
      const base: TurnState = {
        ...state,
        phase: event.fatal ? 'error' : 'idle',
        attemptId: null,
        runId: null,
        needsUserInput: false,
        error: event.fatal ? event.reason : null,
        fromSubmissionId: null,
        inFlightSubmission: null,
        draftRestore: {
          submissionId: submission.submissionId,
          revision: submission.revision,
          draft: submission.draft,
        },
        lastRefusal: { submissionId: event.submissionId, reason: event.reason },
      };
      return base;
    }

    case 'runStarted':
      return state.phase === 'streaming' ? { ...state, runId: event.runId, error: null } : state;

    case 'needsInput':
      return state.phase === 'streaming' ? { ...state, needsUserInput: event.needed } : state;

    case 'streamFinished':
      if (state.phase !== 'streaming') return state;
      if (state.attemptId !== null && state.attemptId !== event.attemptId) return state;
      return finishStreaming(state);

    case 'cancelRequested': {
      if ((state.phase !== 'streaming' && state.phase !== 'submitting') || state.cancellation) {
        return state;
      }
      if (state.attemptId !== null && event.attemptId === null) return state;
      if (event.attemptId != null && event.attemptId !== state.attemptId) return state;
      if (event.runId != null && event.runId !== state.runId) return state;
      const attemptId = event.attemptId !== undefined ? event.attemptId : state.attemptId;
      const runId = event.runId ?? state.runId;
      const submissionId = state.phase === 'submitting' ? state.fromSubmissionId : null;
      if (attemptId === null && runId === null && submissionId === null) return state;
      const cancellation: TurnCancellation = {
        requestId: event.requestId,
        attemptId,
        runId,
        submissionId,
        phase: 'cancelling',
        cancelInFlight: true,
        promptSettled: false,
      };
      return {
        ...state,
        phase: 'cancelling',
        attemptId: null,
        runId: attemptId === null ? runId : null,
        cancellation,
        needsUserInput: false,
        error: null,
      };
    }

    case 'cancelRetry': {
      const cancellation = state.cancellation;
      if (state.phase !== 'cancelling' || !cancellation) return state;
      return {
        ...state,
        cancellation: {
          ...cancellation,
          requestId: event.requestId,
          phase: 'cancelling',
          cancelInFlight: true,
        },
      };
    }

    case 'cancelAcknowledged': {
      const cancellation = state.cancellation;
      if (
        state.phase !== 'cancelling' ||
        !cancellation ||
        cancellation.requestId !== event.requestId
      ) {
        return state;
      }
      return settleCancellation(state, { ...cancellation, cancelInFlight: false });
    }

    case 'cancelRequestFailed': {
      const cancellation = state.cancellation;
      if (
        state.phase !== 'cancelling' ||
        !cancellation ||
        cancellation.requestId !== event.requestId
      ) {
        return state;
      }
      return settleCancellation(state, {
        ...cancellation,
        cancelInFlight: false,
        phase: cancellation.promptSettled ? cancellation.phase : 'cancelStalled',
      });
    }

    case 'cancelTimedOut': {
      const cancellation = state.cancellation;
      if (
        state.phase !== 'cancelling' ||
        !cancellation ||
        cancellation.requestId !== event.requestId
      ) {
        return state;
      }
      return settleCancellation(state, {
        ...cancellation,
        cancelInFlight: false,
        phase: 'cancelStalled',
      });
    }

    case 'promptSettled': {
      const cancellation = state.cancellation;
      if (state.phase !== 'cancelling' || !cancellation) return state;
      if (cancellation.attemptId === null || cancellation.attemptId !== event.attemptId) {
        return state;
      }
      return settleCancellation(state, { ...cancellation, promptSettled: true });
    }

    case 'runEnded': {
      const cancellation = state.cancellation;
      if (
        state.phase === 'cancelling' &&
        cancellation &&
        cancellation.attemptId === null &&
        cancellation.submissionId === null &&
        cancellation.runId !== null &&
        cancellation.runId === event.runId
      ) {
        return settleCancellation(state, { ...cancellation, promptSettled: true });
      }
      if (state.phase === 'streaming' && state.runId === event.runId) {
        return finishStreaming(state);
      }
      return state;
    }

    case 'authoritativeNoActiveRun': {
      const cancellation = state.cancellation;
      if (state.phase !== 'cancelling' || !cancellation) return state;
      const allowed =
        (cancellation.attemptId === null && cancellation.submissionId === null) ||
        cancellation.promptSettled ||
        (cancellation.phase === 'cancelStalled' && !cancellation.cancelInFlight);
      if (!allowed) return state;
      const pending = state.inFlightSubmission;
      return finishCancellation(
        pending && cancellation.submissionId !== null
          ? {
              ...state,
              draftRestore: {
                submissionId: pending.submissionId,
                revision: pending.revision,
                draft: pending.draft,
              },
            }
          : state
      );
    }

    case 'cancelRejectedByLoad':
      return state;

    case 'error':
      if (
        (state.phase !== 'idle' && state.phase !== 'error') ||
        state.sendingQueueMessage !== null
      ) {
        return state;
      }
      return { ...state, phase: 'error', error: event.message };

    case 'errorDismissed':
      return state.phase === 'error' ? { ...state, phase: 'idle', error: null } : state;

    case 'queueAdd': {
      if (
        state.queued.some((message) => message.id === event.message.id) ||
        state.sendingQueueMessage?.id === event.message.id
      ) {
        return state;
      }
      const wasEmpty = state.queued.length === 0;
      return {
        ...state,
        queued: [...state.queued, event.message],
        queuePaused: wasEmpty ? false : state.queuePaused,
      };
    }

    case 'queueRemove': {
      if (!state.queued.some((message) => message.id === event.id)) return state;
      const queued = state.queued.filter((message) => message.id !== event.id);
      return {
        ...state,
        queued,
        queuePaused: queued.length === 0 ? false : state.queuePaused,
        sendAfterStopId: state.sendAfterStopId === event.id ? null : state.sendAfterStopId,
        requeuedIds: withoutRequeuedId(state.requeuedIds, event.id),
      };
    }

    case 'queueReorder': {
      if (event.ids.length !== state.queued.length) return state;
      const byId = new Map(state.queued.map((message) => [message.id, message]));
      const queued: QueuedTurnMessage[] = [];
      for (const id of event.ids) {
        const message = byId.get(id);
        if (!message || queued.includes(message)) return state;
        queued.push(message);
      }
      return { ...state, queued };
    }

    case 'queuePause':
      if (event.paused) {
        return state.queuePaused ? state : { ...state, queuePaused: true };
      }
      if (!state.queuePaused && state.requeuedIds.length === 0) return state;
      return { ...state, queuePaused: false, requeuedIds: [] };

    case 'queueDrain': {
      const candidate = getQueueDrainCandidate(state);
      if (!candidate || candidate.id !== event.id) return state;
      const queued = state.queued.filter((message) => message.id !== event.id);
      const isSendAfterStop = state.sendAfterStopId === event.id;
      return {
        ...state,
        phase: state.phase === 'error' ? 'idle' : state.phase,
        error: null,
        queued,
        sendingQueueMessage: candidate,
        requeuedIds: withoutRequeuedId(state.requeuedIds, event.id),
        queuePaused: queued.length === 0 ? false : isSendAfterStop ? true : state.queuePaused,
      };
    }

    case 'queueSendAccepted': {
      if (state.sendingQueueMessage?.id !== event.id) return state;
      return {
        ...state,
        sendingQueueMessage: null,
        sendAfterStopId: state.sendAfterStopId === event.id ? null : state.sendAfterStopId,
      };
    }

    case 'queueSendRefused':
    case 'queueSendFailed': {
      const message = state.sendingQueueMessage;
      if (!message || message.id !== event.id) return state;
      return {
        ...state,
        queued: [message, ...state.queued.filter((item) => item.id !== message.id)],
        sendingQueueMessage: null,
        requeuedIds: state.requeuedIds.includes(message.id)
          ? state.requeuedIds
          : [...state.requeuedIds, message.id],
        sendAfterStopId: state.sendAfterStopId === message.id ? null : state.sendAfterStopId,
      };
    }

    case 'queueRequeueCleared':
      return state.requeuedIds.length === 0 ? state : { ...state, requeuedIds: [] };

    case 'sendAfterStopRequested':
      if (
        state.sendAfterStopId === event.id ||
        !state.queued.some((message) => message.id === event.id)
      ) {
        return state;
      }
      return {
        ...state,
        sendAfterStopId: event.id,
        queuePaused: true,
        requeuedIds: withoutRequeuedId(state.requeuedIds, event.id),
      };

    case 'draftRestoreHandled':
      return state.draftRestore?.submissionId === event.submissionId
        ? { ...state, draftRestore: null }
        : state;

    case 'resetSession':
      return createInitialTurnState();

    default: {
      const exhaustive: never = event;
      return exhaustive;
    }
  }
}

export function isSubmissionBusy(state: TurnState): boolean {
  return (
    state.phase === 'submitting' ||
    state.phase === 'streaming' ||
    state.phase === 'cancelling' ||
    state.sendingQueueMessage !== null ||
    state.needsUserInput
  );
}

export function canAcceptPrompt(state: TurnState): boolean {
  return (
    (state.phase === 'idle' || state.phase === 'error') &&
    state.cancellation === null &&
    state.sendingQueueMessage === null
  );
}

export function isPromptCancellationPending(state: TurnState): boolean {
  return state.cancellation !== null;
}

export function isPromptCancellationStalled(state: TurnState): boolean {
  return state.cancellation?.phase === 'cancelStalled';
}

export function isQueueProcessingBlocked(state: TurnState): boolean {
  return state.phase === 'cancelling' || state.cancellation !== null;
}

export function getQueueDrainCandidate(state: TurnState): QueuedTurnMessage | null {
  if (
    (state.phase !== 'idle' && state.phase !== 'error') ||
    state.cancellation !== null ||
    state.needsUserInput ||
    state.sendingQueueMessage !== null ||
    state.queued.length === 0
  ) {
    return null;
  }
  const sendAfterStopId =
    state.sendAfterStopId !== null &&
    state.queued.some((message) => message.id === state.sendAfterStopId)
      ? state.sendAfterStopId
      : null;
  const targetId = sendAfterStopId ?? state.queued[0].id;
  const isSendAfterStop = sendAfterStopId === targetId;
  if (!isSendAfterStop && state.requeuedIds.includes(targetId)) return null;
  if (state.queuePaused && !isSendAfterStop) return null;
  return state.queued.find((message) => message.id === targetId) ?? null;
}
