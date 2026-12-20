const MATCH_HIGHLIGHT_NAME = 'chat-search-match';
const CURRENT_HIGHLIGHT_NAME = 'chat-search-current';
const MAX_HIGHLIGHT_RANGES = 2000;
let highlightOwner: symbol | null = null;

export type ChatSearchRange = ReturnType<typeof document.createRange>;

interface HighlightRegistryLike {
  set(name: string, highlight: unknown): void;
  delete(name: string): void;
}

type HighlightConstructor = new (...ranges: ChatSearchRange[]) => unknown;

function getHighlightApi(): {
  registry: HighlightRegistryLike;
  Highlight: HighlightConstructor;
} | null {
  const css = (globalThis as { CSS?: { highlights?: HighlightRegistryLike } }).CSS;
  const Highlight = (globalThis as { Highlight?: HighlightConstructor }).Highlight;
  return css?.highlights && Highlight ? { registry: css.highlights, Highlight } : null;
}

export function clearChatSearchHighlights(owner?: symbol): void {
  if (owner && highlightOwner !== owner) return;
  highlightOwner = null;
  const api = getHighlightApi();
  if (!api) return;
  api.registry.delete(MATCH_HIGHLIGHT_NAME);
  api.registry.delete(CURRENT_HIGHLIGHT_NAME);
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

interface TextPiece {
  node: Text;
  start: number;
  end: number;
  text: string;
}

function collectTextPieces(scope: HTMLElement): TextPiece[] {
  const pieces: TextPiece[] = [];
  const walker = document.createTreeWalker(scope, NodeFilter.SHOW_TEXT, {
    acceptNode: (node) =>
      node.parentElement?.closest('.katex') ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT,
  });
  let offset = 0;
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const text = node.textContent ?? '';
    if (!text) continue;
    pieces.push({ node: node as Text, start: offset, end: offset + text.length, text });
    offset += text.length;
  }
  return pieces;
}

function pointAt(pieces: TextPiece[], offset: number, isEnd: boolean) {
  for (let i = 0; i < pieces.length; i += 1) {
    const piece = pieces[i];
    if (offset < piece.end) return { node: piece.node, offset: Math.max(0, offset - piece.start) };
    if (offset === piece.end) {
      if (isEnd || i === pieces.length - 1) return { node: piece.node, offset: piece.text.length };
      return { node: pieces[i + 1].node, offset: 0 };
    }
  }
  return null;
}

function createRange(pieces: TextPiece[], start: number, end: number): ChatSearchRange | null {
  const startPoint = pointAt(pieces, start, false);
  const endPoint = pointAt(pieces, end, true);
  if (!startPoint || !endPoint) return null;
  const range = document.createRange();
  range.setStart(startPoint.node, startPoint.offset);
  range.setEnd(endPoint.node, endPoint.offset);
  return range;
}

function findScopeRanges(pieces: TextPiece[], regex: RegExp): ChatSearchRange[] {
  const combined = pieces.map((piece) => piece.text).join('');
  const ranges: ChatSearchRange[] = [];
  regex.lastIndex = 0;
  for (let match = regex.exec(combined); match; match = regex.exec(combined)) {
    const range = createRange(pieces, match.index, match.index + match[0].length);
    if (range) ranges.push(range);
  }
  return ranges;
}

function getSearchScopes(messageElement: HTMLElement): HTMLElement[] {
  return messageElement.hasAttribute('data-chat-search-text')
    ? [messageElement]
    : Array.from(messageElement.querySelectorAll<HTMLElement>('[data-chat-search-text]'));
}

export interface ChatSearchHighlightOptions {
  owner: symbol;
  term: string;
  caseSensitive: boolean;
  currentMessageIndex: number;
  currentLocalIndex: number;
  hasMatchesForMessage?: (messageIndex: number) => boolean;
}

export function applyChatSearchHighlights(
  container: HTMLElement,
  options: ChatSearchHighlightOptions
): ChatSearchRange | null {
  clearChatSearchHighlights();
  const api = getHighlightApi();
  if (!api || !options.term) return null;
  const {
    owner,
    term,
    caseSensitive,
    currentMessageIndex,
    currentLocalIndex,
    hasMatchesForMessage,
  } = options;
  highlightOwner = owner;
  const regex = new RegExp(escapeRegExp(term), caseSensitive ? 'g' : 'gi');
  const matchRanges: ChatSearchRange[] = [];
  let currentRange: ChatSearchRange | null = null;
  let fallbackCurrentRange: ChatSearchRange | null = null;

  for (const messageElement of container.querySelectorAll<HTMLElement>('[data-message-index]')) {
    const messageIndex = Number(messageElement.dataset.messageIndex);
    if (!Number.isInteger(messageIndex) || hasMatchesForMessage?.(messageIndex) === false) continue;
    const isCurrentMessage = messageIndex === currentMessageIndex;
    let occurrence = 0;
    for (const scope of getSearchScopes(messageElement)) {
      for (const range of findScopeRanges(collectTextPieces(scope), regex)) {
        if (isCurrentMessage && occurrence === currentLocalIndex) {
          currentRange = range;
        } else {
          if (isCurrentMessage && !fallbackCurrentRange) fallbackCurrentRange = range;
          if (matchRanges.length < MAX_HIGHLIGHT_RANGES) matchRanges.push(range);
        }
        occurrence += 1;
      }
    }
  }

  if (matchRanges.length > 0)
    api.registry.set(MATCH_HIGHLIGHT_NAME, new api.Highlight(...matchRanges));
  const activeRange = currentRange ?? fallbackCurrentRange;
  if (activeRange) api.registry.set(CURRENT_HIGHLIGHT_NAME, new api.Highlight(activeRange));
  return activeRange;
}

export function scrollToChatSearchMatch(
  container: HTMLElement,
  messageIndex: number,
  range: ChatSearchRange | null
): void {
  const target =
    range?.startContainer.parentElement ??
    container.querySelector<HTMLElement>(`[data-message-index="${messageIndex}"]`);
  if (target && typeof target.scrollIntoView === 'function') {
    target.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'auto' });
  }
}
