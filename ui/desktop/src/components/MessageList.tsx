import { Fragment, memo, useEffect, useMemo, useState } from 'react';
import { isEqual } from 'lodash';
import { defineMessages, useIntl } from '../i18n';
import GooseMessage from './GooseMessage';
import UserMessage from './UserMessage';
import {
  SystemNotificationInline,
  getInlineSystemNotification,
} from './context_management/SystemNotificationInline';
import {
  CreditsExhaustedNotification,
  getCreditsExhaustedNotification,
} from './context_management/CreditsExhaustedNotification';
import type {
  ImageData,
  Message,
  NotificationEvent,
  SystemNotificationContent,
} from '../types/message';
import { getModelDisplayName } from './settings/models/predefinedModelsUtils';
import {
  deriveMessageRowContexts,
  type InferenceModel,
  inferenceModel,
  isModelChange,
  type MessageRowContext,
} from './messageRowContext';

const i18n = defineMessages({
  modelChanged: {
    id: 'messageList.modelChanged',
    defaultMessage: 'Model changed: {previousModel} → {currentModel}',
  },
  requestedModel: {
    id: 'messageList.requestedModel',
    defaultMessage: '{model} (requested)',
  },
  hiddenMessages: {
    id: 'messageList.hiddenMessages',
    defaultMessage: '{count, plural, one {# message hidden} other {# messages hidden}}',
  },
  showAllMessages: {
    id: 'messageList.showAllMessages',
    defaultMessage: 'Show all',
  },
});

const emptyToolCallNotifications = new Map<string, NotificationEvent[]>();
const emptyAppend = () => {};
const HEAD_MESSAGE_COUNT = 20;
const TAIL_MESSAGE_COUNT = 200;
const MESSAGE_DISPLAY_LIMIT = HEAD_MESSAGE_COUNT + TAIL_MESSAGE_COUNT;
const FOCUS_MESSAGE_RADIUS = 8;

function getSystemNotification(message: Message): SystemNotificationContent | undefined {
  return getCreditsExhaustedNotification(message) ?? getInlineSystemNotification(message);
}

function renderSystemNotification(notification: SystemNotificationContent) {
  switch (notification.notificationType) {
    case 'creditsExhausted':
      return <CreditsExhaustedNotification notification={notification} />;
    case 'inlineMessage':
      return <SystemNotificationInline notification={notification} />;
    default:
      return null;
  }
}

interface MessageRowProps {
  append: (value: string) => void;
  index: number;
  isStreaming: boolean;
  isUser: boolean;
  message: Message;
  modelChangeMessage: string | null;
  onMessageUpdate?: (
    messageId: string,
    newContent: string,
    editType: 'fork' | 'edit',
    retainedImages: ImageData[]
  ) => void;
  rowContext: MessageRowContext;
  sessionId: string;
  submitElicitationResponse?: (
    elicitationId: string,
    userData: Record<string, unknown>
  ) => Promise<boolean>;
  toolNotifications: readonly (NotificationEvent[] | undefined)[];
}

function MessageRowComponent({
  append,
  index,
  isStreaming,
  isUser,
  message,
  modelChangeMessage,
  onMessageUpdate,
  rowContext,
  sessionId,
  submitElicitationResponse,
  toolNotifications,
}: MessageRowProps) {
  const notification = getSystemNotification(message);

  if (notification) {
    return (
      <div
        className={`message-row relative ${index === 0 ? 'mt-0' : 'mt-4'} assistant`}
        data-testid="message-container"
        data-message-index={index}
        data-chat-search-text=""
      >
        {renderSystemNotification(notification)}
      </div>
    );
  }

  const hasOnlyToolResponses = message.content.every((content) => content.type === 'toolResponse');

  return (
    <Fragment>
      {modelChangeMessage && (
        <SystemNotificationInline
          notification={{
            msg: modelChangeMessage,
            notificationType: 'inlineMessage',
          }}
        />
      )}
      <div
        className={`message-row relative ${index === 0 ? 'mt-0' : 'mt-4'} ${isUser ? 'user' : 'assistant'} ${rowContext.isInToolCallChain ? 'in-chain' : ''}`}
        data-testid="message-container"
        data-message-index={index}
      >
        {isUser ? (
          !hasOnlyToolResponses && (
            <UserMessage message={message} onMessageUpdate={onMessageUpdate} />
          )
        ) : (
          <GooseMessage
            sessionId={sessionId}
            message={message}
            hideTimestamp={rowContext.hideTimestamp}
            toolStates={rowContext.toolStates}
            toolNotifications={toolNotifications}
            toolConfirmationShownInline={rowContext.toolConfirmationShownInline}
            append={append}
            isStreaming={isStreaming}
            submitElicitationResponse={submitElicitationResponse}
          />
        )}
      </div>
    </Fragment>
  );
}

const MessageRow = memo(MessageRowComponent, isEqual);

interface MessageListProps {
  messages: Message[];
  sessionId: string;
  toolCallNotifications?: Map<string, NotificationEvent[]>;
  append?: (value: string) => void;
  isUserMessage: (message: Message) => boolean;
  isStreamingMessage?: boolean;
  onMessageUpdate?: (
    messageId: string,
    newContent: string,
    editType: 'fork' | 'edit',
    retainedImages: ImageData[]
  ) => void;
  onRenderingComplete?: () => void;
  submitElicitationResponse?: (
    elicitationId: string,
    userData: Record<string, unknown>
  ) => Promise<boolean>;
  focusMessageIndex?: number | null;
}

type DisplayItem =
  | { kind: 'message'; message: Message; index: number }
  | { kind: 'hidden'; key: string; count: number };

function buildDisplayItems(
  visibleMessages: Array<{ message: Message; index: number }>,
  showAll: boolean,
  focusMessageIndex: number | null
): DisplayItem[] {
  if (showAll || visibleMessages.length <= MESSAGE_DISPLAY_LIMIT) {
    return visibleMessages.map(({ message, index }) => ({ kind: 'message', message, index }));
  }

  const headEnd = HEAD_MESSAGE_COUNT;
  const tailStart = visibleMessages.length - TAIL_MESSAGE_COUNT;
  const focusPosition =
    focusMessageIndex == null
      ? -1
      : visibleMessages.findIndex((entry) => entry.index === focusMessageIndex);

  const slices: Array<[number, number]> = [[0, headEnd]];
  if (focusPosition >= headEnd && focusPosition < tailStart) {
    slices.push([
      Math.max(headEnd, focusPosition - FOCUS_MESSAGE_RADIUS),
      Math.min(tailStart, focusPosition + FOCUS_MESSAGE_RADIUS + 1),
    ]);
  }
  slices.push([tailStart, visibleMessages.length]);

  const items: DisplayItem[] = [];
  let previousEnd = 0;
  for (const [start, end] of slices) {
    if (start < previousEnd || start >= end) {
      continue;
    }
    if (start > previousEnd) {
      items.push({ kind: 'hidden', key: `hidden-${previousEnd}`, count: start - previousEnd });
    }
    for (let position = start; position < end; position += 1) {
      const entry = visibleMessages[position];
      items.push({ kind: 'message', message: entry.message, index: entry.index });
    }
    previousEnd = end;
  }
  return items;
}

export default function MessageList({
  messages,
  sessionId,
  toolCallNotifications = emptyToolCallNotifications,
  append = emptyAppend,
  isUserMessage,
  isStreamingMessage = false,
  onMessageUpdate,
  onRenderingComplete,
  submitElicitationResponse,
  focusMessageIndex = null,
}: MessageListProps) {
  const intl = useIntl();
  const [showAllMessages, setShowAllMessages] = useState(false);
  const visibleMessages = useMemo(
    () =>
      messages.flatMap((message, index) =>
        message.metadata.userVisible ? [{ message, index }] : []
      ),
    [messages]
  );
  const displayItems = useMemo(
    () => buildDisplayItems(visibleMessages, showAllMessages, focusMessageIndex),
    [focusMessageIndex, showAllMessages, visibleMessages]
  );

  useEffect(() => {
    onRenderingComplete?.();
  }, [messages.length, onRenderingComplete, sessionId]);

  const rowContexts = useMemo(() => deriveMessageRowContexts(messages), [messages]);
  const modelLabel = (model: InferenceModel) =>
    model.confirmed
      ? getModelDisplayName(model.id)
      : intl.formatMessage(i18n.requestedModel, { model: getModelDisplayName(model.id) });
  const messageRows: React.ReactNode[] = [];

  displayItems.forEach((item) => {
    if (item.kind === 'hidden') {
      messageRows.push(
        <div
          key={item.key}
          className="my-6 flex items-center justify-center gap-2 text-xs text-text-secondary"
        >
          <span>{intl.formatMessage(i18n.hiddenMessages, { count: item.count })}</span>
          <button
            type="button"
            className="underline underline-offset-2 hover:text-text-primary"
            onClick={() => setShowAllMessages(true)}
          >
            {intl.formatMessage(i18n.showAllMessages)}
          </button>
        </div>
      );
      return;
    }

    const { message, index } = item;
    const isUser = isUserMessage(message);
    const messageIdentifier = message.id ?? `msg-${index}-${message.created}`;
    const messageKey = getSystemNotification(message)
      ? `notification-${messageIdentifier}`
      : messageIdentifier;
    const rowContext = rowContexts[index];
    const currentModel = inferenceModel(message);
    const previousModel = rowContext.previousModel;
    const modelChangeMessage =
      currentModel && previousModel && isModelChange(previousModel, currentModel)
        ? intl.formatMessage(i18n.modelChanged, {
            previousModel: modelLabel(previousModel),
            currentModel: modelLabel(currentModel),
          })
        : null;
    const toolNotifications = rowContext.toolStates.map((toolState) =>
      toolCallNotifications.get(toolState.requestId)
    );

    messageRows.push(
      <MessageRow
        key={messageKey}
        append={append}
        index={index}
        isStreaming={
          isStreamingMessage &&
          !isUser &&
          index === messages.length - 1 &&
          message.role === 'assistant'
        }
        isUser={isUser}
        message={message}
        modelChangeMessage={modelChangeMessage}
        onMessageUpdate={onMessageUpdate}
        rowContext={rowContext}
        sessionId={sessionId}
        submitElicitationResponse={submitElicitationResponse}
        toolNotifications={toolNotifications}
      />
    );
  });

  return <>{messageRows}</>;
}
