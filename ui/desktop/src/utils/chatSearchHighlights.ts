const MATCH_HIGHLIGHT_NAME = 'chat-search-match';
const CURRENT_HIGHLIGHT_NAME = 'chat-search-current';
const MAX_HIGHLIGHT_RANGES = 2000;
let highlightOwner: symbol | null = null;

export type ChatSearchRange = ReturnType<typeof document.createRange>;

interface HighlightRegistryLike {
  set(name: string, highlight: unknown): void;
  delete(name: string): void;
}

interface HighlightConstructor {
  new (...ranges: ChatSearchRange[]): unknown;
}

function getHighlightApi(): {
  registry: HighlightRegistryLike;
  Highlight: HighlightConstructor;
} | null {
  const css = (globalThis as { CSS?: { highlights?: HighlightRegistryLike } }).CSS;
  const Highlight = (globalThis as { Highlight?: HighlightConstructor }).Highlight;
  if (!css?.highlights || !Highlight) {
    return null;
  }
  return { registry: css.highlights, Highlight };
}

export function clearChatSearchHighlights(owner?: symbol): void {
  if (owner && highlightOwner !== owner) {
    return;
  }
  highlightOwner = null;
  const api = getHighlightApi();
  if (!api) {
    return;
  }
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
  const walker = document.createTreeWalker(scope, NodeFilter.SHOW_TEXT);
  let offset = 0;
  let node = walker.nextNode();
  while (node) {
    const text = node.textContent ?? '';
    if (text) {
      pieces.push({ node: node as Text, start: offset, end: offset + text.length, text });
      offset += text.length;
    }
    node = walker.nextNode();
  }
  return pieces;
}

function pointAt(
  pieces: TextPiece[],
  offset: number,
  isEnd: boolean
): { node: Text; offset: number } | null {
  for (let i = 0; i < pieces.length; i += 1) {
    const piece = pieces[i];
    if (offset < piece.end) {
      return { node: piece.node, offset: Math.max(0, offset - piece.start) };
    }
    if (offset === piece.end) {
      if (isEnd || i === pieces.length - 1) {
        return { node: piece.node, offset: piece.text.length };
      }
      return { node: pieces[i + 1].node, offset: 0 };
    }
  }
  return null;
}

function createRange(pieces: TextPiece[], start: number, end: number): ChatSearchRange | null {
  const startPoint = pointAt(pieces, start, false);
  const endPoint = pointAt(pieces, end, true);
  if (!startPoint || !endPoint) {
    return null;
  }
  const range = document.createRange();
  range.setStart(startPoint.node, startPoint.offset);
  range.setEnd(endPoint.node, endPoint.offset);
  return range;
}

function findScopeRanges(pieces: TextPiece[], regex: RegExp): ChatSearchRange[] {
  const combined = pieces.map((piece) => piece.text).join('');
  const ranges: ChatSearchRange[] = [];
  regex.lastIndex = 0;
  let match = regex.exec(combined);
  while (match) {
    const range = createRange(pieces, match.index, match.index + match[0].length);
    if (range) {
      ranges.push(range);
    }
    match = regex.exec(combined);
  }
  return ranges;
}

function getSearchScopes(messageElement: HTMLElement): HTMLElement[] {
  if (messageElement.hasAttribute('data-chat-search-text')) {
    return [messageElement];
  }
  return Array.from(messageElement.querySelectorAll<HTMLElement>('[data-chat-search-text]'));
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
  const {
    owner,
    term,
    caseSensitive,
    currentMessageIndex,
    currentLocalIndex,
    hasMatchesForMessage,
  } = options;
  if (!api || !term) {
    return null;
  }
  highlightOwner = owner;

  const regex = new RegExp(escapeRegExp(term), caseSensitive ? 'g' : 'gi');
  const matchRanges: ChatSearchRange[] = [];
  let currentRange: ChatSearchRange | null = null;
  let fallbackCurrentRange: ChatSearchRange | null = null;

  const messageElements = container.querySelectorAll<HTMLElement>('[data-message-index]');
  for (const messageElement of messageElements) {
    const messageIndex = Number(messageElement.dataset.messageIndex);
    if (!Number.isInteger(messageIndex) || hasMatchesForMessage?.(messageIndex) === false) {
      continue;
    }

    const isCurrentMessage = messageIndex === currentMessageIndex;
    let messageOccurrence = 0;

    for (const scope of getSearchScopes(messageElement)) {
      const pieces = collectTextPieces(scope);
      for (const range of findScopeRanges(pieces, regex)) {
        const occurrence = messageOccurrence;
        messageOccurrence += 1;
        if (isCurrentMessage && occurrence === currentLocalIndex) {
          currentRange = range;
          continue;
        }
        if (isCurrentMessage && !fallbackCurrentRange) {
          fallbackCurrentRange = range;
        }
        if (matchRanges.length < MAX_HIGHLIGHT_RANGES) {
          matchRanges.push(range);
        }
      }
    }
  }

  if (matchRanges.length > 0) {
    api.registry.set(MATCH_HIGHLIGHT_NAME, new api.Highlight(...matchRanges));
  }
  const activeRange = currentRange ?? fallbackCurrentRange;
  if (activeRange) {
    api.registry.set(CURRENT_HIGHLIGHT_NAME, new api.Highlight(activeRange));
  }
  return activeRange;
}

export function scrollToChatSearchMatch(
  container: HTMLElement,
  messageIndex: number,
  range: ChatSearchRange | null
): void {
  if (range && typeof range.getBoundingClientRect === 'function') {
    const rect = range.getBoundingClientRect();
    const viewport = container.closest<HTMLElement>('[data-radix-scroll-area-viewport]');
    if (viewport && (rect.width > 0 || rect.height > 0)) {
      const viewportRect = viewport.getBoundingClientRect();
      const top =
        viewport.scrollTop + rect.top - viewportRect.top - (viewportRect.height - rect.height) / 2;
      viewport.scrollTo({ top, behavior: 'auto' });
      return;
    }
    const element = range.startContainer.parentElement;
    if (element && typeof element.scrollIntoView === 'function') {
      element.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'auto' });
      return;
    }
  }
  const messageElement = container.querySelector<HTMLElement>(
    `[data-message-index="${messageIndex}"]`
  );
  if (messageElement && typeof messageElement.scrollIntoView === 'function') {
    messageElement.scrollIntoView({ block: 'center', inline: 'nearest', behavior: 'auto' });
  }
}
