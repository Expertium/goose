import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  snapshot: undefined as unknown,
  submitMessage: vi.fn(),
  loadSession: vi.fn(),
  loadLatest: vi.fn(),
  restoreSession: vi.fn(),
  retryStop: vi.fn(),
  updateMessage: vi.fn(),
  getSessionListItem: vi.fn(),
  setMessages: vi.fn(),
  setSessionActiveRunId: vi.fn(),
  toastError: vi.fn(),
}));
vi.mock('../toasts', () => ({ toastError: mocks.toastError }));

vi.mock('../acp/chatSessionController', () => ({
  acpChatSessionController: {
    submitMessage: mocks.submitMessage,
    loadSession: mocks.loadSession,
    loadLatest: mocks.loadLatest,
    restoreSession: mocks.restoreSession,
    retryStop: mocks.retryStop,
    updateMessage: mocks.updateMessage,
  },
}));

vi.mock('../acp/chatSessionStore', () => ({
  useAcpChatSessionSnapshot: () => mocks.snapshot,
  acpChatSessionStore: { getSnapshot: () => mocks.snapshot },
  acpChatSessionActions: {
    setMessages: mocks.setMessages,
    setSessionActiveRunId: mocks.setSessionActiveRunId,
  },
}));

vi.mock('../acp/sessions', () => ({
  acpGetSessionListItem: mocks.getSessionListItem,
}));

vi.mock('../acp/acpConnection', () => ({
  isAcpRecovering: () => false,
}));

import { useChatSession } from './useChatSession';
import { IntlTestWrapper } from '../i18n/test-utils';
import { ChatState } from '../types/chatState';
import { createUserMessage, type Message } from '../types/message';

function assistantMessage(text: string): Message {
  return {
    id: 'assistant-1',
    role: 'assistant',
    created: 0,
    content: [{ type: 'text', text }],
    metadata: { userVisible: true, agentVisible: true },
  };
}

function renderChatSession(
  messages: Message[],
  overrides: Record<string, unknown> = {},
  params: { isActive?: boolean } = {}
) {
  mocks.snapshot = {
    session: { id: 'sess-1', message_count: messages.length },
    messages,
    chatState: ChatState.Idle,
    sessionLoadError: undefined,
    sessionRefreshError: undefined,
    replaying: false,
    activePromptAttemptId: null,
    pendingCancelPromptAttemptId: null,
    activeRunId: null,
    ...overrides,
  };
  return renderHook(
    () =>
      useChatSession({
        sessionId: 'sess-1',
        onStreamFinish: vi.fn(),
        isActive: params.isActive,
      }),
    { wrapper: IntlTestWrapper }
  );
}

describe('useChatSession onMessageUpdate', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('returns false and shows an error when the update is refused', async () => {
    mocks.updateMessage.mockRejectedValue(new Error('Cannot update message while prompt is active'));
    const { result } = renderChatSession([createUserMessage('Question')]);

    let accepted = true;
    await act(async () => {
      accepted = await result.current.onMessageUpdate('msg-1', 'Updated', 'edit', []);
    });

    expect(accepted).toBe(false);
    expect(mocks.toastError).toHaveBeenCalled();
  });

  it('returns false without a toast when the update is refused before sending', async () => {
    mocks.updateMessage.mockResolvedValue(false);
    const { result } = renderChatSession([createUserMessage('Question')]);

    let accepted = true;
    await act(async () => {
      accepted = await result.current.onMessageUpdate('msg-1', 'Updated', 'edit', []);
    });

    expect(accepted).toBe(false);
    expect(mocks.toastError).not.toHaveBeenCalled();
  });
});

describe('useChatSession handleSubmit', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it('does not send the last assistant message as a new prompt on an empty submit', async () => {
    const { result } = renderChatSession([
      createUserMessage('Question'),
      assistantMessage('Answer'),
    ]);

    await act(() => result.current.handleSubmit({ msg: '', images: [] }));

    expect(mocks.submitMessage).not.toHaveBeenCalled();
  });

  it('sends the last user message again on an empty submit', async () => {
    const question = createUserMessage('Question');
    const { result } = renderChatSession([question]);

    await act(() => result.current.handleSubmit({ msg: '', images: [] }));

    expect(mocks.submitMessage).toHaveBeenCalledTimes(1);
    expect(mocks.submitMessage).toHaveBeenCalledWith('sess-1', question, expect.anything());
  });

  it('refuses to submit when a session replay started after the last render', async () => {
    const question = createUserMessage('Question');
    const { result } = renderChatSession([question]);
    mocks.snapshot = { ...(mocks.snapshot as object), replaying: true };

    const accepted = await act(() => result.current.handleSubmit({ msg: 'Next', images: [] }));

    expect(accepted).toBe(false);
    expect(mocks.submitMessage).not.toHaveBeenCalled();
    expect(mocks.setMessages).not.toHaveBeenCalled();
  });

  it.each([
    ['replaying', { replaying: true }, false],
    ['busy', { chatState: ChatState.Streaming }, true],
    ['pending dispatch', { chatState: ChatState.Thinking }, true],
    ['unloaded', { session: undefined }, false],
    ['loading', { chatState: ChatState.LoadingConversation }, false],
  ])('does not submit while %s', async (_state, options, toasted) => {
    const question = createUserMessage('Question');
    const { result } = renderChatSession([question], options);
    const accepted = await act(() => result.current.handleSubmit({ msg: 'Next', images: [] }));
    expect(accepted).toBe(false);
    expect(mocks.submitMessage).not.toHaveBeenCalled();
    expect(mocks.toastError).toHaveBeenCalledTimes(toasted ? 1 : 0);
    expect(mocks.setMessages).not.toHaveBeenCalled();
  });
  it.each([
    ['Next', true],
    ['/clear', false],
  ])('keeps concurrent messages after refused %s rollback', async (msg, optimistic) => {
    const question = createUserMessage('Question');
    let resolve!: (accepted: boolean) => void;
    mocks.submitMessage.mockReturnValueOnce(new Promise<boolean>((r) => (resolve = r)));
    const { result } = renderChatSession([question]);
    let pending!: Promise<boolean>;
    await act(async () => void (pending = result.current.handleSubmit({ msg, images: [] })));
    if (!optimistic) expect(mocks.setMessages).toHaveBeenCalledWith('sess-1', []);
    const streamed = createUserMessage('From phone');
    const during = optimistic ? [...(mocks.setMessages.mock.calls[0][1] as Message[])] : [];
    during.push(streamed);
    mocks.snapshot = { ...(mocks.snapshot as object), messages: during };
    await act(async () => {
      resolve(false);
      expect(await pending).toBe(false);
    });
    expect(mocks.setMessages).toHaveBeenLastCalledWith('sess-1', [question, streamed]);
  });
  it('blocks submit and queue while a tracked-run cancellation is pending', async () => {
    vi.resetAllMocks();
    mocks.submitMessage.mockResolvedValue(true);
    const question = createUserMessage('Question');
    const { result } = renderChatSession([question], {
      pendingCancelPromptAttemptId: null,
      promptCancellation: {
        attemptId: null,
        runId: 'run-1',
        phase: 'cancelling',
        requestId: 'request-1',
        cancelInFlight: true,
        promptSettled: false,
      },
    });

    const accepted = await act(() => result.current.handleSubmit({ msg: 'Next', images: [] }));

    expect(accepted).toBe(false);
    expect(mocks.submitMessage).not.toHaveBeenCalled();
    expect(result.current.queueProcessingBlocked).toBe(true);
    expect(result.current.promptCancellationPending).toBe(true);
  });

  it('exposes cancelStalled and retries stop for the active session', async () => {
    vi.resetAllMocks();
    const { result } = renderChatSession([createUserMessage('Question')], {
      promptCancellation: {
        attemptId: 'attempt-1',
        runId: 'run-1',
        phase: 'cancelStalled',
        requestId: 'request-1',
        cancelInFlight: false,
        promptSettled: false,
      },
    });

    expect(result.current.promptCancellationStalled).toBe(true);
    act(() => result.current.retryStopStreaming());
    expect(mocks.retryStop).toHaveBeenCalledWith('sess-1');
  });

  it('does not reload a hidden chat when the window regains focus', async () => {
    renderChatSession([createUserMessage('Question')], {}, { isActive: false });
    mocks.loadSession.mockClear();

    window.dispatchEvent(new Event('focus'));

    expect(mocks.loadSession).not.toHaveBeenCalled();
  });

  it('does not poll a hidden chat', async () => {
    vi.useFakeTimers();
    renderChatSession([createUserMessage('Question')], {}, { isActive: false });
    mocks.getSessionListItem.mockResolvedValue({ messageCount: 1 });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(4500);
    });

    expect(mocks.getSessionListItem).not.toHaveBeenCalled();
  });

  it('keeps polling a tracked-run cancellation and syncs the ended run', async () => {
    vi.useFakeTimers();
    vi.resetAllMocks();
    mocks.getSessionListItem.mockResolvedValue({ activeRunId: null, messageCount: 1 });
    renderChatSession(
      [createUserMessage('Question')],
      {
        chatState: ChatState.Streaming,
        activeRunId: 'run-1',
        promptCancellation: {
          attemptId: null,
          runId: 'run-1',
          phase: 'cancelling',
          requestId: 'request-1',
          cancelInFlight: true,
          promptSettled: false,
        },
      },
      { isActive: true }
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1500);
    });

    expect(mocks.getSessionListItem).toHaveBeenCalled();
    expect(mocks.setSessionActiveRunId).toHaveBeenCalledWith('sess-1', null);
  });

  it('keeps polling after a response arrives while the chat becomes replaying', async () => {
    vi.useFakeTimers();
    let resolveInfo!: (value: { messageCount: number }) => void;
    mocks.getSessionListItem.mockReturnValueOnce(
      new Promise((resolve) => {
        resolveInfo = resolve;
      })
    );
    const { rerender } = renderChatSession([createUserMessage('Question')], {}, { isActive: true });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1500);
    });
    expect(mocks.getSessionListItem).toHaveBeenCalledTimes(1);

    await act(async () => {
      mocks.snapshot = { ...(mocks.snapshot as object), replaying: true };
      rerender();
    });
    mocks.getSessionListItem.mockResolvedValue({ messageCount: 1 });
    await act(async () => {
      resolveInfo({ messageCount: 1 });
      await Promise.resolve();
    });
    await act(async () => {
      mocks.snapshot = { ...(mocks.snapshot as object), replaying: false };
      rerender();
    });

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1500);
    });
    expect(mocks.getSessionListItem).toHaveBeenCalledTimes(2);
  });
});

describe('useChatSession windowed submit', () => {
  beforeEach(() => vi.clearAllMocks());

  it('leaves a message window and submits after the latest messages load', async () => {
    mocks.loadLatest.mockImplementation(async () => {
      mocks.snapshot = { ...(mocks.snapshot as object), windowed: false };
    });
    const { result } = renderChatSession([], { windowed: true });
    await act(() => result.current.handleSubmit({ msg: 'Hello', images: [] }));
    expect(mocks.loadLatest).toHaveBeenCalledWith('sess-1');
    expect(mocks.submitMessage).toHaveBeenCalledTimes(1);
  });

  it('does not submit when loading latest messages fails', async () => {
    mocks.loadLatest.mockRejectedValue(new Error('offline'));
    const { result } = renderChatSession([], { windowed: true });
    await act(() => result.current.handleSubmit({ msg: 'Hello', images: [] }));
    expect(mocks.submitMessage).not.toHaveBeenCalled();
    expect(mocks.toastError).toHaveBeenCalled();
  });

  it('refuses a busy submit before reloading a message window', async () => {
    const { result } = renderChatSession([], { windowed: true, chatState: ChatState.Streaming });
    await act(() => result.current.handleSubmit({ msg: 'Hello', images: [] }));
    expect(mocks.loadLatest).not.toHaveBeenCalled();
    expect(mocks.submitMessage).not.toHaveBeenCalled();
    expect(mocks.toastError).toHaveBeenCalled();
  });
});
