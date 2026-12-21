import { useCallback, useLayoutEffect, useMemo, useRef, useState, type RefObject } from 'react';
import type { Message } from '../types/message';
import * as chatSearch from '../utils/chatSearch';
import * as highlights from '../utils/chatSearchHighlights';

type Focus = { sessionId: string; messageIndex: number | null; messageId: string | null };

export interface ChatSearchViewProps {
  onSearch: (term: string, caseSensitive: boolean) => void;
  onNavigate: (direction: 'next' | 'prev') => void;
  searchResults: { count: number; currentIndex: number } | undefined;
  highlightMatches: false;
}

export function useChatSearch({
  messages,
  sessionId,
  containerRef,
  isActiveSession,
}: {
  messages: Message[];
  sessionId: string;
  containerRef: RefObject<HTMLElement | null>;
  isActiveSession: boolean;
}): {
  searchViewProps: ChatSearchViewProps;
  focusMessageIndex: number | null;
  refreshHighlights: () => void;
} {
  const [term, setTerm] = useState('');
  const [caseSensitive, setCaseSensitive] = useState(false);
  const [currentOrdinal, setCurrentOrdinal] = useState(0);
  const [searchRenderVersion, setSearchRenderVersion] = useState(0);
  const refreshHighlights = useCallback(() => setSearchRenderVersion((version) => version + 1), []);
  const [deferredMessages, setDeferredMessages] = useState(messages);
  const scrolledKeyRef = useRef('');
  const previousSessionRef = useRef(sessionId);
  const debounceRef = useRef<number | null>(null);
  const messagesRef = useRef(messages);
  messagesRef.current = messages;
  const sessionIdRef = useRef(sessionId);
  sessionIdRef.current = sessionId;
  const deferredSessionRef = useRef(sessionId);
  const owner = useMemo(() => Symbol('chat-search'), []);

  const active = term.length > 0;
  const deferredMatchesSession = deferredSessionRef.current === sessionId;
  const indexMessages = active && deferredMatchesSession ? deferredMessages : messages;
  const lastFocus = useRef<Focus>({ sessionId, messageIndex: null, messageId: null });
  if (lastFocus.current.sessionId !== sessionId) {
    lastFocus.current = { sessionId, messageIndex: null, messageId: null };
  }
  // Throttle index rebuilds while a response streams in, so search work does not starve per chunk.
  useLayoutEffect(() => {
    if (!active) {
      if (debounceRef.current != null) window.clearTimeout(debounceRef.current);
      debounceRef.current = null;
      return;
    }
    if (!deferredMatchesSession || deferredMessages === messages || debounceRef.current != null)
      return;
    debounceRef.current = window.setTimeout(() => {
      debounceRef.current = null;
      deferredSessionRef.current = sessionIdRef.current;
      setDeferredMessages(messagesRef.current);
    }, 120);
  }, [active, deferredMatchesSession, deferredMessages, messages]);
  const index = useMemo(
    () => (active ? chatSearch.buildChatSearchIndex(indexMessages) : null),
    [active, indexMessages]
  );
  const results = useMemo(
    () => (index ? chatSearch.searchChatIndex(index, term, caseSensitive) : null),
    [index, term, caseSensitive]
  );

  const total = results?.total ?? 0;
  const effectiveOrdinal = total > 0 ? Math.min(currentOrdinal, total - 1) : 0;
  const currentMatch = useMemo(
    () => (results ? chatSearch.resolveChatMatch(results, effectiveOrdinal) : null),
    [results, effectiveOrdinal]
  );
  const currentMessageIndex = currentMatch?.messageIndex ?? null;
  const currentLocalIndex = currentMatch?.localIndex ?? null;

  const handleSearch = useCallback((nextTerm: string, nextCaseSensitive: boolean) => {
    deferredSessionRef.current = sessionIdRef.current;
    setDeferredMessages(messagesRef.current);
    setTerm(nextTerm);
    setCaseSensitive(nextCaseSensitive);
    setCurrentOrdinal(0);
  }, []);

  const handleNavigate = useCallback(
    (direction: 'next' | 'prev') => {
      if (total > 0)
        setCurrentOrdinal(
          (previous) => (previous + (direction === 'next' ? 1 : total - 1)) % total
        );
    },
    [total]
  );

  const scrollKey =
    active && currentMessageIndex != null && currentLocalIndex != null
      ? `${sessionId}:${term}:${caseSensitive}:${currentMessageIndex}:${currentLocalIndex}:${searchRenderVersion}`
      : '';

  useLayoutEffect(() => {
    const container = containerRef.current;
    const sessionChanged = previousSessionRef.current !== sessionId;
    if (sessionChanged) previousSessionRef.current = sessionId;
    const reset = () => {
      highlights.clearChatSearchHighlights(owner);
      scrolledKeyRef.current = '';
    };
    // Inactive sessions keep their query so the hidden search bar stays in sync, but release highlights.
    if (!container || !isActiveSession || sessionChanged) {
      reset();
      if (!container || sessionChanged) {
        if (term) setTerm('');
        if (caseSensitive) setCaseSensitive(false);
        if (currentOrdinal !== 0) setCurrentOrdinal(0);
        lastFocus.current = { sessionId, messageIndex: null, messageId: null };
        if (sessionChanged) {
          deferredSessionRef.current = sessionId;
          setDeferredMessages(messagesRef.current);
          if (debounceRef.current != null) window.clearTimeout(debounceRef.current);
          debounceRef.current = null;
        }
      }
      return;
    }
    if (!active || !results || currentMessageIndex == null || currentLocalIndex == null) {
      reset();
      return;
    }
    if (indexMessages !== messages) {
      reset();
      return;
    }

    const range = highlights.applyChatSearchHighlights(container, {
      owner,
      term,
      caseSensitive,
      currentMessageIndex,
      currentLocalIndex,
      hasMatchesForMessage: (messageIndex) =>
        chatSearch.messageHasChatMatches(results, messageIndex),
    });
    if (scrolledKeyRef.current !== scrollKey) {
      scrolledKeyRef.current = scrollKey;
      highlights.scrollToChatSearchMatch(container, currentMessageIndex, range);
    }
  }, [
    containerRef,
    active,
    results,
    term,
    caseSensitive,
    currentMessageIndex,
    currentLocalIndex,
    indexMessages,
    messages,
    scrollKey,
    isActiveSession,
    owner,
    sessionId,
    currentOrdinal,
  ]);

  useLayoutEffect(
    () => () => {
      if (debounceRef.current != null) window.clearTimeout(debounceRef.current);
      highlights.clearChatSearchHighlights(owner);
    },
    [owner]
  );

  const searchViewProps = useMemo<ChatSearchViewProps>(
    () => ({
      onSearch: handleSearch,
      onNavigate: handleNavigate,
      highlightMatches: false,
      searchResults:
        active && results
          ? { count: total, currentIndex: total > 0 ? effectiveOrdinal + 1 : 0 }
          : undefined,
    }),
    [active, results, total, effectiveOrdinal, handleSearch, handleNavigate]
  );

  if (active && currentMessageIndex == null) {
    lastFocus.current = { sessionId, messageIndex: null, messageId: null };
    return { searchViewProps, focusMessageIndex: null, refreshHighlights };
  }
  if (currentMessageIndex != null) {
    const messageId = indexMessages[currentMessageIndex]?.id ?? null;
    if (lastFocus.current.messageId !== messageId) {
      lastFocus.current = { sessionId, messageIndex: currentMessageIndex, messageId };
    }
  }
  // Keep the last match window rendered after closing search, tracking its message by id.
  let retainedFocusIndex = lastFocus.current.messageIndex;
  const trackedId = lastFocus.current.messageId;
  if (trackedId && messages[retainedFocusIndex ?? -1]?.id !== trackedId) {
    const remapped = messages.findIndex((message) => message.id === trackedId);
    retainedFocusIndex = remapped === -1 ? null : remapped;
    lastFocus.current = {
      sessionId,
      messageIndex: retainedFocusIndex,
      messageId: retainedFocusIndex == null ? null : trackedId,
    };
  }
  return { searchViewProps, focusMessageIndex: retainedFocusIndex, refreshHighlights };
}
