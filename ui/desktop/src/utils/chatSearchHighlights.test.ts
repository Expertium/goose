import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  applyChatSearchHighlights,
  type ChatSearchRange,
  clearChatSearchHighlights,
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

  it('highlights cross-node matches, separates the current match and respects ownership', () => {
    const registry = installHighlightApi();
    const owner = Symbol('chat-search');
    const container = document.createElement('div');
    container.innerHTML = `
      <div data-message-index="0"><div data-chat-search-text="">al<strong>pha</strong> alpha <span class="katex">alpha</span></div></div>
      <div data-message-index="1"><div data-chat-search-text="">Alpha</div></div>
    `;

    applyChatSearchHighlights(container, {
      owner,
      term: 'alpha',
      caseSensitive: false,
      currentMessageIndex: 1,
      currentLocalIndex: 0,
    });

    expect(registry.get('chat-search-match')?.ranges.map((range) => range.toString())).toEqual([
      'alpha',
      'alpha',
    ]);
    expect(registry.get('chat-search-current')?.ranges.map((range) => range.toString())).toEqual([
      'Alpha',
    ]);

    clearChatSearchHighlights(Symbol('other-session'));
    expect(registry.size).toBe(2);
    clearChatSearchHighlights(owner);
    expect(registry.size).toBe(0);

    applyChatSearchHighlights(container, {
      owner: Symbol('next-search'),
      term: 'alpha',
      caseSensitive: true,
      currentMessageIndex: 0,
      currentLocalIndex: 1,
    });
    expect(registry.get('chat-search-match')?.ranges[0].startOffset).toBe(0);
    expect(registry.get('chat-search-current')?.ranges[0].startOffset).toBe(1);
    expect(registry.get('chat-search-current')?.ranges[0].startContainer.textContent).toBe(
      ' alpha '
    );
  });
});
