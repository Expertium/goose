import type {
  RequestPermissionRequest,
  SessionNotification,
} from '@agentclientprotocol/sdk/unstable';
import type { GooseSessionNotification_unstable } from '@aaif/goose-acp-client';
import { act, renderHook } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Message } from '../../types/message';
import { ChatState } from '../../types/chatState';
import type { Session } from '../../types/session';
import {
  acpElicitationUserInputRequestId,
  acpChatSessionActions,
  acpPermissionUserInputRequestId,
  acpChatSessionStore,
  useAcpChatSessionSnapshot,
} from '../chatSessionStore';
import type { AcpElicitationRequest } from '../elicitationRequests';
import type { AcpPermissionRequest } from '../permissionRequestTypes';

function message(id: string, text: string): Message {
  return {
    id,
    role: 'user',
    created: 123,
    content: [{ type: 'text', text }],
    metadata: { userVisible: true, agentVisible: true },
  };
}

function session(id: string, conversation: Message[] = []): Session {
  return {
    id,
    name: `Session ${id}`,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    working_dir: '/tmp',
    message_count: conversation.length,
    extension_data: {},
    source: 'test',
    conversation,
    usage: { input_tokens: 1, output_tokens: 2, total_tokens: 3 },
    accumulated_usage: { input_tokens: 4, output_tokens: 5, total_tokens: 9 },
  } as Session;
}

function permissionRequest(sessionId: string, toolCallId = 'tool-1'): AcpPermissionRequest {
  const request: RequestPermissionRequest = {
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
      _meta: {
        goose: {
          toolCall: {
            toolName: 'edit_file',
          },
        },
      },
    },
  };
  return { generation: `generation-${toolCallId}`, request };
}

function elicitationRequest(sessionId: string): AcpElicitationRequest {
  return {
    id: 'acp_elicitation_1',
    sessionId,
    requester: 'Calendar',
    request: {
      mode: 'form',
      sessionId,
      message: 'Choose a project',
      requestedSchema: {
        type: 'object',
        properties: {
          project: {
            type: 'string',
          },
        },
      },
    },
  };
}

function toolProgressNotification(sessionId: string): SessionNotification {
  return {
    sessionId,
    update: {
      sessionUpdate: 'tool_call_update',
      toolCallId: 'tool-1',
      status: 'in_progress',
      _meta: {
        toolNotification: {
          type: 'progress',
          params: {
            progressToken: 'scan-repo',
            progress: 3,
          },
        },
      },
    },
  };
}

function agentMessageChunkNotification(
  sessionId: string,
  messageId: string,
  text: string,
  created?: number
): SessionNotification {
  return {
    sessionId,
    update: {
      sessionUpdate: 'agent_message_chunk',
      messageId,
      content: {
        type: 'text',
        text,
      },
      ...(created === undefined ? {} : { _meta: { goose: { created } } }),
    },
  };
}

function idlessAgentMessageNotification(
  sessionId: string,
  text: string,
  created?: number
): SessionNotification {
  return {
    sessionId,
    update: {
      sessionUpdate: 'agent_message_chunk',
      content: { type: 'text', text },
      ...(created === undefined ? {} : { _meta: { goose: { created } } }),
    },
  };
}

function userSteerChunkNotification(
  sessionId: string,
  messageId: string,
  text: string
): SessionNotification {
  return {
    sessionId,
    update: {
      sessionUpdate: 'user_message_chunk',
      messageId,
      content: {
        type: 'text',
        text,
      },
      _meta: {
        goose: {
          messageId,
          steer: true,
        },
      },
    } as SessionNotification['update'],
  };
}

function activeRunNotification(sessionId: string, activeRunId: string | null): SessionNotification {
  return {
    sessionId,
    update: {
      sessionUpdate: 'session_info_update',
      _meta: {
        goose: {
          activeRunId,
        },
      },
    } as SessionNotification['update'],
  };
}

function queuedSteerNotification(sessionId: string, messageId: string): SessionNotification {
  return {
    sessionId,
    update: {
      sessionUpdate: 'session_info_update',
      _meta: {
        goose: {
          queuedSteer: { messageId, runId: 'run-1' },
        },
      },
    } as SessionNotification['update'],
  };
}

describe('acpChatSessionStore', () => {
  const sessionIds = new Set<string>();
  const sessionId = (id: string): string => {
    sessionIds.add(id);
    return id;
  };

  afterEach(() => {
    for (const id of sessionIds) {
      acpChatSessionActions.deleteSnapshot(id);
    }
    sessionIds.clear();
  });

  it('finishes session load with session metadata', () => {
    const currentSessionId = sessionId('session-1');
    const initialMessage = message('message-1', 'Hello');

    acpChatSessionActions.setMessages(currentSessionId, [initialMessage]);

    const snapshot = acpChatSessionActions.finishSessionLoad(
      currentSessionId,
      session(currentSessionId),
      true,
      true
    );

    expect(snapshot.session?.id).toBe(currentSessionId);
    expect(snapshot.messages).toEqual([initialMessage]);
    expect(snapshot.chatState).toBe(ChatState.Idle);
    expect(snapshot.sessionLoadError).toBeUndefined();
    expect(snapshot.hasEarlier).toBe(true);
    expect(snapshot.fullHistory).toBe(true);
  });

  it('prepends earlier history notifications and preserves later live messages', () => {
    const currentSessionId = sessionId('session-earlier');
    acpChatSessionActions.setMessages(currentSessionId, [message('later', 'Later')]);

    const snapshot = acpChatSessionActions.prependEarlierMessages(
      currentSessionId,
      [agentMessageChunkNotification(currentSessionId, 'earlier', 'Earlier')],
      true,
      'earlier'
    );

    expect(snapshot.messages.map((item) => item.id)).toEqual(['earlier', 'later']);
    expect(snapshot.hasEarlier).toBe(true);
    expect(snapshot.earlierCursor).toBe('earlier');

    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'live', 'Live')
    );
    expect(
      acpChatSessionStore.getSnapshot(currentSessionId)?.messages.map((item) => item.id)
    ).toEqual(['earlier', 'later', 'live']);
  });

  it('deduplicates earlier messages by id and applies goose usage notifications', () => {
    const id = sessionId('session-earlier-dedupe');
    acpChatSessionActions.setMessages(id, [message('later', 'Live later')]);
    const usage = {
      sessionId: id,
      update: {
        sessionUpdate: 'message_usage',
        messageId: 'earlier',
        usage: { inputTokens: 10, outputTokens: 5, totalTokens: 15 },
      },
    } as unknown as GooseSessionNotification_unstable;
    const snapshot = acpChatSessionActions.prependEarlierMessages(
      id,
      [
        agentMessageChunkNotification(id, 'earlier', 'Earlier'),
        agentMessageChunkNotification(id, 'later', 'Stale duplicate'),
        usage,
      ],
      true,
      'earlier'
    );
    expect(snapshot.messages.map((item) => item.id)).toEqual(['earlier', 'later']);
    expect(snapshot.messages[1].content).toEqual([{ type: 'text', text: 'Live later' }]);
    expect(snapshot.messages[0].metadata?.usage?.totalTokens).toBe(15);
  });

  it('records earlier history load errors and clears them on reload', () => {
    const id = sessionId('session-earlier-error');
    acpChatSessionActions.setMessages(id, [message('later', 'Later')]);
    expect(acpChatSessionActions.setEarlierHistoryError(id, 'down').earlierHistoryError).toBe(
      'down'
    );
    acpChatSessionActions.setEarlierHistoryError(id, undefined);
    expect(acpChatSessionStore.getSnapshot(id)?.earlierHistoryError).toBeUndefined();
    acpChatSessionActions.setEarlierHistoryError(id, 'still down');
    expect(
      acpChatSessionActions.finishSessionLoad(id, session(id)).earlierHistoryError
    ).toBeUndefined();
  });

  it('keeps multiple session snapshots isolated', () => {
    const firstSessionId = sessionId('session-1');
    const secondSessionId = sessionId('session-2');

    acpChatSessionActions.setMessages(firstSessionId, [message('message-1', 'One')]);
    acpChatSessionActions.setMessages(secondSessionId, [message('message-2', 'Two')]);

    expect(acpChatSessionStore.getSnapshot(firstSessionId)?.messages[0].id).toBe('message-1');
    expect(acpChatSessionStore.getSnapshot(secondSessionId)?.messages[0].id).toBe('message-2');
  });

  it('deletes session snapshots', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.setMessages(currentSessionId, [message('message-1', 'One')]);

    acpChatSessionActions.deleteSnapshot(currentSessionId);

    expect(acpChatSessionStore.getSnapshot(currentSessionId)).toBeUndefined();
  });

  it('ignores stale prompt attempts and leaves the current attempt active', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-a');
    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-b');

    expect(acpChatSessionActions.finishPromptAttemptIfCurrent(currentSessionId, 'attempt-a')).toBe(
      false
    );

    expect(acpChatSessionStore.getSnapshot(currentSessionId)).toMatchObject({
      activePromptAttemptId: 'attempt-b',
      chatState: ChatState.Streaming,
      sessionLoadError: undefined,
    });

    expect(acpChatSessionActions.finishPromptAttemptIfCurrent(currentSessionId, 'attempt-b')).toBe(
      true
    );
    expect(acpChatSessionStore.getSnapshot(currentSessionId)).toMatchObject({
      activePromptAttemptId: null,
      chatState: ChatState.Idle,
    });
  });

  it('keeps loaded sessions streaming when a prompt attempt is active', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');

    const snapshot = acpChatSessionActions.finishSessionLoad(
      currentSessionId,
      session(currentSessionId)
    );

    expect(snapshot.activePromptAttemptId).toBe('attempt-1');
    expect(snapshot.chatState).toBe(ChatState.Streaming);
  });

  it('keeps cancellation fail-closed across settle, stall, and timeout transitions', () => {
    const currentSessionId = sessionId('session-1');
    const start = () => {
      acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
      return acpChatSessionActions.startPromptCancellation(
        currentSessionId,
        'attempt-1',
        'request-1'
      );
    };

    expect(start()?.promptCancellation).toMatchObject({
      attemptId: 'attempt-1',
      phase: 'cancelling',
      cancelInFlight: true,
    });

    const settled = acpChatSessionActions.settlePromptCancellation(currentSessionId, 'attempt-1');
    expect(settled?.promptCancellation?.promptSettled).toBe(true);
    expect(settled?.pendingCancelPromptAttemptId).toBe('attempt-1');
    expect(
      acpChatSessionActions.reportPromptCancelRequest(currentSessionId, 'request-1', 'sent')
    ).toMatchObject({
      promptCancellation: null,
      pendingCancelPromptAttemptId: null,
      chatState: ChatState.Idle,
    });

    start();
    expect(
      acpChatSessionActions.reportPromptCancelRequest(currentSessionId, 'request-1', 'failed')
        ?.promptCancellation
    ).toMatchObject({ phase: 'cancelStalled', cancelInFlight: false });
    start();
    const timedOut = acpChatSessionActions.reportPromptCancelRequest(
      currentSessionId,
      'request-1',
      'stalled'
    );
    expect(timedOut?.promptCancellation).toMatchObject({
      phase: 'cancelStalled',
      cancelInFlight: false,
      promptSettled: false,
    });
    expect(
      acpChatSessionActions.settlePromptCancellation(currentSessionId, 'attempt-1')
    ).toMatchObject({
      promptCancellation: null,
      pendingCancelPromptAttemptId: null,
      chatState: ChatState.Idle,
    });

    start();
    acpChatSessionActions.settlePromptCancellation(currentSessionId, 'attempt-1');
    expect(
      acpChatSessionActions.reportPromptCancelRequest(currentSessionId, 'request-1', 'stalled')
    ).toMatchObject({
      promptCancellation: null,
      pendingCancelPromptAttemptId: null,
      chatState: ChatState.Idle,
    });
  });

  it('retries with a fresh cancel request, ignores stale callbacks, and preserves cancellation across replay resets', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.startPromptCancellation(currentSessionId, 'attempt-1', 'request-1');
    acpChatSessionActions.reportPromptCancelRequest(currentSessionId, 'request-1', 'stalled');

    expect(
      acpChatSessionActions.retryPromptCancellation(currentSessionId, 'request-2')
        ?.promptCancellation
    ).toMatchObject({
      phase: 'cancelling',
      requestId: 'request-2',
      cancelInFlight: true,
    });
    expect(
      acpChatSessionActions.reportPromptCancelRequest(currentSessionId, 'request-1', 'failed')
    ).toBeUndefined();
    expect(acpChatSessionActions.startSessionLoad(currentSessionId)).toMatchObject({
      promptCancellation: { attemptId: 'attempt-1', requestId: 'request-2' },
      pendingCancelPromptAttemptId: 'attempt-1',
    });
  });

  it('keeps a local prompt barrier on authoritative load until the prompt settles, and exits tracked runs on confirmed run end', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.setSessionActiveRunId(currentSessionId, 'run_1');
    acpChatSessionActions.startPromptCancellation(currentSessionId, 'attempt-1', 'request-1');
    expect(acpChatSessionActions.confirmNoActiveRun(currentSessionId)).toBeUndefined();
    expect(
      acpChatSessionActions.settlePromptCancellation(currentSessionId, 'attempt-1')
        ?.promptCancellation
    ).toMatchObject({ promptSettled: true, cancelInFlight: true });
    expect(acpChatSessionActions.confirmNoActiveRun(currentSessionId)).toMatchObject({
      promptCancellation: null,
      pendingCancelPromptAttemptId: null,
      chatState: ChatState.Idle,
    });

    acpChatSessionActions.setSessionActiveRunId(currentSessionId, 'run_1');
    acpChatSessionActions.startActiveRunCancellation(currentSessionId, 'run_1', 'request-2');
    expect(acpChatSessionStore.getSnapshot(currentSessionId)?.pendingCancelPromptAttemptId).toBeNull();
    expect(
      acpChatSessionActions.setSessionActiveRunId(currentSessionId, null)?.promptCancellation
    ).toMatchObject({ promptSettled: true, cancelInFlight: true });
    expect(
      acpChatSessionActions.reportPromptCancelRequest(currentSessionId, 'request-2', 'sent')
    ).toMatchObject({
      promptCancellation: null,
      activeRunId: null,
      chatState: ChatState.Idle,
    });
  });

  it('clears a stalled local cancellation on authoritative load', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.startPromptCancellation(currentSessionId, 'attempt-1', 'request-1');
    expect(acpChatSessionActions.confirmNoActiveRun(currentSessionId)).toBeUndefined();
    acpChatSessionActions.reportPromptCancelRequest(currentSessionId, 'request-1', 'stalled');
    expect(acpChatSessionActions.confirmNoActiveRun(currentSessionId)).toMatchObject({
      promptCancellation: null,
      pendingCancelPromptAttemptId: null,
      chatState: ChatState.Idle,
    });
  });

  it('removes pending local steer messages when cancellation starts', () => {
    const currentSessionId = sessionId('session-1');
    const localSteerMessage = {
      ...message('steer-1', 'hello'),
      metadata: { userVisible: true, agentVisible: true, steer: true },
    };

    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.addPendingLocalSteerMessage(currentSessionId, localSteerMessage);

    expect(acpChatSessionStore.getSnapshot(currentSessionId)?.messages).toHaveLength(1);

    const cancellationSnapshot = acpChatSessionActions.startPromptCancellation(
      currentSessionId,
      'attempt-1',
      'request-1'
    );

    expect(cancellationSnapshot?.messages).toEqual([]);
  });

  it('keeps confirmed local steer messages when cancellation starts', () => {
    const currentSessionId = sessionId('session-1');
    const localSteerMessage = {
      ...message('steer-1', 'hello'),
      metadata: { userVisible: true, agentVisible: true, steer: true },
    };

    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.addPendingLocalSteerMessage(currentSessionId, localSteerMessage);
    acpChatSessionActions.applyAcpSessionNotification(
      userSteerChunkNotification(currentSessionId, 'steer-1', 'hello')
    );

    const cancellationSnapshot = acpChatSessionActions.startPromptCancellation(
      currentSessionId,
      'attempt-1',
      'request-1'
    );

    expect(cancellationSnapshot?.messages).toHaveLength(1);
    expect(cancellationSnapshot?.messages[0].id).toBe('steer-1');
  });

  it('preserves steer text accumulation when another local steer is added', () => {
    const currentSessionId = sessionId('session-1');
    const firstSteerMessage = {
      ...message('steer-1', 'hello'),
      metadata: { userVisible: true, agentVisible: true, steer: true },
    };
    const secondSteerMessage = {
      ...message('steer-2', 'second'),
      metadata: { userVisible: true, agentVisible: true, steer: true },
    };

    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.addPendingLocalSteerMessage(currentSessionId, firstSteerMessage);
    acpChatSessionActions.applyAcpSessionNotification(
      userSteerChunkNotification(currentSessionId, 'steer-1', 'hel')
    );

    acpChatSessionActions.addPendingLocalSteerMessage(currentSessionId, secondSteerMessage);
    const snapshot = acpChatSessionActions.applyAcpSessionNotification(
      userSteerChunkNotification(currentSessionId, 'steer-1', 'lo')
    );

    const firstMessage = snapshot.messages.find((item) => item.id === 'steer-1');
    expect(firstMessage?.content[0]).toMatchObject({ type: 'text', text: 'hello' });
  });

  it('drops a queued steer that was never picked up when cancellation starts', () => {
    const currentSessionId = sessionId('session-1');
    const localSteerMessage = {
      ...message('steer-1', 'hello'),
      metadata: { userVisible: true, agentVisible: true, steer: true },
    };

    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');

    // queuedSteer only confirms queue acceptance; pickup needs a user_message_chunk.
    acpChatSessionActions.applyAcpSessionNotification(
      queuedSteerNotification(currentSessionId, 'steer-1')
    );

    acpChatSessionActions.addPendingLocalSteerMessage(currentSessionId, localSteerMessage);

    const snapshot = acpChatSessionStore.getSnapshot(currentSessionId);
    expect(snapshot?.messages).toHaveLength(1);

    const cancellationSnapshot = acpChatSessionActions.startPromptCancellation(
      currentSessionId,
      'attempt-1',
      'request-1'
    );
    expect(cancellationSnapshot?.messages).toHaveLength(0);
  });

  describe('a steer picked up by the server shows its text once', () => {
    const steerMessage = (id: string, text: string): Message => ({
      ...message(id, text),
      metadata: { userVisible: true, agentVisible: true, steer: true },
    });
    const steerText = (snapshot: { messages: Message[] } | undefined, id: string) => {
      const steer = snapshot?.messages.filter((item) => item.id === id) ?? [];
      expect(steer).toHaveLength(1);
      return steer[0].content[0];
    };

    it('when queuedSteer arrives before the steer response', () => {
      const currentSessionId = sessionId('session-1');

      acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
      // The server sends queuedSteer before it answers the steer request.
      acpChatSessionActions.applyAcpSessionNotification(
        queuedSteerNotification(currentSessionId, 'steer-1')
      );
      acpChatSessionActions.addPendingLocalSteerMessage(
        currentSessionId,
        steerMessage('steer-1', 'make it isosceles')
      );
      const snapshot = acpChatSessionActions.applyAcpSessionNotification(
        userSteerChunkNotification(currentSessionId, 'steer-1', 'make it isosceles')
      );

      expect(steerText(snapshot, 'steer-1')).toMatchObject({
        type: 'text',
        text: 'make it isosceles',
      });
    });

    it('when queuedSteer arrives after the steer response', () => {
      const currentSessionId = sessionId('session-1');

      acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
      acpChatSessionActions.addPendingLocalSteerMessage(
        currentSessionId,
        steerMessage('steer-1', 'make it isosceles')
      );
      acpChatSessionActions.applyAcpSessionNotification(
        queuedSteerNotification(currentSessionId, 'steer-1')
      );
      const snapshot = acpChatSessionActions.applyAcpSessionNotification(
        userSteerChunkNotification(currentSessionId, 'steer-1', 'make it isosceles')
      );

      expect(steerText(snapshot, 'steer-1')).toMatchObject({
        type: 'text',
        text: 'make it isosceles',
      });
    });

    it('when the store rebuilds its adapter between queuedSteer and pickup', () => {
      const currentSessionId = sessionId('session-1');

      acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
      acpChatSessionActions.addPendingLocalSteerMessage(
        currentSessionId,
        steerMessage('steer-1', 'first')
      );
      acpChatSessionActions.applyAcpSessionNotification(
        queuedSteerNotification(currentSessionId, 'steer-1')
      );
      // Each of these rebuilds the adapter from the store's messages.
      acpChatSessionActions.addPendingLocalSteerMessage(
        currentSessionId,
        steerMessage('steer-2', 'second')
      );
      acpChatSessionActions.setMessages(
        currentSessionId,
        acpChatSessionStore.getSnapshot(currentSessionId)?.messages ?? []
      );
      const snapshot = acpChatSessionActions.applyAcpSessionNotification(
        userSteerChunkNotification(currentSessionId, 'steer-1', 'first')
      );

      expect(steerText(snapshot, 'steer-1')).toMatchObject({ type: 'text', text: 'first' });
    });

    it('when the server streams the steer text in two chunks', () => {
      const currentSessionId = sessionId('session-1');

      acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
      acpChatSessionActions.applyAcpSessionNotification(
        queuedSteerNotification(currentSessionId, 'steer-1')
      );
      acpChatSessionActions.addPendingLocalSteerMessage(
        currentSessionId,
        steerMessage('steer-1', 'hello')
      );
      acpChatSessionActions.applyAcpSessionNotification(
        userSteerChunkNotification(currentSessionId, 'steer-1', 'hel')
      );
      // A rebuild between the chunks must keep the streamed part, not the local text.
      acpChatSessionActions.addPendingLocalSteerMessage(
        currentSessionId,
        steerMessage('steer-2', 'second')
      );
      const snapshot = acpChatSessionActions.applyAcpSessionNotification(
        userSteerChunkNotification(currentSessionId, 'steer-1', 'lo')
      );

      expect(steerText(snapshot, 'steer-1')).toMatchObject({ type: 'text', text: 'hello' });
    });

    it('when the server streams a steer this window never drew', () => {
      const currentSessionId = sessionId('session-1');

      acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
      acpChatSessionActions.applyAcpSessionNotification(
        userSteerChunkNotification(currentSessionId, 'steer-1', 'hel')
      );
      acpChatSessionActions.setMessages(
        currentSessionId,
        acpChatSessionStore.getSnapshot(currentSessionId)?.messages ?? []
      );
      const snapshot = acpChatSessionActions.applyAcpSessionNotification(
        userSteerChunkNotification(currentSessionId, 'steer-1', 'lo')
      );

      expect(steerText(snapshot, 'steer-1')).toMatchObject({ type: 'text', text: 'hello' });
    });
  });

  it('stores active run ids from session info notifications', () => {
    const currentSessionId = sessionId('session-1');

    const snapshot = acpChatSessionActions.applyAcpSessionNotification(
      activeRunNotification(currentSessionId, 'run-1')
    );

    expect(snapshot.activeRunId).toBe('run-1');
    expect(acpChatSessionStore.getSnapshot(currentSessionId)?.activeRunId).toBe('run-1');

    const clearedSnapshot = acpChatSessionActions.applyAcpSessionNotification(
      activeRunNotification(currentSessionId, null)
    );

    expect(clearedSnapshot.activeRunId).toBeNull();
  });

  it('clears active run ids when the prompt attempt finishes', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.applyAcpSessionNotification(
      activeRunNotification(currentSessionId, 'run-1')
    );

    expect(acpChatSessionActions.finishPromptAttemptIfCurrent(currentSessionId, 'attempt-1')).toBe(
      true
    );
    expect(acpChatSessionStore.getSnapshot(currentSessionId)?.activeRunId).toBeNull();
  });

  it('clears active run ids before replaying a session load', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.applyAcpSessionNotification(
      activeRunNotification(currentSessionId, 'run-1')
    );

    const snapshot = acpChatSessionActions.startSessionLoad(currentSessionId);

    expect(snapshot.activeRunId).toBeNull();
  });

  it('stores ACP tool notifications and clears them for a new prompt attempt', () => {
    const currentSessionId = sessionId('session-1');

    const snapshot = acpChatSessionActions.applyAcpSessionNotification(
      toolProgressNotification(currentSessionId)
    );

    expect(snapshot.notifications).toHaveLength(1);
    expect(snapshot.notifications[0]).toMatchObject({
      type: 'Notification',
      request_id: 'tool-1',
      message: {
        method: 'notifications/progress',
        params: {
          progressToken: 'scan-repo',
          progress: 3,
        },
      },
    });

    const nextSnapshot = acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');

    expect(nextSnapshot.notifications).toEqual([]);
  });

  it('shows live reasoning, tool calls, and text before the prompt finishes', () => {
    const id = sessionId('session-live-streaming');
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.finishSessionLoad(id, session(id));
    acpChatSessionActions.startPromptAttempt(id, 'attempt-1');
    const listener = vi.fn();
    const unsubscribe = acpChatSessionStore.subscribe(id, listener);

    const withTool = acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: {
        sessionUpdate: 'tool_call',
        toolCallId: 'tool-1',
        title: 'Read file',
        kind: 'read',
        status: 'pending',
        rawInput: { path: 'README.md' },
        _meta: { goose: { messageId: 'assistant-live' } },
      },
    } as SessionNotification);
    expect(withTool.messages[0].content).toEqual([
      expect.objectContaining({ type: 'toolRequest', id: 'tool-1' }),
    ]);

    const withThought = acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: {
        sessionUpdate: 'agent_thought_chunk',
        messageId: 'assistant-live',
        content: { type: 'text', text: 'Checking the README' },
      },
    } as SessionNotification);
    expect(withThought.messages[0].content).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ type: 'thinking', thinking: 'Checking the README' }),
        expect.objectContaining({ type: 'toolRequest', id: 'tool-1' }),
      ])
    );

    const final = acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'assistant-live', 'Done')
    );
    expect(final.messages[0].content).toEqual(
      expect.arrayContaining([expect.objectContaining({ type: 'text', text: 'Done' })])
    );
    expect(listener).toHaveBeenCalledTimes(3);
    expect(final.chatState).toBe(ChatState.Streaming);
    unsubscribe();
  });

  it('keeps the transcript on screen while a reload replays it', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-1', 'Hello')
    );
    acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    expect(acpChatSessionStore.getSnapshot(currentSessionId)?.chatState).toBe(ChatState.Idle);

    // Another device added a turn, so the chat view asks for the transcript again.
    const reloading = acpChatSessionActions.startSessionLoad(currentSessionId);

    expect(reloading.chatState).toBe(ChatState.Idle);
    expect(reloading.messages.map((item) => item.id)).toEqual(['message-1']);

    // The replay streams into the adapter; what is on screen stays until it finishes.
    const during = acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-1', 'Hello')
    );
    expect(during.messages.map((item) => item.id)).toEqual(['message-1']);

    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'World')
    );
    const finished = acpChatSessionActions.finishSessionLoad(
      currentSessionId,
      session(currentSessionId)
    );

    expect(finished.chatState).toBe(ChatState.Idle);
    expect(finished.messages.map((item) => item.id)).toEqual(['message-1', 'message-2']);
  });

  it('marks a visible chat as replaying while preserving its messages', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.setMessages(currentSessionId, [message('message-1', 'Hello')]);

    const reloading = acpChatSessionActions.startSessionLoad(currentSessionId);

    expect(reloading.replaying).toBe(true);
    expect(reloading.chatState).toBe(ChatState.Idle);
    expect(reloading.messages.map((item) => item.id)).toEqual(['message-1']);
  });

  it('keeps a pending steer across a reload until the transcript confirms it', () => {
    const currentSessionId = sessionId('session-1');
    const steerMessage = {
      ...message('steer-1', 'queued guidance'),
      metadata: { userVisible: true, agentVisible: true, steer: true },
    };
    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.addPendingLocalSteerMessage(currentSessionId, steerMessage);

    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'World')
    );
    const afterFirstReplay = acpChatSessionActions.finishSessionLoad(
      currentSessionId,
      session(currentSessionId)
    );
    expect(afterFirstReplay.messages.map((item) => item.id)).toEqual(['message-2', 'steer-1']);

    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      userSteerChunkNotification(currentSessionId, 'steer-1', 'queued guidance')
    );
    const afterSecondReplay = acpChatSessionActions.finishSessionLoad(
      currentSessionId,
      session(currentSessionId)
    );
    expect(afterSecondReplay.messages.filter((item) => item.id === 'steer-1')).toHaveLength(1);
  });

  it('keeps a pending local prompt message across a reload until cleared', () => {
    const currentSessionId = sessionId('session-1');
    const promptMessage = message('prompt-1', 'Hello');
    acpChatSessionActions.setMessages(currentSessionId, [promptMessage]);
    acpChatSessionActions.markPendingLocalPromptMessage(currentSessionId, promptMessage);

    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'World')
    );
    const afterFirstReplay = acpChatSessionActions.finishSessionLoad(
      currentSessionId,
      session(currentSessionId)
    );
    expect(afterFirstReplay.messages.map((item) => item.id)).toEqual(['message-2', 'prompt-1']);

    acpChatSessionActions.clearPendingLocalPromptMessage(currentSessionId, 'prompt-1');
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-server', 'Hello')
    );
    const afterSecondReplay = acpChatSessionActions.finishSessionLoad(
      currentSessionId,
      session(currentSessionId)
    );
    expect(afterSecondReplay.messages.map((item) => item.id)).toEqual(['message-server']);
  });

  it('does not keep a pending prompt message that is not in the transcript', () => {
    const currentSessionId = sessionId('session-1');
    const clearMessage = message('clear-1', '/clear');
    acpChatSessionActions.markPendingLocalPromptMessage(currentSessionId, clearMessage);

    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'World')
    );
    const replayed = acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    expect(replayed.messages.map((item) => item.id)).toEqual(['message-2']);
  });

  it('keeps local-only transcript messages added during a replay', () => {
    const currentSessionId = sessionId('session-1');
    const notice = message('notice-1', 'Out of credits');
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.appendLocalTranscriptMessage(currentSessionId, notice);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'World')
    );
    const replayed = acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    expect(replayed.messages.map((item) => item.id)).toEqual(['notice-1', 'message-2']);
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'World')
    );
    const reloaded = acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    expect(reloaded.messages.map((item) => item.id)).toEqual(['message-2']);
  });

  it('does not carry a local-only notice added while idle into a later replay', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.setMessages(currentSessionId, [message('kept-1', 'Kept')]);
    acpChatSessionActions.appendLocalTranscriptMessage(
      currentSessionId,
      message('notice-1', 'Out of credits')
    );
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'World')
    );
    const replayed = acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    expect(replayed.messages.map((item) => item.id)).toEqual(['message-2']);
  });

  it('drops local-only transcript messages when the transcript is cleared during a replay', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.appendLocalTranscriptMessage(
      currentSessionId,
      message('notice-1', 'Out of credits')
    );
    acpChatSessionActions.setMessages(currentSessionId, []);
    const replayed = acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    expect(replayed.messages).toEqual([]);
  });

  it('prunes a local-only notice removed by an explicit transcript update', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.appendLocalTranscriptMessage(
      currentSessionId,
      message('notice-1', 'Out of credits')
    );
    acpChatSessionActions.setMessages(currentSessionId, [message('kept-1', 'Kept')]);
    acpChatSessionActions.startSessionLoad(currentSessionId);
    const replayed = acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    expect(replayed.messages).toEqual([]);
  });

  it('keeps in-flight replay notifications when messages roll back during the replay', () => {
    const currentSessionId = sessionId('session-1');
    const question = message('question-1', 'Question');
    const clearMessage = message('clear-1', '/clear');
    acpChatSessionActions.setMessages(currentSessionId, [question, clearMessage]);
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-server', 'Answer')
    );

    // A deferred submit cancelled by Stop rolls back: /clear is removed, then the visible transcript is restored.
    acpChatSessionActions.setMessages(currentSessionId, []);
    const rolledBack = acpChatSessionActions.setMessages(currentSessionId, [question]);
    expect(rolledBack.messages.map((item) => item.id)).toEqual(['question-1']);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'Follow up')
    );

    const replayed = acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    expect(replayed.messages.map((item) => item.id)).toEqual(['message-server', 'message-2']);
  });

  it('surfaces a background refresh failure without replacing the visible chat', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.setMessages(currentSessionId, [message('message-1', 'Hello')]);
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-partial', 'Partial')
    );

    const failed = acpChatSessionActions.failSessionRefresh(currentSessionId, 'refresh failed');

    expect(failed.sessionLoadError).toBeUndefined();
    expect(failed.sessionRefreshError).toBe('refresh failed');
    expect(failed.replaying).toBe(false);
    expect(failed.messages.map((item) => item.id)).toEqual(['message-1', 'message-partial']);

    const late = acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'Later')
    );
    expect(late.messages.map((item) => item.id)).toEqual([
      'message-1',
      'message-partial',
      'message-2',
    ]);
  });

  it('accepts a steered prompt attempt and tracks its run until it ends', () => {
    const currentSessionId = sessionId('session-1');
    const original = message('message-1', 'Hello');
    const steered = {
      ...message('steer-9', 'Hello'),
      metadata: { userVisible: true, agentVisible: true, steer: true },
    };
    acpChatSessionActions.setMessages(currentSessionId, [original]);
    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');

    const accepted = acpChatSessionActions.acceptSteeredPromptAttempt(
      currentSessionId,
      'attempt-1',
      'run_9',
      'message-1',
      steered
    );

    expect(accepted).toMatchObject({
      activePromptAttemptId: null,
      activeRunId: 'run_9',
      chatState: ChatState.Streaming,
    });
    expect(accepted?.messages.map((item) => item.id)).toEqual(['steer-9']);

    const ended = acpChatSessionActions.finishTrackedSteer(currentSessionId, 'run_9');
    expect(ended.activeRunId).toBeNull();
    expect(ended.chatState).toBe(ChatState.Idle);
    expect(ended.messages.map((item) => item.id)).toEqual([]);
  });

  it('still shows the loading state when nothing is on screen yet', () => {
    const snapshot = acpChatSessionActions.startSessionLoad(sessionId('session-2'));

    expect(snapshot.chatState).toBe(ChatState.LoadingConversation);
    expect(snapshot.messages).toEqual([]);
  });

  it('resets replayed messages before starting an unloaded session load', () => {
    const currentSessionId = sessionId('session-1');
    const replayedChunk = agentMessageChunkNotification(currentSessionId, 'message-1', 'Hello');

    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(replayedChunk);

    const loadingSnapshot = acpChatSessionActions.startSessionLoad(currentSessionId);
    expect(loadingSnapshot.messages).toEqual([]);

    // While a load replay is in flight, per-notification snapshots stay frozen
    // at the load-start state (avoids O(n^2) cloning on large sessions); the
    // replayed conversation materializes in the finishSessionLoad snapshot.
    const replayedSnapshot = acpChatSessionActions.applyAcpSessionNotification(replayedChunk);
    expect(replayedSnapshot.messages).toEqual([]);

    const finishedSnapshot = acpChatSessionActions.finishSessionLoad(
      currentSessionId,
      session(currentSessionId)
    );

    expect(finishedSnapshot.messages).toHaveLength(1);
    expect(finishedSnapshot.messages[0].content).toEqual([{ type: 'text', text: 'Hello' }]);
  });

  it('keeps replayed messages when a session load fails', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-1', 'Hello')
    );

    const failedSnapshot = acpChatSessionActions.failSessionLoad(currentSessionId, 'boom');
    expect(failedSnapshot.sessionLoadError).toBe('boom');
    expect(failedSnapshot.messages.map((item) => item.id)).toEqual(['message-1']);

    const lateSnapshot = acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-2', 'World')
    );

    expect(lateSnapshot.messages.map((item) => item.id)).toEqual(['message-1', 'message-2']);
    expect(
      acpChatSessionStore.getSnapshot(currentSessionId)?.messages.map((item) => item.id)
    ).toEqual(['message-1', 'message-2']);
  });

  it('applies permission requests as waiting action-required messages', () => {
    const currentSessionId = sessionId('session-1');

    const snapshot = acpChatSessionActions.applyPermissionRequest(
      permissionRequest(currentSessionId, 'tool-1')
    );

    expect(snapshot.chatState).toBe(ChatState.WaitingForUserInput);
    expect(snapshot.messages).toHaveLength(1);
    expect(snapshot.messages[0].role).toBe('assistant');
    expect(snapshot.messages[0].content[0]).toMatchObject({
      type: 'actionRequired',
      data: {
        actionType: 'toolConfirmation',
        id: 'tool-1',
      },
    });
  });

  it('removes the current permission card when the request is cancelled', () => {
    const currentSessionId = sessionId('session-1');
    const request = permissionRequest(currentSessionId, 'tool-1');
    acpChatSessionActions.applyPermissionRequest(request);

    const snapshot = acpChatSessionActions.cancelPermissionRequest(
      currentSessionId,
      'tool-1',
      request.generation
    );

    expect(snapshot?.messages).toEqual([]);
  });

  it('resumes streaming only after the final pending user input request resolves', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.startPromptAttempt(currentSessionId, 'attempt-1');
    acpChatSessionActions.applyPermissionRequest(permissionRequest(currentSessionId, 'tool-1'));
    acpChatSessionActions.applyElicitationRequest(elicitationRequest(currentSessionId));

    const afterElicitation = acpChatSessionActions.resolveUserInputRequest(
      currentSessionId,
      acpElicitationUserInputRequestId('acp_elicitation_1')
    );

    expect(afterElicitation?.chatState).toBe(ChatState.WaitingForUserInput);

    const afterPermission = acpChatSessionActions.resolveUserInputRequest(
      currentSessionId,
      acpPermissionUserInputRequestId('tool-1')
    );

    expect(afterPermission?.chatState).toBe(ChatState.Streaming);
  });

  it('does not resume streaming after user input resolves without an active prompt', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.applyPermissionRequest(permissionRequest(currentSessionId, 'tool-1'));

    const snapshot = acpChatSessionActions.resolveUserInputRequest(
      currentSessionId,
      acpPermissionUserInputRequestId('tool-1')
    );

    expect(snapshot?.chatState).toBe(ChatState.Idle);
  });

  it('applies elicitation requests as waiting action-required messages', () => {
    const currentSessionId = sessionId('session-1');

    const snapshot = acpChatSessionActions.applyElicitationRequest(
      elicitationRequest(currentSessionId)
    );

    expect(snapshot.chatState).toBe(ChatState.WaitingForUserInput);
    expect(snapshot.messages).toHaveLength(1);
    expect(snapshot.messages[0].role).toBe('assistant');
    expect(snapshot.messages[0].content[0]).toMatchObject({
      type: 'actionRequired',
      data: {
        actionType: 'elicitation',
        id: 'acp_elicitation_1',
        message: 'Choose a project',
        requester: 'Calendar',
      },
    });
  });

  it('stores submitted elicitation status', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.applyElicitationRequest(elicitationRequest(currentSessionId));

    const snapshot = acpChatSessionActions.setElicitationStatus(
      currentSessionId,
      'acp_elicitation_1',
      'submitted'
    );

    expect(snapshot?.messages[0].content[0]).toMatchObject({
      type: 'actionRequired',
      data: {
        actionType: 'elicitation',
        id: 'acp_elicitation_1',
        isSubmitted: true,
        isCancelled: false,
        requester: 'Calendar',
      },
    });
  });

  it('keeps earlier-loaded pages when a background refresh replaces the tail', () => {
    const actions = acpChatSessionActions;
    const id = sessionId('session-preserve-earlier');
    const replay = (ids: string[]) => {
      for (const messageId of ids) {
        actions.applyAcpSessionNotification(agentMessageChunkNotification(id, messageId, 'T'));
      }
    };
    actions.startSessionLoad(id);
    replay(['tail-1', 'tail-2']);
    actions.finishSessionLoad(id, session(id), true, false, 'tail-1');
    actions.prependEarlierMessages(id, [agentMessageChunkNotification(id, 'o1', 'O')], true, 'o1');
    actions.startSessionLoad(id);
    replay(['tail-1', 'tail-2', 'tail-3']);
    const refreshed = actions.finishSessionLoad(id, session(id), true, false, 'tail-1');
    expect(refreshed.messages.map((item) => item.id)).toEqual(['o1', 'tail-1', 'tail-2', 'tail-3']);
    expect(refreshed.hasEarlier).toBe(true);
    expect(refreshed.earlierCursor).toBe('o1');
  });
  it('keeps earlier pages when a request arrives mid-replay', () => {
    const id = sessionId('session-request-mid-replay');
    const actions = acpChatSessionActions;
    actions.startSessionLoad(id);
    actions.applyAcpSessionNotification(agentMessageChunkNotification(id, 'tail-1', 'Tail one'));
    actions.finishSessionLoad(id, session(id), true, false, 'tail-1');
    actions.prependEarlierMessages(id, [agentMessageChunkNotification(id, 'o1', 'O')], true, 'o1');
    actions.startSessionLoad(id);
    actions.applyAcpSessionNotification(agentMessageChunkNotification(id, 'tail-1', 'Tail one'));
    actions.applyPermissionRequest(permissionRequest(id, 'tool-1'));
    const refreshed = actions.finishSessionLoad(id, session(id), true, false, 'tail-1');
    expect(refreshed.messages.slice(0, 2).map((item) => item.id)).toEqual(['o1', 'tail-1']);
    expect(refreshed.chatState).toBe(ChatState.WaitingForUserInput);
  });
  it('preserves a pending request prompt when replay fails', () => {
    for (const mode of ['load', 'refresh'] as const) {
      const id = sessionId(`session-request-fail-${mode}`);
      const actions = acpChatSessionActions;
      actions.startSessionLoad(id);
      actions.applyAcpSessionNotification(agentMessageChunkNotification(id, 'tail-1', 'T'));
      actions.finishSessionLoad(id, session(id), true, false, 'tail-1');
      actions.startSessionLoad(id);
      actions.applyAcpSessionNotification(agentMessageChunkNotification(id, 'tail-1', 'T'));
      actions.applyPermissionRequest(permissionRequest(id, 'tool-1'));
      const beforeFail = acpChatSessionStore.getSnapshot(id)!;
      const failed =
        mode === 'load'
          ? actions.failSessionLoad(id, 'failed')
          : actions.failSessionRefresh(id, 'failed');
      expect(failed.messages.map((item) => item.id)).toEqual(['tail-1', 'acp_permission_tool-1']);
      expect(failed.messages).not.toBe(beforeFail.messages);
      expect(failed.chatState).toBe(ChatState.WaitingForUserInput);
    }
  });
  it('cancels a pending permission request during a session replay', () => {
    const id = sessionId('session-cancel-during-replay');
    const actions = acpChatSessionActions;
    startExternalRunSession(id);
    const request = permissionRequest(id, 'tool-1');
    actions.applyPermissionRequest(request);
    actions.startSessionLoad(id);
    actions.cancelPermissionRequest(id, 'tool-1', request.generation);
    actions.applyAcpSessionNotification(agentMessageChunkNotification(id, 'tail-1', 'Tail'));
    const finished = actions.finishSessionLoad(id, session(id), true, false, 'tail-1');
    expect(finished.messages.map((item) => item.id)).toEqual(['tail-1']);
    expect(finished.chatState).not.toBe(ChatState.WaitingForUserInput);
  });
  it('advances stateVersion only when run or chat state changes', () => {
    const id = sessionId('session-state-version');
    const first = acpChatSessionActions.setMessages(id, []);
    const second = acpChatSessionActions.setMessages(id, []);
    expect(second.stateVersion).toBe(first.stateVersion);
    const busy = acpChatSessionActions.setSessionActiveRunId(id, 'run_x');
    expect(busy.stateVersion).toBeGreaterThan(second.stateVersion!);
  });
  it('drops earlier pages when a truncated reload no longer starts at the previous tail', () => {
    const actions = acpChatSessionActions;
    const id = sessionId('session-truncated-drop-earlier');
    const replay = (ids: string[]) => {
      for (const messageId of ids) {
        actions.applyAcpSessionNotification(agentMessageChunkNotification(id, messageId, 'M'));
      }
    };
    actions.startSessionLoad(id);
    replay(['tail-2', 'tail-3', 'tail-4']);
    actions.finishSessionLoad(id, session(id), true, false, 'tail-2');
    const card = (messageId: string) => agentMessageChunkNotification(id, messageId, 'E');
    actions.prependEarlierMessages(id, [card('e1'), card('e2')], true, 'e1');
    actions.startSessionLoad(id);
    replay(['tail-3', 'tail-4', 'tail-5']);
    const refreshed = actions.finishSessionLoad(id, session(id), true, false, 'tail-3');
    expect(refreshed.messages.map((item) => item.id)).toEqual(['tail-3', 'tail-4', 'tail-5']);
    expect(refreshed.hasEarlier).toBe(true);
    expect(refreshed.earlierCursor).toBe('tail-3');
  });
  it('keeps an earlier page that finishes while a reload is replaying', () => {
    const actions = acpChatSessionActions;
    const id = sessionId('session-earlier-during-reload');
    const tail = () => agentMessageChunkNotification(id, 'tail-1', 'T');
    actions.startSessionLoad(id);
    actions.applyAcpSessionNotification(tail());
    actions.finishSessionLoad(id, session(id), true, false, 'tail-1');
    actions.startSessionLoad(id);
    actions.applyAcpSessionNotification(tail());
    actions.prependEarlierMessages(id, [agentMessageChunkNotification(id, 'o1', 'O')], false);
    const finished = actions.finishSessionLoad(id, session(id), true, false, 'tail-1');
    expect(finished.messages.map((item) => item.id)).toEqual(['o1', 'tail-1']);
    expect(finished.hasEarlier).toBe(false);
  });
  it('marks the session busy for an external active run and idle when it ends', () => {
    const id = sessionId('session-external-run');
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1', 'Tail')
    );
    acpChatSessionActions.finishSessionLoad(id, session(id));
    const busy = acpChatSessionActions.applyAcpSessionNotification(
      activeRunNotification(id, 'run_background')
    );
    expect(busy.activeRunId).toBe('run_background');
    expect(busy.chatState).toBe(ChatState.Streaming);
    const idle = acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, null));
    expect(idle.activeRunId).toBeNull();
    expect(idle.chatState).toBe(ChatState.Idle);
  });
  it('clears external busy state on cancellation or error via activeRunId sync', () => {
    const id = sessionId('session-external-busy-clear');
    acpChatSessionActions.setSessionMetadata(id, session(id));
    acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, 'run_bg'));
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.Streaming);
    acpChatSessionActions.setSessionActiveRunId(id, null);
    expect(acpChatSessionStore.getSnapshot(id)?.activeRunId).toBeNull();
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.Idle);
  });
  it('keeps external busy state across a reload and clears it when the server reports idle', () => {
    const id = sessionId('session-external-busy-reload');
    const s = session(id);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1', 'Tail')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, 'run_bg'));
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1', 'Tail')
    );
    acpChatSessionActions.finishSessionLoad(id, s, true, false, 'tail-1');
    expect(acpChatSessionStore.getSnapshot(id)?.activeRunId).toBe('run_bg');
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.Streaming);
    acpChatSessionActions.setSessionActiveRunId(id, null);
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.Idle);
  });
  it('does not notify for a notification that changes nothing', () => {
    const id = sessionId('session-noop-notification');
    acpChatSessionActions.startSessionLoad(id);
    const before = acpChatSessionActions.finishSessionLoad(id, session(id));
    const listener = vi.fn();
    const unsubscribe = acpChatSessionStore.subscribe(id, listener);
    const snapshot = acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: { sessionUpdate: 'session_info_update' },
    } as SessionNotification);
    expect(snapshot).toBe(before);
    expect(listener).not.toHaveBeenCalled();
    const read = acpChatSessionStore.getSnapshot(id);
    expect(read?.notifications).toBe(before.notifications);
    expect(read?.tokenState).toBe(before.tokenState);
    unsubscribe();
  });
  it('renders an incoming agent message from an external run immediately', () => {
    const id = sessionId('session-agent-message');
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.finishSessionLoad(id, session(id));
    const listener = vi.fn();
    const unsubscribe = acpChatSessionStore.subscribe(id, listener);
    acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, 'run_background'));
    const snapshot = acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: {
        sessionUpdate: 'user_message_chunk',
        messageId: 'agent-msg-1',
        content: { type: 'text', text: 'Hello from another chat' },
        _meta: {
          goose: {
            messageId: 'agent-msg-1',
            agentMessage: { fromSessionId: 'other', fromTitle: 'Other chat', body: 'Hello' },
          },
        },
      },
    } as SessionNotification);
    expect(snapshot.messages.map((item) => item.id)).toEqual(['agent-msg-1']);
    expect(snapshot.chatState).toBe(ChatState.Streaming);
    expect(listener).toHaveBeenCalled();
    unsubscribe();
  });
  it('stores cancelled elicitation status', () => {
    const currentSessionId = sessionId('session-1');

    acpChatSessionActions.applyElicitationRequest(elicitationRequest(currentSessionId));

    const snapshot = acpChatSessionActions.setElicitationStatus(
      currentSessionId,
      'acp_elicitation_1',
      'cancelled'
    );

    expect(snapshot?.messages[0].content[0]).toMatchObject({
      type: 'actionRequired',
      data: {
        actionType: 'elicitation',
        id: 'acp_elicitation_1',
        isSubmitted: false,
        isCancelled: true,
        requester: 'Calendar',
      },
    });
  });
  it('keeps an external run busy when a session refresh fails', () => {
    const id = sessionId('session-failed-refresh-busy');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1', 'Tail')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, 'run_bg'));
    acpChatSessionActions.startSessionLoad(id);
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.activeRunId).toBe('run_bg');
    expect(snapshot.chatState).toBe(ChatState.Streaming);
  });
  it('keeps a live message received while a session refresh fails', () => {
    const id = sessionId('session-failed-refresh-message');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'history-1', 'History')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'live-1', 'Live')
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['history-1', 'live-1']);
  });
  it('reconciles a partial visible message with its finalized replay copy on refresh failure', () => {
    const currentSessionId = sessionId('session-1');
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-1', 'Partial')
    );
    acpChatSessionActions.finishSessionLoad(currentSessionId, session(currentSessionId));
    acpChatSessionActions.startSessionLoad(currentSessionId);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(currentSessionId, 'message-1', 'Partial reply finalized')
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(currentSessionId, 'refresh failed');
    expect(snapshot.messages).toHaveLength(1);
    expect(snapshot.messages[0].content).toEqual([
      { type: 'text', text: 'Partial reply finalized' },
    ]);
  });

  it('prepends earlier replay messages when a full-history refresh fails', () => {
    const id = sessionId('session-failed-full-history');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-601', 'Tail 601', 601)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1000', 'Tail 1000', 1000)
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'replay-1', 'Replay 1', 1)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'replay-2', 'Replay 2', 2)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.id)).toEqual([
      'replay-1',
      'replay-2',
      'tail-601',
      'tail-1000',
    ]);
    expect(snapshot.hasEarlier).toBe(true);
    expect(snapshot.earlierCursor).toBeUndefined();
  });
  it('orders unmatched replay messages before visible messages with equal timestamps', () => {
    const id = sessionId('session-failed-tied-timestamps');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-601', 'Tail 601', 1000)
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id, { fullHistory: true });
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'replay-1', 'Replay 1', 1000)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'replay-2', 'Replay 2', 1000)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['replay-1', 'replay-2', 'tail-601']);
  });
  it('inserts pending replay messages before the next anchor when timestamps tie', () => {
    const id = sessionId('session-replay-anchor-timestamp-tie');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'a', 'A', 1000)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'b', 'B', 1000)
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'a', 'A', 1000)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'x', 'X', 1000)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'b', 'B', 1000)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['a', 'x', 'b']);
  });
  it('places trusted replay messages between unmatched visible messages between anchors', () => {
    const id = sessionId('session-replay-between-visible');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'a', 'A', 100)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'l', 'L', 200)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'b', 'B', 300)
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'a', 'A', 100)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'x', 'X', 150)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'b', 'B', 300)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['a', 'x', 'l', 'b']);
  });
  it('keeps unmatched messages without timestamps after the visible tail', () => {
    const id = sessionId('session-failed-missing-timestamps');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-601', 'Tail 601', 1000)
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id, { fullHistory: true });
    acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: {
        sessionUpdate: 'agent_message_chunk',
        messageId: 'live-1',
        content: { type: 'text', text: 'Live 1' },
      },
    } as SessionNotification);
    acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: {
        sessionUpdate: 'agent_message_chunk',
        messageId: 'live-2',
        content: { type: 'text', text: 'Live 2' },
      },
    } as SessionNotification);
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['tail-601', 'live-1', 'live-2']);
  });
  it('keeps a live fallback message after the tail while a full-history replay is anchored', () => {
    const id = sessionId('session-live-fallback-full-history');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-601', 'Tail 601', 601)
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id, { fullHistory: true });
    acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: {
        sessionUpdate: 'user_message_chunk',
        _meta: { goose: { created: 1000 } },
        content: { type: 'text', text: 'Live' },
      },
    } as SessionNotification);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-601', 'Tail 601', 601)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.content)).toEqual([
      [{ type: 'text', text: 'Tail 601' }],
      [{ type: 'text', text: 'Live' }],
    ]);
  });
  it('keeps replay metadata consistent after a failed refresh so a later refresh merges history', () => {
    const id = sessionId('session-replay-failure-metadata');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-601', 'Tail 601', 601)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1000', 'Tail 1000', 1000)
    );
    acpChatSessionActions.finishSessionLoad(id, s, true, false, 'cursor-600');
    acpChatSessionActions.startSessionLoad(id, { fullHistory: true });
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'replay-1', 'Replay 1', 1)
    );
    const failed = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(failed.messages.map((item) => item.id)).toEqual(['replay-1', 'tail-601', 'tail-1000']);
    expect(failed.hasEarlier).toBe(true);
    expect(failed.earlierCursor).toBeUndefined();
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-601', 'Tail 601', 601)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1000', 'Tail 1000', 1000)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1001', 'Tail 1001', 1001)
    );
    const refreshed = acpChatSessionActions.finishSessionLoad(id, s, true, false, 'cursor-600');
    expect(refreshed.messages.map((item) => item.id)).toEqual([
      'replay-1',
      'tail-601',
      'tail-1000',
      'tail-1001',
    ]);
    expect(refreshed.hasEarlier).toBe(true);
  });
  it('keeps a live message arriving before a replay anchor after the visible tail', () => {
    const id = sessionId('session-live-before-replay-anchor');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'history-1', 'History 1', 100)
    );
    acpChatSessionActions.finishSessionLoad(id, s, true, false, 'cursor-0');
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: {
        sessionUpdate: 'agent_message_chunk',
        messageId: 'live-1',
        content: { type: 'text', text: 'Live 1' },
      },
    } as SessionNotification);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'history-1', 'History 1', 100)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['history-1', 'live-1']);
    expect(snapshot.hasEarlier).toBe(true);
    expect(snapshot.earlierCursor).toBe('cursor-0');
  });
  it('places mixed fallback and timestamped unmatched replay messages independently', () => {
    const id = sessionId('session-mixed-replay-timestamps');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-601', 'Tail 601', 601)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1000', 'Tail 1000', 1000)
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification({
      sessionId: id,
      update: {
        sessionUpdate: 'agent_message_chunk',
        messageId: 'live-1',
        content: { type: 'text', text: 'Live 1' },
      },
    } as SessionNotification);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'older-1', 'Older 1', 1)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.id)).toEqual([
      'older-1',
      'tail-601',
      'tail-1000',
      'live-1',
    ]);
  });
  it('preserves existing message usage when a failed refresh replays it without usage', () => {
    const id = sessionId('session-reconcile-usage');
    const s = session(id);
    const existing = message('message-1', 'Hello');
    existing.metadata = {
      ...existing.metadata,
      usage: { inputTokens: 10, outputTokens: 5, totalTokens: 15 },
    };
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.setMessages(id, [existing]);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'message-1', 'Hello')
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages[0].metadata.usage).toEqual({
      inputTokens: 10,
      outputTokens: 5,
      totalTokens: 15,
    });
    expect(snapshot.messages[0].created).toBe(123);
  });
  it('deduplicates id-less replay messages already visible on a failed refresh', () => {
    const id = sessionId('session-replay-idless');
    const s = session(id);
    const idless = (): SessionNotification =>
      ({
        sessionId: id,
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: 'Hello' },
          _meta: { goose: { created: 100 } },
        },
      }) as SessionNotification;
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(idless());
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(idless());
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages).toHaveLength(1);
    expect(snapshot.messages[0].content).toEqual([{ type: 'text', text: 'Hello' }]);
  });
  it('reconciles id-less partial messages with trusted timestamps', () => {
    const id = sessionId('session-replay-idless-partial');
    const s = session(id);
    const idless = (text: string): SessionNotification =>
      ({
        sessionId: id,
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text },
          _meta: { goose: { created: 100 } },
        },
      }) as SessionNotification;
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(idless('Partial'));
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(idless('Partial reply finalized'));
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages).toHaveLength(1);
    expect(snapshot.messages[0].content).toEqual([
      { type: 'text', text: 'Partial reply finalized' },
    ]);
  });
  it('reconciles a live fallback partial with a trusted replay finalization', () => {
    const id = sessionId('session-replay-idless-fallback-partial');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      idlessAgentMessageNotification(id, 'Partial')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      idlessAgentMessageNotification(id, 'Partial reply finalized', 100)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages).toHaveLength(1);
    expect(snapshot.messages[0].content).toEqual([
      { type: 'text', text: 'Partial reply finalized' },
    ]);
    expect(snapshot.messages[0].created).toBe(100);
  });
  it('reconciles a live fallback partial with an untimestamped replay finalization', () => {
    const id = sessionId('session-replay-idless-both-fallback');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      idlessAgentMessageNotification(id, 'Partial')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      idlessAgentMessageNotification(id, 'Partial reply finalized')
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages).toHaveLength(1);
    expect(snapshot.messages[0].content).toEqual([
      { type: 'text', text: 'Partial reply finalized' },
    ]);
  });
  it('promotes an id-less live partial when replay returns its id-bearing copy', () => {
    const id = sessionId('session-replay-idless-to-id');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      idlessAgentMessageNotification(id, 'Partial')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'promoted-1', 'Partial reply finalized', 100)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((message) => message.id)).toEqual(['promoted-1']);
    expect(snapshot.messages[0].content).toEqual([
      { type: 'text', text: 'Partial reply finalized' },
    ]);
    expect(snapshot.hasEarlier).toBe(false);
  });
  it('reconciles an id-bearing live partial with an id-less replay copy', () => {
    const id = sessionId('session-replay-id-to-idless');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'existing-1', 'Partial', 100)
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      idlessAgentMessageNotification(id, 'Partial reply finalized', 100)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((message) => message.id)).toEqual(['existing-1']);
    expect(snapshot.messages[0].content).toEqual([
      { type: 'text', text: 'Partial reply finalized' },
    ]);
  });
  it('places trusted replay before a fallback-marked visible message', () => {
    const id = sessionId('session-replay-trusted-before-fallback');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'live-1', 'Live')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'history-1', 'History', 9_000_000_000_000_000)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((message) => message.id)).toEqual(['history-1', 'live-1']);
  });
  it('places trusted replay before a fallback-marked anchor', () => {
    const id = sessionId('session-replay-trusted-before-fallback-anchor');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'anchor-1', 'Live reply')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'x-1', 'Earlier', 9_000_000_000_000_000)
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'anchor-1', 'Live reply')
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((message) => message.id)).toEqual(['x-1', 'anchor-1']);
  });
  it('keeps distinct id-less messages with the same role and timestamp', () => {
    const id = sessionId('session-replay-idless-distinct-content');
    const s = session(id);
    const idless = (text: string): SessionNotification =>
      ({
        sessionId: id,
        update: {
          sessionUpdate: 'user_message_chunk',
          content: { type: 'text', text },
          _meta: { goose: { created: 100 } },
        },
      }) as SessionNotification;
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(idless('A'));
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(idless('B'));
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.content)).toEqual([
      [{ type: 'text', text: 'A' }],
      [{ type: 'text', text: 'B' }],
    ]);
  });
  it('keeps id-less messages with differing trusted timestamps', () => {
    const id = sessionId('session-replay-idless-trusted-mismatch');
    const s = session(id);
    const idless = (created: number): SessionNotification =>
      ({
        sessionId: id,
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: 'Hello' },
          _meta: { goose: { created } },
        },
      }) as SessionNotification;
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(idless(100));
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(idless(200));
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.created)).toEqual([100, 200]);
  });

  it('reconciles trusted created timestamps for id-less messages', () => {
    const id = sessionId('session-replay-idless-trusted-created');
    const s = session(id);
    const liveIdless = (): SessionNotification =>
      ({
        sessionId: id,
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: 'Hello' },
        },
      }) as SessionNotification;
    const trustedIdless = (): SessionNotification =>
      ({
        sessionId: id,
        update: {
          sessionUpdate: 'agent_message_chunk',
          content: { type: 'text', text: 'Hello' },
          _meta: { goose: { created: 100 } },
        },
      }) as SessionNotification;
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(liveIdless());
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(trustedIdless());
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages).toHaveLength(1);
    expect(snapshot.messages[0].created).toBe(100);
  });
  it('reconciles the longest id-less content match when replay finalizes text', () => {
    const id = sessionId('session-replay-prefix-ambiguity');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.setMessages(id, [
      { ...message('', 'Hi'), role: 'assistant', created: 100 },
      { ...message('', 'Hi there'), role: 'assistant', created: 100 },
    ]);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      idlessAgentMessageNotification(id, 'Hi there!', 100)
    );
    const snapshot = acpChatSessionActions.failSessionRefresh(id, 'refresh failed');
    expect(snapshot.messages.map((item) => item.content[0])).toEqual([
      { type: 'text', text: 'Hi' },
      { type: 'text', text: 'Hi there!' },
    ]);
  });
  it('keeps an external run busy when a session load fails', () => {
    const id = sessionId('session-failed-load-busy');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1', 'Tail')
    );
    acpChatSessionActions.finishSessionLoad(id, s);
    acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, 'run_bg'));
    acpChatSessionActions.startSessionLoad(id);
    const snapshot = acpChatSessionActions.failSessionLoad(id, 'load failed');
    expect(snapshot.activeRunId).toBe('run_bg');
    expect(snapshot.chatState).toBe(ChatState.Streaming);
  });
  it('drops queued earlier pages when a reload fails', () => {
    const id = sessionId('session-failed-drop-earlier');
    const s = session(id),
      a = acpChatSessionActions;
    a.setSessionMetadata(id, s);
    a.startSessionLoad(id);
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't1', 'T'));
    a.finishSessionLoad(id, s, true, false, 't1');
    a.startSessionLoad(id);
    a.prependEarlierMessages(id, [agentMessageChunkNotification(id, 'e1', 'E')], false, 'e1');
    a.failSessionRefresh(id, 'failed');
    a.startSessionLoad(id);
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't1', 'T'));
    const snapshot = a.finishSessionLoad(id, s, true, false, 't1');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['t1']);
  });
  it('ignores queued earlier pages when a full history load finishes', () => {
    const id = sessionId('session-full-ignores-earlier');
    const s = session(id),
      a = acpChatSessionActions;
    a.setSessionMetadata(id, s);
    a.startSessionLoad(id);
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't1', 'T'));
    a.finishSessionLoad(id, s, true, false, 't1');
    a.startSessionLoad(id);
    a.prependEarlierMessages(id, [agentMessageChunkNotification(id, 'e1', 'E')], false, 'e1');
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 'all-1', 'H'));
    const snapshot = a.finishSessionLoad(id, s, false, true);
    expect(snapshot.messages.map((item) => item.id)).toEqual(['all-1']);
    expect(snapshot.hasEarlier).toBe(false);
    expect(snapshot.earlierCursor).toBeUndefined();
  });
  it('drops a pending earlier page when the reloaded tail cursor shifted', () => {
    const id = sessionId('session-shifted-pending-page');
    const s = session(id),
      a = acpChatSessionActions;
    a.setSessionMetadata(id, s);
    a.startSessionLoad(id);
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't1', 'O'));
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't2', 'T'));
    a.finishSessionLoad(id, s, true, false, 't1');
    a.startSessionLoad(id);
    a.prependEarlierMessages(id, [agentMessageChunkNotification(id, 'e1', 'E')], false, 'e1', 't1');
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't2', 'T'));
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't3', 'R'));
    const snapshot = a.finishSessionLoad(id, s, true, false, 't2');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['t2', 't3']);
    expect(snapshot.hasEarlier).toBe(true);
    expect(snapshot.earlierCursor).toBe('t2');
  });
  it('drops a pending earlier page when the reloaded transcript was truncated', () => {
    const id = sessionId('session-truncated-pending-page');
    const s = session(id),
      a = acpChatSessionActions;
    a.setSessionMetadata(id, s);
    a.startSessionLoad(id);
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't1', 'O'));
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 't2', 'T'));
    a.finishSessionLoad(id, s, true, false, 't1');
    a.startSessionLoad(id);
    a.prependEarlierMessages(id, [agentMessageChunkNotification(id, 'e1', 'E')], false, 'e1', 't1');
    a.applyAcpSessionNotification(agentMessageChunkNotification(id, 'r1', 'N'));
    const snapshot = a.finishSessionLoad(id, s, true, false, 'r1');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['r1']);
    expect(snapshot.hasEarlier).toBe(true);
    expect(snapshot.earlierCursor).toBe('r1');
  });
  it('applies a pending earlier page when the reloaded tail cursor is unchanged', () => {
    const id = sessionId('session-unchanged-pending-page');
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-101', 'One')
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-102', 'Two')
    );
    acpChatSessionActions.finishSessionLoad(id, s, true, false, 'tail-101');
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.prependEarlierMessages(
      id,
      [agentMessageChunkNotification(id, 'earlier-1', 'Earlier')],
      false,
      'earlier-1',
      'tail-101'
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-101', 'One')
    );
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-102', 'Two')
    );
    const snapshot = acpChatSessionActions.finishSessionLoad(id, s, true, false, 'tail-101');
    expect(snapshot.messages.map((item) => item.id)).toEqual(['earlier-1', 'tail-101', 'tail-102']);
    expect(snapshot.hasEarlier).toBe(false);
    expect(snapshot.earlierCursor).toBe('earlier-1');
  });
  function startExternalRunSession(id: string) {
    const s = session(id);
    acpChatSessionActions.setSessionMetadata(id, s);
    acpChatSessionActions.startSessionLoad(id);
    acpChatSessionActions.applyAcpSessionNotification(
      agentMessageChunkNotification(id, 'tail-1', 'Tail')
    );
    acpChatSessionActions.finishSessionLoad(id, s, false, false);
    acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, 'run_bg'));
    return s;
  }
  it('returns to Idle when an external run ends with a request then resolves or cancels it', () => {
    for (const action of ['resolve', 'cancel'] as const) {
      const id = sessionId(`session-external-waiting-${action}`);
      startExternalRunSession(id);
      const request = permissionRequest(id, 'tool-1');
      acpChatSessionActions.applyPermissionRequest(request);
      acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, null));
      expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.WaitingForUserInput);
      if (action === 'resolve') {
        acpChatSessionActions.resolveUserInputRequest(
          id,
          acpPermissionUserInputRequestId('tool-1')
        );
      } else {
        acpChatSessionActions.cancelPermissionRequest(id, 'tool-1', request.generation);
      }
      const snapshot = acpChatSessionStore.getSnapshot(id);
      expect(snapshot?.chatState).toBe(ChatState.Idle);
      expect(snapshot?.progressMessage).toBeUndefined();
    }
  });
  it('clears busy state when the synced active run clears to null', () => {
    const id = sessionId('session-synced-waiting-idle');
    startExternalRunSession(id);
    const request = permissionRequest(id, 'tool-1');
    acpChatSessionActions.applyPermissionRequest(request);
    acpChatSessionActions.resolveUserInputRequest(id, acpPermissionUserInputRequestId('tool-1'));
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.Streaming);
    acpChatSessionActions.setSessionActiveRunId(id, null);
    const snapshot = acpChatSessionStore.getSnapshot(id);
    expect(snapshot?.chatState).toBe(ChatState.Idle);
    expect(snapshot?.progressMessage).toBeUndefined();
  });
  it('keeps WaitingForUserInput when an external run ends with a pending request', () => {
    const id = sessionId('session-external-waiting-still-pending');
    startExternalRunSession(id);
    acpChatSessionActions.applyPermissionRequest(permissionRequest(id, 'tool-1'));
    acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, null));
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.WaitingForUserInput);
  });
  it('returns to Idle when an external run ends and an elicitation is cancelled', () => {
    const id = sessionId('session-external-elicitation-cancel');
    startExternalRunSession(id);
    acpChatSessionActions.applyElicitationRequest(elicitationRequest(id));
    acpChatSessionActions.applyAcpSessionNotification(activeRunNotification(id, null));
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.WaitingForUserInput);
    const actions = acpChatSessionActions;
    actions.setElicitationStatus(id, 'acp_elicitation_1', 'cancelled');
    actions.resolveUserInputRequest(id, acpElicitationUserInputRequestId('acp_elicitation_1'));
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.Idle);
  });
  it('preserves pending input requests across session reloads', () => {
    const actions = acpChatSessionActions;
    for (const outcome of ['finish', 'fail'] as const) {
      const id = sessionId(`session-pending-reload-${outcome}`);
      startExternalRunSession(id);
      actions.applyPermissionRequest(permissionRequest(id, 'tool-1'));
      actions.startSessionLoad(id);
      actions.applyAcpSessionNotification(agentMessageChunkNotification(id, 'tail-1', 'Tail'));
      const snapshot =
        outcome === 'finish'
          ? actions.finishSessionLoad(id, session(id), false, false)
          : actions.failSessionRefresh(id, 'failed');
      expect(snapshot.chatState).toBe(ChatState.WaitingForUserInput);
      expect(
        snapshot.messages.some((item) =>
          item.content.some((part) => part.type === 'actionRequired')
        )
      ).toBe(true);
    }
  });
  it('ignores a permission cancellation with a stale generation', () => {
    const actions = acpChatSessionActions;
    const id = sessionId('session-stale-cancel');
    actions.setMessages(id, []);
    const request = permissionRequest(id, 'tool-1');
    actions.applyPermissionRequest(request);
    const stale = actions.cancelPermissionRequest(id, 'tool-1', request.generation + 1);
    expect(stale?.chatState).toBe(ChatState.WaitingForUserInput);
    actions.cancelPermissionRequest(id, 'tool-1', request.generation);
    expect(acpChatSessionStore.getSnapshot(id)?.chatState).toBe(ChatState.Idle);
  });
  it('ignores a stale cancellation for a request applied during replay', () => {
    const a = acpChatSessionActions;
    const id = sessionId('session-replay-stale-cancel');
    startExternalRunSession(id);
    const first = permissionRequest(id, 'tool-1');
    a.applyPermissionRequest(first);
    a.startSessionLoad(id);
    const live = { ...first, generation: 'generation-live' };
    a.applyPermissionRequest(live);
    const stale = a.cancelPermissionRequest(id, 'tool-1', first.generation);
    expect(stale?.chatState).toBe(ChatState.WaitingForUserInput);
    const matched = a.cancelPermissionRequest(id, 'tool-1', live.generation);
    expect(matched?.chatState).not.toBe(ChatState.WaitingForUserInput);
  });
});

describe('useAcpChatSessionSnapshot', () => {
  const sessionId = 'hook-session-1';

  afterEach(() => {
    acpChatSessionActions.deleteSnapshot(sessionId);
  });

  it('subscribes to session store snapshots', () => {
    const { result } = renderHook(() => useAcpChatSessionSnapshot(sessionId));

    expect(result.current).toBeUndefined();

    const nextMessage = message('message-1', 'Hello from hook');
    act(() => {
      acpChatSessionActions.setMessages(sessionId, [nextMessage]);
    });

    expect(result.current?.messages).toEqual([nextMessage]);
  });
});
it('suppresses live messages only when later messages are hidden', () => {
  acpChatSessionActions.failSessionLoad('windowed', 'boom');
  acpChatSessionActions.applyMessageWindow('windowed', [], { hasEarlier: false, hasLater: true });
  acpChatSessionActions.applyAcpSessionNotification(
    agentMessageChunkNotification('windowed', 'live-1', 'Hidden')
  );
  expect(acpChatSessionStore.getSnapshot('windowed')?.messages).toHaveLength(0);
  acpChatSessionActions.applyMessageWindow('windowed', [], { hasEarlier: true, hasLater: false });
  acpChatSessionActions.applyAcpSessionNotification(
    agentMessageChunkNotification('windowed', 'live-2', 'Shown')
  );
  expect(acpChatSessionStore.getSnapshot('windowed')?.messages).toHaveLength(1);
});

it('keeps pending request cards and local steers when applying a message window', () => {
  const id = 'window-preserve';
  acpChatSessionActions.failSessionLoad(id, 'boom');
  acpChatSessionActions.applyPermissionRequest(permissionRequest(id, 'tool-1'));
  acpChatSessionActions.applyElicitationRequest(elicitationRequest(id));
  const steer = {
    ...message('steer-1', 'steer me'),
    metadata: { userVisible: true, agentVisible: true, steer: true },
  };
  acpChatSessionActions.addPendingLocalSteerMessage(id, steer);
  const snapshot = acpChatSessionActions.applyMessageWindow(id, [], {
    hasEarlier: true,
    hasLater: false,
  });
  expect(
    snapshot.messages.filter((item) => item.content[0]?.type === 'actionRequired')
  ).toHaveLength(2);
  expect(snapshot.messages.some((item) => item.id === 'steer-1')).toBe(true);
});
