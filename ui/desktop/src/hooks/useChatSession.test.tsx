import { act, renderHook } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  snapshot: undefined as unknown,
  submitMessage: vi.fn(),
  loadSession: vi.fn(),
  getSessionListItem: vi.fn(),
}));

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
  acpChatSessionActions: { setMessages: vi.fn(), setSessionActiveRunId: vi.fn() },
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

    await act(() => result.current.handleSubmit({ msg: 'Next', images: [] }));

    expect(mocks.submitMessage).not.toHaveBeenCalled();
  });

  it('does not reload a hidden chat when the window regains focus', async () => {
    renderChatSession([createUserMessage('Question')], {}, { isActive: false });
    mocks.loadSession.mockClear();

    window.dispatchEvent(new Event('focus'));

    expect(mocks.loadSession).not.toHaveBeenCalled();
  });
});
