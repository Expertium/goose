import { act, renderHook } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  snapshot: undefined as unknown,
  submitMessage: vi.fn(),
  loadSession: vi.fn(),
  getSessionListItem: vi.fn(),
  setMessages: vi.fn(),
  toastError: vi.fn(),
}));

vi.mock('../toasts', () => ({ toastError: mocks.toastError }));

vi.mock('../acp/chatSessionController', () => ({
  acpChatSessionController: {
    submitMessage: mocks.submitMessage,
    loadSession: mocks.loadSession,
    restoreSession: vi.fn(),
  },
}));

vi.mock('../acp/chatSessionStore', () => ({
  useAcpChatSessionSnapshot: () => mocks.snapshot,
  acpChatSessionStore: { getSnapshot: () => mocks.snapshot },
  acpChatSessionActions: { setMessages: mocks.setMessages, setSessionActiveRunId: vi.fn() },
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

describe('useChatSession handleSubmit', () => {
  beforeEach(() => {
    vi.clearAllMocks();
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

  it('does not submit while the transcript is replaying', async () => {
    const question = createUserMessage('Question');
    const { result } = renderChatSession([question], { replaying: true });
    let accepted: unknown;

    await act(async () => {
      accepted = await result.current.handleSubmit({ msg: 'Next', images: [] });
    });

    expect(accepted).toBe(false);
    expect(mocks.submitMessage).not.toHaveBeenCalled();
    expect(mocks.toastError).toHaveBeenCalled();
  });

  it('returns false and keeps the transcript when the session is busy', async () => {
    const question = createUserMessage('Question');
    const { result } = renderChatSession([question], { chatState: ChatState.Streaming });
    let accepted: unknown;

    await act(async () => {
      accepted = await result.current.handleSubmit({ msg: 'Next', images: [] });
    });

    expect(accepted).toBe(false);
    expect(mocks.setMessages).not.toHaveBeenCalled();
    expect(mocks.submitMessage).not.toHaveBeenCalled();
  });

  it('rolls back only the optimistic message when submission is refused', async () => {
    const question = createUserMessage('Question');
    let resolve!: (accepted: boolean) => void;
    mocks.submitMessage.mockReturnValueOnce(new Promise<boolean>((r) => (resolve = r)));
    const { result } = renderChatSession([question]);
    let pending!: Promise<boolean>;

    await act(async () => {
      pending = result.current.handleSubmit({ msg: 'Next', images: [] });
    });

    const optimistic = mocks.setMessages.mock.calls[0][1] as Message[];
    const streamed = createUserMessage('From phone');
    mocks.snapshot = { ...(mocks.snapshot as object), messages: [...optimistic, streamed] };
    await act(async () => {
      resolve(false);
      expect(await pending).toBe(false);
    });

    expect(mocks.setMessages).toHaveBeenLastCalledWith('sess-1', [question, streamed]);
  });

  it('keeps concurrent messages when a refused /clear rolls back', async () => {
    const question = createUserMessage('Question');
    let resolve!: (accepted: boolean) => void;
    mocks.submitMessage.mockReturnValueOnce(new Promise<boolean>((r) => (resolve = r)));
    const { result } = renderChatSession([question]);
    let pending!: Promise<boolean>;

    await act(async () => {
      pending = result.current.handleSubmit({ msg: '/clear', images: [] });
    });

    expect(mocks.setMessages).toHaveBeenCalledWith('sess-1', []);
    const concurrent = createUserMessage('From phone');
    mocks.snapshot = { ...(mocks.snapshot as object), messages: [concurrent] };
    await act(async () => {
      resolve(false);
      expect(await pending).toBe(false);
    });

    expect(mocks.setMessages).toHaveBeenLastCalledWith('sess-1', [question, concurrent]);
  });

  it('does not reload a hidden chat when the window regains focus', async () => {
    renderChatSession([createUserMessage('Question')], {}, { isActive: false });
    mocks.loadSession.mockClear();

    window.dispatchEvent(new Event('focus'));

    expect(mocks.loadSession).not.toHaveBeenCalled();
  });
});
