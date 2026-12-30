import { act, render, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { acpReadAllConfig } from '../acp/config';
import { getConfiguredExtensions } from '../acp/extensions';
import { invalidateContextReportsForConfigChange } from '../acp/contextReport';
import type { ExtensionConfig } from '../types/extensions';
import { ConfigProvider, useConfig } from './ConfigContext';

vi.mock('../acp/config', () => ({
  acpReadAllConfig: vi.fn(),
  acpReadConfig: vi.fn(),
  acpUpsertConfig: vi.fn(async () => undefined),
  acpRemoveConfig: vi.fn(async () => undefined),
}));
vi.mock('../acp/providers', () => ({ acpListProviderDetails: vi.fn(async () => []) }));
vi.mock('../acp/extensions', () => ({
  getConfiguredExtensions: vi.fn(async () => ({ extensions: [], warnings: [] })),
  addConfigExtension: vi.fn(async () => undefined),
  removeConfigExtension: vi.fn(async () => undefined),
  setConfigExtensionEnabled: vi.fn(async () => undefined),
}));
vi.mock('../acp/contextReport', () => ({
  invalidateContextReportsForConfigChange: vi.fn(),
}));
vi.mock('./settings/extensions', () => ({
  pruneDeprecatedBundledExtensions: vi.fn(async (extensions: unknown[]) => extensions),
  syncBundledExtensions: vi.fn(async () => undefined),
}));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

type ConfigActions = ReturnType<typeof useConfig>;

describe('ConfigProvider context report invalidation', () => {
  let context: ConfigActions | null = null;

  function Capture() {
    context = useConfig();
    return null;
  }

  beforeEach(async () => {
    vi.clearAllMocks();
    context = null;
    vi.mocked(acpReadAllConfig).mockResolvedValue({});
    vi.mocked(getConfiguredExtensions).mockResolvedValue({ extensions: [], warnings: [] });
    render(
      <ConfigProvider>
        <Capture />
      </ConfigProvider>
    );
    await waitFor(() => expect(acpReadAllConfig).toHaveBeenCalledTimes(1));
  });

  it.each<[string, (config: ConfigActions) => Promise<void>]>([
    [
      'adding an extension',
      (config) =>
        config.addExtension(
          'developer',
          { type: 'builtin', name: 'developer' } as ExtensionConfig,
          true
        ),
    ],
    ['toggling an extension', (config) => config.setExtensionEnabled('developer', false)],
    ['upserting a config value', (config) => config.upsert('GOOSE_MODE', 'auto', false)],
    ['removing a config value', (config) => config.remove('GOOSE_MODE', false)],
  ])('invalidates context reports before follow-up reads finish after %s', async (_name, action) => {
    const reload = deferred<Record<string, unknown>>();
    vi.mocked(acpReadAllConfig).mockReturnValueOnce(reload.promise);

    const pending = action(context!);

    await waitFor(() => expect(invalidateContextReportsForConfigChange).toHaveBeenCalledTimes(1));
    expect(acpReadAllConfig).toHaveBeenCalledTimes(2);

    reload.resolve({});
    await act(async () => {
      await pending;
    });
  });
});