import { RequestError } from '@agentclientprotocol/sdk/unstable';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { Message } from '../../types/message';
import { ChatState } from '../../types/chatState';
import type { Session } from '../../types/session';
import {
  acpChatSessionController,
  activeRunIdFromError,
  PROMPT_CANCEL_SETTLE_TIMEOUT_MS,
} from '../chatSessionController';
import {
  acpChatSessionActions,
  acpChatSessionStore,
  type AcpChatSessionSnapshot,
} from '../chatSessionStore';
import { acpCancelPrompt, acpPromptSession, acpSteerSession } from '../prompt';
import {
  requestAcpPermission,
  resolveAcpPermissionRequest,
} from '../permissionRequests';
import { requestAcpElicitation } from '../elicitationRequests';
import {
  acpForkSession,
  acpGetSessionListItem,
  acpLoadEarlierMessages,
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
    addPendingLocalSteerMessage: vi.fn(),
    clearActivePromptAttempt: vi.fn(),
    startPromptCancellation: vi.fn(),
    clearPromptCancellation: vi.fn(),
    restorePromptCancellation: vi.fn(),
    waitForPromptCancellation: vi.fn(),
    setChatState: vi.fn(),
    setSessionActiveRunId: vi.fn(),
    setSessionMetadata: vi.fn(),
    setSessionLoadError: vi.fn(),
    applyPermissionRequest: vi.fn(),
    cancelPermissionRequest: vi.fn(),
    applyElicitationRequest: vi.fn(),
    setElicitationStatus: vi.fn(),
    resolveUserInputRequest: vi.fn(),
  },
  acpPermissionUserInputRequestId: (toolCallId: string) => `permission:${toolCallId}`,
  acpElicitationUserInputRequestId: (elicitationId: string) => `elicitation:${elicitationId}`,
}));

vi.mock('../sessions', () => ({
  acpGetSessionListItem: vi.fn(),
  acpLoadEarlierMessages: vi.fn(),
  acpLoadSession: vi.fn(),
  isAcpSessionLoadInFlight: vi.fn(),
  sessionInfoToSession: vi.fn(),
  acpForkSession: vi.fn(),
  acpTruncateSessionConversation: vi.fn(),
}));

vi.mock('../prompt', () => ({
  acpCancelPrompt: vi.fn(),
  acpPromptSession: vi.fn(),
  acpSteerSession: vi.fn(),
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
});

describe("acpChatSessionController.submitMessage into another client's run", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(snapshotWithActivePrompt(null));
    vi.mocked(acpChatSessionStore.subscribe).mockReturnValue(vi.fn());
    vi.mocked(acpChatSessionActions.clearPromptCancellation).mockReturnValue(undefined);
    vi.mocked(acpChatSessionActions.finishPromptAttemptIfCurrent).mockReturnValue(true);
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
    vi.clearAllMocks();
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);
  });

  it('marks cancellation pending while clearing visible prompt activity', () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
      snapshotWithActivePrompt('attempt-1')
    );

    acpChatSessionController.stop(SESSION_ID);

    expect(acpChatSessionActions.startPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      'attempt-1'
    );
    expect(acpCancelPrompt).toHaveBeenCalledWith(SESSION_ID);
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
      'attempt-1'
    );
    expect(acpCancelPrompt).toHaveBeenCalledWith(SESSION_ID);
    expect(acpChatSessionActions.setChatState).not.toHaveBeenCalled();
  });

  it('restores prompt tracking when the cancel request rejects', async () => {
    vi.useFakeTimers();
    try {
      const sessionId = 'cancel-reject-session';
      vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
        snapshotWithActivePrompt('attempt-1')
      );
      vi.mocked(acpCancelPrompt).mockRejectedValue(new Error('cancel failed'));
      vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
        new Promise(() => {})
      );
      void requestAcpPermission({
        sessionId,
        toolCall: { toolCallId: 'tool-call-1' },
        options: [],
      } as never);

      acpChatSessionController.stop(sessionId);
      for (let tick = 0; tick < 8; tick++) await Promise.resolve();

      expect(acpChatSessionActions.restorePromptCancellation).toHaveBeenCalledWith(
        sessionId,
        'attempt-1'
      );
      expect(acpChatSessionActions.clearPromptCancellation).not.toHaveBeenCalled();
      expect(acpChatSessionActions.clearActivePromptAttempt).not.toHaveBeenCalled();
      expect(acpChatSessionActions.cancelPermissionRequest).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it('abandons a timed-out cancellation once and ignores a late cancel rejection', async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
        snapshotWithActivePrompt('attempt-1')
      );
      vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
        new Promise(() => {})
      );
      vi.mocked(acpChatSessionActions.clearPromptCancellation).mockReturnValue(
        snapshotWithActivePrompt(null)
      );
      let rejectCancel!: (error: Error) => void;
      vi.mocked(acpCancelPrompt).mockReturnValue(
        new Promise((_resolve, reject) => {
          rejectCancel = reject;
        })
      );

      acpChatSessionController.stop(SESSION_ID);
      await vi.advanceTimersByTimeAsync(PROMPT_CANCEL_SETTLE_TIMEOUT_MS);

      expect(acpChatSessionActions.clearPromptCancellation).toHaveBeenCalledTimes(1);
      expect(acpChatSessionActions.clearPromptCancellation).toHaveBeenCalledWith(
        SESSION_ID,
        'attempt-1'
      );
      expect(acpChatSessionActions.clearActivePromptAttempt).not.toHaveBeenCalled();

      rejectCancel(new Error('late cancel failure'));
      await Promise.resolve();

      expect(acpChatSessionActions.clearPromptCancellation).toHaveBeenCalledTimes(1);
      expect(acpChatSessionActions.clearActivePromptAttempt).not.toHaveBeenCalled();
      expect(acpChatSessionActions.restorePromptCancellation).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it('cancels late requests arriving after cancel acceptance when settlement times out', async () => {
    vi.useFakeTimers();
    try {
      const sessionId = 'late-request-timeout-session';
      const activeSnapshot = snapshotWithActivePrompt('attempt-1');
      const pendingSnapshot: AcpChatSessionSnapshot = {
        ...activeSnapshot,
        activePromptAttemptId: null,
        pendingCancelPromptAttemptId: 'attempt-1',
      };
      let snapshot = activeSnapshot;
      vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(() => snapshot);
      vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation(() => {
        snapshot = pendingSnapshot;
        return pendingSnapshot;
      });
      vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);
      vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
        new Promise(() => {})
      );

      acpChatSessionController.stop(sessionId);
      for (let tick = 0; tick < 8; tick++) await Promise.resolve();
      expect(acpChatSessionActions.cancelPermissionRequest).not.toHaveBeenCalled();

      void requestAcpPermission({
        sessionId,
        toolCall: { toolCallId: 'tool-call-late' },
        options: [],
      } as never);
      void requestAcpElicitation({
        mode: 'form',
        sessionId,
        message: 'Choose a project',
        requestedSchema: { type: 'object', properties: {} },
      } as never);

      await vi.advanceTimersByTimeAsync(PROMPT_CANCEL_SETTLE_TIMEOUT_MS);

      expect(acpChatSessionActions.cancelPermissionRequest).toHaveBeenCalledWith(
        sessionId,
        'tool-call-late',
        expect.any(String)
      );
      expect(acpChatSessionActions.setElicitationStatus).toHaveBeenCalledWith(
        sessionId,
        expect.stringMatching(/^acp_elicitation_/),
        'cancelled'
      );
      expect(acpChatSessionActions.resolveUserInputRequest).toHaveBeenCalled();
      expect(acpChatSessionActions.clearPromptCancellation).toHaveBeenCalledWith(
        sessionId,
        'attempt-1'
      );
    } finally {
      vi.useRealTimers();
    }
  });

  it('ignores a late cancel acceptance after the cancellation barrier cleared', async () => {
    vi.useFakeTimers();
    try {
      const sessionId = 'late-cancel-acceptance-session';
      const activeSnapshot = snapshotWithActivePrompt('attempt-1');
      const pendingSnapshot: AcpChatSessionSnapshot = {
        ...activeSnapshot,
        activePromptAttemptId: null,
        pendingCancelPromptAttemptId: 'attempt-1',
      };
      const clearedSnapshot: AcpChatSessionSnapshot = {
        ...activeSnapshot,
        activePromptAttemptId: 'attempt-2',
        chatState: ChatState.Idle,
      };
      let snapshot = activeSnapshot;
      vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(() => snapshot);
      vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation(() => {
        snapshot = pendingSnapshot;
        return pendingSnapshot;
      });
      vi.mocked(acpChatSessionActions.clearPromptCancellation).mockImplementation(() => {
        snapshot = clearedSnapshot;
        return clearedSnapshot;
      });
      vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
        new Promise(() => {})
      );
      let resolveCancel!: () => void;
      vi.mocked(acpCancelPrompt).mockReturnValue(
        new Promise((resolve) => {
          resolveCancel = resolve;
        })
      );

      acpChatSessionController.stop(sessionId);
      await vi.advanceTimersByTimeAsync(PROMPT_CANCEL_SETTLE_TIMEOUT_MS);
      expect(acpChatSessionActions.clearPromptCancellation).toHaveBeenCalledWith(
        sessionId,
        'attempt-1'
      );

      void requestAcpPermission({
        sessionId,
        toolCall: { toolCallId: 'tool-call-new' },
        options: [],
      } as never);
      resolveCancel();
      for (let tick = 0; tick < 8; tick++) await Promise.resolve();

      expect(acpChatSessionActions.cancelPermissionRequest).not.toHaveBeenCalled();
      expect(acpChatSessionActions.setElicitationStatus).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it('gives settlement a fresh timeout after a slow cancel request', async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
        snapshotWithActivePrompt('attempt-1')
      );
      vi.mocked(acpChatSessionActions.clearPromptCancellation).mockReturnValue(
        snapshotWithActivePrompt(null)
      );
      let resolveCancel!: () => void;
      let resolveSettled!: () => void;
      vi.mocked(acpCancelPrompt).mockReturnValue(
        new Promise((resolve) => {
          resolveCancel = resolve;
        })
      );
      vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
        new Promise((resolve) => {
          resolveSettled = resolve;
        })
      );

      acpChatSessionController.stop(SESSION_ID);
      await vi.advanceTimersByTimeAsync(PROMPT_CANCEL_SETTLE_TIMEOUT_MS - 500);
      resolveCancel();
      await Promise.resolve();
      await vi.advanceTimersByTimeAsync(2_000);
      resolveSettled();
      await Promise.resolve();
      await Promise.resolve();

      expect(acpChatSessionActions.clearPromptCancellation).not.toHaveBeenCalled();
      expect(acpChatSessionActions.clearActivePromptAttempt).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(['reject', 'timeout'] as const)(
    'preserves a newer active run when cancellation ends by %s',
    async (ending) => {
      vi.useFakeTimers();
      try {
        const activeRunSnapshot = {
          ...snapshotWithActivePrompt(null),
          activeRunId: 'run-2',
          chatState: ChatState.Streaming,
        };
        vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(
          snapshotWithActivePrompt('attempt-1')
        );
        vi.mocked(acpChatSessionActions.clearPromptCancellation).mockReturnValue(
          activeRunSnapshot
        );
        vi.mocked(acpCancelPrompt).mockReturnValue(
          ending === 'reject'
            ? Promise.reject(new Error('cancel failed'))
            : new Promise(() => {})
        );
        vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
          new Promise(() => {})
        );

        acpChatSessionController.stop(SESSION_ID);
        if (ending === 'timeout') {
          await vi.advanceTimersByTimeAsync(PROMPT_CANCEL_SETTLE_TIMEOUT_MS);
        }
        for (let i = 0; i < 8; i++) await Promise.resolve();

        if (ending === 'reject') {
          expect(acpChatSessionActions.restorePromptCancellation).toHaveBeenCalledWith(
            SESSION_ID,
            'attempt-1'
          );
          expect(acpChatSessionActions.clearPromptCancellation).not.toHaveBeenCalled();
        } else {
          expect(acpChatSessionActions.clearPromptCancellation).toHaveBeenCalledWith(
            SESSION_ID,
            'attempt-1'
          );
          expect(acpChatSessionActions.restorePromptCancellation).not.toHaveBeenCalled();
        }
        expect(acpChatSessionActions.clearActivePromptAttempt).not.toHaveBeenCalled();
      } finally {
        vi.useRealTimers();
      }
    }
  );

  it('blocks approving a pending permission request while the stop cancellation is pending', async () => {
    const sessionId = 'stop-pending-approval-session';
    const activeSnapshot = snapshotWithActivePrompt('attempt-1');
    let snapshot: AcpChatSessionSnapshot = activeSnapshot;
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(() => snapshot);
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation(() => {
      snapshot = {
        ...activeSnapshot,
        activePromptAttemptId: null,
        pendingCancelPromptAttemptId: 'attempt-1',
      };
      return snapshot;
    });
    let resolveCancel!: () => void;
    vi.mocked(acpCancelPrompt).mockReturnValue(
      new Promise((resolve) => {
        resolveCancel = resolve;
      })
    );
    vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
      new Promise(() => {})
    );
    const approval = requestAcpPermission({
      sessionId,
      toolCall: { toolCallId: 'tool-call-1' },
      options: [],
    } as never);
    const applied = vi.mocked(acpChatSessionActions.applyPermissionRequest).mock.calls[0][0];

    acpChatSessionController.stop(sessionId);

    expect(
      resolveAcpPermissionRequest(sessionId, 'tool-call-1', applied.generation, 'allow_once')
    ).toBe(false);
    await Promise.resolve();
    expect(acpChatSessionActions.cancelPermissionRequest).not.toHaveBeenCalled();

    resolveCancel();
    await Promise.resolve();
    await Promise.resolve();

    expect(acpChatSessionActions.cancelPermissionRequest).toHaveBeenCalledWith(
      sessionId,
      'tool-call-1',
      expect.any(String)
    );
    await expect(approval).resolves.toEqual({ outcome: { outcome: 'cancelled' } });
  });
});

describe('acpChatSessionController.submitMessage', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(snapshotWithActivePrompt(null));
    vi.mocked(acpPromptSession).mockResolvedValue({ stopReason: 'cancelled' } as never);
    vi.mocked(acpChatSessionActions.clearPromptCancellation).mockReturnValue(undefined);
    vi.mocked(acpChatSessionActions.finishPromptAttemptIfCurrent).mockReturnValue(true);
  });

  it('clears a pending cancellation barrier when the original prompt settles', async () => {
    vi.mocked(acpChatSessionActions.clearPromptCancellation).mockReturnValueOnce(
      snapshotWithActivePrompt(null)
    );
    const onFinish = vi.fn();

    const accepted = await acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish,
    });

    expect(accepted).toBe(true);
    expect(acpChatSessionActions.clearPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      expect.any(String)
    );
    expect(acpChatSessionActions.finishPromptAttemptIfCurrent).not.toHaveBeenCalled();
    expect(onFinish).not.toHaveBeenCalled();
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
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation(snapshot);
    vi.mocked(acpChatSessionActions.clearPromptCancellation).mockImplementation((_sid, id) =>
      id === attemptId ? snapshotWithActivePrompt(null) : undefined
    );
    const accepted = acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish: vi.fn(),
    });
    await Promise.resolve();
    void (acpChatSessionController.stop(SESSION_ID), resolve({ stopReason: 'cancelled' }));
    await expect(accepted).resolves.toBe(true);
    expect(acpChatSessionActions.startPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      attemptId
    );
  });

  it.each([
    { label: 'before cancel acceptance', cancelAccepted: false, toolCallId: 'tool-call-1' },
    { label: 'after a late request', cancelAccepted: true, toolCallId: 'tool-call-late' },
  ])('cancels pending requests on settlement $label', async ({ cancelAccepted, toolCallId }) => {
    let attemptId = '';
    let storedSnapshot = snapshotWithActivePrompt(null);
    let resolvePrompt!: (value: { stopReason: string }) => void;
    let resolveSettled!: () => void;
    vi.mocked(acpPromptSession).mockReturnValueOnce(new Promise((r) => (resolvePrompt = r)) as never);
    vi.mocked(acpChatSessionActions.startPromptAttempt).mockImplementation((_sid, id) => {
      attemptId = id;
      storedSnapshot = snapshotWithActivePrompt(id);
      return storedSnapshot;
    });
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(() => storedSnapshot);
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation((_sid, id) => {
      storedSnapshot = { ...snapshotWithActivePrompt(null), pendingCancelPromptAttemptId: id };
      return storedSnapshot;
    });
    vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockImplementation(
      () => new Promise((resolve) => (resolveSettled = resolve))
    );
    vi.mocked(acpChatSessionActions.clearPromptCancellation).mockImplementation((_sid, id) => {
      if (id !== attemptId) return undefined;
      storedSnapshot = snapshotWithActivePrompt(null);
      resolveSettled();
      return storedSnapshot;
    });
    vi.mocked(acpCancelPrompt).mockReturnValue(
      cancelAccepted ? Promise.resolve(undefined) : new Promise(() => {})
    );

    const createRequests = () => ({
      permission: requestAcpPermission({
        sessionId: SESSION_ID,
        toolCall: { toolCallId },
      } as never),
      elicitation: requestAcpElicitation({
        mode: 'form',
        sessionId: SESSION_ID,
        message: 'Choose',
        requestedSchema: { type: 'object', properties: {} },
      } as never),
    });
    const submitted = acpChatSessionController.submitMessage(SESSION_ID, userMessage(), {
      getCurrentSnapshot: () => snapshotWithActivePrompt(null),
      onFinish: vi.fn(),
    });
    await Promise.resolve();
    let requests = cancelAccepted ? undefined : createRequests();
    acpChatSessionController.stop(SESSION_ID);
    if (cancelAccepted) {
      for (let tick = 0; tick < 8; tick++) await Promise.resolve();
      requests = createRequests();
    }
    resolvePrompt({ stopReason: 'cancelled' });
    const { permission, elicitation } = requests!;

    await expect(submitted).resolves.toBe(true);
    await expect(permission).resolves.toEqual({ outcome: { outcome: 'cancelled' } });
    await expect(elicitation).resolves.toEqual({ action: 'cancel' });
    expect(acpChatSessionActions.cancelPermissionRequest).toHaveBeenCalledWith(
      SESSION_ID,
      toolCallId,
      expect.any(String)
    );
    expect(acpChatSessionActions.setElicitationStatus).toHaveBeenCalledWith(
      SESSION_ID,
      expect.stringMatching(/^acp_elicitation_/),
      'cancelled'
    );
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
    expect(acpChatSessionActions.setMessages).toHaveBeenCalled();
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
    vi.clearAllMocks();
    vi.mocked(acpTruncateSessionConversation).mockResolvedValue(undefined as never);
    vi.mocked(acpPromptSession).mockResolvedValue({ stopReason: 'end_turn' } as never);
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(snapshotWithActivePrompt(null));
    vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockResolvedValue(undefined);
  });

  it('rejects edits before truncating while cancellation is pending', async () => {
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue({
      ...snapshotWithActivePrompt(null),
      pendingCancelPromptAttemptId: 'attempt-1',
    });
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

  it('ignores edits before truncating while a prompt is active', async () => {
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
    ).resolves.toBeUndefined();

    expect(acpChatSessionActions.setChatState).not.toHaveBeenCalledWith(
      SESSION_ID,
      ChatState.Thinking
    );
    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
    expect(acpChatSessionActions.setMessages).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();
  });

  it('waits for pending tool permission cancellation before truncating and rerunning', async () => {
    const existingMessage = userMessage();
    const permissionMessage = pendingToolPermissionMessage();
    const activeSnapshot: AcpChatSessionSnapshot = {
      ...snapshotWithActivePrompt('attempt-1'),
      chatState: ChatState.WaitingForUserInput,
      messages: [existingMessage, permissionMessage],
    };
    let storedSnapshot = activeSnapshot;
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(() => storedSnapshot);
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockReturnValue({
      ...activeSnapshot,
      activePromptAttemptId: null,
      pendingCancelPromptAttemptId: 'attempt-1',
    });
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);

    let resolvePromptCancellation: () => void;
    const promptCancellationSettled = new Promise<void>((resolve) => {
      resolvePromptCancellation = resolve;
    });
    vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
      promptCancellationSettled
    );

    const updatePromise = acpChatSessionController.updateMessage(
      SESSION_ID,
      existingMessage.id,
      'Updated',
      'edit',
      [],
      {
        getCurrentSnapshot: () => activeSnapshot,
        onFinish: vi.fn(),
      }
    );

    await Promise.resolve();
    await Promise.resolve();

    expect(acpCancelPrompt).toHaveBeenCalledWith(SESSION_ID);
    expect(acpChatSessionActions.waitForPromptCancellation).toHaveBeenCalledWith(
      SESSION_ID,
      'attempt-1'
    );
    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
    expect(acpPromptSession).not.toHaveBeenCalled();

    storedSnapshot = {
      ...snapshotWithActivePrompt(null),
      messages: [existingMessage, permissionMessage],
    };
    resolvePromptCancellation!();
    await updatePromise;

    expect(acpTruncateSessionConversation).toHaveBeenCalledWith(
      SESSION_ID,
      existingMessage.created
    );
    expect(acpPromptSession).toHaveBeenCalled();
    expect(acpChatSessionActions.clearPromptCancellation).not.toHaveBeenCalledWith(
      SESSION_ID,
      'attempt-1'
    );
  });

  it('cancels pending permission requests before waiting for prompt cancellation', async () => {
    const existingMessage = userMessage();
    const activeSnapshot: AcpChatSessionSnapshot = {
      ...snapshotWithActivePrompt('attempt-1'),
      chatState: ChatState.WaitingForUserInput,
      messages: [existingMessage, pendingToolPermissionMessage()],
    };
    const pendingSnapshot: AcpChatSessionSnapshot = {
      ...activeSnapshot,
      activePromptAttemptId: null,
      pendingCancelPromptAttemptId: 'attempt-1',
    };
    let storedSnapshot = activeSnapshot;
    vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(() => storedSnapshot);
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockImplementation(() => {
      storedSnapshot = pendingSnapshot;
      return pendingSnapshot;
    });
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);

    let resolveSettled!: () => void;
    vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
      new Promise<void>((resolve) => {
        resolveSettled = resolve;
      })
    );
    vi.mocked(acpChatSessionActions.cancelPermissionRequest).mockImplementation(() => {
      storedSnapshot = {
        ...pendingSnapshot,
        pendingCancelPromptAttemptId: null,
        chatState: ChatState.Idle,
      };
      resolveSettled();
      return undefined;
    });
    void requestAcpPermission({
      sessionId: SESSION_ID,
      toolCall: { toolCallId: 'tool-call-1' },
      options: [],
    } as never);

    await acpChatSessionController.updateMessage(
      SESSION_ID,
      existingMessage.id,
      'Updated',
      'edit',
      [],
      {
        getCurrentSnapshot: () => activeSnapshot,
        onFinish: vi.fn(),
      }
    );

    expect(acpChatSessionActions.cancelPermissionRequest).toHaveBeenCalledWith(
      SESSION_ID,
      'tool-call-1',
      expect.any(String)
    );
    expect(acpTruncateSessionConversation).toHaveBeenCalled();
  });

  it('restores prompt tracking and keeps pending requests when edit cancellation rejects', async () => {
    const sessionId = 'edit-cancel-fail-session';
    const existingMessage = userMessage();
    const permissionMessage = pendingToolPermissionMessage();
    const activeSnapshot: AcpChatSessionSnapshot = {
      ...snapshotWithActivePrompt('attempt-1'),
      chatState: ChatState.WaitingForUserInput,
      messages: [existingMessage, permissionMessage],
    };
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(activeSnapshot);
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockReturnValue({
      ...activeSnapshot,
      activePromptAttemptId: null,
      pendingCancelPromptAttemptId: 'attempt-1',
    });
    vi.mocked(acpCancelPrompt).mockRejectedValue(new Error('cancel failed'));
    vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
      new Promise(() => {})
    );
    void requestAcpPermission({
      sessionId,
      toolCall: { toolCallId: 'tool-call-1' },
      options: [],
    } as never);

    await expect(
      acpChatSessionController.updateMessage(
        sessionId,
        existingMessage.id,
        'Updated',
        'edit',
        [],
        {
          getCurrentSnapshot: () => activeSnapshot,
          onFinish: vi.fn(),
        }
      )
    ).rejects.toThrow('active prompt could not be cancelled');

    expect(acpChatSessionActions.restorePromptCancellation).toHaveBeenCalledWith(
      sessionId,
      'attempt-1'
    );
    expect(acpChatSessionActions.clearPromptCancellation).not.toHaveBeenCalled();
    expect(acpChatSessionActions.cancelPermissionRequest).not.toHaveBeenCalled();
    expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
  });

  it.each(['resolves', 'rejects'] as const)(
    'applies the edit when the prompt settles before the cancel request %s',
    async (ending) => {
      const existingMessage = userMessage();
      const permissionMessage = pendingToolPermissionMessage();
      const activeSnapshot: AcpChatSessionSnapshot = {
        ...snapshotWithActivePrompt('attempt-1'),
        chatState: ChatState.WaitingForUserInput,
        messages: [existingMessage, permissionMessage],
      };
      let storedSnapshot = activeSnapshot;
      vi.mocked(acpChatSessionStore.getSnapshot).mockImplementation(() => storedSnapshot);
      vi.mocked(acpChatSessionActions.startPromptCancellation).mockReturnValue({
        ...activeSnapshot,
        activePromptAttemptId: null,
        pendingCancelPromptAttemptId: 'attempt-1',
      });
      let rejectCancel!: (error: Error) => void;
      vi.mocked(acpCancelPrompt).mockReturnValue(
        new Promise((_resolve, reject) => {
          rejectCancel = reject;
        })
      );
      let resolveSettled!: () => void;
      vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
        new Promise<void>((resolve) => {
          resolveSettled = resolve;
        })
      );

      const updatePromise = acpChatSessionController.updateMessage(
        SESSION_ID,
        existingMessage.id,
        'Updated',
        'edit',
        [],
        { getCurrentSnapshot: () => activeSnapshot, onFinish: vi.fn() }
      );
      await Promise.resolve();
      storedSnapshot = {
        ...snapshotWithActivePrompt(null),
        messages: [existingMessage, permissionMessage],
      };
      resolveSettled();
      await Promise.resolve();
      if (ending === 'rejects') rejectCancel(new Error('cancel failed'));

      await expect(updatePromise).resolves.toBeUndefined();
      expect(acpTruncateSessionConversation).toHaveBeenCalled();
    }
  );

  it('abandons the prompt and does not truncate when cancellation times out', async () => {
    const existingMessage = userMessage();
    const activeSnapshot: AcpChatSessionSnapshot = {
      ...snapshotWithActivePrompt('attempt-1'),
      chatState: ChatState.WaitingForUserInput,
      messages: [existingMessage, pendingToolPermissionMessage()],
    };
    vi.mocked(acpChatSessionStore.getSnapshot).mockReturnValue(activeSnapshot);
    vi.mocked(acpChatSessionActions.startPromptCancellation).mockReturnValue({
      ...activeSnapshot,
      activePromptAttemptId: null,
      pendingCancelPromptAttemptId: 'attempt-1',
    });
    vi.mocked(acpChatSessionActions.clearPromptCancellation).mockReturnValue(
      snapshotWithActivePrompt(null)
    );
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);
    vi.mocked(acpChatSessionActions.waitForPromptCancellation).mockReturnValue(
      new Promise<void>(() => {})
    );

    vi.useFakeTimers();
    try {
      const updatePromise = acpChatSessionController.updateMessage(
        SESSION_ID,
        existingMessage.id,
        'Updated',
        'edit',
        [],
        { getCurrentSnapshot: () => activeSnapshot, onFinish: vi.fn() }
      );
      const expectation = expect(updatePromise).rejects.toThrow('did not stop in time');
      await vi.advanceTimersByTimeAsync(PROMPT_CANCEL_SETTLE_TIMEOUT_MS);
      await expectation;

      expect(acpChatSessionActions.clearPromptCancellation).toHaveBeenCalledWith(
        SESSION_ID,
        'attempt-1'
      );
      expect(acpChatSessionActions.clearActivePromptAttempt).not.toHaveBeenCalled();
      expect(acpChatSessionActions.restorePromptCancellation).not.toHaveBeenCalled();
      expect(acpTruncateSessionConversation).not.toHaveBeenCalled();
      expect(acpPromptSession).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it('ignores edits while the transcript is replaying', async () => {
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
    ).resolves.toBeUndefined();

    await expect(
      acpChatSessionController.updateMessage(
        SESSION_ID,
        existingMessage.id,
        'Updated',
        'fork',
        [],
        { getCurrentSnapshot: () => replayingSnapshot, onFinish: vi.fn() }
      )
    ).resolves.toBeUndefined();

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
});
