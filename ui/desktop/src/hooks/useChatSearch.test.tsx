import { fireEvent, render, screen } from '@testing-library/react';
import { useRef } from 'react';
import { describe, expect, it } from 'vitest';
import type { Message } from '../types/message';
import { useChatSearch } from './useChatSearch';

const messages = [
  {
    id: 'm0',
    role: 'user',
    created: 1,
    content: [{ type: 'text', text: 'alpha alpha' }],
    metadata: { userVisible: true },
  },
  {
    id: 'm1',
    role: 'assistant',
    created: 2,
    content: [{ type: 'text', text: 'nothing' }],
    metadata: { userVisible: true },
  },
  {
    id: 'm2',
    role: 'assistant',
    created: 3,
    content: [{ type: 'text', text: 'Alpha' }],
    metadata: { userVisible: true },
  },
] as Message[];

function Harness() {
  const containerRef = useRef<HTMLDivElement>(null);
  const { searchViewProps, focusMessageIndex } = useChatSearch({
    messages,
    sessionId: 'session-1',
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
      <div ref={containerRef}>
        {messages.map((message, index) => (
          <div key={message.id} data-message-index={index} data-chat-search-text="">
            {message.content[0]?.type === 'text' ? message.content[0].text : ''}
          </div>
        ))}
      </div>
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

  it('honors case sensitivity and clears on empty search', () => {
    render(<Harness />);
    fireEvent.click(screen.getByText('sensitive'));
    expect(screen.getByTestId('results').textContent).toBe('1/1');
    expect(screen.getByTestId('focus').textContent).toBe('2');

    fireEvent.click(screen.getByText('clear'));
    expect(screen.getByTestId('results').textContent).toBe('none');
    // Keep the last match message rendered after closing search to avoid a viewport jump.
    expect(screen.getByTestId('focus').textContent).toBe('2');
  });
});
