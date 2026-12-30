import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { IntlTestWrapper } from '../i18n/test-utils';
import type { Message } from '../types/message';
import { formatMessageTimestamp } from '../utils/timeUtils';
import UserMessage from './UserMessage';

const message: Message = {
  content: [{ type: 'text', text: 'Find all callers of load_session' }],
  created: Date.now(),
  id: 'msg-1',
  metadata: { agentVisible: true, userVisible: true },
  role: 'user',
};

describe('UserMessage', () => {
  it('offers editing when the message can be updated', () => {
    render(<UserMessage message={message} onMessageUpdate={vi.fn()} />, {
      wrapper: IntlTestWrapper,
    });

    expect(screen.getByRole('button', { name: /Edit message/ })).toBeInTheDocument();
  });

  it('keeps the edited draft when updating the message is refused', async () => {
    const onMessageUpdate = vi.fn().mockResolvedValue(false);
    render(<UserMessage message={message} onMessageUpdate={onMessageUpdate} />, {
      wrapper: IntlTestWrapper,
    });

    fireEvent.click(screen.getByRole('button', { name: /Edit message:/ }));
    const textarea = screen.getByLabelText('Edit message content');
    fireEvent.change(textarea, { target: { value: 'Updated prompt' } });
    fireEvent.click(screen.getByRole('button', { name: 'Edit message in place' }));

    await waitFor(() => expect(onMessageUpdate).toHaveBeenCalledTimes(1));
    expect(await screen.findByLabelText('Edit message content')).toHaveValue('Updated prompt');
    expect(screen.getByText(/your edit is kept as a draft/i)).toBeInTheDocument();
  });

  it('hides editing when the message cannot be updated', () => {
    render(<UserMessage message={message} />, { wrapper: IntlTestWrapper });

    expect(screen.queryByRole('button', { name: /Edit message/ })).not.toBeInTheDocument();
  });

  it('shows messages received from another chat without editing', () => {
    const received: Message = {
      ...message,
      metadata: {
        agentMessage: {
          fromSessionId: 'session-a',
          fromTitle: 'Alpha chat',
          body: 'Please review this.',
        },
        agentVisible: true,
        userVisible: true,
      },
    };
    render(<UserMessage message={received} onMessageUpdate={vi.fn()} />, {
      wrapper: IntlTestWrapper,
    });

    expect(screen.getByText("Received a message from 'Alpha chat'")).toBeInTheDocument();
    expect(screen.getByText('Please review this.')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Edit message/ })).not.toBeInTheDocument();
  });

  it('moves the timestamp out of the way when the copy action appears on hover', () => {
    const received: Message = {
      ...message,
      metadata: {
        agentMessage: {
          fromSessionId: 'session-a',
          fromTitle: 'Alpha chat',
          body: 'Please review this.',
        },
        agentVisible: true,
        userVisible: true,
      },
    };
    render(<UserMessage message={received} />, { wrapper: IntlTestWrapper });

    const timestamp = screen.getByText(formatMessageTimestamp(received.created));
    expect(timestamp).toHaveClass('group-hover:opacity-0');
    expect(timestamp).toHaveClass('group-hover:-translate-y-4');
  });
});
