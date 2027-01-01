import { act, fireEvent, render, screen } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { IntlTestWrapper } from '../../i18n/test-utils';
import { SearchView } from './SearchView';

type Listener = () => void;

describe('SearchView active session scoping', () => {
  let electronListeners: Record<string, Listener[]>;

  beforeEach(() => {
    electronListeners = {};
    const on = vi.fn((event: string, listener: Listener) => {
      electronListeners[event] = [...(electronListeners[event] ?? []), listener];
      return () => {
        electronListeners[event] = electronListeners[event]?.filter((item) => item !== listener);
      };
    });
    (window.electron as unknown as { on: typeof on }).on = on;
  });

  const renderViews = (activeSession: 'first' | 'second') => (
    <IntlTestWrapper>
      <SearchView active={activeSession === 'first'} placeholder="first search">
        <div>first content</div>
      </SearchView>
      <SearchView active={activeSession === 'second'} placeholder="second search">
        <div>second content</div>
      </SearchView>
    </IntlTestWrapper>
  );

  it('opens the find bar only in the active session on Ctrl/Cmd+F', () => {
    render(renderViews('first'));
    fireEvent.keyDown(window, { key: 'f', metaKey: true });
    expect(screen.getByPlaceholderText('first search')).toBeInTheDocument();
    expect(screen.queryByPlaceholderText('second search')).toBeNull();
  });

  it('handles find menu commands only in the active session', () => {
    render(renderViews('second'));
    act(() => {
      electronListeners['find-command']?.forEach((listener) => listener());
    });
    expect(screen.queryByPlaceholderText('first search')).toBeNull();
    expect(screen.getByPlaceholderText('second search')).toBeInTheDocument();
  });

  it('keeps independent open state per session when the active view switches', () => {
    const { rerender } = render(renderViews('first'));
    fireEvent.keyDown(window, { key: 'f', metaKey: true });
    expect(screen.getByPlaceholderText('first search')).toBeInTheDocument();
    rerender(renderViews('second'));
    fireEvent.keyDown(window, { key: 'f', metaKey: true });
    expect(screen.getByPlaceholderText('second search')).toBeInTheDocument();
    expect(screen.getByPlaceholderText('first search')).toBeInTheDocument();
  });
});
