import { describe, expect, it } from 'vitest';
import {
  canAcceptPrompt,
  createInitialTurnState,
  getQueueDrainCandidate,
  isPromptCancellationStalled,
  isQueueProcessingBlocked,
  isSubmissionBusy,
  turnStateReducer,
  type QueuedTurnMessage,
  type TurnEvent,
  type TurnState,
} from '../turnState';

const reduce = (state: TurnState, ...events: TurnEvent[]) =>
  events.reduce(turnStateReducer, state);

const queued = (id: string): QueuedTurnMessage => ({
  id,
  content: `content-${id}`,
  timestamp: 1,
});

const submitting = (): TurnState =>
  reduce(createInitialTurnState(), {
    type: 'submitRequested',
    submissionId: 'sub-1',
    revision: 3,
    draft: { text: 'hello' },
  });

const streaming = (): TurnState =>
  reduce(submitting(), { type: 'submitAccepted', submissionId: 'sub-1', attemptId: 'attempt-1' });

const running = (): TurnState => reduce(streaming(), { type: 'runStarted', runId: 'run-1' });

const localCancelling = (requestId = 'request-1'): TurnState =>
  reduce(running(), {
    type: 'cancelRequested',
    requestId,
    attemptId: 'attempt-1',
    runId: 'run-1',
  });

const trackedCancelling = (requestId = 'request-1'): TurnState =>
  reduce({ ...running(), attemptId: null }, {
    type: 'cancelRequested',
    requestId,
    runId: 'run-1',
  });

describe('turnState submit lifecycle', () => {
  it('transitions idle -> submitting -> streaming -> idle', () => {
    const pending = submitting();
    expect(pending.phase).toBe('submitting');
    expect(pending.inFlightSubmission?.draft).toEqual({ text: 'hello' });
    expect(isSubmissionBusy(pending)).toBe(true);

    const accepted = reduce(pending, {
      type: 'submitAccepted',
      submissionId: 'sub-1',
      attemptId: 'attempt-1',
    });
    expect(accepted).toMatchObject({
      phase: 'streaming',
      attemptId: 'attempt-1',
      runId: null,
      inFlightSubmission: null,
    });

    const active = reduce(accepted, { type: 'runStarted', runId: 'run-1' }, { type: 'needsInput', needed: true });
    expect(active).toMatchObject({ runId: 'run-1', needsUserInput: true });
    expect(isSubmissionBusy(reduce(active, { type: 'needsInput', needed: false }))).toBe(true);

    expect(reduce(active, { type: 'streamFinished', attemptId: 'attempt-stale' })).toBe(active);
    const finished = reduce(active, { type: 'streamFinished', attemptId: 'attempt-1' });
    expect(finished).toMatchObject({
      phase: 'idle',
      attemptId: null,
      runId: null,
      needsUserInput: false,
    });
    expect(isSubmissionBusy(finished)).toBe(false);
  });

  it('restores the rejected draft exactly once and records a fatal error', () => {
    const refused = reduce(submitting(), {
      type: 'submitRejected',
      submissionId: 'sub-1',
      reason: 'busy',
    });
    expect(refused).toMatchObject({
      phase: 'idle',
      draftRestore: { submissionId: 'sub-1', revision: 3, draft: { text: 'hello' } },
      lastRefusal: { submissionId: 'sub-1', reason: 'busy' },
    });
    expect(
      reduce(refused, { type: 'draftRestoreHandled', submissionId: 'sub-1' }).draftRestore
    ).toBeNull();
    expect(
      reduce(refused, { type: 'draftRestoreHandled', submissionId: 'sub-2' }).draftRestore
    ).not.toBeNull();

    const failed = reduce(submitting(), {
      type: 'submitRejected',
      submissionId: 'sub-1',
      reason: 'network',
      fatal: true,
    });
    expect(failed).toMatchObject({ phase: 'error', error: 'network', draftRestore: { submissionId: 'sub-1' } });
    expect(reduce(failed, { type: 'errorDismissed' })).toMatchObject({ phase: 'idle', error: null });
    expect(reduce(failed, { type: 'draftRestoreHandled', submissionId: 'sub-1' })).toMatchObject({
      phase: 'error',
      draftRestore: null,
    });
  });

  it('ignores stale acceptance and clears previous error on a new submit', () => {
    expect(
      reduce(submitting(), { type: 'submitAccepted', submissionId: 'sub-stale', attemptId: 'a' })
    ).toEqual(submitting());
    expect(
      reduce(streaming(), { type: 'submitRejected', submissionId: 'sub-1', reason: 'late' })
    ).toEqual(streaming());

    const errored = reduce(createInitialTurnState(), { type: 'error', message: 'boom' });
    expect(errored).toMatchObject({ phase: 'error', error: 'boom' });
    expect(canAcceptPrompt(errored)).toBe(true);
    expect(
      reduce(errored, {
        type: 'submitRequested',
        submissionId: 'sub-2',
        revision: 1,
        draft: { text: 'retry' },
      })
    ).toMatchObject({ phase: 'submitting', error: null, lastRefusal: null });
  });

  it('records a busy refusal for a direct submit while streaming', () => {
    const state = running();
    const next = reduce(state, {
      type: 'submitRequested',
      submissionId: 'sub-2',
      revision: 1,
      draft: { text: 'queued separately by adapter' },
    });
    expect(next.phase).toBe('streaming');
    expect(next.attemptId).toBe('attempt-1');
    expect(next.runId).toBe('run-1');
    expect(next.queued).toEqual([]);
    expect(next.lastRefusal).toEqual({ submissionId: 'sub-2', reason: 'busy' });
  });

  it('ignores errors during submitting and streaming', () => {
    const pending = submitting();
    expect(reduce(pending, { type: 'error', message: 'submit failed' })).toBe(pending);
    const active = running();
    expect(reduce(active, { type: 'error', message: 'stream failed' })).toBe(active);
  });
});

describe('turnState cancellation', () => {
  it('tracks a local attempt cancellation fail-closed until prompt settles and cancel ends', () => {
    const cancelling = localCancelling();
    expect(cancelling).toMatchObject({
      phase: 'cancelling',
      attemptId: null,
      runId: null,
      cancellation: {
        requestId: 'request-1',
        attemptId: 'attempt-1',
        runId: 'run-1',
        phase: 'cancelling',
        cancelInFlight: true,
        promptSettled: false,
      },
    });
    expect(isQueueProcessingBlocked(cancelling)).toBe(true);
    expect(isPromptCancellationStalled(cancelling)).toBe(false);

    const acked = reduce(cancelling, { type: 'cancelAcknowledged', requestId: 'request-1' });
    expect(acked.cancellation).toMatchObject({ cancelInFlight: false, phase: 'cancelling' });

    const settled = reduce(acked, { type: 'promptSettled', attemptId: 'attempt-1' });
    expect(settled).toMatchObject({
      phase: 'idle',
      attemptId: null,
      runId: null,
      cancellation: null,
    });

    const settledFirst = reduce(cancelling, { type: 'promptSettled', attemptId: 'attempt-1' });
    expect(settledFirst.cancellation).toMatchObject({
      promptSettled: true,
      cancelInFlight: true,
    });
    expect(settledFirst.phase).toBe('cancelling');
    expect(
      reduce(settledFirst, { type: 'cancelAcknowledged', requestId: 'request-1' }).cancellation
    ).toBeNull();
  });

  it('uses the active prompt attempt when cancelRequested omits attemptId', () => {
    const cancelling = reduce(streaming(), { type: 'cancelRequested', requestId: 'request-1' });
    expect(cancelling).toMatchObject({
      phase: 'cancelling',
      attemptId: null,
      runId: null,
      cancellation: { attemptId: 'attempt-1', runId: null },
    });
    const settled = reduce(cancelling, { type: 'promptSettled', attemptId: 'attempt-1' });
    expect(settled.cancellation).toMatchObject({ promptSettled: true, cancelInFlight: true });
    expect(reduce(settled, { type: 'cancelAcknowledged', requestId: 'request-1' }).phase).toBe(
      'idle'
    );
  });

  it('cancels a pending submission and settles on accept or reject', () => {
    const cancelling = reduce(submitting(), { type: 'cancelRequested', requestId: 'request-1' });
    expect(cancelling.cancellation).toMatchObject({ attemptId: null, submissionId: 'sub-1', cancelInFlight: true });
    expect(reduce(cancelling, { type: 'authoritativeNoActiveRun' })).toBe(cancelling);
    const accepted = reduce(cancelling, { type: 'submitAccepted', submissionId: 'sub-1', attemptId: 'attempt-1' });
    expect(accepted.cancellation).toMatchObject({ attemptId: 'attempt-1' });
    const acked = reduce(accepted, { type: 'cancelAcknowledged', requestId: 'request-1' });
    expect(acked.cancellation).toMatchObject({ cancelInFlight: false });
    const settled = reduce(acked, { type: 'promptSettled', attemptId: 'attempt-1' });
    expect(settled).toMatchObject({ phase: 'idle', cancellation: null });
    const rejected = reduce(cancelling, {
      type: 'submitRejected',
      submissionId: 'sub-1',
      reason: 'x',
      fatal: true,
    });
    expect(rejected.cancellation).toMatchObject({ promptSettled: true, cancelInFlight: true });
    expect(rejected.draftRestore).toMatchObject({ submissionId: 'sub-1' });
    const rejectSettled = reduce(rejected, { type: 'cancelAcknowledged', requestId: 'request-1' });
    expect(rejectSettled).toMatchObject({
      phase: 'idle',
      cancellation: null,
      error: null,
      draftRestore: { submissionId: 'sub-1' },
    });
  });

  it('ignores promptSettled for a pending submission cancellation until an attempt is adopted', () => {
    const cancelling = reduce(submitting(), { type: 'cancelRequested', requestId: 'request-1' });
    expect(reduce(cancelling, { type: 'promptSettled', attemptId: 'attempt-1' })).toBe(cancelling);
    const accepted = reduce(cancelling, {
      type: 'submitAccepted',
      submissionId: 'sub-1',
      attemptId: 'attempt-1',
    });
    expect(reduce(accepted, { type: 'promptSettled', attemptId: 'stale' })).toBe(accepted);
    const acked = reduce(accepted, { type: 'cancelAcknowledged', requestId: 'request-1' });
    expect(acked.cancellation).toMatchObject({ cancelInFlight: false });
    expect(reduce(acked, { type: 'promptSettled', attemptId: 'attempt-1' })).toMatchObject({
      phase: 'idle',
      cancellation: null,
    });
  });

  it('requires a fresh stop request when a pending-submission ack precedes submitAccepted', () => {
    const cancelling = reduce(submitting(), { type: 'cancelRequested', requestId: 'request-1' });
    const acked = reduce(cancelling, { type: 'cancelAcknowledged', requestId: 'request-1' });
    expect(acked.cancellation).toMatchObject({ cancelInFlight: false });
    const accepted = reduce(acked, {
      type: 'submitAccepted',
      submissionId: 'sub-1',
      attemptId: 'attempt-1',
    });
    expect(accepted.phase).toBe('cancelling');
    expect(accepted.cancellation).toMatchObject({
      attemptId: 'attempt-1',
      submissionId: null,
      phase: 'cancelStalled',
      cancelInFlight: false,
    });
    expect(isPromptCancellationStalled(accepted)).toBe(true);
    const retried = reduce(accepted, { type: 'cancelRetry', requestId: 'request-2' });
    expect(retried.cancellation).toMatchObject({
      requestId: 'request-2',
      phase: 'cancelling',
      cancelInFlight: true,
    });
    const retriedAck = reduce(retried, { type: 'cancelAcknowledged', requestId: 'request-2' });
    expect(reduce(retriedAck, { type: 'promptSettled', attemptId: 'attempt-1' })).toMatchObject({
      phase: 'idle',
      cancellation: null,
    });
  });

  it('clears a stalled pending-submission cancellation on authoritative load and restores its draft', () => {
    const stalled = reduce(submitting(), { type: 'cancelRequested', requestId: 'request-1' }, { type: 'cancelTimedOut', requestId: 'request-1' });
    expect(reduce(stalled, { type: 'authoritativeNoActiveRun' })).toMatchObject({ phase: 'idle', cancellation: null, draftRestore: { submissionId: 'sub-1' } });
    const accepted = reduce(stalled, { type: 'submitAccepted', submissionId: 'sub-1', attemptId: 'attempt-1' });
    expect(accepted.cancellation).toMatchObject({ attemptId: 'attempt-1', submissionId: null });
    expect(reduce(accepted, { type: 'authoritativeNoActiveRun' })).toMatchObject({ phase: 'idle', cancellation: null });
  });

  it('stalls on timeout/failure, retries, and clears when prompt already settled', () => {
    const cancelling = localCancelling();
    const failed = reduce(cancelling, { type: 'cancelRequestFailed', requestId: 'request-1' });
    expect(failed.cancellation).toMatchObject({
      phase: 'cancelStalled',
      cancelInFlight: false,
    });
    expect(isPromptCancellationStalled(failed)).toBe(true);
    expect(failed.phase).toBe('cancelling');

    const retried = reduce(failed, { type: 'cancelRetry', requestId: 'request-2' });
    expect(retried.cancellation).toMatchObject({
      requestId: 'request-2',
      phase: 'cancelling',
      cancelInFlight: true,
    });
    expect(
      reduce(retried, { type: 'cancelAcknowledged', requestId: 'request-1' })
    ).toBe(retried);

    const timedOut = reduce(cancelling, { type: 'cancelTimedOut', requestId: 'request-1' });
    expect(timedOut.cancellation).toMatchObject({ phase: 'cancelStalled', cancelInFlight: false });
    expect(
      reduce(timedOut, { type: 'promptSettled', attemptId: 'attempt-1' })
    ).toMatchObject({ phase: 'idle', cancellation: null, attemptId: null, runId: null });

    const settledThenTimedOut = reduce(
      reduce(cancelling, { type: 'promptSettled', attemptId: 'attempt-1' }),
      { type: 'cancelTimedOut', requestId: 'request-1' }
    );
    expect(settledThenTimedOut).toMatchObject({ phase: 'idle', cancellation: null });
  });

  it('clears a tracked-run cancellation on run end or authoritative load', () => {
    const cancelling = trackedCancelling();
    expect(cancelling).toMatchObject({ phase: 'cancelling', attemptId: null, runId: 'run-1', cancellation: { attemptId: null, runId: 'run-1' } });
    expect(reduce(cancelling, { type: 'runEnded', runId: 'run-other' })).toBe(cancelling);

    const ended = reduce(cancelling, { type: 'runEnded', runId: 'run-1' });
    expect(ended).toMatchObject({
      phase: 'cancelling',
      cancellation: { promptSettled: true, cancelInFlight: true },
    });
    expect(
      reduce(ended, { type: 'cancelAcknowledged', requestId: 'request-1' }).phase
    ).toBe('idle');

    expect(reduce(cancelling, { type: 'authoritativeNoActiveRun' })).toMatchObject({
      phase: 'idle',
      cancellation: null,
      runId: null,
    });
  });

  it('does not settle a local prompt cancellation on run end', () => {
    const acked = reduce(localCancelling(), {
      type: 'cancelAcknowledged',
      requestId: 'request-1',
    });
    expect(acked.cancellation).toMatchObject({ attemptId: 'attempt-1', cancelInFlight: false });
    expect(reduce(acked, { type: 'runEnded', runId: 'run-1' })).toBe(acked);
    expect(reduce(acked, { type: 'promptSettled', attemptId: 'attempt-1' }).phase).toBe('idle');
  });

  it('rejects stale cancellation ids and ID-less stream completion while an attempt is active', () => {
    const active = running();
    expect(
      reduce(active, { type: 'cancelRequested', requestId: 'request-stale', attemptId: 'attempt-old' })
    ).toBe(active);
    expect(
      reduce(active, { type: 'cancelRequested', requestId: 'request-stale', runId: 'run-other' })
    ).toBe(active);
    expect(reduce(active, { type: 'streamFinished' })).toBe(active);
    expect(reduce(active, { type: 'streamFinished', attemptId: null })).toBe(active);
    const cancelled = reduce(active, {
      type: 'cancelRequested',
      requestId: 'request-1',
      attemptId: 'attempt-1',
      runId: 'run-1',
    });
    expect(cancelled).toMatchObject({
      phase: 'cancelling',
      cancellation: { attemptId: 'attempt-1', runId: 'run-1' },
    });
  });

  it('rejects explicit null attemptId while a local attempt is active', () => {
    const active = running();
    expect(
      reduce(active, {
        type: 'cancelRequested',
        requestId: 'request-1',
        attemptId: null,
        runId: 'run-1',
      })
    ).toBe(active);
    const noRun = streaming();
    expect(
      reduce(noRun, { type: 'cancelRequested', requestId: 'request-1', attemptId: null })
    ).toBe(noRun);
    expect(reduce(noRun, { type: 'cancelRequested', requestId: 'request-1' })).toMatchObject({
      phase: 'cancelling',
      cancellation: { attemptId: 'attempt-1', runId: null },
    });
  });

  it('rejects cancelRequested when there is no usable cancellation target', () => {
    const noTarget = { ...streaming(), attemptId: null, runId: null };
    expect(
      reduce(noTarget, { type: 'cancelRequested', requestId: 'request-1', attemptId: null })
    ).toBe(noTarget);
    const orphanSubmission = { ...submitting(), fromSubmissionId: null, inFlightSubmission: null };
    expect(reduce(orphanSubmission, { type: 'cancelRequested', requestId: 'request-1' })).toBe(
      orphanSubmission
    );
  });

  it('keeps a pending-submission cancellation awaiting its submission outcome', () => {
    const rejectedRunId = reduce(submitting(), {
      type: 'cancelRequested',
      requestId: 'request-1',
      runId: 'run-1',
    });
    expect(rejectedRunId.phase).toBe('submitting');
    const cancelling = reduce(submitting(), { type: 'cancelRequested', requestId: 'request-1' });
    const pendingWithRun = {
      ...cancelling,
      runId: 'run-1',
      cancellation: { ...cancelling.cancellation!, runId: 'run-1' },
    };
    expect(reduce(pendingWithRun, { type: 'runEnded', runId: 'run-1' })).toBe(pendingWithRun);
  });

  it('guards in-flight local cancellations from reload but clears stalled local ones', () => {
    const cancelling = localCancelling();
    expect(reduce(cancelling, { type: 'authoritativeNoActiveRun' })).toBe(cancelling);
    expect(reduce(cancelling, { type: 'cancelRejectedByLoad' })).toBe(cancelling);

    const stalled = reduce(cancelling, { type: 'cancelTimedOut', requestId: 'request-1' });
    expect(reduce(stalled, { type: 'cancelRejectedByLoad' })).toBe(stalled);
    expect(reduce(stalled, { type: 'authoritativeNoActiveRun' })).toMatchObject({
      phase: 'idle',
      cancellation: null,
      attemptId: null,
      runId: null,
    });
  });

  it('ignores errors while cancelling and finishes streaming on run end', () => {
    const cancelling = localCancelling();
    expect(reduce(cancelling, { type: 'error', message: 'late error' })).toBe(cancelling);

    const active = running();
    expect(reduce(active, { type: 'runEnded', runId: 'run-other' })).toBe(active);
    expect(reduce(active, { type: 'runEnded', runId: 'run-1' })).toMatchObject({
      phase: 'idle',
      attemptId: null,
      runId: null,
    });
  });
});

describe('turnState queue and draft mechanics', () => {
  it('allows queue additions during streaming and cancelling without changing phase', () => {
    const busy = reduce(running(), { type: 'queueAdd', message: queued('m1') });
    expect(busy).toMatchObject({ phase: 'streaming', queued: [{ id: 'm1' }] });
    const cancelling = reduce(localCancelling(), { type: 'queueAdd', message: queued('m2') });
    expect(cancelling).toMatchObject({
      phase: 'cancelling',
      cancellation: { requestId: 'request-1' },
      queued: [{ id: 'm2' }],
    });
    expect(reduce(cancelling, { type: 'queueAdd', message: queued('m2') })).toBe(cancelling);

    const pausedOnly = reduce(createInitialTurnState(), { type: 'queuePause', paused: true });
    expect(reduce(pausedOnly, { type: 'queuePause', paused: true })).toBe(pausedOnly);
    const fresh = createInitialTurnState();
    expect(reduce(fresh, { type: 'queuePause', paused: false })).toBe(fresh);
    const paused = reduce(pausedOnly, { type: 'queueAdd', message: queued('m1') });
    expect(paused.queuePaused).toBe(false);
  });

  it('drains one message once, prioritizes send-after-stop, and requeues refusals at the front', () => {
    let state = reduce(
      createInitialTurnState(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'queueAdd', message: queued('m2') },
      { type: 'queuePause', paused: true }
    );
    expect(getQueueDrainCandidate(state)).toBeNull();
    expect(reduce(state, { type: 'queueDrain', id: 'm1' })).toBe(state);

    state = reduce(state, { type: 'sendAfterStopRequested', id: 'm2' });
    expect(state.queuePaused).toBe(true);
    expect(getQueueDrainCandidate(state)?.id).toBe('m2');
    const drained = reduce(state, { type: 'queueDrain', id: 'm2' });
    expect(drained.queued.map((message) => message.id)).toEqual(['m1']);
    expect(drained.sendingQueueMessage?.id).toBe('m2');
    expect(drained.queuePaused).toBe(true);

    const refused = reduce(drained, { type: 'queueSendRefused', id: 'm2' });
    expect(refused.queued.map((message) => message.id)).toEqual(['m2', 'm1']);
    expect(refused.requeuedIds).toEqual(['m2']);
    expect(refused.sendingQueueMessage).toBeNull();
    expect(refused.sendAfterStopId).toBeNull();
    expect(getQueueDrainCandidate(refused)).toBeNull();
    expect(reduce(refused, { type: 'queueSendRefused', id: 'm2' })).toBe(refused);

    const requeueCleared = reduce(refused, { type: 'queueRequeueCleared' });
    expect(getQueueDrainCandidate(requeueCleared)).toBeNull();
    const resumed = reduce(requeueCleared, { type: 'queuePause', paused: false });
    expect(getQueueDrainCandidate(resumed)?.id).toBe('m2');
    const accepted = reduce(reduce(resumed, { type: 'queueDrain', id: 'm2' }), {
      type: 'queueSendAccepted',
      id: 'm2',
    });
    expect(accepted.sendingQueueMessage).toBeNull();
    expect(accepted.sendAfterStopId).toBeNull();
    expect(getQueueDrainCandidate(accepted)?.id).toBe('m1');
  });

  it('ignores duplicate queue additions while the same message id is sending', () => {
    const ready = reduce(createInitialTurnState(), { type: 'queueAdd', message: queued('m1') });
    const sending = reduce(ready, { type: 'queueDrain', id: 'm1' });
    const duplicate = reduce(sending, { type: 'queueAdd', message: queued('m1') });
    expect(duplicate).toBe(sending);
    expect(duplicate.queued).toEqual([]);

    const accepted = reduce(duplicate, { type: 'queueSendAccepted', id: 'm1' });
    expect(accepted.sendingQueueMessage).toBeNull();
    expect(accepted.queued).toEqual([]);

    const refused = reduce(duplicate, { type: 'queueSendRefused', id: 'm1' });
    expect(refused.sendingQueueMessage).toBeNull();
    expect(refused.queued.map((message) => message.id)).toEqual(['m1']);
    expect(refused.requeuedIds).toEqual(['m1']);
  });

  it('keeps prompt acceptance busy while a drained queue message is sending', () => {
    const ready = reduce(createInitialTurnState(), { type: 'queueAdd', message: queued('m1') });
    const drained = reduce(ready, { type: 'queueDrain', id: 'm1' });
    expect(drained.phase).toBe('idle');
    expect(drained.sendingQueueMessage?.id).toBe('m1');
    expect(canAcceptPrompt(drained)).toBe(false);
    expect(isSubmissionBusy(drained)).toBe(true);
    const refused = reduce(drained, {
      type: 'submitRequested',
      submissionId: 'sub-2',
      revision: 1,
      draft: { text: 'other' },
    });
    expect(refused).toMatchObject({
      phase: 'idle',
      lastRefusal: { submissionId: 'sub-2', reason: 'busy' },
    });
    const accepted = reduce(drained, { type: 'queueSendAccepted', id: 'm1' });
    expect(canAcceptPrompt(accepted)).toBe(true);
    expect(isSubmissionBusy(accepted)).toBe(false);
  });

  it('removes, reorders, and clears send-after-stop state', () => {
    const base = reduce(
      createInitialTurnState(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'queueAdd', message: queued('m2') },
      { type: 'sendAfterStopRequested', id: 'm1' }
    );
    expect(base.queuePaused).toBe(true);
    expect(reduce(base, { type: 'queueReorder', ids: ['m2', 'm1'] }).queued.map((m) => m.id)).toEqual(['m2', 'm1']);
    expect(reduce(base, { type: 'queueReorder', ids: ['m2'] })).toBe(base);
    expect(reduce(base, { type: 'queueReorder', ids: ['m2', 'm2'] })).toBe(base);
    expect(reduce(base, { type: 'queueRemove', id: 'm2' }).queued.map((m) => m.id)).toEqual(['m1']);
    const removed = reduce(base, { type: 'queueRemove', id: 'm1' });
    expect(removed).toMatchObject({ queued: [{ id: 'm2' }], sendAfterStopId: null });
  });

  it('ignores stale send-after-stop ids and falls back to the queue head', () => {
    const base = reduce(
      createInitialTurnState(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'queueAdd', message: queued('m2') }
    );
    expect(reduce(base, { type: 'sendAfterStopRequested', id: 'missing' })).toBe(base);
    expect(getQueueDrainCandidate(base)?.id).toBe('m1');
    const stale = { ...base, sendAfterStopId: 'missing' };
    expect(getQueueDrainCandidate(stale)?.id).toBe('m1');
    expect(reduce(stale, { type: 'queueDrain', id: 'm1' }).sendingQueueMessage?.id).toBe('m1');
  });

  it('drains queued messages while in error phase and clears the error', () => {
    const errored = reduce(
      reduce(createInitialTurnState(), { type: 'queueAdd', message: queued('m1') }),
      { type: 'error', message: 'boom' }
    );
    expect(errored.phase).toBe('error');
    expect(canAcceptPrompt(errored)).toBe(true);
    expect(getQueueDrainCandidate(errored)?.id).toBe('m1');

    const added = reduce(errored, { type: 'queueAdd', message: queued('m2') });
    expect(added.queued.map((message) => message.id)).toEqual(['m1', 'm2']);
    expect(getQueueDrainCandidate(added)?.id).toBe('m1');

    const drained = reduce(errored, { type: 'queueDrain', id: 'm1' });
    expect(drained).toMatchObject({
      phase: 'idle',
      error: null,
      sendingQueueMessage: { id: 'm1' },
    });
    const ignoredError = reduce(drained, { type: 'error', message: 'late error' });
    expect(ignoredError).toBe(drained);
    const accepted = reduce(ignoredError, { type: 'queueSendAccepted', id: 'm1' });
    expect(accepted).toMatchObject({ phase: 'idle', error: null, sendingQueueMessage: null });
  });

  it('clears requeued suppression when the refused message is removed', () => {
    const refused = reduce(
      createInitialTurnState(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'queueDrain', id: 'm1' },
      { type: 'queueSendRefused', id: 'm1' }
    );
    const removed = reduce(refused, { type: 'queueRemove', id: 'm1' });
    expect(removed.requeuedIds).toEqual([]);
    const readded = reduce(removed, { type: 'queueAdd', message: queued('m1') });
    expect(getQueueDrainCandidate(readded)?.id).toBe('m1');
  });

  it('keeps requeue suppression scoped to the requeued message', () => {
    const refused = reduce(
      createInitialTurnState(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'queueAdd', message: queued('m2') },
      { type: 'queueReorder', ids: ['m2', 'm1'] },
      { type: 'queueDrain', id: 'm2' },
      { type: 'queueSendRefused', id: 'm2' }
    );
    expect(getQueueDrainCandidate(refused)).toBeNull();
    const reordered = reduce(refused, { type: 'queueReorder', ids: ['m1', 'm2'] });
    expect(getQueueDrainCandidate(reordered)?.id).toBe('m1');
    const drained = reduce(reordered, { type: 'queueDrain', id: 'm1' });
    expect(drained.requeuedIds).toEqual(['m2']);
    const accepted = reduce(drained, { type: 'queueSendAccepted', id: 'm1' });
    expect(getQueueDrainCandidate(accepted)).toBeNull();
    expect(getQueueDrainCandidate(reduce(accepted, { type: 'queueRequeueCleared' }))?.id).toBe('m2');
  });

  it('clears requeued suppression when send-after-stop or resume targets a refused message', () => {
    const refused = reduce(
      createInitialTurnState(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'queueDrain', id: 'm1' },
      { type: 'queueSendRefused', id: 'm1' }
    );
    expect(getQueueDrainCandidate(refused)).toBeNull();
    const afterStop = reduce(refused, { type: 'sendAfterStopRequested', id: 'm1' });
    expect(afterStop.requeuedIds).toEqual([]);
    expect(getQueueDrainCandidate(afterStop)?.id).toBe('m1');
    const resumed = reduce(refused, { type: 'queuePause', paused: false });
    expect(resumed.requeuedIds).toEqual([]);
    expect(getQueueDrainCandidate(resumed)?.id).toBe('m1');
  });

  it('tracks multiple requeued message ids without losing earlier suppression', () => {
    const refusedM2 = reduce(
      createInitialTurnState(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'queueAdd', message: queued('m2') },
      { type: 'queueReorder', ids: ['m2', 'm1'] },
      { type: 'queueDrain', id: 'm2' },
      { type: 'queueSendRefused', id: 'm2' }
    );
    expect(refusedM2.requeuedIds).toEqual(['m2']);
    const refusedM1 = reduce(
      reduce(refusedM2, { type: 'queueReorder', ids: ['m1', 'm2'] }),
      { type: 'queueDrain', id: 'm1' },
      { type: 'queueSendRefused', id: 'm1' }
    );
    expect(refusedM1.requeuedIds).toEqual(['m2', 'm1']);
    expect(getQueueDrainCandidate(refusedM1)).toBeNull();

    const removedM1 = reduce(refusedM1, { type: 'queueRemove', id: 'm1' });
    expect(removedM1.requeuedIds).toEqual(['m2']);
    expect(getQueueDrainCandidate(removedM1)).toBeNull();
    const requeueCleared = reduce(refusedM1, { type: 'queueRequeueCleared' });
    expect(requeueCleared.requeuedIds).toEqual([]);
    expect(getQueueDrainCandidate(requeueCleared)?.id).toBe('m1');
  });

  it('recovers an in-flight queued send that fails', () => {
    const sending = reduce(
      createInitialTurnState(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'queueAdd', message: queued('m2') },
      { type: 'queueDrain', id: 'm1' }
    );
    expect(reduce(sending, { type: 'queueSendFailed', id: 'missing' })).toBe(sending);
    const failed = reduce(sending, { type: 'queueSendFailed', id: 'm1' });
    expect(failed).toMatchObject({ sendingQueueMessage: null, requeuedIds: ['m1'] });
    expect(failed.queued.map((message) => message.id)).toEqual(['m1', 'm2']);
    expect(getQueueDrainCandidate(failed)).toBeNull();
    const cleared = reduce(failed, { type: 'queueRequeueCleared' });
    expect(getQueueDrainCandidate(cleared)?.id).toBe('m1');
  });

  it('keeps a pending rejected draft when a queued turn drains', () => {
    const ready = reduce(createInitialTurnState(), { type: 'queueAdd', message: queued('m1') });
    const rejected = reduce(
      reduce(ready, {
        type: 'submitRequested',
        submissionId: 'sub-1',
        revision: 4,
        draft: { text: 'unsent' },
      }),
      { type: 'submitRejected', submissionId: 'sub-1', reason: 'x', fatal: true }
    );
    expect(rejected).toMatchObject({ phase: 'error', draftRestore: { submissionId: 'sub-1' } });
    const drained = reduce(rejected, { type: 'queueDrain', id: 'm1' });
    expect(drained).toMatchObject({
      phase: 'idle',
      error: null,
      draftRestore: { submissionId: 'sub-1' },
      sendingQueueMessage: { id: 'm1' },
    });
    expect(reduce(drained, { type: 'draftRestoreHandled', submissionId: 'sub-1' }).draftRestore).toBeNull();
  });

  it('resetSession clears turn, cancellation, queue, and pending draft restore', () => {
    const dirty = reduce(
      localCancelling(),
      { type: 'queueAdd', message: queued('m1') },
      { type: 'sendAfterStopRequested', id: 'm1' },
      { type: 'error', message: 'ignored while cancelling' }
    );
    const withRestore = reduce(
      reduce(submitting(), { type: 'submitRejected', submissionId: 'sub-1', reason: 'busy' }),
      { type: 'queueAdd', message: queued('m2') }
    );
    expect(reduce(dirty, { type: 'resetSession' })).toEqual(createInitialTurnState());
    expect(reduce(withRestore, { type: 'resetSession' })).toEqual(createInitialTurnState());
  });
});
