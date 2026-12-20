import { getTextAndImageContent, type Message } from '../types/message';

export interface ChatSearchIndex {
  texts: readonly string[];
  lowerTexts: readonly string[];
}

export interface ChatSearchResults {
  index: ChatSearchIndex;
  term: string;
  caseSensitive: boolean;
  prefix: Uint32Array;
  total: number;
}

export interface ChatSearchMatch {
  messageIndex: number;
  localIndex: number;
}

function stripMarkdownHiddenSyntax(text: string): string {
  return text
    .replace(/^```[^\n]*$/gm, '')
    .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/`([^`]*)`/g, '$1')
    .replace(/<((?:https?|mailto):[^>]+)>/g, '$1');
}

export function getChatSearchText(message: Message): string {
  if (!message.metadata?.userVisible) {
    return '';
  }

  const systemNotification = message.content.find(
    (content) =>
      content.type === 'systemNotification' &&
      (content.notificationType === 'creditsExhausted' ||
        content.notificationType === 'inlineMessage')
  );
  if (systemNotification?.type === 'systemNotification') {
    return systemNotification.msg;
  }
  if (message.metadata.outputTokenLimitReached && message.metadata.fallbackContent) {
    return '';
  }

  // Tool calls and results live outside the prose bubbles and can be huge. Search only the
  // prose that a match can actually jump to.
  const textContent = getTextAndImageContent(message).textContent;
  const text = message.metadata.agentMessage?.body ?? textContent;
  return stripMarkdownHiddenSyntax(text);
}

export function buildChatSearchIndex(messages: readonly Message[]): ChatSearchIndex {
  const texts: string[] = [];
  const lowerTexts: string[] = [];

  for (const message of messages) {
    const text = getChatSearchText(message);
    texts.push(text);
    lowerTexts.push(text.toLowerCase());
  }

  return { texts, lowerTexts };
}

function countOccurrences(text: string, term: string): number {
  if (!term || !text) {
    return 0;
  }

  let count = 0;
  let position = 0;
  while ((position = text.indexOf(term, position)) !== -1) {
    count += 1;
    position += term.length;
  }
  return count;
}

export function searchChatIndex(
  index: ChatSearchIndex,
  term: string,
  caseSensitive: boolean
): ChatSearchResults {
  const prefix = new Uint32Array(index.texts.length + 1);
  if (!term) {
    return { index, term, caseSensitive, prefix, total: 0 };
  }

  const needle = caseSensitive ? term : term.toLowerCase();
  const haystacks = caseSensitive ? index.texts : index.lowerTexts;
  let total = 0;

  for (let messageIndex = 0; messageIndex < haystacks.length; messageIndex += 1) {
    total += countOccurrences(haystacks[messageIndex], needle);
    prefix[messageIndex + 1] = total;
  }

  return { index, term, caseSensitive, prefix, total };
}

export function resolveChatMatch(
  results: ChatSearchResults | null,
  ordinal: number
): ChatSearchMatch | null {
  if (!results || ordinal < 0 || ordinal >= results.total) {
    return null;
  }

  const { prefix } = results;
  let low = 0;
  let high = prefix.length - 2;
  while (low < high) {
    const middle = (low + high + 1) >>> 1;
    if (prefix[middle] <= ordinal) {
      low = middle;
    } else {
      high = middle - 1;
    }
  }

  return { messageIndex: low, localIndex: ordinal - prefix[low] };
}

export function messageHasChatMatches(results: ChatSearchResults, messageIndex: number): boolean {
  if (messageIndex < 0 || messageIndex + 1 >= results.prefix.length) {
    return false;
  }
  return results.prefix[messageIndex + 1] > results.prefix[messageIndex];
}

export function findChatMatchRange(
  results: ChatSearchResults,
  match: ChatSearchMatch
): { start: number; end: number } | null {
  const text = results.caseSensitive
    ? results.index.texts[match.messageIndex]
    : results.index.lowerTexts[match.messageIndex];
  if (text === undefined) {
    return null;
  }

  const needle = results.caseSensitive ? results.term : results.term.toLowerCase();
  let position = text.indexOf(needle);
  for (let found = 0; position !== -1; found += 1) {
    if (found === match.localIndex) {
      return { start: position, end: position + needle.length };
    }
    position = text.indexOf(needle, position + needle.length);
  }
  return null;
}
