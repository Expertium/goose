const MATCH_HIGHLIGHT_NAME = 'chat-search-match';
const CURRENT_HIGHLIGHT_NAME = 'chat-search-current';
const MAX_HIGHLIGHT_RANGES = 2000;
let highlightOwner: symbol | null = null;

export type ChatSearchRange = ReturnType<typeof document.createRange>;

type HighlightRegistryLike = {
  set(name: string, value: unknown): void;
  delete(name: string): void;
};
type HighlightConstructor = new (...ranges: ChatSearchRange[]) => unknown;

function getHighlightApi() {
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

type TextPiece = { node: Text; start: number; end: number; text: string };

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
    if (offset <= piece.end) {
      if (offset === piece.end && !isEnd && i < pieces.length - 1)
        return { node: pieces[i + 1].node, offset: 0 };
      return { node: piece.node, offset: offset - piece.start };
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
  currentLocalIndex: number | null;
  hasMatchesForMessage?: (messageIndex: number) => boolean;
}

export function applyChatSearchHighlights(
  container: HTMLElement,
  options: ChatSearchHighlightOptions
): ChatSearchRange | null {
  clearChatSearchHighlights();
  const api = getHighlightApi();
  if (!api || !options.term) return null;
  highlightOwner = options.owner;
  const regex = new RegExp(escapeRegExp(options.term), options.caseSensitive ? 'g' : 'gi');
  const matchRanges: ChatSearchRange[] = [];
  let currentRange: ChatSearchRange | null = null;
  let fallbackCurrentRange: ChatSearchRange | null = null;

  for (const messageElement of container.querySelectorAll<HTMLElement>('[data-message-index]')) {
    const messageIndex = Number(messageElement.dataset.messageIndex);
    const hasMatches = options.hasMatchesForMessage?.(messageIndex) === false;
    if (!Number.isInteger(messageIndex) || hasMatches) continue;
    const isCurrentMessage = messageIndex === options.currentMessageIndex;
    let occurrence = 0;
    let firstNode: Text | null = null;
    let lastNode: Text | null = null;
    for (const scope of getSearchScopes(messageElement)) {
      const pieces = collectTextPieces(scope);
      if (isCurrentMessage)
        for (const piece of pieces)
          if (piece.node) {
            firstNode ??= piece.node;
            lastNode = piece.node;
          }
      for (const range of findScopeRanges(pieces, regex)) {
        if (isCurrentMessage && occurrence === options.currentLocalIndex) {
          currentRange = range;
        } else {
          if (isCurrentMessage && options.currentLocalIndex !== null && !fallbackCurrentRange)
            fallbackCurrentRange = range;
          if (matchRanges.length < MAX_HIGHLIGHT_RANGES) matchRanges.push(range);
        }
        occurrence += 1;
      }
    }
    if (isCurrentMessage && !currentRange && !fallbackCurrentRange && firstNode && lastNode) {
      fallbackCurrentRange = document.createRange();
      fallbackCurrentRange.setStart(firstNode, 0);
      fallbackCurrentRange.setEnd(lastNode, lastNode.textContent?.length ?? 0);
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
  const row = container.querySelector<HTMLElement>(`[data-message-index="${messageIndex}"]`);
  const target = range?.startContainer.parentElement ?? row;
  if (row && row !== target && typeof row.scrollIntoView === 'function') {
    row.scrollIntoView({ block: 'nearest', inline: 'nearest', behavior: 'auto' });
  }
  if (target && typeof target.scrollIntoView === 'function') {
    target.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'auto' });
  }
}
