import type {
  CreateElicitationRequest,
  CreateElicitationResponse,
  ElicitationContentValue,
  ElicitationSchema,
} from '@agentclientprotocol/sdk/unstable';
import { v7 as uuidv7 } from 'uuid';
import { isRecord } from './adapter/shared';
import { acpChatSessionActions, acpElicitationUserInputRequestId } from './chatSessionStore';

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

    pendingRequests.set(key, { request: elicitationRequest, resolve, timeoutId });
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

  pendingRequests.delete(key);
  clearTimeout(pending.timeoutId);
  acpChatSessionActions.setElicitationStatus(sessionId, elicitationId, 'submitted');
  acpChatSessionActions.resolveUserInputRequest(
    sessionId,
    acpElicitationUserInputRequestId(elicitationId)
  );
  pending.resolve(acceptedElicitationResponse(userData));
  return true;
}

export function pendingAcpElicitationRequestIds(sessionId: string): string[] {
  const elicitationIds: string[] = [];
  for (const pending of pendingRequests.values()) {
    if (pending.request.sessionId === sessionId) {
      elicitationIds.push(pending.request.id);
    }
  }
  return elicitationIds;
}

export function cancelAcpElicitationRequests(
  sessionId: string,
  elicitationIds: readonly string[]
): void {
  for (const elicitationId of elicitationIds) {
    const key = elicitationRequestKey(sessionId, elicitationId);
    const pending = pendingRequests.get(key);
    if (!pending) {
      continue;
    }
    pendingRequests.delete(key);
    clearTimeout(pending.timeoutId);
    acpChatSessionActions.setElicitationStatus(sessionId, elicitationId, 'cancelled');
    acpChatSessionActions.resolveUserInputRequest(
      sessionId,
      acpElicitationUserInputRequestId(elicitationId)
    );
    pending.resolve(cancelledElicitationResponse());
  }
}

export function cancelAcpElicitationRequestsForSession(sessionId: string): void {
  cancelAcpElicitationRequests(sessionId, pendingAcpElicitationRequestIds(sessionId));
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
