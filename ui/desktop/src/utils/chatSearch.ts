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

const PROTECTED_PART = /\uE000(\d+)\uE001/g;

function markdownToSearchText(markdown: string): string {
  const parts: string[] = [];
  const protect = (value: string) => `\uE000${parts.push(value) - 1}\uE001`;
  let text = markdown
    .replace(/```[^\n]*\n([\s\S]*?)```/g, (_, code: string) => protect(code.replace(/\n$/, '')))
    .replace(/`([^`\n]+)`/g, (_, code: string) => protect(code))
    .replace(/\$\$[\s\S]*?\$\$|\\\[[\s\S]*?\\\]|\\\([\s\S]*?\\\)/g, '')
    .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
    .replace(/\[([^\]]+)\]\([^)]*\)/g, '$1')
    .replace(/^\s*\[[^\]]+\]:\s*\S+\s*$/gm, '')
    .replace(/<((?:https?|mailto):[^>]+)>/g, '$1')
    .replace(/^\s*\|?(?:\s*:?-{3,}:?\s*\|)+\s*:?-{3,}:?\s*\|?\s*$/gm, '')
    .replace(/^\s*>+\s?/gm, '')
    .replace(/^\s{0,3}#{1,6}\s+/gm, '')
    .replace(/\s+#+\s*$/gm, '')
    .replace(/^\s*(?:[-*+]|\d+[.)])\s+(?:\[[ xX]\]\s*)?/gm, '')
    .replace(/(\*\*\*|___)(.+?)\1/g, '$2')
    .replace(/(\*\*|__)(.+?)\1/g, '$2')
    .replace(/~~(.+?)~~/g, '$1')
    .replace(/(^|[^\w*])\*([^*\n]+)\*/g, '$1$2')
    .replace(/(^|[^\w_])_([^_\n]+)_/g, '$1$2');
  text = text
    .split('\n')
    .map((line) => {
      const trimmed = line.trim();
      if (!trimmed.startsWith('|') || !trimmed.endsWith('|')) return line;
      return trimmed
        .slice(1, -1)
        .split('|')
        .map((cell) => cell.trim())
        .join('');
    })
    .join('');
  return text.replace(PROTECTED_PART, (_, index: string) => parts[Number(index)]);
}

export function getChatSearchText(message: Message): string {
  if (!message.metadata?.userVisible) return '';
  const content = message.content;
  const notification =
    content.find(
      (item) => item.type === 'systemNotification' && item.notificationType === 'creditsExhausted'
    ) ??
    content.find(
      (item) => item.type === 'systemNotification' && item.notificationType === 'inlineMessage'
    );
  if (notification?.type === 'systemNotification') return notification.msg;
  if (message.metadata.outputTokenLimitReached && message.metadata.fallbackContent) return '';
  const text = getTextAndImageContent(message).textContent;
  return markdownToSearchText(message.metadata.agentMessage?.body ?? text);
}

export function buildChatSearchIndex(messages: readonly Message[]): ChatSearchIndex {
  const texts = messages.map(getChatSearchText);
  return { texts, lowerTexts: texts.map((text) => text.toLowerCase()) };
}

function countOccurrences(text: string, term: string): number {
  let count = 0;
  for (
    let position = text.indexOf(term);
    position !== -1;
    position = text.indexOf(term, position + term.length)
  ) {
    count += 1;
  }
  return count;
}

export function searchChatIndex(
  index: ChatSearchIndex,
  term: string,
  caseSensitive: boolean
): ChatSearchResults {
  const prefix = new Uint32Array(index.texts.length + 1);
  if (term) {
    const searchTerm = caseSensitive ? term : term.toLowerCase();
    const sources = caseSensitive ? index.texts : index.lowerTexts;
    for (let i = 0; i < sources.length; i += 1) {
      prefix[i + 1] = prefix[i] + countOccurrences(sources[i], searchTerm);
    }
  }
  return { index, term, caseSensitive, prefix, total: prefix[prefix.length - 1] };
}

export function messageHasChatMatches(results: ChatSearchResults, messageIndex: number): boolean {
  if (messageIndex < 0 || messageIndex + 1 >= results.prefix.length) return false;
  return results.prefix[messageIndex + 1] > results.prefix[messageIndex];
}

export function resolveChatMatch(
  results: ChatSearchResults,
  ordinal: number
): ChatSearchMatch | null {
  if (ordinal < 0 || ordinal >= results.total) return null;
  let low = 0;
  let high = results.prefix.length - 2;
  while (low < high) {
    const mid = Math.ceil((low + high) / 2);
    if (results.prefix[mid] <= ordinal) low = mid;
    else high = mid - 1;
  }
  return { messageIndex: low, localIndex: ordinal - results.prefix[low] };
}
