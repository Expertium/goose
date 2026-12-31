import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Message } from '../../types/message';
import type { Session } from '../../types/session';
import { ChatState } from '../../types/chatState';
import { acpChatSessionController } from '../chatSessionController';
import { acpChatSessionActions, acpChatSessionStore } from '../chatSessionStore';
import { acquireAcpPromptClient } from '../prompt';

vi.mock('../sessions', () => ({
  acpLoadSession: vi.fn(),
  acpTruncateSessionConversation: vi.fn(),
  isAcpSessionLoadInFlight: vi.fn(() => false),
  sessionInfoToSession: vi.fn(),
}));

vi.mock('../prompt', () => ({
  acquireAcpPromptClient: vi.fn(async () => ({})),
  acpCancelPrompt: vi.fn(async () => undefined),
  acpPromptSession: vi.fn(async () => ({ stopReason: 'end_turn' })),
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

function userMessage(): Message & { id: string } {
  return {
    id: 'message-1',
    role: 'user',
    created: 123,
    content: [{ type: 'text', text: 'Hello' }],
    metadata: { userVisible: true, agentVisible: true },
  };
}

function session(sessionId: string): Session {
  return {
    id: sessionId,
    name: 'Loaded session',
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    working_dir: '/tmp',
    message_count: 0,
    extension_data: {},
    source: 'test',
  } as Session;
}

const deferred = <T,>() => {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => (resolve = done));
  return { promise, resolve };
};

const sessionsToClean: string[] = [];

beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(acquireAcpPromptClient).mockResolvedValue({} as never);
});

afterEach(() => {
  for (const sessionId of sessionsToClean.splice(0)) {
    acpChatSessionActions.deleteSnapshot(sessionId);
  }
  vi.useRealTimers();
});

describe('pending prompt dispatch with the real store', () => {
  it('keeps Thinking when a replay completes while the prompt is parked', async () => {
    const sessionId = 'pending-replay-1';
    sessionsToClean.push(sessionId);
    acpChatSessionActions.startSessionLoad(sessionId);

    const submitted = acpChatSessionController.submitMessage(sessionId, userMessage(), {
      getCurrentSnapshot: () => acpChatSessionStore.getSnapshot(sessionId),
      onFinish: vi.fn(),
    });

    expect(acpChatSessionStore.getSnapshot(sessionId)?.chatState).toBe(ChatState.Thinking);
    acpChatSessionActions.finishSessionLoad(sessionId, session(sessionId), false, false);
    expect(acpChatSessionStore.getSnapshot(sessionId)?.chatState).toBe(ChatState.Thinking);

    await expect(submitted).resolves.toBe(true);
    expect(acpChatSessionStore.getSnapshot(sessionId)?.chatState).toBe(ChatState.Idle);
  });

  it('preserves Streaming when Stop cancels a parked submit during an active run', async () => {
    vi.useFakeTimers();
    const sessionId = 'pending-run-2';
    sessionsToClean.push(sessionId);
    acpChatSessionActions.setSessionActiveRunId(sessionId, 'run-1');
    const client = deferred<never>();
    vi.mocked(acquireAcpPromptClient).mockReturnValueOnce(client.promise);

    const submitted = acpChatSessionController.submitMessage(sessionId, userMessage(), {
      getCurrentSnapshot: () => acpChatSessionStore.getSnapshot(sessionId),
      onFinish: vi.fn(),
    });
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();
    expect(acpChatSessionStore.getSnapshot(sessionId)?.chatState).toBe(ChatState.Thinking);

    acpChatSessionController.stop(sessionId);
    client.resolve({} as never);
    await expect(submitted).resolves.toBe(false);
    expect(acpChatSessionStore.getSnapshot(sessionId)?.chatState).toBe(ChatState.Streaming);
  });
});