import { afterEach, describe, expect, it, vi } from 'vitest';
import type { RequestPermissionRequest } from '@agentclientprotocol/sdk/unstable';
import { ChatState } from '../../types/chatState';
import { acpChatSessionActions, acpChatSessionStore } from '../chatSessionStore';
import { acpChatSessionController } from '../chatSessionController';
import { requestAcpPermission } from '../permissionRequests';
import { acpCancelPrompt } from '../prompt';

vi.mock('../prompt', () => ({
  acpCancelPrompt: vi.fn(),
  acpPromptSession: vi.fn(),
  acpSteerSession: vi.fn(),
}));

function permissionRequest(sessionId: string): RequestPermissionRequest {
  return {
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
}

function hasPermissionCard(sessionId: string): boolean {
  const messages = acpChatSessionStore.getSnapshot(sessionId)?.messages ?? [];
  return messages.some((message) =>
    message.content.some(
      (part) =>
        part.type === 'actionRequired' &&
        part.data.actionType === 'toolConfirmation' &&
        part.data.id === 'tool-1'
    )
  );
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
    void requestAcpPermission(permissionRequest(sessionId));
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
    expect(hasPermissionCard(sessionId)).toBe(true);
    expect(snapshots.some((item) => item.pendingCancelPromptAttemptId === 'attempt-1')).toBe(true);
    unsubscribe();
  });

  it('keeps a live prompt streaming after its permission card is cancelled and the edit times out', async () => {
    vi.useFakeTimers();
    const sessionId = 'cancel-sent-timeout-store-test';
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
    void requestAcpPermission(permissionRequest(sessionId));
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);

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
    await Promise.resolve();
    await Promise.resolve();
    expect(hasPermissionCard(sessionId)).toBe(false);
    vi.advanceTimersByTime(10_000);
    await rejection;

    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(snapshot.activePromptAttemptId).toBe('attempt-1');
    expect(snapshot.chatState).toBe(ChatState.Streaming);
    expect(hasPermissionCard(sessionId)).toBe(false);
  });

  it('keeps a pending permission card when stop times out before the cancel is sent', () => {
    vi.useFakeTimers();
    const sessionId = 'stop-timeout-pending-card-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-2');
    void requestAcpPermission(permissionRequest(sessionId));
    vi.mocked(acpCancelPrompt).mockReturnValue(new Promise(() => {}));

    acpChatSessionController.stop(sessionId);
    vi.advanceTimersByTime(10_000);

    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(snapshot.activePromptAttemptId).toBe('attempt-2');
    expect(snapshot.chatState).toBe(ChatState.WaitingForUserInput);
    expect(hasPermissionCard(sessionId)).toBe(true);
  });

  it('does not report waiting for input after stop cancels the card and times out', async () => {
    vi.useFakeTimers();
    const sessionId = 'stop-timeout-cancelled-card-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-3');
    void requestAcpPermission(permissionRequest(sessionId));
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);

    acpChatSessionController.stop(sessionId);
    await Promise.resolve();
    expect(hasPermissionCard(sessionId)).toBe(false);
    vi.advanceTimersByTime(10_000);

    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(snapshot.activePromptAttemptId).toBe('attempt-3');
    expect(snapshot.chatState).toBe(ChatState.Streaming);
    expect(hasPermissionCard(sessionId)).toBe(false);
  });

  it('does not resurrect a run id that changed during cancellation', () => {
    vi.useFakeTimers();
    const sessionId = 'stop-timeout-run-id-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-4');
    acpChatSessionActions.setSessionActiveRunId(sessionId, 'run-1');
    vi.mocked(acpCancelPrompt).mockReturnValue(new Promise(() => {}));

    acpChatSessionController.stop(sessionId);
    acpChatSessionActions.setSessionActiveRunId(sessionId, null);
    vi.advanceTimersByTime(10_000);

    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(snapshot.activePromptAttemptId).toBe('attempt-4');
    expect(snapshot.activeRunId).toBeNull();
  });
});