import { methods, type SessionInfo } from '@agentclientprotocol/sdk/unstable';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { getAcpClient } from '../acpConnection';
import {
  acpGetSessionListItem,
  acpListSessions,
  acpLoadSession,
  acpNewSession,
  parseLoadMeta,
  SESSION_LOAD_REPLAY_TAIL,
  sessionInfoToSession,
} from '../sessions';

vi.mock('../acpConnection', () => ({
  getAcpClient: vi.fn(),
}));

function sessionInfo(overrides: Partial<SessionInfo> = {}): SessionInfo {
  return {
    sessionId: 'session-1',
    cwd: '/tmp',
    title: 'Scheduled session',
    updatedAt: '2026-01-01T00:00:00Z',
    _meta: {
      createdAt: '2026-01-01T00:00:00Z',
      messageCount: 0,
      sessionType: 'scheduled',
    },
    ...overrides,
  } as unknown as SessionInfo;
}

function newSessionClient() {
  const client = {
    connection: {
      agent: {
        request: vi.fn().mockResolvedValue({ sessionId: 'session-1' }),
      },
    },
    goose: {
      sessionInfo_unstable: vi.fn().mockResolvedValue({ session: sessionInfo() }),
    },
  };
  vi.mocked(getAcpClient).mockResolvedValue(
    client as unknown as Awaited<ReturnType<typeof getAcpClient>>
  );
  return client;
}

describe('ACP sessions', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('preserves session type from ACP session info metadata', () => {
    const session = sessionInfoToSession(sessionInfo());

    expect(session.session_type).toBe('scheduled');
  });

  it('does not synthesize a title when ACP omits one', () => {
    const session = sessionInfoToSession(sessionInfo({ title: undefined }));

    expect(session.name).toBe('');
  });

  it('only requests acp session types when explicitly included', async () => {
    const client = {
      connection: {
        agent: {
          request: vi.fn().mockResolvedValue({ sessions: [] }),
        },
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    await acpListSessions();
    expect(client.connection.agent.request).toHaveBeenLastCalledWith(methods.agent.session.list, {
      _meta: { types: ['user', 'scheduled'] },
    });

    await acpListSessions(undefined, { includeAcp: true });
    expect(client.connection.agent.request).toHaveBeenLastCalledWith(methods.agent.session.list, {
      _meta: { types: ['user', 'scheduled', 'acp'] },
    });
  });

  it('returns session info refreshed after loading the ACP session', async () => {
    const loadedSessionInfo = sessionInfo({
      _meta: {
        createdAt: '2026-01-01T00:00:00Z',
        messageCount: 0,
        providerId: 'anthropic',
        modelId: 'claude-sonnet-4-5',
      },
    });
    const client = {
      connection: {
        agent: {
          request: vi.fn().mockResolvedValue({}),
        },
      },
      goose: {
        sessionInfo_unstable: vi
          .fn()
          .mockResolvedValueOnce({ session: sessionInfo() })
          .mockResolvedValueOnce({ session: loadedSessionInfo }),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const result = await acpLoadSession('session-1');

    expect(client.connection.agent.request).toHaveBeenCalledWith(methods.agent.session.load, {
      sessionId: 'session-1',
      cwd: '/tmp',
      mcpServers: [],
      _meta: { replayTail: SESSION_LOAD_REPLAY_TAIL },
    });
    expect(client.goose.sessionInfo_unstable).toHaveBeenCalledTimes(2);
    expect(result.sessionInfo).toBe(loadedSessionInfo);
    expect(sessionInfoToSession(result.sessionInfo).provider_name).toBe('anthropic');
    expect(sessionInfoToSession(result.sessionInfo).model_config?.model_name).toBe(
      'claude-sonnet-4-5'
    );
  });

  it('omits replayTail when full history is requested', async () => {
    const client = {
      connection: {
        agent: { request: vi.fn().mockResolvedValue({ _meta: { replaySkipped: 0 } }) },
      },
      goose: { sessionInfo_unstable: vi.fn().mockResolvedValue({ session: sessionInfo() }) },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const result = await acpLoadSession('session-1', { fullHistory: true });

    expect(client.connection.agent.request).toHaveBeenCalledWith(methods.agent.session.load, {
      sessionId: 'session-1',
      cwd: '/tmp',
      mcpServers: [],
    });
    expect(result.meta.replaySkipped).toBe(0);
  });

  it('serializes a full-history load behind an in-flight bounded load', async () => {
    let resolveBounded!: (value: unknown) => void;
    const boundedRequest = new Promise((resolve) => {
      resolveBounded = resolve;
    });
    const events: string[] = [];
    const client = newSessionClient();
    const request = client.connection.agent.request
      .mockImplementationOnce(() => {
        events.push('request-bounded');
        return boundedRequest;
      })
      .mockImplementationOnce(() => {
        events.push('request-full');
        return Promise.resolve({ _meta: { replaySkipped: 0 } });
      });

    const boundedLoad = acpLoadSession('session-1');
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(1));
    const onStart = vi.fn(() => events.push('start-full'));
    const fullLoad = acpLoadSession('session-1', { fullHistory: true, onStart });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(request).toHaveBeenCalledTimes(1);
    expect(onStart).not.toHaveBeenCalled();

    resolveBounded({ _meta: { replaySkipped: 2 } });
    await expect(boundedLoad).resolves.toMatchObject({
      meta: { replaySkipped: 2 },
      fullHistory: false,
    });
    await expect(fullLoad).resolves.toMatchObject({
      meta: { replaySkipped: 0 },
      fullHistory: true,
    });
    expect(request).toHaveBeenCalledTimes(2);
    expect(events).toEqual(['request-bounded', 'start-full', 'request-full']);
    expect(request.mock.calls[0][1]).toMatchObject({
      _meta: { replayTail: SESSION_LOAD_REPLAY_TAIL },
    });
    expect(request.mock.calls[1][1]).not.toHaveProperty('_meta');
  });

  it('reuses an in-flight full-history load for bounded requests', async () => {
    let resolveFull!: (value: unknown) => void;
    const fullRequest = new Promise((resolve) => {
      resolveFull = resolve;
    });
    const client = newSessionClient();
    const request = client.connection.agent.request.mockReturnValueOnce(fullRequest);

    const fullLoad = acpLoadSession('session-1', { fullHistory: true });
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(1));
    const boundedLoad = acpLoadSession('session-1');
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(request).toHaveBeenCalledTimes(1);

    resolveFull({ _meta: { replaySkipped: 0 } });
    await Promise.all([fullLoad, boundedLoad]);
    expect(request).toHaveBeenCalledTimes(1);
  });

  it('sends an explicitly empty extension set as an empty list', async () => {
    const client = newSessionClient();

    await acpNewSession('/tmp', []);

    expect(client.connection.agent.request).toHaveBeenCalledWith(methods.agent.session.new, {
      cwd: '/tmp',
      mcpServers: [],
      _meta: {
        client: 'goose-desktop',
        enabledExtensions: [],
      },
    });
  });

  it('omits the extension key when the caller names no set', async () => {
    const client = newSessionClient();

    await acpNewSession('/tmp', undefined);

    expect(client.connection.agent.request).toHaveBeenCalledWith(methods.agent.session.new, {
      cwd: '/tmp',
      mcpServers: [],
      _meta: { client: 'goose-desktop' },
    });
  });

  it('carries the recipe parameter scope id in new-session metadata', async () => {
    const createdSessionInfo = sessionInfo();
    const client = {
      connection: {
        agent: {
          request: vi.fn().mockResolvedValue({ sessionId: 'session-1' }),
        },
      },
      goose: {
        sessionInfo_unstable: vi.fn().mockResolvedValue({ session: createdSessionInfo }),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    await acpNewSession('/tmp', undefined, {
      recipeDeeplink: 'goose://recipe?url=example',
      recipeParameterScopeId: 'scope-1',
      scheduledJobId: 'daily-recipe',
    });

    expect(client.connection.agent.request).toHaveBeenCalledWith(methods.agent.session.new, {
      cwd: '/tmp',
      mcpServers: [],
      _meta: {
        client: 'goose-desktop',
        recipeDeeplink: 'goose://recipe?url=example',
        recipeParameterScopeId: 'scope-1',
        scheduledJobId: 'daily-recipe',
      },
    });
  });

  it('returns a list item from ACP session info', async () => {
    const client = {
      goose: {
        sessionInfo_unstable: vi.fn().mockResolvedValue({
          session: sessionInfo({
            title: 'Subagent session',
            _meta: {
              createdAt: '2026-01-01T00:00:00Z',
              lastMessageAt: '2026-01-01T00:01:00Z',
              messageCount: 3,
              sessionType: 'sub_agent',
              providerId: 'anthropic',
              modelId: 'claude-sonnet-4-5',
            },
          }),
        }),
      },
    };
    vi.mocked(getAcpClient).mockResolvedValue(
      client as unknown as Awaited<ReturnType<typeof getAcpClient>>
    );

    const item = await acpGetSessionListItem('session-1');

    expect(client.goose.sessionInfo_unstable).toHaveBeenCalledWith({ sessionId: 'session-1' });
    expect(item).toMatchObject({
      id: 'session-1',
      name: 'Subagent session',
      workingDir: '/tmp',
      messageCount: 3,
      lastMessageAt: '2026-01-01T00:01:00Z',
      providerId: 'anthropic',
      modelId: 'claude-sonnet-4-5',
    });
  });

  it('parses replaySkipped from normalized or legacy response meta', () => {
    expect(parseLoadMeta({ meta: { replaySkipped: 12 } } as never).replaySkipped).toBe(12);
    expect(
      parseLoadMeta({ _meta: { replaySkipped: 5 }, meta: { replaySkipped: 12 } } as never)
        .replaySkipped
    ).toBe(5);
  });
});
