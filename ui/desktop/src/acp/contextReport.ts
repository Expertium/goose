import type { ContextReportResponse_unstable } from '@aaif/goose-acp-client';
import { getAcpClient } from './acpConnection';

export type ContextReport = ContextReportResponse_unstable;
export type ContextSegment = ContextReport['segments'][number];
export type ContextPart = NonNullable<ContextSegment['parts']>[number];
export type ContextCategory = ContextSegment['category'];

export interface ContextReportCacheMeta {
  isTurnRunning: boolean;
  totalTokens: number;
  /** Context-affecting settings (model, provider, working directory) at fetch time. */
  signature?: string;
}

interface ContextReportCacheEntry {
  report: ContextReport;
  totalTokens: number;
  fetchedWhileIdle: boolean;
  signature: string;
  generation: number;
}

const reportCache = new Map<string, ContextReportCacheEntry>();
const prefetchesInFlight = new Set<string>();
let configGeneration = 0;

/**
 * Invalidate every cached report after a change that alters the model's prompt,
 * tools, or context window (for example enabling or removing an extension).
 */
export function invalidateContextReportsForConfigChange(): void {
  configGeneration += 1;
}

// The report depends on settings that do not change the live token total on
// their own (switching model/provider changes limits and system prompt; moving
// the working directory changes workspace context).
function signatureOf(meta: ContextReportCacheMeta): string {
  return meta.signature ?? '';
}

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
    signature: signatureOf(meta),
    generation: configGeneration,
  });
}

export function isContextReportFresh(sessionId: string, meta: ContextReportCacheMeta): boolean {
  const entry = reportCache.get(sessionId);
  if (!entry) {
    return false;
  }
  return (
    !meta.isTurnRunning &&
    entry.fetchedWhileIdle &&
    entry.totalTokens === meta.totalTokens &&
    entry.signature === signatureOf(meta) &&
    entry.generation === configGeneration
  );
}

export function prefetchContextReport(
  sessionId: string,
  totalTokens: number,
  signature = ''
): void {
  const meta: ContextReportCacheMeta = { isTurnRunning: false, totalTokens, signature };
  if (!totalTokens || isContextReportFresh(sessionId, meta)) {
    return;
  }
  const key = `${sessionId}:${totalTokens}:${signature}:${configGeneration}`;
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