import { describe, expect, it } from 'vitest';
import type { Message, MessageContent } from '../types/message';
import {
  buildChatSearchIndex,
  getChatSearchText,
  resolveChatMatch,
  searchChatIndex,
} from './chatSearch';

function message(id: string, content: MessageContent[], userVisible = true): Message {
  return {
    id,
    role: 'assistant',
    created: 1,
    content,
    metadata: { userVisible },
  } as Message;
}

function text(value: string): MessageContent {
  return { type: 'text', text: value } as MessageContent;
}

describe('chat search index', () => {
  it('extracts prose only and ignores hidden messages and tool output', () => {
    const hidden = message('hidden', [text('secret')], false);
    const toolResponse = message('tool', [
      {
        type: 'toolResponse',
        id: 'call-1',
        toolResult: { status: 'success', value: { content: [], isError: false } },
      } as MessageContent,
    ]);
    const assistant = message('assistant', [text('Needle in prose')]);

    expect(getChatSearchText(hidden)).toBe('');
    expect(getChatSearchText(toolResponse)).toBe('');
    expect(getChatSearchText(assistant)).toBe('Needle in prose');

    const index = buildChatSearchIndex([hidden, toolResponse, assistant]);
    const results = searchChatIndex(index, 'secret', false);
    expect(results.total).toBe(0);

    const matches = searchChatIndex(index, 'needle', false);
    expect(matches.total).toBe(1);
    expect(resolveChatMatch(matches, 0)).toEqual({ messageIndex: 2, localIndex: 0 });
  });

  it('includes system notification text', () => {
    const notification = message('notice', [
      {
        type: 'systemNotification',
        msg: 'Credits exhausted',
        notificationType: 'creditsExhausted',
      } as MessageContent,
    ]);

    expect(getChatSearchText(notification)).toBe('Credits exhausted');
  });

  it('counts matches per message and resolves ordinals across messages', () => {
    const first = message('first', [text('alpha ALPHA alpha')]);
    const second = message('second', [text('nothing here')]);
    const third = message('third', [text('Alpha and alpha')]);
    const index = buildChatSearchIndex([first, second, third]);

    const insensitive = searchChatIndex(index, 'alpha', false);
    expect(insensitive.total).toBe(5);
    expect(resolveChatMatch(insensitive, 0)).toEqual({ messageIndex: 0, localIndex: 0 });
    expect(resolveChatMatch(insensitive, 2)).toEqual({ messageIndex: 0, localIndex: 2 });
    expect(resolveChatMatch(insensitive, 3)).toEqual({ messageIndex: 2, localIndex: 0 });
    expect(resolveChatMatch(insensitive, 4)).toEqual({ messageIndex: 2, localIndex: 1 });
    expect(resolveChatMatch(insensitive, 5)).toBeNull();

    const sensitive = searchChatIndex(index, 'Alpha', true);
    expect(sensitive.total).toBe(1);
    expect(resolveChatMatch(sensitive, 0)).toEqual({ messageIndex: 2, localIndex: 0 });
  });
});
