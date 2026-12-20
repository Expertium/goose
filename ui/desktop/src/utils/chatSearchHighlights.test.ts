import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  applyChatSearchHighlights,
  type ChatSearchRange,
  clearChatSearchHighlights,
} from './chatSearchHighlights';

class FakeHighlight {
  ranges: ChatSearchRange[];
  constructor(...ranges: ChatSearchRange[]) {
    this.ranges = ranges;
  }
}

function installHighlightApi() {
  const registry = new Map<string, FakeHighlight>();
  vi.stubGlobal('CSS', { highlights: registry });
  vi.stubGlobal('Highlight', FakeHighlight);
  return registry;
}

describe('chatSearchHighlights', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('highlights cross-node matches and separates the current match', () => {
    const registry = installHighlightApi();
    const container = document.createElement('div');
    container.innerHTML = `
      <div data-message-index="0"><div data-chat-search-text="">al<strong>pha</strong> alpha</div></div>
      <div data-message-index="1"><div data-chat-search-text="">Alpha</div></div>
    `;

    applyChatSearchHighlights(container, {
      term: 'alpha',
      caseSensitive: false,
      currentMessageIndex: 1,
      currentLocalIndex: 0,
    });

    const matches = registry.get('chat-search-match');
    const current = registry.get('chat-search-current');
    expect(matches?.ranges.map((range) => range.toString())).toEqual(['alpha', 'alpha']);
    expect(current?.ranges.map((range) => range.toString())).toEqual(['Alpha']);

    clearChatSearchHighlights();
    expect(registry.size).toBe(0);
  });

  it('selects the occurrence from the current local index', () => {
    const registry = installHighlightApi();
    const container = document.createElement('div');
    container.innerHTML = `
      <div data-message-index="0"><div data-chat-search-text="">alpha beta alpha</div></div>
    `;

    applyChatSearchHighlights(container, {
      term: 'alpha',
      caseSensitive: true,
      currentMessageIndex: 0,
      currentLocalIndex: 1,
    });

    const matches = registry.get('chat-search-match');
    const current = registry.get('chat-search-current');
    expect(matches?.ranges).toHaveLength(1);
    expect(matches?.ranges[0].startOffset).toBe(0);
    expect(current?.ranges[0].startOffset).toBe(11);
  });
});
