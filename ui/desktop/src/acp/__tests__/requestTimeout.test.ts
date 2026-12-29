import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ACP_REQUEST_TIMEOUT_MS, withAcpRequestTimeout } from '../requestTimeout';

describe('withAcpRequestTimeout', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('clears its timer when the request resolves', async () => {
    const request = Promise.resolve('ok');

    await expect(withAcpRequestTimeout(request, 'Loading')).resolves.toBe('ok');
    expect(vi.getTimerCount()).toBe(0);
  });

  it('rejects on timeout and consumes a late request rejection', async () => {
    let rejectRequest!: (reason: Error) => void;
    const request = new Promise<string>((_, reject) => {
      rejectRequest = reject;
    });
    const result = withAcpRequestTimeout(request, 'Loading');
    const assertion = expect(result).rejects.toThrow('Loading timed out');

    await vi.advanceTimersByTimeAsync(ACP_REQUEST_TIMEOUT_MS);
    await assertion;
    rejectRequest(new Error('late failure'));
    await Promise.resolve();
    expect(vi.getTimerCount()).toBe(0);
  });
});