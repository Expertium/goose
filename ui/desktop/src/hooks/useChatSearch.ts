import { useCallback, useLayoutEffect, useMemo, useRef, useState, type RefObject } from 'react';
import { useEffect } from 'react';
import type { Message } from '../types/message';
import * as chatSearch from '../utils/chatSearch';
import * as highlights from '../utils/chatSearchHighlights';
import { acpSearchSessionMessages, type AcpMessageMatch } from '../acp/sessions';
import { acpChatSessionController } from '../acp/chatSessionController';
import { toastError } from '../toasts';

type Focus = { sessionId: string; messageIndex: number | null; messageId: string | null };
const REMOTE_SEARCH_LIMIT = 200;
const blank = { matches: [] as AcpMessageMatch[], total: 0, hasMore: false, loadingMore: false };
type RemoteStatus = 'loading' | 'ready' | 'error';
type RemoteSearchState = typeof blank & { key: string; status: RemoteStatus; nextCursor?: string };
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
  hasHiddenHistory = false,
  windowed = false,
}: {
  messages: Message[];
  sessionId: string;
  containerRef: RefObject<HTMLElement | null>;
  isActiveSession: boolean;
  hasHiddenHistory?: boolean;
  windowed?: boolean;
}): {
  searchViewProps: ChatSearchViewProps;
  focusMessageIndex: number | null;
  refreshHighlights: () => void;
} {
  const [term, setTerm] = useState('');
  const [retryNonce, setRetryNonce] = useState(0);
  const [caseSensitive, setCaseSensitive] = useState(false);
  const [currentOrdinal, setCurrentOrdinal] = useState(0);
  const [navigationNonce, setNavigationNonce] = useState(0);
  const [searchRenderVersion, setSearchRenderVersion] = useState(0);
  const refreshHighlights = useCallback(() => setSearchRenderVersion((version) => version + 1), []);
  const [deferredMessages, setDeferredMessages] = useState(messages);
  const [remote, setRemote] = useState<RemoteSearchState | null>(null);
  const scrolledKeyRef = useRef('');
  const previousSessionRef = useRef(sessionId);
  const debounceRef = useRef<number | null>(null);
  const messagesRef = useRef(messages);
  messagesRef.current = messages;
  const sessionIdRef = useRef(sessionId);
  sessionIdRef.current = sessionId;
  const deferredSessionRef = useRef(sessionId);
  const remoteRequestRef = useRef(0);
  const windowRequestRef = useRef(0);
  const previousWindowedRef = useRef(windowed);
  const suppressedAnchorRef = useRef(false);
  const invalidateWindowRequest = useCallback(() => void (windowRequestRef.current += 1), []);
  const owner = useMemo(() => Symbol('chat-search'), []);

  const active = term.length > 0;
  const remoteKey =
    active && isActiveSession && hasHiddenHistory
      ? `${sessionId}\u0000${term}\u0000${caseSensitive ? '1' : '0'}\u0000${retryNonce}`
      : '';
  const remoteFailed = remoteKey !== '' && remote?.key === remoteKey && remote.status === 'error';
  const useRemote = remoteKey !== '' && !remoteFailed;
  const remoteReady = useRemote && remote?.key === remoteKey && remote.status === 'ready';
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
  useEffect(() => {
    if (!remoteKey) {
      void (remoteRequestRef.current++, (windowRequestRef.current += 1), setRemote(null));
      return;
    }
    const requestId = ((windowRequestRef.current += 1), ++remoteRequestRef.current);
    setRemote({ ...blank, key: remoteKey, status: 'loading' });
    acpSearchSessionMessages(sessionId, term, { caseSensitive, limit: REMOTE_SEARCH_LIMIT })
      .then((page) => {
        if (requestId !== remoteRequestRef.current) return;
        setRemote({ ...blank, ...page, key: remoteKey, status: 'ready', total: page.totalMatches });
      })
      .catch(() => {
        if (requestId !== remoteRequestRef.current) return;
        setRemote({ ...blank, key: remoteKey, status: 'error' });
        toastError({ title: "Couldn't search full history", msg: 'Showing loaded messages only.' });
      });
    return () => {
      if (remoteRequestRef.current === requestId) remoteRequestRef.current += 1;
    };
  }, [remoteKey, sessionId, term, caseSensitive]);
  // While the full-history search runs, keep showing matches from the loaded window so the
  // find bar answers immediately; the remote result replaces them when it arrives.
  const index = useMemo(
    () => (active && !remoteReady ? chatSearch.buildChatSearchIndex(indexMessages) : null),
    [active, remoteReady, indexMessages]
  );
  const results = useMemo(
    () => (index ? chatSearch.searchChatIndex(index, term, caseSensitive) : null),
    [index, term, caseSensitive]
  );
  const remoteTotal = remoteReady && remote ? remote.total : 0;
  const remoteEffectiveOrdinal =
    remoteTotal > 0 ? ((currentOrdinal % remoteTotal) + remoteTotal) % remoteTotal : 0;
  const remoteMatch = remoteTotal > 0 ? remote?.matches[remoteEffectiveOrdinal] : undefined;
  useEffect(() => {
    if (!remoteReady || !remote) return;
    const needsPage = remoteEffectiveOrdinal >= remote.matches.length && remote.hasMore;
    if (!needsPage || remote.loadingMore || !remote.nextCursor) return;
    const requestId = remoteRequestRef.current;
    setRemote({ ...remote, loadingMore: true });
    acpSearchSessionMessages(sessionId, term, {
      caseSensitive,
      limit: REMOTE_SEARCH_LIMIT,
      cursor: remote.nextCursor,
    })
      .then((page) => {
        if (requestId !== remoteRequestRef.current) return;
        setRemote((current) =>
          current?.key === remoteKey
            ? {
                ...current,
                ...page,
                matches: [...current.matches, ...page.matches],
                loadingMore: false,
              }
            : current
        );
      })
      .catch(() => {
        if (requestId !== remoteRequestRef.current) return;
        setRemote((current) =>
          current?.key === remoteKey
            ? { ...current, total: current.matches.length, loadingMore: false, hasMore: false }
            : current
        );
        setCurrentOrdinal((value) => Math.min(value, Math.max(remote.matches.length - 1, 0)));
        toastError({ title: "Couldn't load more results", msg: 'Search again to retry.' });
      });
  }, [remoteReady, remote, remoteEffectiveOrdinal, remoteKey, sessionId, term, caseSensitive]);
  const localTotal = results?.total ?? 0;
  const total = remoteReady ? remoteTotal : localTotal;
  const loadedTotal =
    remoteReady && remote?.hasMore ? Math.min(remoteTotal, remote.matches.length) : total;
  const effectiveOrdinal = remoteReady
    ? remoteEffectiveOrdinal
    : Math.min(currentOrdinal, Math.max(localTotal - 1, 0));
  const localMatch = useMemo(
    () => (!remoteReady && results ? chatSearch.resolveChatMatch(results, effectiveOrdinal) : null),
    [remoteReady, results, effectiveOrdinal]
  );
  const remoteAnchorId = remoteReady ? remoteMatch?.messageId : undefined;
  const remoteAnchorIndex = remoteAnchorId
    ? messages.findIndex((message) => message.id === remoteAnchorId)
    : -1;
  useEffect(() => {
    invalidateWindowRequest();
    const leavingWindow = previousWindowedRef.current && !windowed;
    previousWindowedRef.current = windowed;
    if (leavingWindow) suppressedAnchorRef.current = true;
    else if (remoteAnchorIndex !== -1) suppressedAnchorRef.current = false;
    if (!isActiveSession || !remoteReady || !remoteAnchorId || remoteAnchorIndex !== -1)
      return invalidateWindowRequest;
    if (suppressedAnchorRef.current) return invalidateWindowRequest;
    const requestId = windowRequestRef.current;
    Promise.resolve()
      .then(() =>
        acpChatSessionController.loadMessageAround(
          sessionId,
          remoteAnchorId,
          () => requestId === windowRequestRef.current && sessionIdRef.current === sessionId
        )
      )
      .catch((error) => {
        if (requestId === windowRequestRef.current && sessionIdRef.current === sessionId)
          toastError({ title: "Couldn't load messages", msg: String(error) });
      });
    return invalidateWindowRequest;
  }, [
    invalidateWindowRequest,
    isActiveSession,
    remoteReady,
    remoteAnchorId,
    remoteAnchorIndex,
    sessionId,
    windowed,
    navigationNonce,
  ]);
  const remoteIndex = remoteAnchorIndex === -1 ? null : remoteAnchorIndex;
  const currentMessageIndex = remoteReady ? remoteIndex : (localMatch?.messageIndex ?? null);
  const currentLocalIndex = remoteReady
    ? remoteIndex === null
      ? null
      : 0
    : (localMatch?.localIndex ?? null);
  const searchable = results !== null || useRemote;
  const highlightTarget = currentMessageIndex != null && currentLocalIndex != null;

  const handleSearch = useCallback((nextTerm: string, nextCaseSensitive: boolean) => {
    suppressedAnchorRef.current = false;
    deferredSessionRef.current = sessionIdRef.current;
    setDeferredMessages(messagesRef.current);
    setTerm(nextTerm.trim());
    setRetryNonce((value) => value + 1);
    setCaseSensitive(nextCaseSensitive);
    setCurrentOrdinal(0);
    setNavigationNonce((value) => value + 1);
  }, []);

  const handleNavigate = useCallback(
    (direction: 'next' | 'prev') => {
      if (total <= 0) return;
      suppressedAnchorRef.current = false;
      const modulo = loadedTotal > 0 ? loadedTotal : total;
      setCurrentOrdinal((previous) => {
        const canLoadNext = useRemote && remoteReady && remote?.hasMore;
        if (canLoadNext && direction === 'next' && previous + 1 >= loadedTotal) return loadedTotal;
        const delta = direction === 'next' ? 1 : modulo - 1;
        return (previous + delta) % modulo;
      });
      setNavigationNonce((value) => value + 1);
    },
    [total, useRemote, remoteReady, remote, loadedTotal]
  );

  const scrollKey =
    active && highlightTarget
      ? `${sessionId}:${term}:${caseSensitive}:${currentMessageIndex}:${currentLocalIndex ?? 'any'}:${searchRenderVersion}`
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
    if (!active || !searchable || !highlightTarget) {
      reset();
      return;
    }
    if (results !== null && indexMessages !== messages) {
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
        !results || chatSearch.messageHasChatMatches(results, messageIndex),
    });
    if (scrolledKeyRef.current !== scrollKey) {
      scrolledKeyRef.current = scrollKey;
      highlights.scrollToChatSearchMatch(container, currentMessageIndex, range);
    }
  }, [
    containerRef,
    active,
    results,
    searchable,
    term,
    caseSensitive,
    currentMessageIndex,
    currentLocalIndex,
    highlightTarget,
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

  const resultOf = (show: boolean, count: number, ordinal: number) =>
    show ? { count, currentIndex: count ? ordinal + 1 : 0 } : undefined;
  const searchResults = remoteReady
    ? resultOf(true, remoteTotal, remoteEffectiveOrdinal)
    : resultOf(active && !!results, localTotal, effectiveOrdinal);
  const searchViewProps = useMemo<ChatSearchViewProps>(
    () => ({
      onSearch: handleSearch,
      onNavigate: handleNavigate,
      highlightMatches: false,
      searchResults,
    }),
    [searchResults, handleSearch, handleNavigate]
  );

  if (active && currentMessageIndex == null) {
    lastFocus.current = { sessionId, messageIndex: null, messageId: null };
    return { searchViewProps, focusMessageIndex: null, refreshHighlights };
  }
  if (currentMessageIndex != null) {
    const messageId = (remoteReady ? messages : indexMessages)[currentMessageIndex]?.id ?? null;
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
