import { afterEach, describe, expect, it, vi } from 'vitest';
import type { RequestPermissionRequest } from '@agentclientprotocol/sdk/unstable';
import { ChatState } from '../../types/chatState';
import type { Message } from '../../types/message';
import { acpChatSessionActions, acpChatSessionStore } from '../chatSessionStore';
import { acpChatSessionController } from '../chatSessionController';
import { requestAcpPermission, resolveAcpPermissionRequest } from '../permissionRequests';
import { acpCancelPrompt, acpPromptSession } from '../prompt';

vi.mock('../prompt', () => ({
  acpCancelPrompt: vi.fn(),
  acpPromptSession: vi.fn(),
  acpSteerSession: vi.fn(),
}));

function permissionRequest(
  sessionId: string,
  toolCallId = 'tool-1'
): RequestPermissionRequest {
  return {
    sessionId,
    options: [{ optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' }],
    toolCall: {
      toolCallId,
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

function userMessage(): Message & { id: string } {
  return {
    id: 'message-1',
    role: 'user',
    created: 123,
    content: [{ type: 'text', text: 'Hello' }],
    metadata: { userVisible: true, agentVisible: true },
  };
}

function hasPermissionCard(
  sessionId: string,
  toolCallId = 'tool-1'
): boolean {
  const messages = acpChatSessionStore.getSnapshot(sessionId)?.messages ?? [];
  return messages.some((message) =>
    message.content.some(
      (part) =>
        part.type === 'actionRequired' &&
        part.data.actionType === 'toolConfirmation' &&
        part.data.id === toolCallId
    )
  );
}

function permissionGeneration(sessionId: string, toolCallId = 'tool-1'): string | undefined {
  const part = acpChatSessionStore
    .getSnapshot(sessionId)
    ?.messages.flatMap((message) => message.content)
    .find(
      (item) =>
        item.type === 'actionRequired' &&
        item.data.actionType === 'toolConfirmation' &&
        item.data.id === toolCallId
    );
  return part?.type === 'actionRequired' && 'generation' in part.data
    ? (part.data.generation as string)
    : undefined;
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

  it('cancels a pending permission when stop resolves after timeout and the prompt settles', async () => {
    vi.useFakeTimers();
    const sessionId = 'stop-timeout-late-cancel-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-5');
    const permission = requestAcpPermission(permissionRequest(sessionId));
    let resolveCancel!: () => void;
    vi.mocked(acpCancelPrompt).mockReturnValue(
      new Promise<void>((resolve) => {
        resolveCancel = resolve;
      })
    );

    acpChatSessionController.stop(sessionId);
    vi.advanceTimersByTime(10_000);
    expect(hasPermissionCard(sessionId)).toBe(true);

    resolveCancel();
    await Promise.resolve();
    await Promise.resolve();
    await expect(permission).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    expect(hasPermissionCard(sessionId)).toBe(false);

    acpChatSessionActions.finishPromptAttemptIfCurrent(sessionId, 'attempt-5');
    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(snapshot.activePromptAttemptId).toBeNull();
    expect(snapshot.chatState).toBe(ChatState.Idle);
    expect(hasPermissionCard(sessionId)).toBe(false);
  });

  it('cancels a pending permission when an edit cancel resolves after timeout', async () => {
    vi.useFakeTimers();
    const sessionId = 'edit-timeout-late-cancel-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-6');
    acpChatSessionActions.setMessages(sessionId, [
      {
        id: 'user-1',
        role: 'user',
        created: 100,
        content: [{ type: 'text', text: 'Edit me' }],
        metadata: { userVisible: true, agentVisible: true },
      },
    ]);
    const permission = requestAcpPermission(permissionRequest(sessionId));
    let resolveCancel!: () => void;
    vi.mocked(acpCancelPrompt).mockReturnValue(
      new Promise<void>((resolve) => {
        resolveCancel = resolve;
      })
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
    expect(hasPermissionCard(sessionId)).toBe(true);

    resolveCancel();
    await Promise.resolve();
    await Promise.resolve();
    await expect(permission).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(hasPermissionCard(sessionId)).toBe(false);
    expect(snapshot.activePromptAttemptId).toBe('attempt-6');
    expect(snapshot.chatState).toBe(ChatState.Streaming);
  });

  it('keeps a new active run and its pending permission when clearing cancellation', async () => {
    const sessionId = 'clear-cancellation-new-run-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-old');
    acpChatSessionActions.startPromptCancellation(sessionId, 'attempt-old');
    acpChatSessionActions.setSessionActiveRunId(sessionId, 'new-run');
    void requestAcpPermission(permissionRequest(sessionId));

    acpChatSessionActions.clearPromptCancellation(sessionId, 'attempt-old');

    const snapshot = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(snapshot.pendingCancelPromptAttemptId).toBeNull();
    expect(snapshot.activeRunId).toBe('new-run');
    expect(snapshot.chatState).toBe(ChatState.WaitingForUserInput);
    expect(hasPermissionCard(sessionId)).toBe(true);
  });

  it('cancels a permission click while prompt cancellation is pending', async () => {
    vi.useFakeTimers();
    const sessionId = 'permission-during-cancellation-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-9');
    const permission = requestAcpPermission(permissionRequest(sessionId));
    vi.mocked(acpCancelPrompt).mockReturnValue(new Promise(() => {}));
    acpChatSessionController.stop(sessionId);

    expect(
      resolveAcpPermissionRequest(sessionId, 'tool-1', permissionGeneration(sessionId), 'allow_once')
    ).toBe(true);
    await expect(permission).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    expect(hasPermissionCard(sessionId)).toBe(false);
  });

  it('cancels only the cancelled prompt permissions when a new run starts', async () => {
    vi.useFakeTimers();
    const sessionId = 'cancel-owner-new-run-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-10');
    const oldPermission = requestAcpPermission(permissionRequest(sessionId, 'tool-1'));
    let resolveCancel!: () => void;
    vi.mocked(acpCancelPrompt).mockReturnValue(
      new Promise<void>((resolve) => {
        resolveCancel = resolve;
      })
    );
    acpChatSessionController.stop(sessionId);
    acpChatSessionActions.setSessionActiveRunId(sessionId, 'new-run');
    void requestAcpPermission(permissionRequest(sessionId, 'tool-2'));

    resolveCancel();
    await Promise.resolve();
    await Promise.resolve();

    await expect(oldPermission).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    expect(hasPermissionCard(sessionId, 'tool-1')).toBe(false);
    expect(hasPermissionCard(sessionId, 'tool-2')).toBe(true);
  });

  it('cancels old tagged requests after a new local prompt starts', async () => {
    vi.useFakeTimers();
    const sessionId = 'cancel-old-tag-new-prompt-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-10');
    const oldPermission = requestAcpPermission(permissionRequest(sessionId, 'tool-1'));
    let resolveCancel!: () => void;
    vi.mocked(acpCancelPrompt).mockReturnValue(
      new Promise<void>((resolve) => {
        resolveCancel = resolve;
      })
    );
    acpChatSessionController.stop(sessionId);
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-20');
    void requestAcpPermission(permissionRequest(sessionId, 'tool-2'));

    resolveCancel();
    await Promise.resolve();
    await Promise.resolve();

    await expect(oldPermission).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    expect(hasPermissionCard(sessionId, 'tool-1')).toBe(false);
    expect(hasPermissionCard(sessionId, 'tool-2')).toBe(true);
  });

  it('cancels permission requests emitted after stop during pending cancellation', async () => {
    vi.useFakeTimers();
    const sessionId = 'after-stop-permission-test';
    acpChatSessionActions.startPromptAttempt(sessionId, 'attempt-30');
    acpChatSessionActions.setSessionActiveRunId(sessionId, 'run-30');
    vi.mocked(acpCancelPrompt).mockReturnValue(new Promise(() => {}));
    acpChatSessionController.stop(sessionId);
    const afterStop = requestAcpPermission(permissionRequest(sessionId, 'tool-1'));
    acpChatSessionActions.setSessionActiveRunId(sessionId, 'run-30');
    const lateUpdate = requestAcpPermission(permissionRequest(sessionId, 'tool-2'));

    expect(
      resolveAcpPermissionRequest(sessionId, 'tool-1', permissionGeneration(sessionId), 'allow_once')
    ).toBe(true);
    expect(
      resolveAcpPermissionRequest(
        sessionId,
        'tool-2',
        permissionGeneration(sessionId, 'tool-2'),
        'allow_once'
      )
    ).toBe(true);
    await expect(afterStop).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    await expect(lateUpdate).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    expect(hasPermissionCard(sessionId, 'tool-1')).toBe(false);
    expect(hasPermissionCard(sessionId, 'tool-2')).toBe(false);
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

  it('cancels permission requests when a restored prompt settles', async () => {
    vi.useFakeTimers();
    const sessionId = 'restored-settle-permission-test';
    let resolvePrompt!: () => void;
    vi.mocked(acpPromptSession).mockReturnValue(
      new Promise((resolve) => {
        resolvePrompt = resolve as () => void;
      }) as never
    );
    const submit = acpChatSessionController.submitMessage(sessionId, userMessage(), {
      getCurrentSnapshot: () => acpChatSessionStore.getSnapshot(sessionId)!,
      onFinish: vi.fn(),
    });
    const attemptId = acpChatSessionStore.getSnapshot(sessionId)!.activePromptAttemptId!;
    const permission = requestAcpPermission(permissionRequest(sessionId));
    vi.mocked(acpCancelPrompt).mockReturnValue(new Promise(() => {}));
    acpChatSessionController.stop(sessionId);
    vi.advanceTimersByTime(10_000);
    expect(acpChatSessionStore.getSnapshot(sessionId)!.activePromptAttemptId).toBe(attemptId);

    resolvePrompt();
    await expect(submit).resolves.toBe(true);
    await expect(permission).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    expect(hasPermissionCard(sessionId)).toBe(false);
  });

  it('keeps a new run when an old prompt settles after timeout restore', async () => {
    vi.useFakeTimers();
    const sessionId = 'new-run-timeout-settle-test';
    let resolvePrompt!: () => void;
    vi.mocked(acpPromptSession).mockReturnValue(
      new Promise((resolve) => {
        resolvePrompt = resolve as () => void;
      }) as never
    );
    const submit = acpChatSessionController.submitMessage(sessionId, userMessage(), {
      getCurrentSnapshot: () => acpChatSessionStore.getSnapshot(sessionId)!,
      onFinish: vi.fn(),
    });
    const oldPermission = requestAcpPermission(permissionRequest(sessionId, 'tool-1'));
    vi.mocked(acpCancelPrompt).mockReturnValue(new Promise(() => {}));
    acpChatSessionController.stop(sessionId);
    acpChatSessionActions.setSessionActiveRunId(sessionId, 'new-run');
    const newPermission = requestAcpPermission(permissionRequest(sessionId, 'tool-2'));
    vi.advanceTimersByTime(10_000);

    const restored = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(restored.activePromptAttemptId).toBeNull();
    expect(restored.activeRunId).toBe('new-run');
    await expect(oldPermission).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    expect(hasPermissionCard(sessionId, 'tool-1')).toBe(false);

    resolvePrompt();
    await expect(submit).resolves.toBe(true);
    expect(hasPermissionCard(sessionId, 'tool-2')).toBe(true);
    const settled = acpChatSessionStore.getSnapshot(sessionId)!;
    expect(settled.activeRunId).toBe('new-run');
    void newPermission;
  });

  it('cancels untagged requests when stopping an external run', async () => {
    const sessionId = 'unowned-request-stop-test';
    acpChatSessionActions.setSessionActiveRunId(sessionId, 'external-run');
    const permission = requestAcpPermission(permissionRequest(sessionId));
    vi.mocked(acpCancelPrompt).mockResolvedValue(undefined);

    acpChatSessionController.stop(sessionId);
    await Promise.resolve();
    await Promise.resolve();

    await expect(permission).resolves.toMatchObject({ outcome: { outcome: 'cancelled' } });
    expect(hasPermissionCard(sessionId)).toBe(false);
  });
});