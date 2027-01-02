import { describe, it, expect } from 'vitest';
import { render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router';
import {
  GroupedExtensionLoadingToast,
  type ExtensionLoadingStatus,
} from '../GroupedExtensionLoadingToast';
import { IntlTestWrapper } from '../../i18n/test-utils';

const renderWithRouter = (component: React.ReactElement) => {
  return render(
    <IntlTestWrapper>
      <MemoryRouter>{component}</MemoryRouter>
    </IntlTestWrapper>
  );
};

const summaryState = () =>
  screen.getByTestId('grouped-extension-loading-summary').getAttribute('data-state');

describe('GroupedExtensionLoadingToast', () => {
  it('reports loading while the group is incomplete', () => {
    const extensions: ExtensionLoadingStatus[] = [
      { name: 'developer', status: 'loading' },
      { name: 'memory', status: 'loading' },
    ];

    renderWithRouter(
      <GroupedExtensionLoadingToast extensions={extensions} totalCount={2} isComplete={false} />
    );

    expect(summaryState()).toBe('loading');
    expect(screen.queryByTestId('grouped-extension-loading-error-count')).not.toBeInTheDocument();
  });

  it('reports complete when all loaded with no errors', () => {
    const extensions: ExtensionLoadingStatus[] = [
      { name: 'developer', status: 'success' },
      { name: 'memory', status: 'success' },
    ];

    renderWithRouter(
      <GroupedExtensionLoadingToast extensions={extensions} totalCount={2} isComplete={true} />
    );

    expect(summaryState()).toBe('complete');
    expect(screen.queryByTestId('grouped-extension-loading-error-count')).not.toBeInTheDocument();
  });

  it('reports partial when complete with failures', () => {
    const extensions: ExtensionLoadingStatus[] = [
      { name: 'developer', status: 'success' },
      { name: 'memory', status: 'error', error: 'Failed to connect' },
    ];

    renderWithRouter(
      <GroupedExtensionLoadingToast extensions={extensions} totalCount={2} isComplete={true} />
    );

    expect(summaryState()).toBe('partial');
    expect(screen.getByTestId('grouped-extension-loading-error-count')).toHaveAttribute(
      'data-error-count',
      '1'
    );
  });

  it('reports loading with the error count for a mixed group', () => {
    const extensions: ExtensionLoadingStatus[] = [
      { name: 'developer', status: 'success' },
      { name: 'memory', status: 'loading' },
      { name: 'Square MCP Server', status: 'error', error: 'Connection failed' },
    ];

    renderWithRouter(
      <GroupedExtensionLoadingToast extensions={extensions} totalCount={3} isComplete={false} />
    );

    expect(summaryState()).toBe('loading');
    expect(screen.getByTestId('grouped-extension-loading-error-count')).toHaveAttribute(
      'data-error-count',
      '1'
    );
  });
});
