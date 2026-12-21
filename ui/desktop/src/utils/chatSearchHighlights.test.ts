import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  applyChatSearchHighlights,
  type ChatSearchRange,
  clearChatSearchHighlights,
  scrollToChatSearchMatch,
} from './chatSearchHighlights';

type FakeHighlight = { ranges: ChatSearchRange[] };

function installHighlightApi() {
  const registry = new Map<string, FakeHighlight>();
  vi.stubGlobal('CSS', { highlights: registry });
  vi.stubGlobal(
    'Highlight',
    class {
      ranges: ChatSearchRange[];
      constructor(...ranges: ChatSearchRange[]) {
        this.ranges = ranges;
      }
    }
  );
  return registry;
}

describe('chatSearchHighlights', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  const textsFor = (registry: Map<string, FakeHighlight>, name: string) =>
    registry.get(name)?.ranges.map((range) => range.toString());

  const options = (
    owner: symbol,
    currentMessageIndex: number,
    currentLocalIndex: number,
    caseSensitive = false
  ) => ({ owner, term: 'alpha', caseSensitive, currentMessageIndex, currentLocalIndex });

  it('highlights cross-node matches, separates the current match and respects ownership', () => {
    const registry = installHighlightApi();
    const owner = Symbol('chat-search');
    const container = document.createElement('div');
    container.innerHTML = `
      <div data-message-index="0"><div data-chat-search-text="">al<strong>pha</strong> alpha <span class="katex">alpha</span></div></div>
      <div data-message-index="1"><div data-chat-search-text="">Alpha</div></div>
    `;
    const range = applyChatSearchHighlights(container, options(owner, 1, 0));
    expect(textsFor(registry, 'chat-search-match')).toEqual(['alpha', 'alpha']);
    expect(textsFor(registry, 'chat-search-current')).toEqual(['Alpha']);
    const row = container.querySelector<HTMLElement>('[data-message-index="1"]')!;
    const matchText = row.firstElementChild as HTMLElement;
    row.scrollIntoView = vi.fn();
    matchText.scrollIntoView = vi.fn();
    scrollToChatSearchMatch(container, 1, range);
    expect(row.scrollIntoView).toHaveBeenCalled();
    expect(matchText.scrollIntoView).toHaveBeenCalled();
    clearChatSearchHighlights(Symbol('other-session'));
    expect(registry.size).toBe(2);
    clearChatSearchHighlights(owner);
    expect(registry.size).toBe(0);
    applyChatSearchHighlights(container, options(Symbol('next-search'), 0, 1, true));
    const currentRange = registry.get('chat-search-current')?.ranges[0];
    expect(registry.get('chat-search-match')?.ranges[0].startOffset).toBe(0);
    expect(currentRange?.startOffset).toBe(1);
    expect(currentRange?.startContainer.textContent).toBe(' alpha ');
  });
});
