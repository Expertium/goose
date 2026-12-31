import type { Message } from '../types/message';
import { isCreatedFallback } from './adapter/shared';

function trustedCreated(message: Message): number | undefined {
  if (isCreatedFallback(message) || !Number.isFinite(message.created)) {
    return undefined;
  }
  return message.created;
}

function textContent(message: Message): string | undefined {
  if (!message.content.every((part) => part.type === 'text')) {
    return undefined;
  }
  return message.content.map((part) => (part.type === 'text' ? part.text : '')).join('');
}

/**
 * A pending optimistic prompt and a transcript message match when they share role, content
 * and (when both carry a trusted timestamp) creation time. The server assigns its own message
 * id, so id equality alone cannot identify the server copy of a locally sent prompt.
 */
export function pendingPromptMatchesMessage(pending: Message, candidate: Message): boolean {
  if (pending.role !== 'user' || candidate.role !== 'user') {
    return false;
  }
  const pendingCreated = trustedCreated(pending);
  const candidateCreated = trustedCreated(candidate);
  if (
    pendingCreated !== undefined &&
    candidateCreated !== undefined &&
    pendingCreated !== candidateCreated
  ) {
    return false;
  }
  const pendingText = textContent(pending);
  const candidateText = textContent(candidate);
  if (pendingText !== undefined && candidateText !== undefined) {
    return pendingText.length > 0 && pendingText === candidateText;
  }
  return JSON.stringify(pending.content) === JSON.stringify(candidate.content);
}