import { RequestError } from '@agentclientprotocol/sdk/unstable';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { Message } from '../../types/message';
import { ChatState } from '../../types/chatState';
import type { Session } from '../../types/session';
import { acpChatSessionController, activeRunIdFromError } from '../chatSessionController';
import {
  acpChatSessionActions,
  acpChatSessionStore,
  type AcpChatSessionSnapshot,
} from '../chatSessionStore';
import { cacheContextReport, clearContextReportCache, readCachedContextReport } from '../contextReport';
import {
  acquireAcpPromptClient,
  acpCancelPrompt,
  acpPromptSession,
  acpSteerSession,
} from '../prompt';
import { AcpClientAcquireError } from '../errors';
import { cancelAcpPermissionRequests, pendingAcpPermissionRequestIds } from '../permissionRequests';
import { pendingAcpElicitationRequestIds } from '../elicitationRequests';
import {
  acpForkSession,
  acpGetSessionListItem,
  acpLoadEarlierMessages,
  acpLoadMessagesAround,
  acpLoadSession,
  acpTruncateSessionConversation,
  isAcpSessionLoadInFlight,
  sessionInfoToSession,
} from '../sessions';

vi.mock('../../utils/extensionErrorUtils', () => ({
  showExtensionLoadResults: vi.fn(),
}));

vi.mock('../chatSessionStore', () => ({
  acpChatSessionStore: {
    getSnapshot: vi.fn(),
    subscribe: vi.fn(() => vi.fn()),
  },
  acpChatSessionActions: {
    startSessionLoad: vi.fn(),
    finishSessionLoad: vi.fn(),
    prependEarlierMessages: vi.fn(),
    setEarlierHistoryError: vi.fn(),
    failSessionLoad: vi.fn(),
    failSessionRefresh: vi.fn(),
    startPromptAttempt: vi.fn(),
    acceptSteeredPromptAttempt: vi.fn(),
    finishTrackedSteer: vi.fn(),
    finishPromptAttemptIfCurrent: vi.fn(),
    isCurrentPromptAttempt: vi.fn(),
    setMessages: vi.fn(),
    appendLocalTranscriptMessage: vi.fn(),
    addPendingLocalSteerMessage: vi.fn(),
    markPendingLocalPromptMessage: vi.fn(),
    clearPendingLocalPromptMessage: vi.fn(),
    clearActivePromptAttempt: vi.fn(),
    startPromptCancellation: vi.fn(),
    startActiveRunCancellation: vi.fn(),
    retryPromptCancellation: vi.fn(),
    reportPromptCancelRequest: vi.fn(),
    settlePromptCancellation: vi.fn(),
    confirmNoActiveRun: vi.fn(),
    beginPendingPromptDispatch: vi.fn(),
    endPendingPromptDispatch: vi.fn(),
    setChatState: vi.fn(),
    setSessionActiveRunId: vi.fn(),
    setSessionMetadata: vi.fn(),
    setSessionLoadError: vi.fn(),
    applyMessageWindow: vi.fn(),
  },
}));

vi.mock('../sessions', () => ({
  acpGetSessionListItem: vi.fn(),
  acpLoadEarlierMessages: vi.fn(),
  acpLoadMessagesAround: vi.fn(),
  acpLoadSession: vi.fn(),
  isAcpSessionLoadInFlight: vi.fn(),
  sessionInfoToSession: vi.fn(),
  acpForkSession: vi.fn(),
  acpTruncateSessionConversation: vi.fn(),
}));

vi.mock('../prompt', () => ({
  acquireAcpPromptClient: vi.fn(async () => ({})),
  acpCancelPrompt: vi.fn(),
  acpPromptSession: vi.fn(),
  acpSteerSession: vi.fn(),
}));

vi.mock('../permissionRequests', () => ({
  pendingAcpPermissionRequestIds: vi.fn(() => []),
  cancelAcpPermissionRequests: vi.fn(),
}));

vi.mock('../elicitationRequests', () => ({
  pendingAcpElicitationRequestIds: vi.fn(() => []),
  cancelAcpElicitationRequests: vi.fn(),
}));

const SESSION_ID = 'session-1';

function userMessage(): Message & { id: string } {
  return {
    id: 'message-1',
    role: 'user',
    created: 123,
    content: [{ type: 'text', text: 'Hello' }],
    metadata: { userVisible: true, agentVisible: true },
  };
}

function loadedSession(): Session {
  return {
    id: SESSION_ID,
    name: 'Loaded session',
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    working_dir: '/tmp',
    message_count: 0,
    extension_data: {},
    source: 'test',
  } as Session;
}

function mockLoadResult(hasEarlier = false) {
  return {
    sessionInfo: {
      sessionId: SESSION_ID,
      cwd: '/tmp',
      title: 'Loaded session',
      updatedAt: '2026-01-01T00:00:00Z',
    },
    response: {},
    meta: hasEarlier ? { hasEarlier: true } : {},
  } as Awaited<ReturnType<typeof acpLoadSession>>;
}

function snapshotWithActivePrompt(activePromptAttemptId: string | null): AcpChatSessionSnapshot {
  return {
    session: undefined,
    messages: [],
    tokenState: {
      inputTokens: 0,
      outputTokens: 0,
      totalTokens: 0,
      accumulatedInputTokens: 0,
      accumulatedOutputTokens: 0,
      accumulatedTotalTokens: 0,
    },
    notifications: [],
    progressMessage: undefined,
    chatState: activePromptAttemptId ? ChatState.Streaming : ChatState.Idle,
    sessionLoadError: undefined,
    sessionRefreshError: undefined,
    replaying: false,
    activePromptAttemptId,
    activeRunId: activePromptAttemptId ? 'run-1' : null,
    pendingCancelPromptAttemptId: null,
  };
}

function cancellingState(
  attemptId: string | null,
  requestId: string,
  runId: string | null = 'run-1'
): NonNullable<AcpChatSessionSnapshot['promptCancellation']> {
  return {
    attemptId,
    runId,
    phase: 'cancelling',
    requestId,
    cancelInFlight: true,
    promptSettled: false,
  };
}

function snapshotWithCancellation(
  promptCancellation: AcpChatSessionSnapshot['promptCancellation'],
  pendingCancelPromptAttemptId: string | null = promptCancellation?.attemptId ?? null
): AcpChatSessionSnapshot {
  return {
    ...snapshotWithActivePrompt(null),
    pendingCancelPromptAttemptId,
    promptCancellation,
  };
}

function mockPendingToolPermissionCancellation(
  existingMessage: Message,
  permissionMessage: Message
) {
  const state = {
    snapshot: {
      ...snapshotWithActivePrompt('attempt-1'),
      chatState: ChatState.WaitingForUserInput,
      messages: [existingMessage, permissionMessage],
    } as AcpChatSessionSnapshot,
    listener: undefined as ((snapshot: AcpChatSessionSnapshot) => void) | undefined,
  };
  vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(() => state.snapshot);
  vi.mocked(acpChatSessionStore.subscribe).mockImplementation((_sid, callback) => {
    state.listener = callback;
    return () => undefined;
  });
  vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation(
    (_sid, attemptId, requestId) => {
      state.snapshot = {
        ...snapshotWithCancellation(cancellingState(attemptId, requestId)),
        messages: [existingMessage, permissionMessage],
      };
      return state.snapshot;
    }
  );
  vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);
  return state;
}

function pendingToolPermissionMessage(): Message & { id: string } {
  return {
    id: 'permission-message-1',
    role: 'assistant',
    created: 124,
    content: [
      {
        type: 'toolConfirmationRequest',
        id: 'tool-call-1',
        toolName: 'developer__shell',
        arguments: {},
        prompt: null,
      },
    ],
    metadata: { userVisible: true, agentVisible: true },
  };
}

describe('acpChatSessionController.loadSession', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(undefined);
    vi.mocked(acpLoadSession).mockResolvedValue(mockLoadResult());
    vi.mocked(sessionInfoToSession).mockReturnValue(loadedSession());
  });

  it('starts a fresh session load before ACP replays notifications', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);

    await acpChatSessionController.loadSession(SESSION_ID);

    expect(acpChatSessionActions.startSessionLoad).toHaveBeenCalledWith(SESSION_ID);
    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID);
    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenCalledWith(
      SESSION_ID,
      loadedSession(),
      false,
      false
    );
  });

  it('confirms no active run only when load metadata reports null activeRunId', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(acpLoadSession).mockResolvedValue({
      ...mockLoadResult(),
      meta: { ...mockLoadResult().meta, activeRunId: null },
    });
    await acpChatSessionController.loadSession(SESSION_ID);
    expect(acpChatSessionActions.confirmNoActiveRun).toHaveBeenCalledWith(SESSION_ID);

    vi.mocked(acpChatSessionActions.confirmNoActiveRun).mockClear();
    vi.mocked(acpLoadSession).mockResolvedValue({
      ...mockLoadResult(),
      meta: { ...mockLoadResult().meta, activeRunId: 'run_1' },
    });
    await acpChatSessionController.loadSession(SESSION_ID);
    expect(acpChatSessionActions.confirmNoActiveRun).not.toHaveBeenCalled();
  });

  it('uses the pre-load message count as the replay baseline', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(acpLoadSession).mockResolvedValue({ ...mockLoadResult(), replayMessageCount: 2 });
    vi.mocked(sessionInfoToSession).mockReturnValue({ ...loadedSession(), message_count: 5 });

    await acpChatSessionController.loadSession(SESSION_ID);

    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenCalledWith(
      SESSION_ID,
      { ...loadedSession(), message_count: 2 },
      false,
      false
    );
  });

  it('picks up an already-running background turn right after loading', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(acpGetSessionListItem).mockResolvedValue({
      activeRunId: 'run_bg',
    } as never);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      replaying: false,
      activePromptAttemptId: null,
      activeRunId: null,
    } as never);
    await acpChatSessionController.loadSession(SESSION_ID);
    await vi.waitFor(() => {
      expect(acpChatSessionActions.setSessionActiveRunId).toHaveBeenCalledWith(
        SESSION_ID,
        'run_bg'
      );
    });
  });
  it('ignores a stale session-info response after the run state changed', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    let resolveInfo: (value: unknown) => void = () => {};
    vi.mocked(acpGetSessionListItem).mockReturnValue(
      new Promise((resolve) => {
        resolveInfo = resolve;
      }) as never
    );
    const initialSnapshot = {
      ...snapshotWithActivePrompt(null),
      activeRunId: null,
      chatState: ChatState.Idle,
    };
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(initialSnapshot as never);
    await acpChatSessionController.loadSession(SESSION_ID);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...initialSnapshot,
      activeRunId: 'run_new',
      chatState: ChatState.Streaming,
    } as never);
    resolveInfo({ activeRunId: null });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(acpChatSessionActions.setSessionActiveRunId).not.toHaveBeenCalled();
  });
  it('ignores a stale session-info response when run state changed and reverted', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    let resolveInfo: (value: unknown) => void = () => {};
    vi.mocked(acpGetSessionListItem).mockReturnValue(
      new Promise((resolve) => {
        resolveInfo = resolve;
      }) as never
    );
    const snapshot = {
      ...snapshotWithActivePrompt(null),
      activeRunId: null,
      chatState: ChatState.Idle,
    };
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshot,
      stateVersion: 1,
    } as never);
    await acpChatSessionController.loadSession(SESSION_ID);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshot,
      stateVersion: 3,
    } as never);
    resolveInfo({ activeRunId: 'run_stale' });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(acpChatSessionActions.setSessionActiveRunId).not.toHaveBeenCalled();
  });
  it('skips syncing active run while a prompt cancellation is pending', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(acpGetSessionListItem).mockResolvedValue({ activeRunId: 'run_bg' } as never);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      pendingCancelPromptAttemptId: 'attempt-1',
    } as never);
    await acpChatSessionController.loadSession(SESSION_ID);
    await Promise.resolve();
    expect(acpGetSessionListItem).not.toHaveBeenCalled();
    expect(acpChatSessionActions.setSessionActiveRunId).not.toHaveBeenCalled();
  });
  it('persists full-history mode for later reloads', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(acpLoadSession).mockResolvedValueOnce(mockLoadResult(true));
    await acpChatSessionController.loadSession(SESSION_ID, { force: true, fullHistory: true });
    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID, { fullHistory: true });
    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenCalledWith(
      SESSION_ID,
      loadedSession(),
      true,
      true
    );

    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
      fullHistory: true,
    });
    await acpChatSessionController.loadSession(SESSION_ID, { force: true });
    expect(acpLoadSession).toHaveBeenLastCalledWith(SESSION_ID, { fullHistory: true });
    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenLastCalledWith(
      SESSION_ID,
      loadedSession(),
      false,
      true
    );
  });

  it('bypasses a cached snapshot when full history is requested', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
      fullHistory: false,
    });
    vi.mocked(acpLoadSession).mockResolvedValueOnce(mockLoadResult(true));

    await acpChatSessionController.loadSession(SESSION_ID, { fullHistory: true });

    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID, { fullHistory: true });
    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenCalledWith(
      SESSION_ID,
      loadedSession(),
      true,
      true
    );
  });

  it('forwards the earliest history cursor when loading', async () => {
    const result = mockLoadResult(true);
    vi.mocked(acpLoadSession).mockResolvedValueOnce({
      ...result,
      meta: { ...result.meta, earliestCursor: 'msg-1' },
    });

    await acpChatSessionController.loadSession(SESSION_ID, { force: true });

    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenCalledWith(
      SESSION_ID,
      loadedSession(),
      true,
      false,
      'msg-1'
    );
  });

  it('queues a full-history load behind an in-flight load', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    let resolveFirst!: (result: ReturnType<typeof mockLoadResult>) => void;
    vi.mocked(acpLoadSession).mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveFirst = resolve;
        })
    );

    const first = acpChatSessionController.loadSession(SESSION_ID, { force: true });
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(1));
    const second = acpChatSessionController.loadSession(SESSION_ID, {
      force: true,
      fullHistory: true,
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(acpLoadSession).toHaveBeenCalledTimes(1);

    resolveFirst(mockLoadResult(true));
    await Promise.all([first, second]);
    expect(acpLoadSession).toHaveBeenNthCalledWith(1, SESSION_ID);
    expect(acpLoadSession).toHaveBeenNthCalledWith(2, SESSION_ID, { fullHistory: true });
    expect(
      vi.mocked(acpChatSessionActions.startSessionLoad).mock.invocationCallOrder[1]
    ).toBeLessThan(vi.mocked(acpLoadSession).mock.invocationCallOrder[1]);
  });

  it('does not reset replay state when joining an in-flight session load', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(true);

    await acpChatSessionController.loadSession(SESSION_ID);

    expect(acpChatSessionActions.startSessionLoad).not.toHaveBeenCalled();
    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID);
    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenCalledWith(
      SESSION_ID,
      loadedSession(),
      false,
      false
    );
  });

  it('retries a failed cached session load', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
      sessionLoadError: 'Sign in to your provider, then try again.',
    });
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);

    await acpChatSessionController.loadSession(SESSION_ID);

    expect(acpChatSessionActions.startSessionLoad).toHaveBeenCalledWith(SESSION_ID);
    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID);
  });

  it('replays a cached session when the load is forced', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
    });
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);

    await acpChatSessionController.loadSession(SESSION_ID, { force: true });

    expect(acpChatSessionActions.startSessionLoad).toHaveBeenCalledWith(SESSION_ID);
    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID);
  });

  it('keeps a visible chat when a background refresh fails', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
    });
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(acpLoadSession).mockRejectedValueOnce(new Error('network down'));

    await acpChatSessionController.loadSession(SESSION_ID, { force: true, background: true });

    expect(acpChatSessionActions.failSessionRefresh).toHaveBeenCalledWith(
      SESSION_ID,
      'network down'
    );
    expect(acpChatSessionActions.failSessionLoad).not.toHaveBeenCalled();
  });

  it('restores a cached session from the server', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
    });
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);

    await acpChatSessionController.restoreSession(SESSION_ID);

    expect(acpChatSessionActions.startSessionLoad).toHaveBeenCalledWith(SESSION_ID);
    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID);
    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenCalledWith(
      SESSION_ID,
      loadedSession(),
      false,
      false
    );
  });

  it('restores persisted full-history mode', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
      fullHistory: true,
    });
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);

    await acpChatSessionController.restoreSession(SESSION_ID);

    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID, { fullHistory: true });
    expect(acpChatSessionActions.finishSessionLoad).toHaveBeenCalledWith(
      SESSION_ID,
      loadedSession(),
      false,
      true
    );
  });

  it('invalidates the cached context report after reloading the transcript', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    clearContextReportCache();
    cacheContextReport(SESSION_ID, {} as never, { isTurnRunning: false, totalTokens: 1 });
    await acpChatSessionController.loadSession(SESSION_ID);
    expect(readCachedContextReport(SESSION_ID)).toBeNull();
  });
});

describe("acpChatSessionController.submitMessage into another client's run", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(snapshotWithActivePrompt(null));
    vi.mocked(acpChatSessionStore.subscribe).mockReturnValue(vi.fn());
    vi.mocked(acpChatSessionActions.settlePromptCancellation).mockReturnValue(undefined);
    vi.mocked(acpChatSessionActions.finishPromptAttemptIfCurrent).mockReturnValue(true);
    vi.mocked(acpChatSessionActions.isCurrentPromptAttempt).mockReturnValue(true);
    vi.mocked(acpChatSessionActions.acceptSteeredPromptAttempt).mockReturnValue(
      snapshotWithActivePrompt(null)
    );
    vi.mocked(acpSteerSession).mockResolvedValue({
      runId: 'run_49000226-a3a4-47b1-9e0d-deacd39130cc',
      messageId: 'steer_1',
    } as Awaited<ReturnType<typeof acpSteerSession>>);
  });

  const onFinish = vi.fn();

  it('steers the message into the run the server names', async () => {
    vi.mocked(acpPromptSession).mockRejectedValue(
      new Error(
        'session already has active run `run_49000226-a3a4-47b1-9e0d-deacd39130cc`; use _goose/unstable/session/steer'
      )
    );

    await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt('attempt-1'),
      onFinish,
    });

    expect(acpSteerSession).toHaveBeenCalledWith(
      SESSION_ID,
      expect.objectContaining({ id: 'message-1' }),
      'run_49000226-a3a4-47b1-9e0d-deacd39130cc'
    );
    expect(onFinish).toHaveBeenCalledWith({ status: 'completed' });
  });

  it('keeps a steered submission active until the external run ends', async () => {
    let listener: ((snapshot: AcpChatSessionSnapshot) => void) | undefined;
    vi.mocked(acpChatSessionActions.acceptSteeredPromptAttempt).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      activeRunId: 'run_9',
    });
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      activeRunId: 'run_9',
    });
    vi.mocked(acpChatSessionStore.subscribe).mockImplementation((_id, next) => {
      listener = next;
      return vi.fn();
    });
    vi.mocked(acpPromptSession).mockRejectedValue(
      new Error('session already has active run `run_9`; use _goose/unstable/session/steer')
    );
    vi.mocked(acpSteerSession).mockResolvedValue({
      runId: 'run_9',
      messageId: 'steer_9',
    } as Awaited<ReturnType<typeof acpSteerSession>>);

    const pending = acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt('attempt-1'),
      onFinish,
    });

    await vi.waitFor(() => {
      expect(acpChatSessionActions.acceptSteeredPromptAttempt).toHaveBeenCalledWith(
        SESSION_ID,
        expect.any(String),
        'run_9',
        'message-1',
        expect.objectContaining({
          id: 'steer_9',
          metadata: expect.objectContaining({ steer: true }),
        })
      );
    });
    expect(onFinish).not.toHaveBeenCalled();

    listener?.({ ...snapshotWithActivePrompt(null), activeRunId: null });
    await pending;

    expect(acpChatSessionActions.finishTrackedSteer).toHaveBeenCalledWith(SESSION_ID, 'run_9');
    expect(onFinish).toHaveBeenCalledWith({ status: 'completed' });
  });

  it('steers with a run id that only the error data names', async () => {
    // The server sends -32602 with data = "session already has active run `run_77`; ..." and the
    // message is just "Invalid params", which is all the old code looked at.
    vi.mocked(acpPromptSession).mockRejectedValue(
      new RequestError(
        -32602,
        'Invalid params',
        'session already has active run `run_77`; use _goose/unstable/session/steer'
      )
    );

    await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt('attempt-1'),
      onFinish,
    });

    expect(acpSteerSession).toHaveBeenCalledWith(
      SESSION_ID,
      expect.objectContaining({ id: 'message-1' }),
      'run_77'
    );
    expect(onFinish).toHaveBeenCalledWith({ status: 'completed' });
  });

  it('prompts again when the steer error data says the run is gone', async () => {
    vi.mocked(acpPromptSession)
      .mockRejectedValueOnce(
        new RequestError(
          -32602,
          'Invalid params',
          'session already has active run `run_1`; use _goose/unstable/session/steer'
        )
      )
      .mockResolvedValueOnce({} as Awaited<ReturnType<typeof acpPromptSession>>);
    vi.mocked(acpSteerSession).mockRejectedValue(
      new RequestError(-32602, 'Invalid params', 'no active run to steer')
    );

    await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt('attempt-1'),
      onFinish,
    });

    expect(acpPromptSession).toHaveBeenCalledTimes(2);
    expect(onFinish).toHaveBeenCalledWith({ status: 'completed' });
  });

  it('prompts again when that run ended in between', async () => {
    vi.mocked(acpPromptSession)
      .mockRejectedValueOnce(
        new Error('session already has active run `run_1`; use _goose/unstable/session/steer')
      )
      .mockResolvedValueOnce({} as Awaited<ReturnType<typeof acpPromptSession>>);
    vi.mocked(acpSteerSession).mockRejectedValue(new Error('no active run to steer'));

    await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt('attempt-1'),
      onFinish,
    });

    expect(acpPromptSession).toHaveBeenCalledTimes(2);
    expect(onFinish).toHaveBeenCalledWith({ status: 'completed' });
  });

  it('reports any other failure as before', async () => {
    vi.mocked(acpPromptSession).mockRejectedValue(new Error('HTTP 500'));

    await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt('attempt-1'),
      onFinish,
    });

    expect(acpSteerSession).not.toHaveBeenCalled();
    expect(onFinish).toHaveBeenCalledWith(expect.objectContaining({ status: 'failed' }));
  });
});

const promptSnapshot =
  (promptMessage: Message, state = { replaying: false }, extra: Partial<AcpChatSessionSnapshot> = {}) =>
  (): AcpChatSessionSnapshot => ({
    ...snapshotWithActivePrompt(null),
    session: loadedSession(),
    replaying: state.replaying,
    messages: [promptMessage],
    ...extra,
  });
const deferred = <T,>() => {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => (resolve = done));
  return { promise, resolve };
};
const editMessage = (message: Message, getCurrentSnapshot: () => AcpChatSessionSnapshot) =>
  acpChatSessionController.updateMessage(SESSION_ID, message.id ?? 'message-1', 'Updated', 'edit', [], {
    getCurrentSnapshot,
    onFinish: vi.fn(),
  });
describe('activeRunIdFromError', () => {
  it('reads the run id from the error data', () => {
    const error = new RequestError(
      -32602,
      'Invalid params',
      'session already has active run `run_ab-12`; use _goose/unstable/session/steer'
    );

    expect(activeRunIdFromError(error)).toBe('run_ab-12');
  });

  it('reads an object payload', () => {
    const error = new RequestError(-32602, 'Invalid params', { actualRunId: 'run_z' });

    expect(activeRunIdFromError(error)).toBe('run_z');
  });

  it('still reads a plain message', () => {
    expect(
      activeRunIdFromError(new Error('session already has active run `run_plain`; use steer'))
    ).toBe('run_plain');
  });

  it('accepts a resumed run id', () => {
    const error = new RequestError(
      -32602,
      'Invalid params',
      'session already has active run `resume_ab-12`; use _goose/unstable/session/steer'
    );

    expect(activeRunIdFromError(error)).toBe('resume_ab-12');
  });

  it('reads a resumed run id from an object payload', () => {
    const error = new RequestError(-32602, 'Invalid params', { actualRunId: 'resume_z' });

    expect(activeRunIdFromError(error)).toBe('resume_z');
  });

  it('finds nothing in an unrelated failure', () => {
    expect(activeRunIdFromError(new Error('HTTP 500'))).toBeNull();
    expect(activeRunIdFromError(new RequestError(-32602, 'Invalid params', 'other'))).toBeNull();
  });
});

describe('acpChatSessionController.stop', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
    vi.resetAllMocks();
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
      snapshotWithActivePrompt('attempt-1')
    );
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation((_sid, id, req) =>
      snapshotWithCancellation(cancellingState(id, req))
    );

    vi.mocked(acpChatSessionActions.retryPromptCancellation).mockImplementation((_sid, req) =>
      snapshotWithCancellation(cancellingState('attempt-1', req))
    );
    vi.mocked(pendingAcpPermissionRequestIds).mockReturnValue([]);
    vi.mocked(pendingAcpElicitationRequestIds).mockReturnValue([]);
  });

  it('cancels an active run when no prompt attempt is tracked', () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      activeRunId: 'run-1',
      chatState: ChatState.Streaming,
    });
    vi.mocked(acpChatSessionActions.startActiveRunCancellation).mockReturnValue(
      snapshotWithCancellation(cancellingState(null, 'request-1'))
    );

    acpChatSessionController.stop(SESSION_ID);

    expect(acpChatSessionActions.startActiveRunCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      'run-1',
      expect.any(String)
    );
    expect(acpCancelPrompt).toHaveBeenCalledWith(SESSION_ID, 'run-1');
    expect(acpChatSessionActions.startPromptCancellation).not.toHaveBeenCalled();
  });

  it('retries an existing stalled cancellation with a fresh request id', () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
      snapshotWithCancellation({
        ...cancellingState('attempt-1', 'request-0'),
        phase: 'cancelStalled',
        cancelInFlight: false,
      })
    );
    vi.mocked(pendingAcpPermissionRequestIds).mockReturnValue(['tool-1']);

    acpChatSessionController.stop(SESSION_ID);

    expect(acpChatSessionActions.retryPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      expect.any(String)
    );
    expect(acpCancelPrompt).toHaveBeenCalledWith(SESSION_ID, 'run-1');
    expect(cancelAcpPermissionRequests).toHaveBeenCalledWith(SESSION_ID, ['tool-1']);
    expect(acpChatSessionActions.startPromptCancellation).not.toHaveBeenCalled();
  });

  it('enters cancelStalled after 10 seconds without prompt settlement', () => {
    vi.useFakeTimers();
    acpChatSessionController.stop(SESSION_ID);
    expect(acpChatSessionActions.startPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      'attempt-1',
      expect.any(String)
    );
    expect(acpChatSessionActions.reportPromptCancelRequest).not.toHaveBeenCalled();
    const requestId = vi.mocked(acpChatSessionActions.startPromptCancellation).mock.calls[0][2];

    vi.advanceTimersByTime(10_000);

    expect(acpChatSessionActions.reportPromptCancelRequest).toHaveBeenCalledWith(
      SESSION_ID,
      requestId,
      'stalled'
    );
    vi.useRealTimers();
  });

  it('settles the cancel request as failed when the cancel notification rejects', async () => {
    vi.mocked(acpCancelPrompt).mockRejectedValue(new Error('offline'));
    vi.spyOn(console, 'warn').mockImplementation(() => undefined);
    acpChatSessionController.stop(SESSION_ID);
    await Promise.resolve();
    const requestId = vi.mocked(acpChatSessionActions.startPromptCancellation).mock.calls[0][2];

    expect(acpChatSessionActions.reportPromptCancelRequest).toHaveBeenCalledWith(
      SESSION_ID,
      requestId,
      'failed'
    );
  });

  it('leaves the chat state alone when stopping during a session load', () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      chatState: ChatState.LoadingConversation,
    });

    acpChatSessionController.stop(SESSION_ID);

    expect(acpChatSessionActions.setChatState).not.toHaveBeenCalled();
    expect(acpChatSessionActions.startPromptCancellation).not.toHaveBeenCalled();
    expect(acpCancelPrompt).not.toHaveBeenCalled();
  });

  it('cancels a leftover prompt attempt when stopping during a session load', () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt('attempt-1'),
      chatState: ChatState.LoadingConversation,
    });

    acpChatSessionController.stop(SESSION_ID);

    expect(acpChatSessionActions.startPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      'attempt-1',
      expect.any(String)
    );
    expect(acpCancelPrompt).toHaveBeenCalledWith(SESSION_ID, 'run-1');
    expect(acpChatSessionActions.setChatState).not.toHaveBeenCalled();
  });
});

describe('acpChatSessionController.submitMessage', () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(sessionInfoToSession).mockReturnValue(loadedSession());
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(snapshotWithActivePrompt(null));
    vi.mocked(acquireAcpPromptClient).mockResolvedValue({} as never);
    vi.mocked(acpPromptSession).mockResolvedValue({ stopReason: 'cancelled' } as never);
    vi.mocked(acpChatSessionActions.settlePromptCancellation).mockReturnValue(undefined);
    vi.mocked(acpChatSessionActions.finishPromptAttemptIfCurrent).mockReturnValue(true);
    vi.mocked(acpChatSessionActions.isCurrentPromptAttempt).mockReturnValue(true);
    vi.mocked(pendingAcpPermissionRequestIds).mockReturnValue([]);
    vi.mocked(pendingAcpElicitationRequestIds).mockReturnValue([]);
  });

const submit = (promptMessage: Message, getCurrentSnapshot: () => AcpChatSessionSnapshot) =>
    acpChatSessionController.submitMessage(SESSION_ID, promptMessage, {
      getCurrentSnapshot,
      onFinish: vi.fn(),
    });

  it('invalidates the cached context report when a prompt settles', async () => {
    clearContextReportCache();
    cacheContextReport(SESSION_ID, {} as never, { isTurnRunning: false, totalTokens: 1 });
    const accepted = await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish: vi.fn(),
    });
    expect(accepted).toBe(true);
    expect(readCachedContextReport(SESSION_ID)).toBeNull();
  });
  it('marks the session thinking while the first prompt is parked and refuses a second submit', async () => {
    const state = { replaying: true };
    const promptMessage = userMessage();
    const snapshot = promptSnapshot(promptMessage, state);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    const firstSubmit = submit(promptMessage, snapshot);
    expect(acpChatSessionActions.beginPendingPromptDispatch).toHaveBeenCalledWith(SESSION_ID);
    await expect(submit(userMessage(), snapshot)).resolves.toBe(false);
    expect(acpChatSessionActions.markPendingLocalPromptMessage).toHaveBeenCalledTimes(1);
    expect(acpPromptSession).not.toHaveBeenCalled();
    acpChatSessionController.stop(SESSION_ID);
    await expect(firstSubmit).resolves.toBe(false);
    expect(acpChatSessionActions.endPendingPromptDispatch).toHaveBeenCalledWith(SESSION_ID);
  });
  it('settles a cancelled prompt when the original prompt resolves', async () => {
    vi.mocked(acpChatSessionActions.settlePromptCancellation).mockReturnValueOnce(
      snapshotWithActivePrompt(null)
    );
    const onFinish = vi.fn();

    const accepted = await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish,
    });

    expect(accepted).toBe(true);
    expect(acpChatSessionActions.settlePromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      expect.any(String)
    );
    expect(acpChatSessionActions.finishPromptAttemptIfCurrent).not.toHaveBeenCalled();
    expect(onFinish).not.toHaveBeenCalled();
  });
  it('waits for an in-flight session replay before sending the prompt', async () => {
    const state = { replaying: false };
    const snapshot = promptSnapshot(userMessage(), state);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    const loadResult = deferred<ReturnType<typeof mockLoadResult>>();
    vi.mocked(acpLoadSession).mockReturnValueOnce(loadResult.promise);
    const load = acpChatSessionController.loadSession(SESSION_ID, { force: true, background: true });
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(1));
    state.replaying = true;
    const submitted = submit(userMessage(), snapshot);
    await Promise.resolve();
    expect(acpPromptSession).not.toHaveBeenCalled();
    state.replaying = false;
    loadResult.resolve(mockLoadResult());
    await load;
    await expect(submitted).resolves.toBe(true);
    expect(acpPromptSession).toHaveBeenCalledTimes(1);
  });
  it('waits for a queued session replay that starts after the first replay finishes', async () => {
    const state = { replaying: false };
    const snapshot = promptSnapshot(userMessage(), state);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    const firstResult = deferred<ReturnType<typeof mockLoadResult>>();
    const secondResult = deferred<ReturnType<typeof mockLoadResult>>();
    vi.mocked(acpLoadSession)
      .mockReturnValueOnce(firstResult.promise)
      .mockImplementationOnce(() => {
        state.replaying = true;
        return secondResult.promise;
      });
    const loadOptions = { force: true, background: true };
    const firstLoad = acpChatSessionController.loadSession(SESSION_ID, loadOptions);
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(1));
    state.replaying = true;
    const submitted = submit(userMessage(), snapshot);
    await Promise.resolve();
    expect(acpPromptSession).not.toHaveBeenCalled();

    const secondLoad = acpChatSessionController.loadSession(SESSION_ID, loadOptions);
    state.replaying = false;
    firstResult.resolve(mockLoadResult());
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(2));
    await Promise.resolve();
    expect(acpPromptSession).not.toHaveBeenCalled();

    state.replaying = false;
    secondResult.resolve(mockLoadResult());
    await Promise.all([firstLoad, secondLoad]);
    await expect(submitted).resolves.toBe(true);
    expect(acpPromptSession).toHaveBeenCalledTimes(1);
  });

  it('keeps the optimistic prompt message marked until the replay wait finishes', async () => {
    const state = { replaying: false };
    const promptMessage = userMessage();
    const snapshot = promptSnapshot(promptMessage, state);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    const loadResult = deferred<ReturnType<typeof mockLoadResult>>();
    vi.mocked(acpLoadSession).mockReturnValueOnce(loadResult.promise);
    const load = acpChatSessionController.loadSession(SESSION_ID, { force: true, background: true });
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(1));
    state.replaying = true;
    const submitted = submit(promptMessage, snapshot);
    await Promise.resolve();
    expect(acpChatSessionActions.markPendingLocalPromptMessage).toHaveBeenCalledWith(SESSION_ID, promptMessage);
    expect(acpPromptSession).not.toHaveBeenCalled();
    expect(acpChatSessionActions.clearPendingLocalPromptMessage).not.toHaveBeenCalled();

    state.replaying = false;
    loadResult.resolve(mockLoadResult());
    await load;
    await expect(submitted).resolves.toBe(true);
    expect(acpChatSessionActions.clearPendingLocalPromptMessage).toHaveBeenCalledWith(SESSION_ID, 'message-1');
    const clearOrder = vi.mocked(acpChatSessionActions.clearPendingLocalPromptMessage).mock.invocationCallOrder[0];
    expect(vi.mocked(acpChatSessionActions.markPendingLocalPromptMessage).mock.invocationCallOrder[0]).toBeLessThan(
      clearOrder
    );
    expect(clearOrder).toBeLessThan(vi.mocked(acpPromptSession).mock.invocationCallOrder[0]);
    expect(acpPromptSession).toHaveBeenCalledTimes(1);
  });

  it('does not dispatch when Stop is pressed while the ACP client is still being acquired', async () => {
    const promptMessage = userMessage();
    const snapshot = promptSnapshot(promptMessage);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    const client = deferred<never>();
    vi.mocked(acquireAcpPromptClient).mockReturnValueOnce(client.promise);
    const submitted = submit(promptMessage, snapshot);
    await vi.waitFor(() => expect(acquireAcpPromptClient).toHaveBeenCalledTimes(1));
    acpChatSessionController.stop(SESSION_ID);
    expect(acpChatSessionActions.startPromptCancellation).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();
    client.resolve({} as never);
    await expect(submitted).resolves.toBe(false);
    expect(acpPromptSession).not.toHaveBeenCalled();
    expect(acpChatSessionActions.clearPendingLocalPromptMessage).toHaveBeenCalledWith(SESSION_ID, 'message-1');
  });

  it('reports a refused prompt when the ACP client cannot be acquired', async () => {
    const promptMessage = userMessage();
    const snapshot = promptSnapshot(promptMessage);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    vi.mocked(acquireAcpPromptClient).mockRejectedValueOnce(new AcpClientAcquireError(new Error('no backend')));
    const onFinish = vi.fn();
    await expect(
      acpChatSessionController.submitMessage(SESSION_ID, promptMessage, { getCurrentSnapshot: snapshot, onFinish })
    ).resolves.toBe(false);
    expect(onFinish).toHaveBeenCalledWith({ status: 'failed', message: expect.stringContaining('no backend') });
    expect(acpPromptSession).not.toHaveBeenCalled();
    expect(acpChatSessionActions.clearPendingLocalPromptMessage).toHaveBeenCalledWith(SESSION_ID, 'message-1');
  });

  it('rejects a barrier-cancelled prompt before waiting on replay', async () => {
    const promptMessage = userMessage();
    const snapshot = promptSnapshot(promptMessage, { replaying: true }, {
      pendingCancelPromptAttemptId: 'cancelled-attempt',
    });
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    await expect(submit(promptMessage, snapshot)).rejects.toThrow(
      'Cannot submit while prompt cancellation is pending'
    );
    expect(acpChatSessionActions.markPendingLocalPromptMessage).not.toHaveBeenCalled();
    expect(acquireAcpPromptClient).not.toHaveBeenCalled();
  });

  it('unsubscribes from replay flag updates when the wait is cancelled', async () => {
    const promptMessage = userMessage();
    const unsubscribe = vi.fn();
    const snapshot = promptSnapshot(promptMessage, { replaying: true });
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    vi.mocked(acpChatSessionStore.subscribe).mockReturnValueOnce(unsubscribe);
    const submitted = submit(promptMessage, snapshot);
    await vi.waitFor(() => expect(acpChatSessionStore.subscribe).toHaveBeenCalledTimes(1));
    acpChatSessionController.stop(SESSION_ID);
    await expect(submitted).resolves.toBe(false);
    expect(unsubscribe).toHaveBeenCalledTimes(1);
  });

  it('cancels a replay wait even when a prompt cancellation is already pending', async () => {
    const promptMessage = userMessage();
    const unsubscribe = vi.fn();
    let cancellationPending = false;
    const snapshot = (): AcpChatSessionSnapshot => ({
      ...(cancellationPending
        ? snapshotWithCancellation(cancellingState('attempt-1', 'request-1'))
        : snapshotWithActivePrompt(null)),
      session: loadedSession(),
      replaying: true,
      messages: [promptMessage],
    });
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    vi.mocked(acpChatSessionStore.subscribe).mockReturnValueOnce(unsubscribe);
    const submitted = submit(promptMessage, snapshot);
    await vi.waitFor(() => expect(acpChatSessionStore.subscribe).toHaveBeenCalledTimes(1));
    cancellationPending = true;
    acpChatSessionController.stop(SESSION_ID);
    await expect(submitted).resolves.toBe(false);
    expect(acpChatSessionActions.retryPromptCancellation).toHaveBeenCalledWith(SESSION_ID, expect.any(String));
    expect(unsubscribe).toHaveBeenCalledTimes(1);
  });
  it('waits for a replay enqueued during ACP client acquisition before dispatching', async () => {
    const state = { replaying: false };
    const promptMessage = userMessage();
    const snapshot = promptSnapshot(promptMessage, state);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    const client = deferred<never>();
    vi.mocked(acquireAcpPromptClient).mockReturnValueOnce(client.promise);
    const loadResult = deferred<ReturnType<typeof mockLoadResult>>();
    vi.mocked(acpLoadSession).mockReturnValueOnce(loadResult.promise);
    const submitted = submit(promptMessage, snapshot);
    await vi.waitFor(() => expect(acquireAcpPromptClient).toHaveBeenCalledTimes(1));
    const load = acpChatSessionController.loadSession(SESSION_ID, { force: true, background: true });
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(1));
    state.replaying = true;
    client.resolve({} as never);
    await Promise.resolve();
    await Promise.resolve();
    expect(acpPromptSession).not.toHaveBeenCalled();
    expect(acpChatSessionActions.clearPendingLocalPromptMessage).not.toHaveBeenCalled();
    state.replaying = false;
    loadResult.resolve(mockLoadResult());
    await load;
    await expect(submitted).resolves.toBe(true);
    expect(acpChatSessionActions.clearPendingLocalPromptMessage).toHaveBeenCalledWith(SESSION_ID, 'message-1');
    expect(vi.mocked(acpChatSessionActions.clearPendingLocalPromptMessage).mock.invocationCallOrder[0]).toBeLessThan(
      vi.mocked(acpPromptSession).mock.invocationCallOrder[0]
    );
    expect(acpPromptSession).toHaveBeenCalledTimes(1);
  });
  it('does not register a prompt message that is missing from the transcript', async () => {
    const clearMessage = userMessage();
    const snapshot = (): AcpChatSessionSnapshot => ({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
      replaying: false,
      messages: [],
    });
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    await expect(submit(clearMessage, snapshot)).resolves.toBe(true);
    expect(acpChatSessionActions.markPendingLocalPromptMessage).not.toHaveBeenCalled();
    expect(acpChatSessionActions.clearPendingLocalPromptMessage).not.toHaveBeenCalled();
    expect(acpPromptSession).toHaveBeenCalledTimes(1);
  });
  it('aborts a prompt waiting for replay when stop is called', async () => {
    let replaying = false;
    const promptMessage = userMessage();
    const snapshot = () => ({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
      replaying,
      messages: [promptMessage],
    });
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    const loadResult = deferred<ReturnType<typeof mockLoadResult>>();
    vi.mocked(acpLoadSession).mockReturnValueOnce(loadResult.promise);
    const load = acpChatSessionController.loadSession(SESSION_ID, { force: true, background: true });
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(1));
    replaying = true;
    const submit = acpChatSessionController.submitMessage(SESSION_ID, promptMessage, {
      getCurrentSnapshot: snapshot,
      onFinish: vi.fn(),
    });
    await Promise.resolve();
    expect(acpChatSessionActions.markPendingLocalPromptMessage).toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();
    acpChatSessionController.stop(SESSION_ID);
    await expect(submit).resolves.toBe(false);
    expect(acpPromptSession).not.toHaveBeenCalled();
    expect(acpChatSessionActions.startPromptAttempt).not.toHaveBeenCalled();
    expect(acpChatSessionActions.clearPendingLocalPromptMessage).toHaveBeenCalledWith(
      SESSION_ID,
      promptMessage.id
    );
    replaying = false;
    loadResult.resolve(mockLoadResult());
    await load;
  });
  it('does not block the prompt on a message window load', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      session: loadedSession(),
      replaying: false,
    });
    let resolveWindow!: (value: unknown) => void;
    vi.mocked(acpLoadMessagesAround).mockReturnValueOnce(
      new Promise((resolve) => {
        resolveWindow = resolve;
      }) as never
    );
    const windowLoad = acpChatSessionController.loadMessageAround(SESSION_ID, 'msg-2');
    await vi.waitFor(() => expect(acpLoadMessagesAround).toHaveBeenCalledTimes(1));
    await expect(
      acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
        getCurrentSnapshot: () => snapshotWithActivePrompt(null),
        onFinish: vi.fn(),
      })
    ).resolves.toBe(true);
    expect(acpPromptSession).toHaveBeenCalledTimes(1);
    resolveWindow({ notifications: [], hasEarlier: false, hasLater: false });
    await windowLoad;
  });
  it('returns true when stop() cancels an in-flight prompt', async () => {
    let attemptId = '';
    let resolve!: (value: { stopReason: string }) => void;
    const snapshot = () => snapshotWithActivePrompt(attemptId || null);
    vi.mocked(acpPromptSession).mockReturnValueOnce(new Promise((r) => (resolve = r)) as never);
    vi.mocked(acpChatSessionActions.startPromptAttempt).mockImplementation((_sid, id) =>
      snapshotWithActivePrompt((attemptId = id))
    );
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(snapshot);
    let cancelled = false;
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation(
      (_sid, id, requestId) => {
        cancelled = true;
        return snapshotWithCancellation({
          attemptId: id,
          runId: 'run-1',
          phase: 'cancelling',
          requestId,
          cancelInFlight: true,
          promptSettled: false,
        });
      }
    );
    vi.mocked(acpChatSessionActions.settlePromptCancellation).mockImplementation((_sid, id) =>
      cancelled && id === attemptId ? snapshotWithActivePrompt(null) : undefined
    );
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);
    const accepted = acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish: vi.fn(),
    });
    await vi.waitFor(() => expect(acpPromptSession).toHaveBeenCalledTimes(1));
    void (acpChatSessionController.stop(SESSION_ID), resolve({ stopReason: 'cancelled' }));
    await expect(accepted).resolves.toBe(true);
    expect(acpChatSessionActions.startPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      attemptId,
      expect.any(String)
    );
    expect(acpCancelPrompt).toHaveBeenCalledWith(SESSION_ID, 'run-1');
  });

  it('rejects while a cancellation barrier is pending', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      pendingCancelPromptAttemptId: 'attempt-1',
    });

    await expect(
      acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
        getCurrentSnapshot: () => snapshotWithActivePrompt(null),
        onFinish: vi.fn(),
      })
    ).rejects.toThrow('Cannot submit while prompt cancellation is pending');

    expect(acpChatSessionActions.startPromptAttempt).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();
  });

  it.each([
    { code: -32603, message: 'Network error: connection refused', data: { reason: 'turn_failed' } },
    { code: -32000, message: 'Authentication required', data: { reason: 'turn_failed' } },
    { code: -32603, message: 'Error in agent response stream', data: undefined },
  ])(
    'reports a failed accepted turn without refusing the message ($code)',
    async ({ code, message, data }) => {
      vi.mocked(acpPromptSession).mockRejectedValueOnce({ code, message, data });
      const onFinish = vi.fn();
      const accepted = await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
        getCurrentSnapshot: () => snapshotWithActivePrompt(null),
        onFinish,
      });
      expect(accepted).toBe(true);
      expect(onFinish).toHaveBeenCalledWith({ status: 'failed', message });
    }
  );

  it('finishes a credits failure without a submit error', async () => {
    vi.mocked(acpChatSessionActions.isCurrentPromptAttempt).mockReturnValue(true);
    vi.mocked(acpPromptSession).mockRejectedValueOnce({
      code: -32603,
      message: 'Out of credits',
      data: { reason: 'credits_exhausted' },
    });
    const onFinish = vi.fn();

    const accepted = await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish,
    });

    expect(accepted).toBe(true);
    expect(acpChatSessionActions.appendLocalTranscriptMessage).toHaveBeenCalled();
    expect(onFinish).toHaveBeenCalledWith({ status: 'failed' });
  });

  it.each([
    [-32602, 'Session not found'],
    [-32000, 'Authentication required'],
  ])('reports prompt error %i as refused', async (code, message) => {
    vi.mocked(acpPromptSession).mockRejectedValueOnce(new RequestError(code, message));
    const onFinish = vi.fn();
    const accepted = await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish,
    });
    expect(accepted).toBe(false);
    expect(onFinish).toHaveBeenCalledWith({ status: 'failed', message: expect.any(String) });
  });

  it('keeps the message when a prompt fails with a transport error', async () => {
    vi.mocked(acpPromptSession).mockRejectedValueOnce(
      Object.assign(new Error('connection reset'), { name: 'NetworkError', code: 19 })
    );
    const onFinish = vi.fn();
    const accepted = await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish,
    });
    expect(accepted).toBe(true);
    expect(onFinish).toHaveBeenCalledWith({ status: 'failed', message: 'connection reset' });
  });
});

describe('acpChatSessionController.updateMessage', () => {
  beforeEach(() => {
    vi.resetAllMocks();
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(sessionInfoToSession).mockReturnValue(loadedSession());
    vi.mocked(acpTruncateSessionConversation).mockResolvedValue(undefined as never);
    vi.mocked(acpPromptSession).mockResolvedValue({ stopReason: 'end_turn' } as never);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(snapshotWithActivePrompt(null));
    vi.mocked(acpChatSessionStore.subscribe).mockReturnValue(vi.fn());
    vi.mocked(acpChatSessionActions.isCurrentPromptAttempt).mockReturnValue(true);
    vi.mocked(acpChatSessionActions.settlePromptCancellation).mockReturnValue(undefined);
    vi.mocked(pendingAcpPermissionRequestIds).mockReturnValue([]);
    vi.mocked(pendingAcpElicitationRequestIds).mockReturnValue([]);
    vi.mocked(acquireAcpPromptClient).mockResolvedValue({} as never);
  });

  it('rejects edits before truncating while cancellation is pending', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
      snapshotWithCancellation({
        attemptId: 'attempt-1',
        runId: 'run-1',
        phase: 'cancelStalled',
        requestId: 'request-1',
        cancelInFlight: false,
        promptSettled: false,
      })
    );
    const existingMessage = userMessage();
    const currentSnapshot: AcpChatSessionSnapshot = {
      ...snapshotWithActivePrompt(null),
      messages: [existingMessage],
    };

    await expect(
      acpChatSessionController.updateMessage(
        SESSION_ID,
        existingMessage.id,
        'Updated',
        'edit',
        [],
        {
          getCurrentSnapshot: () => currentSnapshot,
          onFinish: vi.fn(),
        }
      )
    ).rejects.toThrow('Cannot submit while prompt cancellation is pending');

    expect(acpChatSessionActions.setChatState).not.toHaveBeenCalledWith(
      SESSION_ID,
      ChatState.Thinking
    );
    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
    expect(acpChatSessionActions.setMessages).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();
  });

  it('refuses edits before truncating while a prompt is active', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
      snapshotWithActivePrompt('attempt-1')
    );
    const existingMessage = userMessage();
    const currentSnapshot: AcpChatSessionSnapshot = {
      ...snapshotWithActivePrompt('attempt-1'),
      messages: [existingMessage],
    };

    await expect(
      acpChatSessionController.updateMessage(
        SESSION_ID,
        existingMessage.id,
        'Updated',
        'edit',
        [],
        {
          getCurrentSnapshot: () => currentSnapshot,
          onFinish: vi.fn(),
        }
      )
    ).rejects.toThrow('Cannot update message while prompt is active');

    expect(acpChatSessionActions.setChatState).not.toHaveBeenCalledWith(
      SESSION_ID,
      ChatState.Thinking
    );
    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
    expect(acpChatSessionActions.setMessages).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();
  });

  it('rolls back an edit when the prompt cannot be dispatched', async () => {
    vi.mocked(acquireAcpPromptClient).mockRejectedValueOnce(
      new AcpClientAcquireError(new Error('no backend'))
    );
    const existingMessage = userMessage();
    const currentSnapshot = promptSnapshot(existingMessage);
    const accepted = await editMessage(existingMessage, currentSnapshot);
    expect(accepted).toBe(false);
    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
    expect(acpChatSessionActions.setMessages).toHaveBeenLastCalledWith(SESSION_ID, [existingMessage]);
    expect(acpChatSessionActions.setChatState).toHaveBeenLastCalledWith(SESSION_ID, ChatState.Idle);
    expect(acpPromptSession).not.toHaveBeenCalled();
  });
  it('keeps the truncated transcript when the prompt is refused after truncation', async () => {
    vi.mocked(acpPromptSession).mockRejectedValueOnce(new RequestError(-32602, 'Session not found'));
    const existingMessage = userMessage();
    const currentSnapshot = promptSnapshot(existingMessage);
    const accepted = await editMessage(existingMessage, currentSnapshot);
    expect(accepted).toBe(false);
    expect(acpTruncateSessionConversation).toHaveBeenCalled();
    expect(acpChatSessionActions.setMessages).toHaveBeenCalledTimes(3);
    expect(acpChatSessionActions.setMessages).toHaveBeenLastCalledWith(SESSION_ID, []);
    expect(acpChatSessionActions.setChatState).toHaveBeenLastCalledWith(SESSION_ID, ChatState.Idle);
  });
  it('reapplies the truncated transcript when a replay completes during an edit wait', async () => {
    const existingMessage = userMessage();
    const state = { replaying: false };
    const currentSnapshot = promptSnapshot(existingMessage, state);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(currentSnapshot);
    const client = deferred<never>();
    vi.mocked(acquireAcpPromptClient).mockReturnValueOnce(client.promise);
    const loadResult = deferred<ReturnType<typeof mockLoadResult>>();
    vi.mocked(acpLoadSession).mockReturnValueOnce(loadResult.promise);
    const editPromise = editMessage(existingMessage, currentSnapshot);
    await vi.waitFor(() => expect(acquireAcpPromptClient).toHaveBeenCalledTimes(1));
    const load = acpChatSessionController.loadSession(SESSION_ID, { force: true, background: true });
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(1));
    state.replaying = true;
    client.resolve({} as never);
    await vi.waitFor(() => expect(acpTruncateSessionConversation).toHaveBeenCalledTimes(1));
    state.replaying = false;
    loadResult.resolve(mockLoadResult());
    await load;
    await expect(editPromise).resolves.toBe(true);
    const finishOrder = vi.mocked(acpChatSessionActions.finishSessionLoad).mock.invocationCallOrder[0];
    expect(vi.mocked(acpChatSessionActions.setMessages).mock.invocationCallOrder.some((o) => o > finishOrder)).toBe(true);
    expect(acpPromptSession).toHaveBeenCalledTimes(1);
  });

  it('keeps truncated history without the unsent edit when Stop interrupts truncation', async () => {
    const existingMessage = userMessage();
    const currentSnapshot = promptSnapshot(existingMessage);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(currentSnapshot);
    const truncate = deferred<void>();
    vi.mocked(acpTruncateSessionConversation).mockReturnValueOnce(truncate.promise);

    const editPromise = acpChatSessionController.updateMessage(SESSION_ID, existingMessage.id, 'Updated', 'edit', [], { getCurrentSnapshot: currentSnapshot, onFinish: vi.fn() });
    await vi.waitFor(() => expect(acpTruncateSessionConversation).toHaveBeenCalledTimes(1));
    acpChatSessionController.stop(SESSION_ID);
    truncate.resolve();
    await expect(editPromise).resolves.toBe(false);
    expect(acpChatSessionActions.setMessages).toHaveBeenLastCalledWith(SESSION_ID, []);
    expect(acpPromptSession).not.toHaveBeenCalled();
  });

  it('keeps truncated history without the unsent edit when Stop cancels the wait after truncation', async () => {
    const existingMessage = userMessage();
    const state = { replaying: false };
    const currentSnapshot = promptSnapshot(existingMessage, state);
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(currentSnapshot);
    const truncate = deferred<void>();
    vi.mocked(acpTruncateSessionConversation).mockReturnValueOnce(truncate.promise);
    const loadResult = deferred<ReturnType<typeof mockLoadResult>>();
    vi.mocked(acpLoadSession).mockReturnValueOnce(loadResult.promise);

    const editPromise = acpChatSessionController.updateMessage(SESSION_ID, existingMessage.id, 'Updated', 'edit', [], { getCurrentSnapshot: currentSnapshot, onFinish: vi.fn() });
    await vi.waitFor(() => expect(acpTruncateSessionConversation).toHaveBeenCalledTimes(1));
    const load = acpChatSessionController.loadSession(SESSION_ID, { force: true, background: true });
    await vi.waitFor(() => expect(acpLoadSession).toHaveBeenCalledTimes(1));
    state.replaying = true;
    truncate.resolve();
    await Promise.resolve();
    await Promise.resolve();
    acpChatSessionController.stop(SESSION_ID);
    await expect(editPromise).resolves.toBe(false);
    expect(acpChatSessionActions.setMessages).toHaveBeenLastCalledWith(SESSION_ID, []);
    expect(acpPromptSession).not.toHaveBeenCalled();
    state.replaying = false;
    loadResult.resolve(mockLoadResult());
    await load;
  });

  it('waits for pending tool permission cancellation before truncating and rerunning', async () => {
    const existingMessage = userMessage();
    const permissionMessage = pendingToolPermissionMessage();
    const state = mockPendingToolPermissionCancellation(existingMessage, permissionMessage);

    const updatePromise = acpChatSessionController.updateMessage(
      SESSION_ID,
      existingMessage.id,
      'Updated',
      'edit',
      [],
      {
        getCurrentSnapshot: () => state.snapshot,
        onFinish: vi.fn(),
      }
    );

    await Promise.resolve();
    await Promise.resolve();

    expect(acpChatSessionActions.startPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      'attempt-1',
      expect.any(String)
    );
    expect(acpCancelPrompt).toHaveBeenCalledWith(SESSION_ID, 'run-1');
    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();

    state.snapshot = {
      ...snapshotWithActivePrompt(null),
      messages: [existingMessage, permissionMessage],
    };
    state.listener!(state.snapshot);
    await updatePromise;

    expect(acpTruncateSessionConversation).toHaveBeenCalledWith(
      SESSION_ID,
      existingMessage.created
    );
    expect(acpPromptSession).toHaveBeenCalled();
  });

  it('aborts a stalled edit without truncating the transcript', async () => {
    const existingMessage = userMessage();
    const permissionMessage = pendingToolPermissionMessage();
    const state = mockPendingToolPermissionCancellation(existingMessage, permissionMessage);

    const updatePromise = acpChatSessionController.updateMessage(
      SESSION_ID,
      existingMessage.id,
      'Updated',
      'edit',
      [],
      {
        getCurrentSnapshot: () => state.snapshot,
        onFinish: vi.fn(),
      }
    );
    await Promise.resolve();
    await Promise.resolve();
    state.listener!(
      snapshotWithCancellation({
        ...cancellingState('attempt-1', 'request-1'),
        phase: 'cancelStalled',
        cancelInFlight: false,
      })
    );

    await expect(updatePromise).rejects.toThrow(
      'Cannot update message because the active prompt could not be cancelled'
    );
    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
    expect(acpChatSessionActions.setMessages).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();
  });

  it('refuses edits while the transcript is replaying', async () => {
    const existingMessage = userMessage();
    const replayingSnapshot: AcpChatSessionSnapshot = {
      ...snapshotWithActivePrompt(null),
      messages: [existingMessage],
      replaying: true,
    };
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(replayingSnapshot);

    await expect(
      acpChatSessionController.updateMessage(
        SESSION_ID,
        existingMessage.id,
        'Updated',
        'edit',
        [],
        { getCurrentSnapshot: () => replayingSnapshot, onFinish: vi.fn() }
      )
    ).rejects.toThrow('Cannot update message while the transcript is replaying');

    await expect(
      acpChatSessionController.updateMessage(
        SESSION_ID,
        existingMessage.id,
        'Updated',
        'fork',
        [],
        { getCurrentSnapshot: () => replayingSnapshot, onFinish: vi.fn() }
      )
    ).rejects.toThrow('Cannot update message while the transcript is replaying');

    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();
    expect(acpForkSession).not.toHaveBeenCalled();
  });

  it('loads earlier messages and prepends them', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      sessionId: SESSION_ID,
      earlierCursor: 'msg-2',
      replaying: false,
    } as unknown as AcpChatSessionSnapshot);
    vi.mocked(acpLoadEarlierMessages).mockResolvedValue({
      notifications: [],
      hasEarlier: true,
      earlierCursor: 'msg-1',
    });

    await acpChatSessionController.loadEarlierMessages(SESSION_ID);

    expect(acpLoadEarlierMessages).toHaveBeenCalledWith(SESSION_ID, 'msg-2');
    expect(acpChatSessionActions.prependEarlierMessages).toHaveBeenCalledWith(
      SESSION_ID,
      [],
      true,
      'msg-1',
      'msg-2'
    );
  });

  type EarlierResult = { notifications: never[]; hasEarlier: boolean; earlierCursor: string };
  const earlierSnapshot = (earlierCursor: string | undefined, replaying = false) =>
    ({ sessionId: SESSION_ID, earlierCursor, replaying }) as unknown as AcpChatSessionSnapshot;
  const pendingEarlier = () => {
    let resolve!: (result: EarlierResult) => void;
    const promise = new Promise<EarlierResult>((res) => (resolve = res));
    return { promise, resolve };
  };

  it('deduplicates overlapping earlier message loads for the same session', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(earlierSnapshot('msg-2'));
    const pending = pendingEarlier();
    vi.mocked(acpLoadEarlierMessages).mockReturnValue(pending.promise);
    const firstLoad = acpChatSessionController.loadEarlierMessages(SESSION_ID);
    const secondLoad = acpChatSessionController.loadEarlierMessages(SESSION_ID);
    await Promise.resolve();
    expect(acpLoadEarlierMessages).toHaveBeenCalledTimes(1);

    pending.resolve({ notifications: [], hasEarlier: false, earlierCursor: 'msg-1' });
    await Promise.all([firstLoad, secondLoad]);
    expect(acpChatSessionActions.prependEarlierMessages).toHaveBeenCalledTimes(1);
    expect(acpChatSessionActions.prependEarlierMessages).toHaveBeenCalledWith(
      SESSION_ID,
      [],
      false,
      'msg-1',
      'msg-2'
    );
  });

  it('records earlier message load failures instead of rejecting', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(earlierSnapshot('msg-2'));
    vi.mocked(acpLoadEarlierMessages).mockRejectedValue(new Error('backend unavailable'));

    await expect(acpChatSessionController.loadEarlierMessages(SESSION_ID)).resolves.toBeUndefined();
    expect(acpChatSessionActions.setEarlierHistoryError).toHaveBeenLastCalledWith(
      SESSION_ID,
      'backend unavailable'
    );
    expect(acpChatSessionActions.prependEarlierMessages).not.toHaveBeenCalled();
  });

  it('discards earlier message pages when the transcript reloads while loading', async () => {
    const snapshot = earlierSnapshot('msg-2');
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(snapshot);
    const pending = pendingEarlier();
    vi.mocked(acpLoadEarlierMessages).mockReturnValue(pending.promise);
    const load = acpChatSessionController.loadEarlierMessages(SESSION_ID);
    await Promise.resolve();
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(earlierSnapshot('msg-3'));
    pending.resolve({ notifications: [], hasEarlier: false, earlierCursor: 'msg-1' });
    await load;
    expect(acpChatSessionActions.prependEarlierMessages).not.toHaveBeenCalled();
  });

  it('keeps an earlier message page when a reload starts while it is in flight', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(earlierSnapshot('msg-2'));
    const pending = pendingEarlier();
    vi.mocked(acpLoadEarlierMessages).mockReturnValue(pending.promise);
    const load = acpChatSessionController.loadEarlierMessages(SESSION_ID);
    await Promise.resolve();
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(earlierSnapshot('msg-2', true));
    pending.resolve({ notifications: [], hasEarlier: true, earlierCursor: 'msg-1' });
    await load;
    expect(acpChatSessionActions.prependEarlierMessages).toHaveBeenCalledWith(
      SESSION_ID,
      [],
      true,
      'msg-1',
      'msg-2'
    );
  });
  it('does not load earlier messages while replaying or without a cursor', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(earlierSnapshot('msg-2', true));
    await acpChatSessionController.loadEarlierMessages(SESSION_ID);
    expect(acpLoadEarlierMessages).not.toHaveBeenCalled();

    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(earlierSnapshot(undefined));
    await acpChatSessionController.loadEarlierMessages(SESSION_ID);
    expect(acpLoadEarlierMessages).not.toHaveBeenCalled();
  });
  it('queues message window loads and ignores stale results', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({ replaying: false } as never);
    let resolveFirst!: (value: unknown) => void;
    const first = new Promise((resolve) => (resolveFirst = resolve));
    const result = {
      notifications: [],
      hasEarlier: true,
      hasLater: false,
      earliestCursor: 'msg-1',
    };
    vi.mocked(acpLoadMessagesAround)
      .mockReturnValueOnce(first as never)
      .mockResolvedValueOnce(result as never);
    let current = true;
    const firstLoad = acpChatSessionController.loadMessageAround(
      SESSION_ID,
      'msg-2',
      () => current
    );
    const secondLoad = acpChatSessionController.loadMessageAround(
      SESSION_ID,
      'msg-2',
      () => current
    );
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(acpLoadMessagesAround).toHaveBeenCalledTimes(1);
    resolveFirst(result);
    await Promise.all([firstLoad, secondLoad]);
    expect(acpLoadMessagesAround).toHaveBeenCalledTimes(2);
    expect(acpChatSessionActions.applyMessageWindow).toHaveBeenCalledTimes(2);
    vi.mocked(acpLoadMessagesAround).mockReset();
    vi.mocked(acpChatSessionActions.applyMessageWindow).mockReset();
    let finish!: (value: unknown) => void;
    vi.mocked(acpLoadMessagesAround).mockReturnValueOnce(
      new Promise((resolve) => (finish = resolve)) as never
    );
    const stale = acpChatSessionController.loadMessageAround(SESSION_ID, 'msg-2', () => current);
    current = false;
    finish(result);
    await stale;
    expect(acpChatSessionActions.applyMessageWindow).not.toHaveBeenCalled();
  });
  it('allows explicit restore in windowed mode and loads latest with leaveWindow', async () => {
    vi.mocked(isAcpSessionLoadInFlight).mockReturnValue(false);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      windowed: true,
      replaying: false,
      fullHistory: false,
      chatState: ChatState.Idle,
    } as never);
    vi.mocked(acpLoadSession).mockResolvedValue(mockLoadResult());
    vi.mocked(acpGetSessionListItem).mockResolvedValue({ messageCount: 0 } as never);
    await acpChatSessionController.restoreSession(SESSION_ID);
    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID);
    await acpChatSessionController.loadLatest(SESSION_ID);
    expect(acpChatSessionActions.startSessionLoad).toHaveBeenCalledWith(SESSION_ID);
    expect(acpLoadSession).toHaveBeenCalledWith(SESSION_ID);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      windowed: true,
      replaying: false,
      fullHistory: false,
      chatState: ChatState.Streaming,
    } as never);
    await acpChatSessionController.loadLatest(SESSION_ID);
    expect(acpChatSessionActions.startSessionLoad).toHaveBeenCalledTimes(2);
  });
});
