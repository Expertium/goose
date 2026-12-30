import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import remarkBreaks from 'remark-breaks';
import remarkMath from 'remark-math';
import remarkRehype from 'remark-rehype';
import { getTextAndImageContent, type Message } from '../types/message';
import { wrapHTMLInCodeBlock } from './htmlSecurity';

export type ChatSearchIndex = { texts: readonly string[]; lowerTexts: readonly string[] };

export interface ChatSearchResults {
  index: ChatSearchIndex;
  term: string;
  caseSensitive: boolean;
  prefix: Uint32Array;
  total: number;
}

export type ChatSearchMatch = { messageIndex: number; localIndex: number };
const markdownProcessor = unified()
  .use(remarkParse)
  .use(remarkGfm)
  .use(remarkBreaks)
  .use(remarkMath, { singleDollarTextMath: false })
  .use(remarkRehype, { allowDangerousHtml: true });

interface HastNode {
  type?: string;
  tagName?: string;
  value?: string;
  properties?: { className?: unknown } | null;
  children?: HastNode[];
}

const TABLE_ELEMENTS = new Set(['table', 'tbody', 'thead', 'tfoot', 'tr']);
const markdownTextCache = new Map<string, string>();

// Mirrors MarkdownContent DOM text with $ math delimiters; code drops a trailing newline, tables drop layout space.
function hastText(node: HastNode, breaksAsSpaces = false): string {
  if (node.type === 'text' || node.type === 'raw') return node.value ?? '';
  const classes = node.properties?.className;
  if (Array.isArray(classes) && classes.includes('language-math')) {
    return `$${(node.children ?? []).map((child) => hastText(child, breaksAsSpaces)).join('')}$`;
  }
  if (node.tagName === 'br') return breaksAsSpaces ? ' ' : '';
  const children = (node.children ?? []).filter(
    (child, i, all) => !breaksAsSpaces || child.value !== '\n' || all[i - 1]?.tagName !== 'br'
  );
  let parts = children.map((child) => hastText(child, breaksAsSpaces));
  if (node.tagName && TABLE_ELEMENTS.has(node.tagName)) {
    parts = parts.filter((part) => part.trim() !== '');
  }
  const text = parts.join('');
  return node.tagName === 'pre' ? text.replace(/\n$/, '') : text;
}

function markdownToSearchText(markdown: string, breaksAsSpaces = false): string {
  const key = `${breaksAsSpaces ? '1' : '0'}:${markdown}`;
  const cached = markdownTextCache.get(key);
  if (cached !== undefined) return cached;
  const tree = markdownProcessor.runSync(markdownProcessor.parse(wrapHTMLInCodeBlock(markdown)));
  const text = hastText(tree as HastNode, breaksAsSpaces);
  if (markdownTextCache.size >= 2000) markdownTextCache.clear();
  markdownTextCache.set(key, text);
  return text;
}

export function getChatSearchText(message: Message, breaksAsSpaces = false): string {
  if (!message.metadata?.userVisible) return '';
  const notification =
    message.content.find(
      (item) => item.type === 'systemNotification' && item.notificationType === 'creditsExhausted'
    ) ??
    message.content.find(
      (item) => item.type === 'systemNotification' && item.notificationType === 'inlineMessage'
    );
  if (notification?.type === 'systemNotification') return notification.msg;
  if (message.metadata.outputTokenLimitReached && message.metadata.fallbackContent) return '';
  const text = getTextAndImageContent(message).textContent;
  return markdownToSearchText(message.metadata.agentMessage?.body ?? text, breaksAsSpaces);
}

export const foldSearchText = (value: string) => value.toLowerCase().replace(/ς/g, 'σ');
export function buildChatSearchIndex(messages: readonly Message[]): ChatSearchIndex {
  const texts = messages.map((message) => getChatSearchText(message, true));
  return { texts, lowerTexts: texts.map(foldSearchText) };
}

export function searchChatIndex(
  index: ChatSearchIndex,
  term: string,
  caseSensitive: boolean
): ChatSearchResults {
  const prefix = new Uint32Array(index.texts.length + 1);
  if (term) {
    const searchTerm = caseSensitive ? term : foldSearchText(term);
    const sources = caseSensitive ? index.texts : index.lowerTexts;
    for (let i = 0; i < sources.length; i += 1) {
      prefix[i + 1] = prefix[i] + (sources[i].includes(searchTerm) ? 1 : 0);
    }
  }
  return { index, term, caseSensitive, prefix, total: prefix[prefix.length - 1] };
}
export function messageHasChatMatches(results: ChatSearchResults, messageIndex: number): boolean {
  return (
    messageIndex >= 0 &&
    messageIndex + 1 < results.prefix.length &&
    results.prefix[messageIndex + 1] > results.prefix[messageIndex]
  );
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
  return { messageIndex: low, localIndex: 0 };
}
