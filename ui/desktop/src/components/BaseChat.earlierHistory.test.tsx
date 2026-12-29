import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import React from 'react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ChatState } from '../types/chatState';
import type { LiveVoiceController } from '../liveVoice/useLiveVoice';
const loadEarlierMessages = vi.fn().mockResolvedValue(undefined);
const loadFullHistory = vi.fn().mockResolvedValue(undefined);
let chatState = ChatState.Idle;
let earlierCursor: string | undefined = 'cursor-1';
vi.mock('../i18n', () => ({
  defineMessages: (messages: Record<string, unknown>) => messages,
  useIntl: () => ({ formatMessage: ({ id }: { id: string }) => id }),
}));
vi.mock('react-router', () => ({
  useLocation: () => ({ state: {}, pathname: '/' }),
  useNavigate: () => vi.fn(),
}));
vi.mock('../hooks/useChatSession', () => ({
  useChatSession: () => ({
    session: { id: 'session-1', name: 'Session', earlierCursor },
    messages: [
      {
        id: 'm1',
        role: 'user',
        created: 1,
        content: [{ type: 'text', text: 'Hello' }],
        metadata: { userVisible: true, agentVisible: true },
      },
    ],
    chatState,
    progressMessage: undefined,
    updateSession: vi.fn(),
    handleSubmit: vi.fn(),
    onSteerQueuedMessage: vi.fn(),
    submitElicitationResponse: vi.fn(),
    stopStreaming: vi.fn(),
    retrySessionLoad: vi.fn(),
    refreshSession: vi.fn(),
    hasEarlier: true,
    earlierCursor,
    earlierHistoryError: undefined,
    loadFullHistory,
    loadEarlierMessages,
    sessionLoadError: undefined,
    sessionRefreshError: undefined,
    tokenState: undefined,
    notifications: [],
    pauseQueueOnStop: false,
    queueProcessingBlocked: false,
    hasActiveRun: chatState === ChatState.Streaming,
    onMessageUpdate: vi.fn(),
  }),
}));
vi.mock('../hooks/useChatSearch', () => ({
  useChatSearch: () => ({
    searchViewProps: {},
    focusMessageIndex: null,
    refreshHighlights: vi.fn(),
  }),
}));
vi.mock('../hooks/useAutoSubmit', () => ({ useAutoSubmit: vi.fn() }));
vi.mock('../hooks/useFileDrop', () => ({
  useFileDrop: () => ({
    droppedFiles: [],
    setDroppedFiles: vi.fn(),
    handleDrop: vi.fn(),
    handleDragOver: vi.fn(),
  }),
}));
vi.mock('../hooks/use-mobile', () => ({ useIsMobile: () => false }));
vi.mock('../hooks/useNavigation', () => ({
  useNavigation: () => vi.fn(),
}));
vi.mock('./Layout/NavigationContext', () => ({
  useNavigationContextSafe: () => undefined,
}));
vi.mock('./Layout/MainPanelLayout', () => ({
  MainPanelLayout: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock('./conversation/SearchView', () => ({
  SearchView: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock('./LoadingGoose', () => ({ default: () => <div data-testid="loading-goose" /> }));
vi.mock('./MessageList', () => ({ default: () => <div data-testid="message-list" /> }));
vi.mock('./ChatInput', () => ({ default: () => <div data-testid="chat-input" /> }));
vi.mock('./ChatInputCard', () => ({
  ChatInputCard: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));
vi.mock('./SubagentSessionNotice', () => ({ SubagentSessionNotice: () => null }));
vi.mock('./RecipeHeader', () => ({ RecipeHeader: () => null }));
vi.mock('./recipes/RecipeActivities', () => ({ default: () => null }));
vi.mock('./SessionActionsHeader', () => ({ default: () => null }));
vi.mock('./GooseSidebar/EnvironmentBadge', () => ({ default: () => null }));
vi.mock('./icons', () => ({ Goose: () => null }));
vi.mock('../utils', () => ({ cn: (...classes: string[]) => classes.filter(Boolean).join(' ') }));
vi.mock('./ui/scroll-area', () => {
  const ScrollArea = React.forwardRef(
    ({ children }: { children: React.ReactNode }, _ref: React.Ref<unknown>) => <div>{children}</div>
  );
  ScrollArea.displayName = 'ScrollArea';
  return { ScrollArea };
});
vi.mock('../acp/acpConnection', () => ({
  isAcpRecovering: false,
  subscribeToAcpRecovery: () => () => undefined,
}));
vi.mock('../acp/liveVoice', () => ({
  acpGetLiveVoiceAvailability: vi.fn().mockResolvedValue(null),
}));
vi.mock('../acp/sessions', () => ({ acpUpdateWorkingDir: vi.fn() }));
import BaseChat from './BaseChat';
import { useAutoSubmit } from '../hooks/useAutoSubmit';
const liveVoice: LiveVoiceController = {
  activeSessionId: null,
  liveVoiceSessionId: null,
  phase: 'idle',
  muted: false,
  start: vi.fn(),
  stop: vi.fn(),
  toggleMute: vi.fn(),
};
function renderBaseChat(props: Partial<React.ComponentProps<typeof BaseChat>> = {}) {
  render(
    <BaseChat
      setChat={vi.fn()}
      suppressEmptyState={false}
      sessionId="session-1"
      isActiveSession={true}
      liveVoice={liveVoice}
      {...props}
    />
  );
}
describe('BaseChat earlier history loading', () => {
  beforeEach(() => {
    chatState = ChatState.Idle;
    earlierCursor = 'cursor-1';
    loadEarlierMessages.mockClear();
    loadFullHistory.mockClear();
  });
  it('allows loading earlier messages while the agent is streaming', async () => {
    chatState = ChatState.Streaming;
    renderBaseChat();
    const button = screen.getByRole('button', { name: 'Load earlier messages' });
    expect(button).toBeEnabled();
    fireEvent.click(button);
    await waitFor(() => expect(loadEarlierMessages).toHaveBeenCalledTimes(1));
    expect(loadFullHistory).not.toHaveBeenCalled();
  });
  it('still disables full-history loading while streaming', () => {
    chatState = ChatState.Streaming;
    earlierCursor = undefined;
    renderBaseChat();
    expect(screen.getByRole('button', { name: 'Load full history' })).toBeDisabled();
  });
  it('suppresses restored auto-submit with existing messages', () => {
    renderBaseChat({ noAutoSubmit: true, initialMessage: { msg: 'Retry', images: [] } });
    expect(vi.mocked(useAutoSubmit).mock.lastCall?.[0].canAutoSubmit).toBe(false);
  });
});
