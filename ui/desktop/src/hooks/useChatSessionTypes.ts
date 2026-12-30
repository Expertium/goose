import type { ChatState } from '../types/chatState';
import type { TokenState } from '../types/chat';
import type { ImageData, Message, NotificationEvent, UserInput } from '../types/message';
import type { Session } from '../types/session';

export interface UseChatSessionParams {
  sessionId: string;
  onStreamFinish: () => void;
  onSessionLoaded?: () => void;
  isActive?: boolean;
}

export interface UseChatSessionResult {
  session?: Session;
  messages: Message[];
  chatState: ChatState;
  progressMessage?: string;
  updateSession: (updater: (session: Session) => Session) => void;
  handleSubmit: (input: UserInput) => Promise<boolean>;
  onSteerQueuedMessage?: (input: UserInput) => Promise<boolean>;
  submitElicitationResponse: (
    elicitationId: string,
    userData: Record<string, unknown>
  ) => Promise<boolean>;
  stopStreaming: () => void;
  retryStopStreaming: () => void;
  promptCancellationPending: boolean;
  promptCancellationStalled: boolean;
  retrySessionLoad: () => Promise<void>;
  refreshSession: () => Promise<void>;
  reloadSession: () => Promise<void>;
  hasEarlier: boolean;
  hasLater: boolean;
  windowed: boolean;
  earlierCursor?: string;
  earlierHistoryError?: string;
  jumpToLatest: () => Promise<void>;
  loadFullHistory: () => Promise<void>;
  loadEarlierMessages: () => Promise<void>;
  sessionLoadError?: string;
  sessionRefreshError?: string;
  tokenState: TokenState;
  notifications: Map<string, NotificationEvent[]>;
  pauseQueueOnStop: boolean;
  queueProcessingBlocked: boolean;
  hasActiveRun: boolean;
  onMessageUpdate: (
    messageId: string,
    newContent: string,
    editType: 'fork' | 'edit',
    retainedImages: ImageData[]
  ) => Promise<boolean>;
}
