import type {
  RequestPermissionRequest,
  RequestPermissionResponse,
} from '@agentclientprotocol/sdk/unstable';
import type { Permission } from '../types/permissions';
import {
  acpChatSessionActions,
  acpChatSessionStore,
  acpPermissionUserInputRequestId,
} from './chatSessionStore';
import type { AcpPermissionRequest } from './permissionRequestTypes';

interface PendingPermissionRequest {
  request: RequestPermissionRequest;
  generation: string;
  promptAttemptId?: string;
  resolve: (response: RequestPermissionResponse) => void;
}

const pendingRequests = new Map<string, PendingPermissionRequest>();

export async function requestAcpPermission(
  request: RequestPermissionRequest
): Promise<RequestPermissionResponse> {
  const key = permissionRequestKey(request.sessionId, request.toolCall.toolCallId);
  const previous = pendingRequests.get(key);
  if (previous) {
    previous.resolve(cancelledPermissionResponse());
  }

  return new Promise<RequestPermissionResponse>((resolve) => {
    const permissionRequest: AcpPermissionRequest = {
      generation: globalThis.crypto.randomUUID(),
      request,
    };
    const snapshot = acpChatSessionStore.getSnapshot(request.sessionId);
    const promptAttemptId =
      snapshot?.activePromptAttemptId ??
      (snapshot?.pendingCancelPromptAttemptId && !snapshot.activeRunId
        ? snapshot.pendingCancelPromptAttemptId
        : undefined);
    pendingRequests.set(key, { ...permissionRequest, promptAttemptId, resolve });
    acpChatSessionActions.applyPermissionRequest(permissionRequest);
  });
}

export function resolveAcpPermissionRequest(
  sessionId: string,
  toolCallId: string,
  generation: string | undefined,
  action: Permission
): boolean {
  const key = permissionRequestKey(sessionId, toolCallId);
  const pending = pendingRequests.get(key);
  if (!pending || !generation || pending.generation !== generation) {
    return false;
  }

  const pendingCancelAttemptId =
    acpChatSessionStore.getSnapshot(sessionId)?.pendingCancelPromptAttemptId;
  pendingRequests.delete(key);
  if (
    pendingCancelAttemptId != null &&
    pending.promptAttemptId === pendingCancelAttemptId
  ) {
    acpChatSessionActions.cancelPermissionRequest(
      sessionId,
      pending.request.toolCall.toolCallId,
      pending.generation
    );
    pending.resolve(cancelledPermissionResponse());
    return true;
  }

  acpChatSessionActions.resolveUserInputRequest(
    sessionId,
    acpPermissionUserInputRequestId(toolCallId)
  );
  pending.resolve(permissionResponseForAction(pending.request, action));
  return true;
}

export function cancelAcpPermissionRequestsForSession(
  sessionId: string,
  promptAttemptId?: string
): void {
  const snapshot = acpChatSessionStore.getSnapshot(sessionId);
  const ownsCurrentCancellation =
    promptAttemptId !== undefined &&
    (snapshot?.activePromptAttemptId === promptAttemptId ||
      (snapshot?.pendingCancelPromptAttemptId === promptAttemptId &&
        snapshot?.activeRunId == null) ||
      (!snapshot?.activePromptAttemptId &&
        !snapshot?.pendingCancelPromptAttemptId &&
        snapshot?.activeRunId == null));
  for (const [key, pending] of pendingRequests) {
    if (
      pending.request.sessionId === sessionId &&
      (promptAttemptId === undefined ||
        pending.promptAttemptId === promptAttemptId ||
        (pending.promptAttemptId === undefined && ownsCurrentCancellation))
    ) {
      pendingRequests.delete(key);
      acpChatSessionActions.cancelPermissionRequest(
        sessionId,
        pending.request.toolCall.toolCallId,
        pending.generation
      );
      pending.resolve(cancelledPermissionResponse());
    }
  }
}

function permissionResponseForAction(
  request: RequestPermissionRequest,
  action: Permission
): RequestPermissionResponse {
  if (action === 'cancel') {
    return cancelledPermissionResponse();
  }

  const optionId = permissionOptionIdForAction(request, action);
  if (!optionId) {
    return cancelledPermissionResponse();
  }

  return {
    outcome: {
      outcome: 'selected',
      optionId,
    },
  };
}

function permissionOptionIdForAction(
  request: RequestPermissionRequest,
  action: Permission
): string | undefined {
  const kind = permissionOptionKindForAction(action);
  if (!kind) {
    return undefined;
  }

  return request.options.find((candidate) => candidate.kind === kind)?.optionId;
}

function permissionOptionKindForAction(action: Permission) {
  switch (action) {
    case 'allow_once':
      return 'allow_once';
    case 'always_allow':
      return 'allow_always';
    case 'deny_once':
      return 'reject_once';
    case 'always_deny':
      return 'reject_always';
    case 'cancel':
      return undefined;
  }
}

function cancelledPermissionResponse(): RequestPermissionResponse {
  return {
    outcome: {
      outcome: 'cancelled',
    },
  };
}

function permissionRequestKey(sessionId: string, toolCallId: string): string {
  return `${sessionId}\u0000${toolCallId}`;
}
