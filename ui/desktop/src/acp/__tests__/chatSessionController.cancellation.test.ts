import { afterEach, describe, expect, it, vi } from 'vitest';
import type { RequestPermissionRequest } from '@agentclientprotocol/sdk/unstable';
import { ChatState } from '../../types/chatState';
import { acpChatSessionActions, acpChatSessionStore } from '../chatSessionStore';
import { acpChatSessionController } from '../chatSessionController';
import { acpCancelPrompt } from '../prompt';
import type { AcpPermissionRequest } from '../permissionRequestTypes';

vi.mock('../prompt', () => ({
  acpCancelPrompt: vi.fn(),
  acpPromptSession: vi.fn(),
  acpSteerSession: vi.fn(),
}));

vi.mock('../permissionRequests', () => ({
  cancelAcpPermissionRequestsForSession: vi.fn(),
}));

vi.mock('../elicitationRequests', () => ({
  cancelAcpElicitationRequestsForSession: vi.fn(),
}));

function permissionRequest(sessionId: string): AcpPermissionRequest {
  const request: RequestPermissionRequest = {
    sessionId,
    options: [{ optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' }],
    toolCall: {
      toolCallId: 'tool-1',
      title: 'Edit file',
      rawInput: { path: 'README.md' },
      content: [
        {
          type: 'content',
          content: { type: 'text', text: 'Allow editing README.md?' },
        },
      ],
    },
  };
  return { generation: 'generation-tool-1', request };
}

describe('acpChatSessionController cancellation timeout with the real store', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.clearAllMocks();
  });

  it('restores a live prompt and pending permission card when an edit cancel times out', async () => {
    vi.useFakeTimers();
    const sessionId = 'cancel-timeout-store-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-1');
    acpChatSessionActions.setMessages(sessionId, [
      {
        id: 'user-1',
        role: 'user',
        created: 100,
        content: [{ type: 'text', text: 'Edit me' }],
        metadata: { userVisible: true, agentVisible: true },
      },
    ]);
    acpChatSessionActions.applyPermissionRequest(permissionRequest(sessionId));
    vi.mocked(acpCancelPrompt).mockReturnValue(new Promise(() => {}));

    const snapshots: Array<{ pendingCancelPromptAttemptId: string | null }> = [];
    const unsubscribe = acpChatSessionStore.subscribe(sessionId, (snapshot) =>
      snapshots.push(snapshot)
    );
    const update = acpChatSessionController.updateMessage(
      sessionId,
      'user-1',
      'Updated',
      'edit',
      [],
      {
        getCurrentSnapshot: () => acpChatSessionStore.getSnapshot(sessionId)!,
        onFinish: vi.fn(),
      }
    );
    const rejection = expect(update).rejects.toThrow('did not stop in time');

    await Promise.resolve();
    await Promise.resolve();
    vi.advanceTimersByTime(10_000);
    await rejection;

    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(snapshot.pendingCancelPromptAttemptId).toBeNull();
    expect(snapshot.activePromptAttemptId).toBe('attempt-1');
    expect(snapshot.chatState).toBe(ChatState.WaitingForUserInput);
    expect(
      snapshot.messages.some((message) =>
        message.content.some(
          (part) =>
            part.type === 'actionRequired' &&
            part.data.actionType === 'toolConfirmation' &&
            part.data.id === 'tool-1'
        )
      )
    ).toBe(true);
    expect(snapshots.some((item) => item.pendingCancelPromptAttemptId === 'attempt-1')).toBe(true);
    unsubscribe();
  });

  it('restores a live prompt when stopping a session cancel times out', () => {
    vi.useFakeTimers();
    const sessionId = 'stop-timeout-store-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-2');
    vi.mocked(acpCancelPrompt).mockReturnValue(new Promise(() => {}));

    acpChatSessionController.stop(sessionId);
    expect(acpChatSessionStore.getSnapshot(sessionId)?.pendingCancelPromptAttemptId).toBe(
      'attempt-2'
    );

    vi.advanceTimersByTime(10_000);

    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(snapshot.pendingCancelPromptAttemptId).toBeNull();
    expect(snapshot.activePromptAttemptId).toBe('attempt-2');
    expect(snapshot.chatState).toBe(ChatState.Streaming);
  });
});