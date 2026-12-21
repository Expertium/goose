import { unified } from 'unified';
import remarkParse from 'remark-parse';
import remarkGfm from 'remark-gfm';
import remarkBreaks from 'remark-breaks';
import remarkMath from 'remark-math';
import remarkRehype from 'remark-rehype';
import { getTextAndImageContent, type Message } from '../types/message';
import { wrapHTMLInCodeBlock } from './htmlSecurity';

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

// Mirrors MarkdownContent DOM text: no math, code drops a trailing newline, tables drop layout space.
function hastText(node: HastNode): string {
  if (node.type === 'text' || node.type === 'raw') return node.value ?? '';
  const classes = node.properties?.className;
  if (Array.isArray(classes) && classes.includes('language-math')) return '';
  let children = (node.children ?? []).map(hastText);
  if (node.tagName && TABLE_ELEMENTS.has(node.tagName)) {
    children = children.filter((child) => child.trim() !== '');
  }
  const text = children.join('');
  return node.tagName === 'pre' ? text.replace(/\n$/, '') : text;
}

function markdownToSearchText(markdown: string): string {
  const cached = markdownTextCache.get(markdown);
  if (cached !== undefined) return cached;
  const tree = markdownProcessor.runSync(markdownProcessor.parse(wrapHTMLInCodeBlock(markdown)));
  const text = hastText(tree as HastNode);
  if (markdownTextCache.size >= 2000) markdownTextCache.clear();
  markdownTextCache.set(markdown, text);
  return text;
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
  let position = text.indexOf(term);
  while (position !== -1) {
    count += 1;
    position = text.indexOf(term, position + term.length);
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
