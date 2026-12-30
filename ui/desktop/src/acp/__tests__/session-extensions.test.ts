import { beforeEach, describe, expect, it, vi } from 'vitest';
import { getAcpClient } from '../acpConnection';
import {
  cacheContextReport,
  clearContextReportCache,
  readCachedContextReport,
} from '../contextReport';
import { ACP_REQUEST_TIMEOUT_MS } from '../requestTimeout';
import {
  addSessionExtension,
  getSessionExtensions,
  removeSessionExtension,
} from '../session-extensions';
import type { ExtensionConfig } from '../../types/extensions';

vi.mock('../acpConnection', () => ({
  getAcpClient: vi.fn(),
}));

const extension = (name: string, extensionKey: string) => ({
  extension: {
    type: 'builtin' as const,
    name,
  },
  extensionKey,
});

describe('ACP session extensions', () => {
  const list = vi.fn();
  const remove = vi.fn();
  const add = vi.fn();

  beforeEach(() => {
    vi.clearAllMocks();
    clearContextReportCache();
    vi.mocked(getAcpClient).mockResolvedValue({
      goose: {
        sessionExtensionsList_unstable: list,
        sessionExtensionsRemove_unstable: remove,
        sessionExtensionsAdd_unstable: add,
      },
    } as unknown as Awaited<ReturnType<typeof getAcpClient>>);
  });

  it('preserves the backend identity on mapped session entries', async () => {
    list.mockResolvedValue({ extensions: [extension('i\u0307', 'i_')] });

    await expect(getSessionExtensions('session')).resolves.toEqual([
      expect.objectContaining({ name: 'i\u0307', extensionKey: 'i_' }),
    ]);
  });

  it('rejects duplicate authoritative identities', async () => {
    list.mockResolvedValue({
      extensions: [extension('first', 'duplicate'), extension('second', 'duplicate')],
    });

    await expect(getSessionExtensions('session')).rejects.toThrow(
      "Duplicate session extension key 'duplicate'"
    );
  });

  it('times out when the extensions list request never resolves', async () => {
    vi.useFakeTimers();
    try {
      list.mockReturnValue(new Promise(() => {}));
      const result = getSessionExtensions('session');
      const assertion = expect(result).rejects.toThrow('Listing session extensions timed out');
      await vi.advanceTimersByTimeAsync(ACP_REQUEST_TIMEOUT_MS);
      await assertion;
    } finally {
      vi.useRealTimers();
    }
  });

  it('times out when ACP client acquisition never resolves', async () => {
    vi.useFakeTimers();
    try {
      vi.mocked(getAcpClient).mockReturnValueOnce(new Promise(() => {}));
      const result = getSessionExtensions('session');
      const assertion = expect(result).rejects.toThrow('Listing session extensions timed out');
      await vi.advanceTimersByTimeAsync(ACP_REQUEST_TIMEOUT_MS);
      await assertion;
    } finally {
      vi.useRealTimers();
    }
  });

  it('removes by the backend identity', async () => {
    await removeSessionExtension('session', 'i_');

    expect(remove).toHaveBeenCalledWith({ sessionId: 'session', extensionKey: 'i_' });
  });

  it('invalidates the cached context report for the session after removing an extension', async () => {
    cacheContextReport('session', { totalTokens: 10 } as never, {
      isTurnRunning: false,
      totalTokens: 10,
    });

    await removeSessionExtension('session', 'i_');

    expect(readCachedContextReport('session')).toBeNull();
  });

  it('invalidates the cached context report for the session after adding an extension', async () => {
    const config = { type: 'builtin', name: 'developer', enabled: true } as ExtensionConfig;
    cacheContextReport('session', { totalTokens: 10 } as never, {
      isTurnRunning: false,
      totalTokens: 10,
    });

    await addSessionExtension('session', config);

    expect(add).toHaveBeenCalledWith({ sessionId: 'session', extension: expect.anything() });
    expect(readCachedContextReport('session')).toBeNull();
  });
});
