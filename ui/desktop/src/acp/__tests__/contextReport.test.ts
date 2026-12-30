import { beforeEach, describe, expect, it, vi } from 'vitest';
import { getAcpClient } from '../acpConnection';
import {
  beginContextReportRequest,
  cacheContextReport,
  clearContextReportCache,
  CONTEXT_REPORT_CACHE_LIMIT,
  deleteCachedContextReport,
  getContextReport,
  getContextReportCacheVersion,
  invalidateContextReportsForConfigChange,
  isContextReportFresh,
  prefetchContextReport,
  readCachedContextReport,
  subscribeContextReportCache,
  type ContextReport,
} from '../contextReport';

vi.mock('../acpConnection', () => ({
  getAcpClient: vi.fn(),
}));

const contextReport = vi.fn();

const report: ContextReport = {
  model: { provider: 'anthropic', modelName: 'claude-opus-5', contextLimit: 200_000 },
  totalTokens: 1_500,
  segments: [],
  providerManagesContext: false,
  autoCompactionPending: false,
} as unknown as ContextReport;

describe('context report cache', () => {
  beforeEach(() => {
    contextReport.mockReset();
    vi.mocked(getAcpClient).mockResolvedValue({
      goose: { contextReport_unstable: contextReport },
    } as never);
    clearContextReportCache();
  });

  it('caches loaded reports and treats them fresh only for the same idle token total', async () => {
    contextReport.mockResolvedValue(report);

    cacheContextReport('session-1', await getContextReport('session-1'), {
      isTurnRunning: false,
      totalTokens: 1_500,
    });

    expect(contextReport).toHaveBeenCalledWith({ sessionId: 'session-1' });
    expect(readCachedContextReport('session-1')).toBe(report);
    expect(isContextReportFresh('session-1', { isTurnRunning: false, totalTokens: 1_500 })).toBe(
      true
    );
    expect(isContextReportFresh('session-1', { isTurnRunning: false, totalTokens: 1_501 })).toBe(
      false
    );
    expect(isContextReportFresh('session-1', { isTurnRunning: true, totalTokens: 1_500 })).toBe(
      false
    );
  });

  it('does not treat a report fetched during a turn as fresh once the turn ends', async () => {
    contextReport.mockResolvedValue(report);

    cacheContextReport('session-1', await getContextReport('session-1'), {
      isTurnRunning: true,
      totalTokens: 1_500,
    });

    expect(isContextReportFresh('session-1', { isTurnRunning: false, totalTokens: 1_500 })).toBe(
      false
    );
  });

  it('prefetches once per idle token total and skips when the cache is fresh', async () => {
    let resolveReport: (value: ContextReport) => void = () => {};
    contextReport.mockReturnValue(
      new Promise<ContextReport>((resolve) => {
        resolveReport = resolve;
      })
    );

    prefetchContextReport('session-1', 1_500);
    prefetchContextReport('session-1', 1_500);
    await vi.waitFor(() => expect(contextReport).toHaveBeenCalledTimes(1));

    resolveReport(report);
    await vi.waitFor(() => expect(readCachedContextReport('session-1')).toBe(report));

    prefetchContextReport('session-1', 1_500);
    expect(contextReport).toHaveBeenCalledTimes(1);
  });

  it('skips prefetch without a token total and ignores prefetch failures', async () => {
    prefetchContextReport('session-1', 0);
    expect(contextReport).not.toHaveBeenCalled();

    contextReport
      .mockRejectedValueOnce(new Error('backend busy'))
      .mockResolvedValueOnce(report);
    prefetchContextReport('session-1', 1_500);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(readCachedContextReport('session-1')).toBeNull();

    prefetchContextReport('session-1', 1_500);
    await vi.waitFor(() => expect(readCachedContextReport('session-1')).toBe(report));
  });

  it('treats a report as stale when the context signature changes', async () => {
    contextReport.mockResolvedValue(report);
    cacheContextReport('session-1', await getContextReport('session-1'), {
      isTurnRunning: false,
      totalTokens: 1_500,
      signature: 'model-a|provider-a|/repo',
    });

    expect(
      isContextReportFresh('session-1', {
        isTurnRunning: false,
        totalTokens: 1_500,
        signature: 'model-a|provider-a|/repo',
      })
    ).toBe(true);
    expect(
      isContextReportFresh('session-1', {
        isTurnRunning: false,
        totalTokens: 1_500,
        signature: 'model-b|provider-a|/repo',
      })
    ).toBe(false);
    expect(
      isContextReportFresh('session-1', {
        isTurnRunning: false,
        totalTokens: 1_500,
        signature: 'model-a|provider-a|/other-repo',
      })
    ).toBe(false);
  });

  it('treats every cached report as stale after an extension config change', async () => {
    contextReport.mockResolvedValue(report);
    cacheContextReport('session-1', await getContextReport('session-1'), {
      isTurnRunning: false,
      totalTokens: 1_500,
    });
    expect(isContextReportFresh('session-1', { isTurnRunning: false, totalTokens: 1_500 })).toBe(
      true
    );

    invalidateContextReportsForConfigChange();

    expect(isContextReportFresh('session-1', { isTurnRunning: false, totalTokens: 1_500 })).toBe(
      false
    );
  });

  it('drops an in-flight prefetch that resolves after an extension config change', async () => {
    let resolveReport: (value: ContextReport) => void = () => {};
    contextReport.mockReturnValue(
      new Promise<ContextReport>((resolve) => {
        resolveReport = resolve;
      })
    );

    prefetchContextReport('session-1', 1_500);
    await vi.waitFor(() => expect(contextReport).toHaveBeenCalledTimes(1));

    invalidateContextReportsForConfigChange();
    resolveReport(report);
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(readCachedContextReport('session-1')).toBeNull();
  });

  it('keeps a newer request cached when an earlier request resolves last', () => {
    const earlier = beginContextReportRequest('session-1');
    const later = beginContextReportRequest('session-1');
    const newerReport = { ...report, totalTokens: 2_000 } as ContextReport;

    expect(
      cacheContextReport('session-1', newerReport, {
        isTurnRunning: false,
        totalTokens: 2_000,
        request: later,
      })
    ).toBe(true);
    expect(
      cacheContextReport('session-1', report, {
        isTurnRunning: false,
        totalTokens: 1_500,
        request: earlier,
      })
    ).toBe(false);

    expect(readCachedContextReport('session-1')).toBe(newerReport);
    expect(isContextReportFresh('session-1', { isTurnRunning: false, totalTokens: 2_000 })).toBe(
      true
    );
  });

  it('drops a session cache and in-flight responses when the session cache is deleted', async () => {
    let resolveReport: (value: ContextReport) => void = () => {};
    contextReport.mockReturnValue(
      new Promise<ContextReport>((resolve) => {
        resolveReport = resolve;
      })
    );

    prefetchContextReport('session-1', 1_500);
    await vi.waitFor(() => expect(contextReport).toHaveBeenCalledTimes(1));
    deleteCachedContextReport('session-1');
    resolveReport(report);
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(readCachedContextReport('session-1')).toBeNull();
  });

  it('drops a response begun before the session cache was deleted and leaves other sessions alone', () => {
    const request = beginContextReportRequest('session-1');
    deleteCachedContextReport('session-1');
    cacheContextReport('session-1', report, {
      isTurnRunning: false,
      totalTokens: 1_500,
      request,
    });
    expect(readCachedContextReport('session-1')).toBeNull();

    cacheContextReport('session-2', report, {
      isTurnRunning: false,
      totalTokens: 1_500,
    });
    expect(readCachedContextReport('session-2')).toBe(report);
  });

  it('evicts the least recently read report once the cache is full', () => {
    for (let index = 0; index < CONTEXT_REPORT_CACHE_LIMIT; index += 1) {
      cacheContextReport(`session-${index}`, report, {
        isTurnRunning: false,
        totalTokens: 1_500,
      });
    }
    // Touch session-0 so session-1 becomes the least recently used entry.
    readCachedContextReport('session-0');
    cacheContextReport('session-extra', report, {
      isTurnRunning: false,
      totalTokens: 1_500,
    });

    expect(readCachedContextReport('session-0')).toBe(report);
    expect(readCachedContextReport('session-1')).toBeNull();
  });

  it('notifies cache-version subscribers on invalidations', () => {
    const listener = vi.fn();
    const unsubscribe = subscribeContextReportCache(listener);
    const initialVersion = getContextReportCacheVersion();

    invalidateContextReportsForConfigChange();
    expect(getContextReportCacheVersion()).toBe(initialVersion + 1);
    expect(listener).toHaveBeenCalledTimes(1);

    deleteCachedContextReport('session-1');
    expect(listener).toHaveBeenCalledTimes(2);

    unsubscribe();
    invalidateContextReportsForConfigChange();
    expect(listener).toHaveBeenCalledTimes(2);
  });
});