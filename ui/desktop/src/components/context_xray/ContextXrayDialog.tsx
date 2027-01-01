import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { RefreshCw, ScrollText } from 'lucide-react';
import { defineMessages, useIntl } from '../../i18n';
import { cn } from '../../utils';
import {
  beginContextReportRequest,
  cacheContextReport,
  getContextReport,
  getContextReportCacheVersion,
  getContextReportFreshnessToken,
  invalidateContextReportForTurnEnd,
  isContextReportFresh,
  readCachedContextReport,
  subscribeContextReportCache,
  type ContextReport,
} from '../../acp/contextReport';
import { formatPercent, formatTokenCount } from '../../utils/usageFormatting';
import { Button } from '../ui/button';
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from '../ui/dialog';
import { Skeleton } from '../ui/skeleton';
import { BreakdownList } from './BreakdownList';
import { CapacityMeter } from './CapacityMeter';

const i18n = defineMessages({
  title: {
    id: 'contextXray.title',
    defaultMessage: 'Context window',
  },
  modelSummary: {
    id: 'contextXray.modelSummary',
    defaultMessage: '{model} · {limit} token context window',
  },
  usage: {
    id: 'contextXray.usage',
    defaultMessage: 'of {limit} tokens · {percent} of the context window',
  },
  refresh: {
    id: 'contextXray.refresh',
    defaultMessage: 'Refresh',
  },
  loadError: {
    id: 'contextXray.loadError',
    defaultMessage: 'Could not load the context report.',
  },
  retry: {
    id: 'contextXray.retry',
    defaultMessage: 'Retry',
  },
  tokenizerNote: {
    id: 'contextXray.tokenizerNote',
    defaultMessage:
      'Token counts are estimated with the DeepSeek V4.1 tokenizer and scaled to the provider-reported total when available.',
  },
  compactNow: {
    id: 'contextXray.compactNow',
    defaultMessage: 'Compact now',
  },
  providerManagesContext: {
    id: 'contextXray.providerManagesContext',
    defaultMessage:
      '{provider} keeps its own conversation history and only receives the latest prompt from goose, so there is no request to break down.',
  },
  autoCompactionPending: {
    id: 'contextXray.autoCompactionPending',
    defaultMessage:
      'Past the auto-compaction threshold: the conversation is compacted before the next request is sent.',
  },
});

function ReportSkeleton() {
  return (
    <div className="flex flex-col gap-6" data-testid="context-report-loading">
      <div className="flex flex-col gap-2">
        <Skeleton className="h-9 w-24" />
        <Skeleton className="h-4 w-56" />
      </div>
      <Skeleton className="h-3 w-full rounded-full" />
      <div className="flex flex-col gap-2">
        {Array.from({ length: 6 }, (_, index) => (
          <Skeleton key={index} className="h-6 w-full" />
        ))}
      </div>
    </div>
  );
}

function buildFetchKey(
  sessionId: string,
  totalTokens: number,
  contextSignature: string,
  isTurnRunning: boolean
): string {
  const token = getContextReportFreshnessToken(sessionId);
  return [sessionId, totalTokens, contextSignature, isTurnRunning ? '1' : '0', token].join('|');
}

interface ContextXrayDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  sessionId: string;
  /** Live session total; refetched when it changes while idle or a turn finishes. */
  totalTokens: number;
  /** While a turn is running, token updates must not restart the report fetch. */
  isTurnRunning: boolean;
  /** Context-affecting settings (model, provider, working directory) at open time. */
  contextSignature?: string;
  onCompact: () => void;
  compactDisabled: boolean;
}

export function ContextXrayDialog({
  open,
  onOpenChange,
  sessionId,
  totalTokens,
  isTurnRunning,
  contextSignature = '',
  onCompact,
  compactDisabled,
}: ContextXrayDialogProps) {
  const intl = useIntl();
  const [report, setReport] = useState<ContextReport | null>(() => readCachedContextReport(sessionId));
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState(false);
  const requestIdRef = useRef(0);
  const wasOpenRef = useRef(false);
  const latestPropsRef = useRef({ open, isTurnRunning, totalTokens, contextSignature });
  const fetchReportRef = useRef<(retryAfterStale?: boolean) => Promise<void>>(async () => {});
  const fetchAttemptRef = useRef<{ key: string; status: 'in-flight' | 'done' | 'failed' } | null>(
    null
  );
  const cacheVersion = useSyncExternalStore(
    subscribeContextReportCache,
    getContextReportCacheVersion,
    getContextReportCacheVersion
  );

  const fetchReport = useCallback(
    async (retryAfterStale = false) => {
      const requestId = ++requestIdRef.current;
      const request = beginContextReportRequest(sessionId);
      const key = buildFetchKey(sessionId, totalTokens, contextSignature, isTurnRunning);
      fetchAttemptRef.current = { key, status: 'in-flight' };
      setLoading(true);
      setError(false);
      try {
        const result = await getContextReport(sessionId);
        if (requestId !== requestIdRef.current) return;
        const cached = cacheContextReport(sessionId, result, {
          isTurnRunning,
          totalTokens,
          signature: contextSignature,
          request,
        });
        if (!cached) {
          // The config, session or turn changed while this request was in flight; discard
          // the superseded report and retry once so the dialog never shows stale data.
          if (!latestPropsRef.current.open) return;
          if (!retryAfterStale) {
            void fetchReportRef.current(true);
            return;
          }
          fetchAttemptRef.current = { key, status: 'failed' };
          const fallback = readCachedContextReport(sessionId);
          if (fallback) {
            setReport(fallback);
            setError(false);
          } else {
            setError(true);
          }
          return;
        }
        fetchAttemptRef.current = { key, status: 'done' };
        setReport(result);
        setError(false);
      } catch (err) {
        if (requestId !== requestIdRef.current) return;
        fetchAttemptRef.current = { key, status: 'failed' };
        console.error('Failed to load context report:', err);
        setError(true);
      } finally {
        if (requestId === requestIdRef.current) setLoading(false);
      }
    },
    [contextSignature, isTurnRunning, sessionId, totalTokens]
  );
  fetchReportRef.current = fetchReport;
  latestPropsRef.current = { open, isTurnRunning, totalTokens, contextSignature };

  const lastFetchRef = useRef<{
    isTurnRunning: boolean;
    totalTokens: number;
    signature: string;
  } | null>(null);
  const previousTurnRef = useRef({ sessionId, running: isTurnRunning });
  useEffect(() => {
    requestIdRef.current += 1;
    lastFetchRef.current = null;
    setReport(readCachedContextReport(sessionId));
    setError(false);
    setLoading(false);
  }, [sessionId]);

  useEffect(() => {
    const previousTurn = previousTurnRef.current;
    previousTurnRef.current = { sessionId, running: isTurnRunning };
    if (previousTurn.sessionId === sessionId && previousTurn.running && !isTurnRunning) {
      // Retire the report even when the dialog is closed: a finished turn changes
      // the transcript without necessarily changing the token total. The cache
      // version bump re-runs this effect, which then decides whether to fetch.
      invalidateContextReportForTurnEnd(sessionId);
      wasOpenRef.current = open;
      return;
    }
    const justOpened = open && !wasOpenRef.current;
    wasOpenRef.current = open;
    if (!open) {
      return;
    }
    const cachedReport = readCachedContextReport(sessionId);
    if (cachedReport) {
      setReport(cachedReport);
    }
    if (justOpened) {
      setError(false);
    }
    const last = lastFetchRef.current;
    const cachedFresh = isContextReportFresh(sessionId, {
      isTurnRunning,
      totalTokens,
      signature: contextSignature,
    });
    const turnJustFinished = Boolean(last?.isTurnRunning) && !isTurnRunning;
    const shouldFetch =
      turnJustFinished || (justOpened && !cachedFresh) || (!cachedFresh && (!last || !isTurnRunning));
    lastFetchRef.current = { isTurnRunning, totalTokens, signature: contextSignature };
    if (!shouldFetch) return;
    const fetchKey = buildFetchKey(sessionId, totalTokens, contextSignature, isTurnRunning);
    const attempt = fetchAttemptRef.current;
    const alreadyAttempted =
      attempt?.key === fetchKey && (attempt.status === 'in-flight' || attempt.status === 'failed');
    if (!justOpened && !turnJustFinished && alreadyAttempted) return;
    void fetchReport();
  }, [cacheVersion, contextSignature, open, isTurnRunning, totalTokens, sessionId, fetchReport]);

  const handleCompact = () => {
    onCompact();
    onOpenChange(false);
  };

  const contextLimit = report?.model.contextLimit ?? 0;

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="flex max-h-[85vh] flex-col sm:max-w-xl">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            {intl.formatMessage(i18n.title)}
            <Button
              type="button"
              variant="ghost"
              size="xs"
              shape="round"
              onClick={() => void fetchReport()}
              disabled={loading}
              aria-label={intl.formatMessage(i18n.refresh)}
              className="text-text-secondary hover:text-text-primary"
            >
              <RefreshCw className={cn('size-3.5', loading && 'animate-spin')} />
            </Button>
          </DialogTitle>
          <DialogDescription>
            {report
              ? intl.formatMessage(i18n.modelSummary, {
                  model: report.model.modelName,
                  limit: formatTokenCount(contextLimit),
                })
              : ' '}
          </DialogDescription>
        </DialogHeader>
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="flex flex-col gap-6">
            {error && (
              <div className="flex items-center gap-3">
                <p className="text-sm text-text-secondary">{intl.formatMessage(i18n.loadError)}</p>
                <Button
                  type="button"
                  variant="secondary"
                  size="sm"
                  onClick={() => void fetchReport()}
                >
                  {intl.formatMessage(i18n.retry)}
                </Button>
              </div>
            )}
            {report?.providerManagesContext ? (
              <p className="text-sm text-text-secondary">
                {intl.formatMessage(i18n.providerManagesContext, {
                  provider: report.model.provider ?? report.model.modelName,
                })}
              </p>
            ) : report ? (
              <>
                <div>
                  <div className="text-3xl font-semibold text-text-primary">
                    {formatTokenCount(report.totalTokens)}
                  </div>
                  <div className="mt-1 text-sm text-text-secondary">
                    {intl.formatMessage(i18n.usage, {
                      limit: formatTokenCount(contextLimit),
                      percent: formatPercent(report.totalTokens, contextLimit),
                    })}
                  </div>
                </div>
                {report.autoCompactionPending && (
                  <p className="text-sm text-orange-500">
                    {intl.formatMessage(i18n.autoCompactionPending)}
                  </p>
                )}
                <CapacityMeter report={report} />
                <BreakdownList report={report} />
                <p className="text-xs text-text-tertiary">
                  {intl.formatMessage(i18n.tokenizerNote)}
                </p>
              </>
            ) : (
              !error && <ReportSkeleton />
            )}
            <div className="flex justify-end">
              <Button
                type="button"
                variant="secondary"
                size="sm"
                shape="pill"
                onClick={handleCompact}
                disabled={compactDisabled}
              >
                <ScrollText className="size-3.5" />
                {intl.formatMessage(i18n.compactNow)}
              </Button>
            </div>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
