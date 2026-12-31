import type { ContextReportResponse_unstable } from '@aaif/goose-acp-client';
import { getAcpClient } from './acpConnection';

export type ContextReport = ContextReportResponse_unstable;
export type ContextSegment = ContextReport['segments'][number];
export type ContextPart = NonNullable<ContextSegment['parts']>[number];
export type ContextCategory = ContextSegment['category'];

/** Token captured before a report request starts, so stale responses never win. */
export interface ContextReportRequest {
  generation: number;
  sessionGeneration: number;
  turnGeneration: number;
  sequence: number;
}

export interface ContextReportCacheMeta {
  isTurnRunning: boolean;
  totalTokens: number;
  /** Context-affecting settings (model, provider, working directory) at fetch time. */
  signature?: string;
  /** Request token from beginContextReportRequest; defaults to the current state. */
  request?: ContextReportRequest;
}

interface ContextReportCacheEntry {
  report: ContextReport;
  totalTokens: number;
  fetchedWhileIdle: boolean;
  signature: string;
  generation: number;
  sessionGeneration: number;
  turnGeneration: number;
  requestSequence: number;
}

export const CONTEXT_REPORT_CACHE_LIMIT = 50;

const reportCache = new Map<string, ContextReportCacheEntry>();
const prefetchesInFlight = new Set<string>();
const sessionGenerations = new Map<string, number>();
const turnGenerations = new Map<string, number>();
const cacheListeners = new Set<() => void>();
let configGeneration = 0;
let requestSequence = 0;
let cacheVersion = 0;

function sessionGenerationOf(sessionId: string): number {
  return sessionGenerations.get(sessionId) ?? 0;
}

function turnGenerationOf(sessionId: string): number {
  return turnGenerations.get(sessionId) ?? 0;
}

function bumpCacheVersion(): void {
  cacheVersion += 1;
  for (const listener of cacheListeners) {
    listener();
  }
}

/** Subscribe to cache invalidations so mounted consumers can re-run prefetch. */
export function subscribeContextReportCache(listener: () => void): () => void {
  cacheListeners.add(listener);
  return () => {
    cacheListeners.delete(listener);
  };
}

export function getContextReportCacheVersion(): number {
  return cacheVersion;
}

/** Session-relevant generation token; unrelated cache writes do not change it. */
export function getContextReportFreshnessToken(sessionId: string): string {
  return `${configGeneration}:${sessionGenerationOf(sessionId)}:${turnGenerationOf(sessionId)}`;
}

export function beginContextReportRequest(sessionId: string): ContextReportRequest {
  requestSequence += 1;
  return {
    generation: configGeneration,
    sessionGeneration: sessionGenerationOf(sessionId),
    turnGeneration: turnGenerationOf(sessionId),
    sequence: requestSequence,
  };
}

/**
 * Invalidate every cached report after a change that alters the model's prompt,
 * tools, or context window (for example enabling or removing an extension).
 */
export function invalidateContextReportsForConfigChange(): void {
  configGeneration += 1;
  bumpCacheVersion();
}

/**
 * Drop one session's cached report (session extension change, session deletion)
 * and any in-flight request started before this call.
 */
export function deleteCachedContextReport(sessionId: string): void {
  sessionGenerations.set(sessionId, sessionGenerationOf(sessionId) + 1);
  reportCache.delete(sessionId);
  bumpCacheVersion();
}

// A turn or transcript reload can stale an idle report even with an unchanged token total.
export function invalidateContextReportForTurnEnd(sessionId: string): void {
  turnGenerations.set(sessionId, turnGenerationOf(sessionId) + 1);
  reportCache.delete(sessionId);
  bumpCacheVersion();
}

function signatureOf(meta: ContextReportCacheMeta): string {
  return meta.signature ?? '';
}

export async function getContextReport(sessionId: string): Promise<ContextReport> {
  const client = await getAcpClient();
  return client.goose.contextReport_unstable({ sessionId });
}

export function readCachedContextReport(sessionId: string): ContextReport | null {
  const entry = reportCache.get(sessionId);
  if (!entry) {
    return null;
  }
  // Refresh recency so the Lru cap evicts the least recently used report.
  reportCache.delete(sessionId);
  reportCache.set(sessionId, entry);
  return entry.report;
}

/** Returns false when the report belongs to a superseded request and was not cached. */
export function cacheContextReport(
  sessionId: string,
  report: ContextReport,
  meta: ContextReportCacheMeta
): boolean {
  const request = meta.request ?? beginContextReportRequest(sessionId);
  if (
    request.generation !== configGeneration ||
    request.sessionGeneration !== sessionGenerationOf(sessionId) ||
    request.turnGeneration !== turnGenerationOf(sessionId)
  ) {
    return false;
  }
  const existing = reportCache.get(sessionId);
  if (existing && existing.requestSequence > request.sequence) {
    return false;
  }
  reportCache.set(sessionId, {
    report,
    totalTokens: meta.totalTokens,
    fetchedWhileIdle: !meta.isTurnRunning,
    signature: signatureOf(meta),
    generation: request.generation,
    sessionGeneration: request.sessionGeneration,
    turnGeneration: request.turnGeneration,
    requestSequence: request.sequence,
  });
  if (reportCache.size > CONTEXT_REPORT_CACHE_LIMIT) {
    const oldest = reportCache.keys().next().value;
    if (oldest !== undefined) {
      reportCache.delete(oldest);
    }
  }
  bumpCacheVersion();
  return true;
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
    entry.generation === configGeneration &&
    entry.sessionGeneration === sessionGenerationOf(sessionId) &&
    entry.turnGeneration === turnGenerationOf(sessionId)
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
  const request = beginContextReportRequest(sessionId);
  const key = `${sessionId}:${totalTokens}:${signature}:${request.generation}:${request.sessionGeneration}:${request.turnGeneration}`;
  if (prefetchesInFlight.has(key)) {
    return;
  }
  prefetchesInFlight.add(key);
  void getContextReport(sessionId)
    .then((report) => cacheContextReport(sessionId, report, { ...meta, request }))
    .catch(() => undefined)
    .finally(() => prefetchesInFlight.delete(key));
}

export function clearContextReportCache(): void {
  reportCache.clear();
  prefetchesInFlight.clear();
  sessionGenerations.clear();
  turnGenerations.clear();
  configGeneration = 0;
  requestSequence = 0;
  bumpCacheVersion();
}