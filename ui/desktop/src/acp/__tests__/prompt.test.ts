import { describe, expect, it, vi } from 'vitest';
import type { Message } from '../../types/message';
import { getAcpClient } from '../acpConnection';
import { acpCancelPrompt, messageToAcpPromptContent } from '../prompt';

vi.mock('../acpConnection', () => ({
  getAcpClient: vi.fn(),
}));

describe('messageToAcpPromptContent', () => {
  it('converts text and image content into ACP prompt blocks', () => {
    const message: Message = {
      id: 'message-1',
      role: 'user',
      created: 123,
      content: [
        { type: 'text', text: 'Describe this' },
        {
          type: 'image',
          data: 'abc123',
          mimeType: 'image/png',
          _meta: { source: 'acp' },
          annotations: { priority: 0.5 },
        },
      ],
      metadata: { userVisible: true, agentVisible: true },
    };

    expect(messageToAcpPromptContent(message)).toEqual([
      { type: 'text', text: 'Describe this' },
      {
        type: 'image',
        data: 'abc123',
        mimeType: 'image/png',
        _meta: { source: 'acp' },
        annotations: { priority: 0.5 },
      },
    ]);
  });

  it('omits empty text content and unsupported content blocks', () => {
    const message: Message = {
      id: 'message-1',
      role: 'user',
      created: 123,
      content: [
        { type: 'text', text: '   ' },
        {
          type: 'toolResponse',
          id: 'tool-1',
          toolResult: { status: 'success', value: [] },
        },
      ],
      metadata: { userVisible: true, agentVisible: true },
    } as Message;

    expect(messageToAcpPromptContent(message)).toEqual([]);
  });
});

describe('acpCancelPrompt', () => {
  it('sends active run id metadata when known and omits it otherwise', async () => {
    vi.resetAllMocks();
    const notify = vi.fn().mockResolvedValue(undefined);
    vi.mocked(getAcpClient).mockResolvedValue({ connection: { agent: { notify } } } as never);

    await acpCancelPrompt('session-1', 'run_1');
    await acpCancelPrompt('session-1');

    expect(notify.mock.calls[0][1]).toEqual({
      sessionId: 'session-1',
      _meta: { goose: { activeRunId: 'run_1' } },
    });
    expect(notify.mock.calls[1][1]).toEqual({ sessionId: 'session-1' });
  });
});
