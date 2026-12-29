import { AppEvents } from '../constants/events';
import { useCallback, useEffect, useRef } from 'react';
import { useSearchParams } from 'react-router';
import { ChatState } from '../types/chatState';
import type { Message, UserInput } from '../types/message';
import type { Session } from '../types/session';

/**
 * Auto-submit scenarios:
 * 1. New session with initial message from Hub (message_count === 0, has initialMessage)
 * 2. Forked session with edited message (shouldStartAgent + initialMessage)
 * 3. Resume with shouldStartAgent (continue existing conversation)
 */

interface UseAutoSubmitProps {
  sessionId: string;
  session: Session | undefined;
  messages: Message[];
  chatState: ChatState;
  initialMessage: UserInput | undefined;
  canAutoSubmit: boolean;
  handleSubmit: (input: UserInput) => void | boolean | Promise<boolean | void>;
}

interface UseAutoSubmitReturn {
  hasAutoSubmitted: boolean;
}

export function useAutoSubmit({
  sessionId,
  session,
  messages,
  chatState,
  initialMessage,
  canAutoSubmit,
  handleSubmit,
}: UseAutoSubmitProps): UseAutoSubmitReturn {
  const [searchParams, setSearchParams] = useSearchParams();
  const hasAutoSubmittedRef = useRef(false);
  const inFlightRef = useRef(false);
  const sessionIdRef = useRef(sessionId);
  sessionIdRef.current = sessionId;
  const lastMessageRole = messages[messages.length - 1]?.role;

  // Reset auto-submit flag when session changes
  useEffect(() => {
    hasAutoSubmittedRef.current = false;
    inFlightRef.current = false;
  }, [sessionId]);

  const clearInitialMessage = useCallback(() => {
    window.dispatchEvent(
      new CustomEvent(AppEvents.CLEAR_INITIAL_MESSAGE, {
        detail: { sessionId },
      })
    );
  }, [sessionId]);

  // Auto-submit logic
  useEffect(() => {
    const currentSessionId = searchParams.get('resumeSessionId');
    const isCurrentSession = currentSessionId === sessionId;
    const shouldStartAgent = isCurrentSession && searchParams.get('shouldStartAgent') === 'true';

    if (!session || hasAutoSubmittedRef.current || inFlightRef.current) {
      return;
    }

    if (!canAutoSubmit) {
      return;
    }

    if (chatState !== ChatState.Idle) {
      return;
    }

    // The ref resets when the chat remounts (opening Settings does that), so
    // shouldStartAgent must also leave the URL to stay a one-shot trigger.
    const markAutoSubmitted = () => {
      hasAutoSubmittedRef.current = true;
      if (shouldStartAgent) {
        setSearchParams(
          (prev) => {
            const next = new URLSearchParams(prev);
            next.delete('shouldStartAgent');
            return next;
          },
          { replace: true }
        );
      }
    };

    const submit = (input: UserInput, clear = true) => {
      inFlightRef.current = true;
      markAutoSubmitted();
      const submittedSessionId = sessionId;
      const settle = (accepted?: boolean | void) => {
        if (sessionIdRef.current !== submittedSessionId) return;
        inFlightRef.current = false;
        if (accepted === false) {
          if (clear && (input.msg.trim() || input.images.length > 0)) {
            const detail = { sessionId: submittedSessionId, input };
            window.dispatchEvent(new CustomEvent(AppEvents.RESTORE_INITIAL_MESSAGE, { detail }));
          } else if (clear) clearInitialMessage();
          return;
        }
        if (clear) clearInitialMessage();
      };
      let result: ReturnType<UseAutoSubmitProps['handleSubmit']>;
      try {
        result = handleSubmit(input);
      } catch {
        settle(false);
        return;
      }
      if (result instanceof Promise) void result.then(settle, () => settle(false));
      else settle(result);
    };
    // Scenario 1: New session with initial message from Hub
    // Hub always creates new sessions, so message_count will be 0
    if (initialMessage && session.message_count === 0 && messages.length === 0) {
      submit(initialMessage);
      return;
    }

    // Scenario 2: Forked session with edited message
    if (shouldStartAgent && initialMessage) {
      if (messages.length > 0) {
        submit(initialMessage);
        return;
      }
      return;
    }

    // Scenario 3: Resume with shouldStartAgent (continue existing conversation)
    if (shouldStartAgent) {
      if (lastMessageRole !== 'user') {
        markAutoSubmitted();
        return;
      }
      submit({ msg: '', images: [] }, false);
      return;
    }
  }, [
    session,
    initialMessage,
    searchParams,
    setSearchParams,
    handleSubmit,
    sessionId,
    messages.length,
    lastMessageRole,
    chatState,
    canAutoSubmit,
    clearInitialMessage,
  ]);

  return {
    hasAutoSubmitted: hasAutoSubmittedRef.current,
  };
}
