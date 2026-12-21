import { describe, expect, it } from 'vitest';
import type { Message, MessageContent } from '../types/message';
import {
  buildChatSearchIndex,
  getChatSearchText,
  resolveChatMatch,
  searchChatIndex,
} from './chatSearch';

function message(id: string, content: MessageContent[], userVisible = true): Message {
  return { id, role: 'assistant', created: 1, content, metadata: { userVisible } } as Message;
}

const text = (value: string) => ({ type: 'text', text: value }) as MessageContent;

const notification = (msg: string, notificationType: 'creditsExhausted' | 'progressMessage') =>
  message('notice', [{ type: 'systemNotification', msg, notificationType } as MessageContent]);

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
    expect(searchChatIndex(index, 'secret', false).total).toBe(0);
    const matches = searchChatIndex(index, 'needle', false);
    expect(matches.total).toBe(1);
    expect(resolveChatMatch(matches, 0)).toEqual({ messageIndex: 2, localIndex: 0 });
  });

  it('normalizes rendered markdown syntax to visible text', () => {
    const doc = message('doc', [
      text(
        '**alpha** beta\n\n# gamma\n\n- delta\n\n> zeta\n\n| eta | theta |\n| --- | --- |\n| iota | kappa |\n\n$$lambda$$ mu and `**keep**`'
      ),
    ]);
    const normalized = buildChatSearchIndex([doc]).texts[0];
    expect(normalized).toBe(
      'alpha beta\ngamma\n\ndelta\n\n\nzeta\n\netathetaiotakappa\n mu and **keep**'
    );
    expect(normalized).not.toContain('lambda');

    const extra = message('extra', [
      text(
        '\\*not italic\\* &amp; [ref][id]\n\n[id]: https://hidden.example\n\n```\nline1\nline2\n```'
      ),
    ]);
    expect(getChatSearchText(extra)).toBe('*not italic* & ref\nline1\nline2');
  });

  it('includes rendered system notification text only', () => {
    expect(getChatSearchText(notification('Credits exhausted', 'creditsExhausted'))).toBe(
      'Credits exhausted'
    );
    expect(getChatSearchText(notification('Not rendered', 'progressMessage'))).toBe('');
  });

  it('matches rendered text for fallback and agent messages', () => {
    const link = message('link', [text('See [the guide](https://hidden.example) and `code`')]);
    expect(getChatSearchText(link)).toBe('See the guide and code');

    const fallback = message('fallback', [text('old partial text')]);
    fallback.metadata.outputTokenLimitReached = true;
    fallback.metadata.fallbackContent = true;
    expect(getChatSearchText(fallback)).toBe('');

    const agent = message('agent', [text('raw message')]);
    agent.metadata.agentMessage = { fromSessionId: 's', fromTitle: 'Agent', body: 'received body' };
    expect(getChatSearchText(agent)).toBe('received body');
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
    expect(resolveChatMatch(sensitive, 0)).toEqual({ messageIndex: 2, localIndex: 0 });
  });
});
