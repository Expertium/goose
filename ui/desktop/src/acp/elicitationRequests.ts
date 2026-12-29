import type {
  CreateElicitationRequest,
  CreateElicitationResponse,
  ElicitationContentValue,
  ElicitationSchema,
} from '@agentclientprotocol/sdk/unstable';
import { v7 as uuidv7 } from 'uuid';
import { isRecord } from './adapter/shared';
import {
  acpChatSessionActions,
  acpChatSessionStore,
  acpElicitationUserInputRequestId,
} from './chatSessionStore';

type SessionScopedFormElicitationRequest = CreateElicitationRequest & {
  mode: 'form';
  sessionId: string;
  requestedSchema: ElicitationSchema;
};

export interface AcpElicitationRequest {
  id: string;
  sessionId: string;
  request: SessionScopedFormElicitationRequest;
  requester?: string;
}

interface PendingElicitationRequest {
  request: AcpElicitationRequest;
  promptAttemptId?: string;
  resolve: (response: CreateElicitationResponse) => void;
  timeoutId: ReturnType<typeof setTimeout>;
}

const pendingRequests = new Map<string, PendingElicitationRequest>();
export const ACP_ELICITATION_TIMEOUT_SECONDS = 300;

export async function requestAcpElicitation(
  request: CreateElicitationRequest,
  isManagedBackend = false
): Promise<CreateElicitationResponse> {
  if (!isSessionScopedFormElicitation(request)) {
    return cancelledElicitationResponse();
  }

  const goose = request._meta?.goose;
  const requester = isManagedBackend && isRecord(goose) ? goose.elicitationRequester : undefined;
  const elicitationRequest: AcpElicitationRequest = {
    id: `acp_elicitation_${uuidv7()}`,
    sessionId: request.sessionId,
    request,
    requester: typeof requester === 'string' ? requester.trim() || undefined : undefined,
  };
  const key = elicitationRequestKey(elicitationRequest.sessionId, elicitationRequest.id);

  return new Promise<CreateElicitationResponse>((resolve) => {
    const timeoutId = setTimeout(() => {
      const pending = pendingRequests.get(key);
      if (!pending) {
        return;
      }

      pendingRequests.delete(key);
      acpChatSessionActions.setElicitationStatus(
        elicitationRequest.sessionId,
        elicitationRequest.id,
        'cancelled'
      );
      acpChatSessionActions.resolveUserInputRequest(
        elicitationRequest.sessionId,
        acpElicitationUserInputRequestId(elicitationRequest.id)
      );
      pending.resolve(cancelledElicitationResponse());
    }, ACP_ELICITATION_TIMEOUT_SECONDS * 1000);

    const snapshot = acpChatSessionStore.getSnapshot(elicitationRequest.sessionId);
    const promptAttemptId =
      snapshot?.activePromptAttemptId ??
      (snapshot?.pendingCancelPromptAttemptId && !snapshot.activeRunId
        ? snapshot.pendingCancelPromptAttemptId
        : undefined);
    pendingRequests.set(key, { request: elicitationRequest, promptAttemptId, resolve, timeoutId });
    acpChatSessionActions.applyElicitationRequest(elicitationRequest);
  });
}

export function resolveAcpElicitationRequest(
  sessionId: string,
  elicitationId: string,
  userData: Record<string, unknown>
): boolean {
  const key = elicitationRequestKey(sessionId, elicitationId);
  const pending = pendingRequests.get(key);
  if (!pending) {
    return false;
  }

  const pendingCancelAttemptId =
    acpChatSessionStore.getSnapshot(sessionId)?.pendingCancelPromptAttemptId;
  pendingRequests.delete(key);
  clearTimeout(pending.timeoutId);
  if (
    pendingCancelAttemptId != null &&
    pending.promptAttemptId === pendingCancelAttemptId
  ) {
    acpChatSessionActions.setElicitationStatus(sessionId, elicitationId, 'cancelled');
    acpChatSessionActions.resolveUserInputRequest(
      sessionId,
      acpElicitationUserInputRequestId(elicitationId)
    );
    pending.resolve(cancelledElicitationResponse());
    return true;
  }
  acpChatSessionActions.setElicitationStatus(sessionId, elicitationId, 'submitted');
  acpChatSessionActions.resolveUserInputRequest(
    sessionId,
    acpElicitationUserInputRequestId(elicitationId)
  );
  pending.resolve(acceptedElicitationResponse(userData));
  return true;
}

export function cancelAcpElicitationRequestsForSession(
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
      clearTimeout(pending.timeoutId);
      acpChatSessionActions.setElicitationStatus(sessionId, pending.request.id, 'cancelled');
      acpChatSessionActions.resolveUserInputRequest(
        sessionId,
        acpElicitationUserInputRequestId(pending.request.id)
      );
      pending.resolve(cancelledElicitationResponse());
    }
  }
}

function isSessionScopedFormElicitation(
  request: CreateElicitationRequest
): request is SessionScopedFormElicitationRequest {
  return request.mode === 'form' && 'sessionId' in request && typeof request.sessionId === 'string';
}

function acceptedElicitationResponse(userData: Record<string, unknown>): CreateElicitationResponse {
  return {
    action: 'accept',
    content: userData as Record<string, ElicitationContentValue>,
  };
}

function cancelledElicitationResponse(): CreateElicitationResponse {
  return { action: 'cancel' };
}

function elicitationRequestKey(sessionId: string, elicitationId: string): string {
  return `${sessionId}\u0000${elicitationId}`;
}
