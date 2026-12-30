import { beforeEach, describe, expect, it, vi } from 'vitest';
import { getAcpClient } from '../acpConnection';
import {
  cacheContextReport,
  clearContextReportCache,
  getContextReport,
  invalidateContextReportsForConfigChange,
  isContextReportFresh,
  prefetchContextReport,
  readCachedContextReport,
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
});