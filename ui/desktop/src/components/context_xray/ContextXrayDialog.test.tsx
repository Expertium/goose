import { render, screen, waitFor, fireEvent, act } from '@testing-library/react';
import type { ComponentProps } from 'react';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { IntlTestWrapper } from '../../i18n/test-utils';
import { ContextXrayDialog } from './ContextXrayDialog';
import {
  cacheContextReport,
  clearContextReportCache,
  invalidateContextReportForTurnEnd,
  invalidateContextReportsForConfigChange,
  readCachedContextReport,
  type ContextReport,
} from '../../acp/contextReport';
import { ChatState, isTurnRunning } from '../../types/chatState';

const defaultSignature = 'model-a|provider-a|/repo';
const loadError = 'Could not load the context report.';
const getContextReport = vi.fn();
const { cacheContextReportMock } = vi.hoisted(() => ({ cacheContextReportMock: vi.fn() }));

vi.mock('../../acp/contextReport', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../acp/contextReport')>();
  cacheContextReportMock.mockImplementation(actual.cacheContextReport);
  return {
    ...actual,
    getContextReport: (...args: unknown[]) => getContextReport(...args),
    cacheContextReport: (...args: Parameters<typeof actual.cacheContextReport>) =>
      cacheContextReportMock(...args),
  };
});

const report: ContextReport = {
  model: { provider: 'anthropic', modelName: 'claude-opus-5', contextLimit: 200_000 },
  totalTokens: 1_800,
  segments: [
    {
      category: 'system_prompt',
      label: 'Base system prompt',
      source: 'prompts/system.md',
      tokenCount: 1_000,
      contentPreview: 'You are goose',
      parts: [],
    },
    {
      category: 'tool_definitions',
      label: 'developer',
      source: null,
      tokenCount: 500,
      contentPreview: null,
      parts: [{ label: 'developer__shell', source: null, tokenCount: 500, contentPreview: null }],
    },
    {
      category: 'messages',
      label: 'User messages',
      source: null,
      tokenCount: 300,
      contentPreview: null,
      parts: [{ label: '#1', source: null, tokenCount: 300, contentPreview: 'hello' }],
    },
  ],
  providerManagesContext: false,
  autoCompactionPending: false,
};

const updatedReport: ContextReport = { ...report, totalTokens: 2_000 };
type DialogProps = ComponentProps<typeof ContextXrayDialog>;

function renderDialog(overrides: Partial<DialogProps> = {}) {
  const props: DialogProps = {
    open: true,
    onOpenChange: vi.fn(),
    sessionId: 'session-1',
    totalTokens: 1_750,
    isTurnRunning: false,
    onCompact: vi.fn(),
    compactDisabled: false,
    contextSignature: defaultSignature,
    ...overrides,
  };
  const view = render(
    <IntlTestWrapper>
      <ContextXrayDialog {...props} />
    </IntlTestWrapper>
  );
  const rerender = (next: Partial<DialogProps>) =>
    view.rerender(
      <IntlTestWrapper>
        <ContextXrayDialog {...props} {...next} />
      </IntlTestWrapper>
    );
  return { props, rerender, unmount: view.unmount };
}

function deferred() {
  let resolve!: (value: ContextReport) => void;
  const promise = new Promise<ContextReport>((r) => (resolve = r));
  return { promise, resolve };
}

describe('ContextXrayDialog', () => {
  beforeEach(() => {
    getContextReport.mockReset();
    clearContextReportCache();
  });

  it('renders the report and compacts from it', async () => {
    getContextReport.mockResolvedValue(report);
    const { props } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledWith('session-1');
    expect(screen.getByText('claude-opus-5 · 200k token context window')).toBeInTheDocument();
    expect(screen.getByText('System prompt')).toBeInTheDocument();
    expect(screen.getByText('Tool definitions')).toBeInTheDocument();
    expect(screen.getByText('Conversation')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Compact now' }));
    expect(props.onCompact).toHaveBeenCalledTimes(1);
    expect(props.onOpenChange).toHaveBeenCalledWith(false);
  });

  it('keeps the cached report visible when a refresh fails and recovers on retry', async () => {
    getContextReport
      .mockResolvedValueOnce(report)
      .mockRejectedValueOnce(new Error('boom'))
      .mockResolvedValueOnce(report);
    renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
    await waitFor(() => expect(screen.getByText(loadError)).toBeInTheDocument());
    expect(screen.getByText('1.8k')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(screen.queryByText(loadError)).not.toBeInTheDocument());
    expect(screen.getByText('1.8k')).toBeInTheDocument();
  });

  it('reopens instantly from the cached report without refetching', async () => {
    getContextReport.mockResolvedValue(report);
    const { unmount } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    unmount();
    renderDialog();
    expect(screen.getByText('1.8k')).toBeInTheDocument();
    expect(getContextReport).toHaveBeenCalledTimes(1);
  });

  it('shows the cached report while a changed token total refreshes in the background', async () => {
    getContextReport.mockResolvedValueOnce(report).mockResolvedValueOnce(updatedReport);
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ totalTokens: 1_900 });
    expect(screen.getByText('1.8k')).toBeInTheDocument();
    expect(getContextReport).toHaveBeenCalledTimes(2);
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
  });

  it('drops the previous report when the session changes', async () => {
    getContextReport.mockResolvedValueOnce(report).mockReturnValueOnce(new Promise(() => {}));
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ sessionId: 'session-2' });
    expect(getContextReport).toHaveBeenLastCalledWith('session-2');
    expect(screen.queryByText('1.8k')).not.toBeInTheDocument();
    expect(screen.getByTestId('context-report-loading')).toBeInTheDocument();
  });

  it('does not restart the fetch on token updates while a turn is running', async () => {
    getContextReport.mockResolvedValueOnce(report).mockReturnValueOnce(new Promise(() => {}));
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ totalTokens: 1_760, isTurnRunning: true });
    rerender({ totalTokens: 1_770, isTurnRunning: true });
    expect(getContextReport).toHaveBeenCalledTimes(1);
    rerender({ totalTokens: 1_800, isTurnRunning: false });
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it('shows a report cached while the dialog was closed when it opens', () => {
    const { rerender } = renderDialog({ open: false });
    cacheContextReport('session-1', report, {
      isTurnRunning: false,
      totalTokens: 1_750,
      signature: defaultSignature,
    });
    rerender({ open: true });
    expect(screen.getByText('1.8k')).toBeInTheDocument();
    expect(getContextReport).not.toHaveBeenCalled();
  });

  it('refreshes the cached report when the context signature changes', async () => {
    getContextReport.mockResolvedValueOnce(report).mockResolvedValueOnce(updatedReport);
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ contextSignature: 'model-b|provider-a|/repo' });
    expect(screen.getByText('1.8k')).toBeInTheDocument();
    expect(getContextReport).toHaveBeenCalledTimes(2);
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
  });

  it('refreshes the cached report after an extension config change', async () => {
    getContextReport.mockResolvedValueOnce(report).mockResolvedValueOnce(updatedReport);
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ open: false });
    invalidateContextReportsForConfigChange();
    rerender({ open: true });
    expect(screen.getByText('1.8k')).toBeInTheDocument();
    expect(getContextReport).toHaveBeenCalledTimes(2);
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
  });

  it('refetches when the report cache is invalidated while the dialog is open', async () => {
    getContextReport.mockResolvedValueOnce(report).mockResolvedValueOnce(updatedReport);
    renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    act(() => invalidateContextReportsForConfigChange());
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it('discards a report from before a config change and refetches', async () => {
    const stale = deferred();
    getContextReport.mockReturnValueOnce(stale.promise).mockResolvedValueOnce(updatedReport);
    renderDialog();
    expect(getContextReport).toHaveBeenCalledTimes(1);
    invalidateContextReportsForConfigChange();
    await act(async () => stale.resolve(report));
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
    expect(readCachedContextReport('session-1')?.totalTokens).toBe(2_000);
  });

  it('shows an error when a stale-report retry is also rejected', async () => {
    cacheContextReportMock.mockReturnValueOnce(false).mockReturnValueOnce(false);
    getContextReport.mockResolvedValue(report);
    renderDialog();
    await waitFor(() => expect(screen.getByText(loadError)).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it('clears a previous error when the dialog is reopened', async () => {
    getContextReport
      .mockRejectedValueOnce(new Error('boom'))
      .mockReturnValueOnce(new Promise(() => {}));
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText(loadError)).toBeInTheDocument());
    rerender({ open: false });
    rerender({ open: true });
    expect(screen.queryByText(loadError)).not.toBeInTheDocument();
  });

  it('clears a failed-load error and retries on reopen while a turn is still running', async () => {
    getContextReport.mockRejectedValueOnce(new Error('boom')).mockResolvedValueOnce(report);
    const { rerender } = renderDialog({ isTurnRunning: true });
    await waitFor(() => expect(screen.getByText(loadError)).toBeInTheDocument());
    rerender({ open: false, isTurnRunning: true });
    rerender({ open: true, isTurnRunning: true });
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it('refreshes when a turn finishes even if the token total did not change', async () => {
    getContextReport.mockResolvedValueOnce(report).mockResolvedValueOnce(updatedReport);
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ isTurnRunning: true });
    expect(getContextReport).toHaveBeenCalledTimes(1);
    rerender({ isTurnRunning: false });
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it('refreshes on reopen after a turn finished while the dialog was closed', async () => {
    getContextReport.mockResolvedValueOnce(report).mockResolvedValueOnce(updatedReport);
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ isTurnRunning: true });
    expect(getContextReport).toHaveBeenCalledTimes(1);
    rerender({ open: false, isTurnRunning: true });
    rerender({ open: true, isTurnRunning: false });
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it('keeps a failed-load error across token updates while the turn is running', async () => {
    getContextReport.mockRejectedValueOnce(new Error('boom'));
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText(loadError)).toBeInTheDocument());
    rerender({ totalTokens: 1_760, isTurnRunning: true });
    expect(screen.getByText(loadError)).toBeInTheDocument();
    expect(getContextReport).toHaveBeenCalledTimes(1);
  });

  it('treats waiting for user input as not running a turn', () => {
    expect(isTurnRunning(ChatState.WaitingForUserInput)).toBe(false);
    expect(isTurnRunning(ChatState.Thinking)).toBe(true);
  });

  it('refreshes on reopen after a turn ends while closed with the same token total', async () => {
    getContextReport.mockResolvedValueOnce(report).mockResolvedValueOnce(updatedReport);
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ open: false, isTurnRunning: true });
    rerender({ open: false, isTurnRunning: false });
    expect(readCachedContextReport('session-1')).toBeNull();
    rerender({ open: true, isTurnRunning: false });
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it('refreshes a stale cache on reopen during a running turn without refetching on token updates', async () => {
    getContextReport.mockResolvedValueOnce(report).mockResolvedValueOnce(updatedReport);
    const { rerender } = renderDialog();
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    rerender({ open: false, isTurnRunning: true });
    rerender({ open: true, isTurnRunning: true });
    expect(screen.getByText('1.8k')).toBeInTheDocument();
    expect(getContextReport).toHaveBeenCalledTimes(2);
    rerender({ open: true, isTurnRunning: true, totalTokens: 1_760 });
    expect(getContextReport).toHaveBeenCalledTimes(2);
    await waitFor(() => expect(screen.getByText('2k')).toBeInTheDocument());
  });

  const cacheIdleReport = (sessionId: string, totalTokens = 1_750, signature = defaultSignature) =>
    cacheContextReport(sessionId, report, { isTurnRunning: false, totalTokens, signature });

  it('shows a report cached by another writer while the dialog is waiting', () => {
    getContextReport.mockReturnValueOnce(new Promise(() => {}));
    renderDialog();
    expect(screen.getByTestId('context-report-loading')).toBeInTheDocument();
    act(() => {
      cacheIdleReport('session-1');
    });
    expect(screen.getByText('1.8k')).toBeInTheDocument();
    expect(getContextReport).toHaveBeenCalledTimes(1);
  });

  it('does not restart an in-flight fetch when the cache changes elsewhere', () => {
    getContextReport.mockReturnValueOnce(deferred().promise);
    renderDialog();
    act(() => {
      cacheIdleReport('other-session', 900, 'other');
    });
    expect(getContextReport).toHaveBeenCalledTimes(1);
  });

  it('does not auto-retry a failed fetch on unrelated cache writes', async () => {
    getContextReport.mockRejectedValueOnce(new Error('boom')).mockResolvedValueOnce(report);
    renderDialog();
    await waitFor(() => expect(screen.getByText(loadError)).toBeInTheDocument());
    act(() => {
      cacheIdleReport('other-session', 900, 'other');
    });
    expect(getContextReport).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByLabelText('Refresh'));
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it.each([
    ['config change', () => invalidateContextReportsForConfigChange()],
    ['turn end', () => invalidateContextReportForTurnEnd('session-1')],
  ])('retries a failed fetch after a same-session invalidation (%s)', async (_name, invalidate) => {
    getContextReport.mockRejectedValueOnce(new Error('boom')).mockResolvedValueOnce(report);
    renderDialog();
    await waitFor(() => expect(screen.getByText(loadError)).toBeInTheDocument());
    act(invalidate);
    await waitFor(() => expect(screen.getByText('1.8k')).toBeInTheDocument());
    expect(getContextReport).toHaveBeenCalledTimes(2);
  });

  it('does not retry a turn-invalidated fetch after the dialog closes', async () => {
    const pending = deferred();
    getContextReport.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(updatedReport);
    const { rerender } = renderDialog({ isTurnRunning: true });
    await waitFor(() => expect(getContextReport).toHaveBeenCalledTimes(1));
    rerender({ open: false });
    rerender({ open: false, isTurnRunning: false });
    await act(async () => pending.resolve(report));
    expect(getContextReport).toHaveBeenCalledTimes(1);
    expect(readCachedContextReport('session-1')).toBeNull();
  });
});