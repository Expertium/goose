import { act, fireEvent, render, screen } from '@testing-library/react';
import { useRef } from 'react';
import { describe, expect, it, vi } from 'vitest';
import type { Message } from '../types/message';
import { useChatSearch } from './useChatSearch';

const { applySpy } = vi.hoisted(() => ({ applySpy: vi.fn() }));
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
}: {
  items?: Message[];
  sessionId?: string;
  isActiveSession?: boolean;
}) {
  const containerRef = useRef<HTMLDivElement>(null);
  const { searchViewProps, focusMessageIndex, refreshHighlights } = useChatSearch({
    messages: items,
    sessionId,
    isActiveSession,
    containerRef,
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
    expect(state()).toBe('1/3|0');
    fireEvent.click(screen.getByText('next'));
    expect(state()).toBe('2/3|0');
    fireEvent.click(screen.getByText('next'));
    expect(state()).toBe('3/3|2');
    fireEvent.click(screen.getByText('next'));
    expect(state()).toBe('1/3|0');
    fireEvent.click(screen.getByText('prev'));
    expect(state()).toBe('3/3|2');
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
    expect(results()).toBe('1/3');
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
      expect(state()).toBe('1/3|1');
      expect(applySpy).not.toHaveBeenCalled();
      act(() => vi.advanceTimersByTime(80));
      rerender(<Harness items={[...updated, message('m4', 'assistant', 'alpha', 5)]} />);
      act(() => vi.advanceTimersByTime(50));
      expect(state()).toBe('1/5|1');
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
