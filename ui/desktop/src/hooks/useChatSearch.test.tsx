import { fireEvent, render, screen } from '@testing-library/react';
import { useRef } from 'react';
import { describe, expect, it } from 'vitest';
import type { Message } from '../types/message';
import { useChatSearch } from './useChatSearch';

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
  const { searchViewProps, focusMessageIndex } = useChatSearch({
    messages: items,
    sessionId,
    isActiveSession,
    containerRef,
  });
  return (
    <div>
      <output data-testid="results">
        {searchViewProps.searchResults
          ? `${searchViewProps.searchResults.currentIndex}/${searchViewProps.searchResults.count}`
          : 'none'}
      </output>
      <output data-testid="focus">{focusMessageIndex ?? 'none'}</output>
      <output data-testid="highlight">{String(searchViewProps.highlightMatches)}</output>
      <button onClick={() => searchViewProps.onSearch('alpha', false)}>search</button>
      <button onClick={() => searchViewProps.onSearch('Alpha', true)}>sensitive</button>
      <button onClick={() => searchViewProps.onSearch('', false)}>clear</button>
      <button onClick={() => searchViewProps.onNavigate('next')}>next</button>
      <button onClick={() => searchViewProps.onNavigate('prev')}>prev</button>
      {items.length > 0 && (
        <div ref={containerRef}>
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
    expect(screen.getByTestId('highlight').textContent).toBe('false');
    expect(screen.getByTestId('results').textContent).toBe('none');

    fireEvent.click(screen.getByText('search'));
    expect(screen.getByTestId('results').textContent).toBe('1/3');
    expect(screen.getByTestId('focus').textContent).toBe('0');

    fireEvent.click(screen.getByText('next'));
    expect(screen.getByTestId('results').textContent).toBe('2/3');
    expect(screen.getByTestId('focus').textContent).toBe('0');

    fireEvent.click(screen.getByText('next'));
    expect(screen.getByTestId('results').textContent).toBe('3/3');
    expect(screen.getByTestId('focus').textContent).toBe('2');

    fireEvent.click(screen.getByText('next'));
    expect(screen.getByTestId('results').textContent).toBe('1/3');
    expect(screen.getByTestId('focus').textContent).toBe('0');

    fireEvent.click(screen.getByText('prev'));
    expect(screen.getByTestId('results').textContent).toBe('3/3');
    expect(screen.getByTestId('focus').textContent).toBe('2');
  });

  it('honors case sensitivity, retains focus and remaps it after a prepend', () => {
    const { rerender } = render(<Harness />);
    fireEvent.click(screen.getByText('sensitive'));
    expect(screen.getByTestId('results').textContent).toBe('1/1');
    expect(screen.getByTestId('focus').textContent).toBe('2');

    fireEvent.click(screen.getByText('clear'));
    expect(screen.getByTestId('results').textContent).toBe('none');
    expect(screen.getByTestId('focus').textContent).toBe('2');

    rerender(<Harness items={[message('pre', 'user', '', 0), ...messages]} />);
    expect(screen.getByTestId('focus').textContent).toBe('3');
  });

  it('resets search state when the conversation empties or the session changes', () => {
    const { rerender } = render(<Harness />);
    fireEvent.click(screen.getByText('sensitive'));
    expect(screen.getByTestId('results').textContent).toBe('1/1');
    rerender(<Harness items={[]} />);
    expect(screen.getByTestId('results').textContent).toBe('none');
    rerender(<Harness />);
    fireEvent.click(screen.getByText('search'));
    rerender(<Harness sessionId="session-2" />);
    expect(screen.getByTestId('results').textContent).toBe('none');
  });

  it('keeps search state while the session is inactive', () => {
    const { rerender } = render(<Harness />);
    fireEvent.click(screen.getByText('search'));
    rerender(<Harness isActiveSession={false} />);
    expect(screen.getByTestId('results').textContent).toBe('1/3');
  });
});
