import { StrictMode } from 'react';
import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { IntlTestWrapper } from '../../i18n/test-utils';
import AppsView from './AppsView';
import { listMcpApps } from '../../acp/mcp-apps';
import { ChatProvider } from '../../contexts/ChatContext';
import type { GooseApp } from '../../types/apps';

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

  it('loads apps under React StrictMode', async () => {
    vi.mocked(listMcpApps).mockResolvedValue([]);

    render(
      <StrictMode>
        <AppsView />
      </StrictMode>,
      { wrapper: IntlTestWrapper }
    );

    expect(await screen.findByText('No apps available')).toBeInTheDocument();
    expect(screen.queryByText('Loading apps...')).not.toBeInTheDocument();
  });

  it('shows cached apps while the session refresh is still pending', async () => {
    const cachedApp: GooseApp = {
      name: 'My App',
      uri: 'app://my-app',
      description: 'Cached app',
      mimeType: 'text/html',
      mcpServers: ['apps'],
    };
    vi.mocked(listMcpApps).mockImplementation((sessionId?: string) =>
      sessionId ? new Promise(() => {}) : Promise.resolve([cachedApp])
    );

    render(
      <ChatProvider
        chat={{
          sessionId: 'session-1',
          name: 'New Chat',
          messages: [],
          recipe: null,
          recipeParameterValues: null,
        }}
        setChat={vi.fn()}
        contextKey="pair-session-1"
      >
        <AppsView />
      </ChatProvider>,
      { wrapper: IntlTestWrapper }
    );

    expect(await screen.findByText('My App')).toBeInTheDocument();
    expect(screen.queryByText('Loading apps...')).not.toBeInTheDocument();
  });
});