import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { useRef } from 'react';
import { describe, expect, it, vi } from 'vitest';
import type { Message } from '../types/message';
import { useChatSearch } from './useChatSearch';
const { applySpy, searchSpy, loadSpy } = vi.hoisted(() => ({
  applySpy: vi.fn(),
  searchSpy: vi.fn(),
  loadSpy: vi.fn(),
}));
vi.mock('../acp/sessions', () => ({ acpSearchSessionMessages: searchSpy }));
vi.mock('../toasts', () => ({ toastError: vi.fn() }));
vi.mock('../acp/chatSessionController', () => ({
  acpChatSessionController: { loadMessageAround: loadSpy },
}));
vi.mock('../utils/chatSearchHighlights', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../utils/chatSearchHighlights')>();
  return {
    ...actual,
    applyChatSearchHighlights: (...args: Parameters<typeof actual.applyChatSearchHighlights>) => {
      applySpy(...args);
      return actual.applyChatSearchHighlights(...args);
    },
  };
});
const results = () => screen.getByTestId('results').textContent;
const focus = () => screen.getByTestId('focus').textContent;
const state = () => `${results()}|${focus()}`;
let latestProps: ReturnType<typeof useChatSearch>['searchViewProps'];
const message = (id: string, role: 'user' | 'assistant', text: string, created: number) =>
  ({
    id,
    role,
    created,
    content: [{ type: 'text', text }],
    metadata: { userVisible: true },
  }) as Message;
const messages = [
  message('m0', 'user', 'alpha alpha', 1),
  message('m1', 'assistant', 'nothing', 2),
  message('m2', 'assistant', 'Alpha', 3),
];
function Harness({
  items = messages,
  sessionId = 'session-1',
  isActiveSession = true,
  hasHiddenHistory = false,
  windowed = false,
}: {
  items?: Message[];
  sessionId?: string;
  isActiveSession?: boolean;
  hasHiddenHistory?: boolean;
  windowed?: boolean;
}) {
  const containerRef = useRef<HTMLDivElement>(null);
  const { searchViewProps, focusMessageIndex, refreshHighlights } = useChatSearch({
    messages: items,
    sessionId,
    isActiveSession,
    containerRef,
    hasHiddenHistory,
    windowed,
  });
  latestProps = searchViewProps;
  return (
    <div>
      <output data-testid="results">
        {searchViewProps.searchResults
          ? `${searchViewProps.searchResults.currentIndex}/${searchViewProps.searchResults.count}`
          : 'none'}
      </output>
      <output data-testid="focus">{focusMessageIndex ?? 'none'}</output>
      <button onClick={() => searchViewProps.onSearch('alpha', false)}>search</button>
      <button onClick={() => searchViewProps.onSearch('Alpha', true)}>sensitive</button>
      <button onClick={() => searchViewProps.onSearch('', false)}>clear</button>
      <button onClick={() => searchViewProps.onNavigate('next')}>next</button>
      <button onClick={() => searchViewProps.onNavigate('prev')}>prev</button>
      <button onClick={refreshHighlights}>refresh</button>
      {items.length > 0 && (
        <div ref={containerRef} data-testid="container">
          {items.map((item, index) => (
            <div key={item.id} data-message-index={index} data-chat-search-text="">
              {item.content[0]?.type === 'text' ? item.content[0].text : ''}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
describe('useChatSearch', () => {
  it('indexes messages, navigates matches and focuses the match message', () => {
    render(<Harness />);
    expect(results()).toBe('none');
    fireEvent.click(screen.getByText('search'));
    expect(state()).toBe('1/2|0');
    fireEvent.click(screen.getByText('next'));
    expect(state()).toBe('2/2|2');
    fireEvent.click(screen.getByText('next'));
    expect(state()).toBe('1/2|0');
    fireEvent.click(screen.getByText('prev'));
    expect(state()).toBe('2/2|2');
  });
  it('honors case sensitivity, retains focus and remaps it after a prepend', () => {
    const { rerender } = render(<Harness />);
    fireEvent.click(screen.getByText('sensitive'));
    expect(state()).toBe('1/1|2');
    fireEvent.click(screen.getByText('clear'));
    expect(state()).toBe('none|2');
    rerender(<Harness items={[message('pre', 'user', '', 0), ...messages]} />);
    expect(focus()).toBe('3');
  });
  it('resets search state when the conversation empties or the session changes', () => {
    const { rerender } = render(<Harness />);
    fireEvent.click(screen.getByText('sensitive'));
    expect(results()).toBe('1/1');
    rerender(<Harness items={[]} />);
    expect(results()).toBe('none');
    expect(focus()).toBe('none');
    rerender(<Harness />);
    fireEvent.click(screen.getByText('search'));
    rerender(<Harness sessionId="session-2" />);
    expect(results()).toBe('none');
  });
  it('keeps search state while the session is inactive', () => {
    const { rerender } = render(<Harness />);
    fireEvent.click(screen.getByText('search'));
    rerender(<Harness isActiveSession={false} />);
    expect(results()).toBe('1/2');
  });
  it('throttles message updates and reapplies highlights once indices catch up', () => {
    vi.useFakeTimers();
    try {
      const { rerender } = render(<Harness />);
      fireEvent.click(screen.getByText('search'));
      applySpy.mockClear();
      const onSearch = latestProps.onSearch;
      const updated = [...messages, message('m3', 'assistant', 'alpha', 4)];
      updated.unshift(message('pre', 'user', '', 0));
      rerender(<Harness items={updated} />);
      expect(state()).toBe('1/2|1');
      expect(applySpy).not.toHaveBeenCalled();
      act(() => vi.advanceTimersByTime(80));
      rerender(<Harness items={[...updated, message('m4', 'assistant', 'alpha', 5)]} />);
      act(() => vi.advanceTimersByTime(50));
      expect(state()).toBe('1/4|1');
      expect(latestProps.onSearch).toBe(onSearch);
      expect(applySpy).toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });
  it('reapplies highlights when the rendered window changes', () => {
    render(<Harness />);
    fireEvent.click(screen.getByText('search'));
    applySpy.mockClear();
    fireEvent.click(screen.getByText('refresh'));
    expect(applySpy).toHaveBeenCalledTimes(1);
  });
});
describe('useChatSearch full-history search', () => {
  const one = (snippet = 'alpha', matchStart = 0) => ({
    matches: [{ messageId: 'm1', snippet, matchStart, matchLength: 5 }],
    totalMatches: 1,
    hasMore: false,
  });
  it('wraps within the loaded page and keeps the full total while paging', async () => {
    searchSpy
      .mockResolvedValueOnce({
        matches: ['m1', 'm2', 'm3'].map((messageId) => ({ messageId })),
        totalMatches: 6,
        hasMore: true,
        nextCursor: 'cursor-1',
      })
      .mockResolvedValueOnce({ matches: [{ messageId: 'm4' }], totalMatches: 3 });
    render(<Harness items={[message('tail', 'assistant', 'nothing', 10)]} hasHiddenHistory />);
    fireEvent.click(screen.getByText('search'));
    await waitFor(() => expect(results()).toBe('1/6'));
    fireEvent.click(screen.getByText('prev'));
    await waitFor(() => expect(results()).toBe('3/6'));
    fireEvent.click(screen.getByText('next'));
    await waitFor(() => expect(results()).toBe('4/6'));
    act(() => latestProps.onSearch('  ', false));
    expect(searchSpy).toHaveBeenCalledTimes(2);
  });
  it('retries trimmed searches and maps repeated trailing matches', async () => {
    searchSpy
      .mockRejectedValueOnce(new Error('offline'))
      .mockResolvedValueOnce(one('…alpha xx…', 1));
    render(<Harness items={[message('m1', 'user', 'yy alpha xx alpha xx', 1)]} hasHiddenHistory />);
    act(() => latestProps.onSearch(' alpha ', false));
    expect(searchSpy.mock.calls[0][1]).toBe('alpha');
    fireEvent.click(screen.getByText('search'));
    await waitFor(() => expect(results()).toBe('1/1'));
    expect(searchSpy).toHaveBeenCalledTimes(2);
    expect(applySpy.mock.calls.at(-1)?.[1]).toMatchObject({ currentLocalIndex: 0 });
  });
  it('shows loaded-window matches while the full-history search is still loading', async () => {
    let resolveSearch!: (value: {
      matches: { messageId: string; snippet: string; matchStart: number; matchLength: number }[];
      totalMatches: number;
      hasMore: boolean;
    }) => void;
    searchSpy.mockReturnValueOnce(
      new Promise((resolve) => {
        resolveSearch = resolve;
      })
    );
    render(
      <Harness
        items={[
          message('loaded', 'assistant', 'alpha visible alpha', 1),
          message('loaded2', 'assistant', 'another alpha', 2),
        ]}
        hasHiddenHistory
      />
    );
    fireEvent.click(screen.getByText('search'));
    expect(results()).toBe('1/2');
    expect(focus()).toBe('0');
    await act(async () => {
      resolveSearch({
        matches: [
          { messageId: 'loaded', snippet: 'alpha visible alpha', matchStart: 0, matchLength: 5 },
        ],
        totalMatches: 1,
        hasMore: false,
      });
    });
    await waitFor(() => expect(results()).toBe('1/1'));
  });
  it('loads around a hidden remote match and suppresses stale window reloads', async () => {
    loadSpy.mockReturnValueOnce(new Promise(() => {}));
    searchSpy.mockResolvedValueOnce({
      matches: [{ messageId: 'remote', snippet: 'alpha', matchStart: 0, matchLength: 5 }],
      totalMatches: 1,
      hasMore: false,
    });
    const tail = [message('tail', 'assistant', 'nothing', 10)];
    const { rerender } = render(<Harness items={tail} hasHiddenHistory windowed />);
    fireEvent.click(screen.getByText('search'));
    await waitFor(() =>
      expect(loadSpy).toHaveBeenCalledWith('session-1', 'remote', expect.any(Function))
    );
    const isCurrent = loadSpy.mock.calls.at(-1)![2] as () => boolean;
    expect(isCurrent()).toBe(true);
    rerender(<Harness items={tail} hasHiddenHistory windowed={false} />);
    expect(isCurrent()).toBe(false);
    rerender(
      <Harness
        items={[message('remote', 'assistant', 'alpha', 5)]}
        hasHiddenHistory
        windowed={false}
      />
    );
    expect(focus()).toBe('0');
    expect(applySpy.mock.calls.at(-1)?.[1]).toMatchObject({ currentMessageIndex: 0 });
  });
});
