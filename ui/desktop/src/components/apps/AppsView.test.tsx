import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { IntlTestWrapper } from '../../i18n/test-utils';
import AppsView from './AppsView';
import { listMcpApps } from '../../acp/mcp-apps';

vi.mock('../../acp/mcp-apps', () => ({
  listMcpApps: vi.fn(),
  deleteMcpApp: vi.fn(),
  exportMcpApp: vi.fn(),
  importMcpApp: vi.fn(),
}));

describe('AppsView', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.spyOn(console, 'warn').mockImplementation(() => {});
  });

  it('recovers from an error when Retry is clicked without an active session', async () => {
    vi.mocked(listMcpApps)
      .mockRejectedValueOnce(new Error('timed out'))
      .mockResolvedValueOnce([]);

    render(<AppsView />, { wrapper: IntlTestWrapper });

    expect(await screen.findByText('Error loading apps: timed out')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));

    await waitFor(() => expect(screen.getByText('No apps available')).toBeInTheDocument());
    expect(screen.queryByText(/Error loading apps/)).not.toBeInTheDocument();
    expect(listMcpApps).toHaveBeenCalledTimes(2);
  });
});