import type { ContextReportResponse_unstable } from '@aaif/goose-acp-client';
import { getAcpClient } from './acpConnection';

export type ContextReport = ContextReportResponse_unstable;
export type ContextSegment = ContextReport['segments'][number];
export type ContextPart = NonNullable<ContextSegment['parts']>[number];
export type ContextCategory = ContextSegment['category'];

export interface ContextReportCacheMeta {
  isTurnRunning: boolean;
  totalTokens: number;
}

interface ContextReportCacheEntry {
  report: ContextReport;
  totalTokens: number;
  fetchedWhileIdle: boolean;
}

const reportCache = new Map<string, ContextReportCacheEntry>();
const prefetchesInFlight = new Set<string>();

export async function getContextReport(sessionId: string): Promise<ContextReport> {
  const client = await getAcpClient();
  return client.goose.contextReport_unstable({ sessionId });
}

export function readCachedContextReport(sessionId: string): ContextReport | null {
  return reportCache.get(sessionId)?.report ?? null;
}

export function cacheContextReport(
  sessionId: string,
  report: ContextReport,
  meta: ContextReportCacheMeta
): void {
  reportCache.set(sessionId, {
    report,
    totalTokens: meta.totalTokens,
    fetchedWhileIdle: !meta.isTurnRunning,
  });
}

export function isContextReportFresh(sessionId: string, meta: ContextReportCacheMeta): boolean {
  const entry = reportCache.get(sessionId);
  if (!entry) {
    return false;
  }
  return !meta.isTurnRunning && entry.fetchedWhileIdle && entry.totalTokens === meta.totalTokens;
}

export function prefetchContextReport(sessionId: string, totalTokens: number): void {
  const meta: ContextReportCacheMeta = { isTurnRunning: false, totalTokens };
  if (!totalTokens || isContextReportFresh(sessionId, meta)) {
    return;
  }
  const key = `${sessionId}:${totalTokens}`;
  if (prefetchesInFlight.has(key)) {
    return;
  }
  prefetchesInFlight.add(key);
  void getContextReport(sessionId)
    .then((report) => cacheContextReport(sessionId, report, meta))
    .catch(() => undefined)
    .finally(() => prefetchesInFlight.delete(key));
}

export function clearContextReportCache(): void {
  reportCache.clear();
  prefetchesInFlight.clear();
}