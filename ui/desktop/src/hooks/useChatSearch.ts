import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type RefObject,
} from 'react';
import type { Message } from '../types/message';
import {
  buildChatSearchIndex,
  messageHasChatMatches,
  resolveChatMatch,
  searchChatIndex,
} from '../utils/chatSearch';
import {
  applyChatSearchHighlights,
  clearChatSearchHighlights,
  scrollToChatSearchMatch,
} from '../utils/chatSearchHighlights';

interface UseChatSearchOptions {
  messages: Message[];
  sessionId: string;
  containerRef: RefObject<HTMLElement | null>;
}

export interface ChatSearchViewProps {
  onSearch: (term: string, caseSensitive: boolean) => void;
  onNavigate: (direction: 'next' | 'prev') => void;
  searchResults: { count: number; currentIndex: number } | undefined;
  highlightMatches: false;
}

export function useChatSearch({ messages, sessionId, containerRef }: UseChatSearchOptions): {
  searchViewProps: ChatSearchViewProps;
  focusMessageIndex: number | null;
} {
  const [term, setTerm] = useState('');
  const [caseSensitive, setCaseSensitive] = useState(false);
  const [currentOrdinal, setCurrentOrdinal] = useState(0);
  const scrolledKeyRef = useRef('');

  const active = term.length > 0;
  const lastFocus = useRef<{ sessionId: string; messageIndex: number | null }>({
    sessionId,
    messageIndex: null,
  });
  if (lastFocus.current.sessionId !== sessionId) {
    lastFocus.current = { sessionId, messageIndex: null };
  }
  const index = useMemo(() => (active ? buildChatSearchIndex(messages) : null), [active, messages]);
  const results = useMemo(
    () => (index ? searchChatIndex(index, term, caseSensitive) : null),
    [index, term, caseSensitive]
  );

  const total = results?.total ?? 0;
  const effectiveOrdinal = total > 0 ? Math.min(currentOrdinal, total - 1) : 0;
  const currentMatch = useMemo(
    () => resolveChatMatch(results, effectiveOrdinal),
    [results, effectiveOrdinal]
  );
  const currentMessageIndex = currentMatch?.messageIndex ?? null;
  const currentLocalIndex = currentMatch?.localIndex ?? null;

  const handleSearch = useCallback((nextTerm: string, nextCaseSensitive: boolean) => {
    setTerm(nextTerm);
    setCaseSensitive(nextCaseSensitive);
    setCurrentOrdinal(0);
  }, []);

  const handleNavigate = useCallback(
    (direction: 'next' | 'prev') => {
      if (total <= 0) {
        return;
      }
      setCurrentOrdinal((previous) => {
        const clamped = Math.min(previous, total - 1);
        return direction === 'next' ? (clamped + 1) % total : (clamped - 1 + total) % total;
      });
    },
    [total]
  );

  const scrollKey =
    active && currentMessageIndex != null && currentLocalIndex != null
      ? `${sessionId}:${term}:${caseSensitive}:${currentMessageIndex}:${currentLocalIndex}`
      : '';

  useLayoutEffect(() => {
    const container = containerRef.current;
    if (
      !container ||
      !active ||
      !results ||
      currentMessageIndex == null ||
      currentLocalIndex == null
    ) {
      clearChatSearchHighlights();
      scrolledKeyRef.current = '';
      return;
    }

    const range = applyChatSearchHighlights(container, {
      term,
      caseSensitive,
      currentMessageIndex,
      currentLocalIndex,
      hasMatchesForMessage: (messageIndex) => messageHasChatMatches(results, messageIndex),
    });
    if (scrolledKeyRef.current !== scrollKey) {
      scrolledKeyRef.current = scrollKey;
      scrollToChatSearchMatch(container, currentMessageIndex, range);
    }
  }, [
    containerRef,
    active,
    results,
    term,
    caseSensitive,
    currentMessageIndex,
    currentLocalIndex,
    messages,
    scrollKey,
  ]);

  useEffect(() => {
    return () => {
      clearChatSearchHighlights();
    };
  }, []);

  const searchResults = useMemo(() => {
    if (!active || !results) return undefined;
    const currentIndex = total > 0 ? effectiveOrdinal + 1 : 0;
    return { count: total, currentIndex };
  }, [active, results, total, effectiveOrdinal]);

  const searchViewProps = useMemo<ChatSearchViewProps>(
    () => ({
      onSearch: handleSearch,
      onNavigate: handleNavigate,
      searchResults,
      highlightMatches: false,
    }),
    [handleSearch, handleNavigate, searchResults]
  );

  if (currentMatch) {
    lastFocus.current.messageIndex = currentMatch.messageIndex;
  }
  // Keep the last match window rendered after closing search so the viewport does not jump.
  const focusMessageIndex = currentMessageIndex ?? lastFocus.current.messageIndex;

  return {
    searchViewProps,
    focusMessageIndex,
  };
}
