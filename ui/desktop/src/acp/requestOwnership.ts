import type { AcpChatSessionSnapshot } from './chatSessionStore';

export function promptRequestOwner(
  snapshot: AcpChatSessionSnapshot | undefined
): string | undefined {
  if (snapshot?.activePromptAttemptId) {
    return snapshot.activePromptAttemptId;
  }
  if (!snapshot?.pendingCancelPromptAttemptId) {
    return undefined;
  }
  if (snapshot.activeRunId == null || snapshot.activeRunId === snapshot.pendingCancelRunId) {
    return snapshot.pendingCancelPromptAttemptId;
  }
  return undefined;
}

export function isStalePromptRequest(
  snapshot: AcpChatSessionSnapshot | undefined,
  promptAttemptId: string | undefined
): boolean {
  return (
    promptAttemptId !== undefined &&
    (promptAttemptId === snapshot?.pendingCancelPromptAttemptId ||
      promptAttemptId !== snapshot?.activePromptAttemptId)
  );
}