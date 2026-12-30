import { act, render, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { acpReadAllConfig, acpRemoveConfig, acpUpsertConfig } from '../acp/config';
import {
  addConfigExtension,
  getConfiguredExtensions,
  setConfigExtensionEnabled,
} from '../acp/extensions';
import { invalidateContextReportsForConfigChange } from '../acp/contextReport';
import type { ExtensionConfig } from '../types/extensions';
import { ConfigProvider, useConfig } from './ConfigContext';

vi.mock('../acp/config', () => ({
  acpReadAllConfig: vi.fn(),
  acpReadConfig: vi.fn(),
  acpUpsertConfig: vi.fn(),
  acpRemoveConfig: vi.fn(),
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

describe('ConfigProvider context report invalidation', () => {
  let context: ReturnType<typeof useConfig> | null = null;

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

  it('invalidates context reports before follow-up config reads finish after adding an extension', async () => {
    const reload = deferred<Record<string, unknown>>();
    vi.mocked(acpReadAllConfig).mockReturnValueOnce(reload.promise);

    const pending = context!.addExtension(
      'developer',
      { type: 'builtin', name: 'developer' } as ExtensionConfig,
      true,
    );

    await waitFor(() => expect(invalidateContextReportsForConfigChange).toHaveBeenCalledTimes(1));
    expect(addConfigExtension).toHaveBeenCalled();
    expect(acpReadAllConfig).toHaveBeenCalledTimes(2);

    reload.resolve({});
    await pending;
  });

  it('invalidates context reports before follow-up config reads finish after toggling an extension', async () => {
    const reload = deferred<Record<string, unknown>>();
    vi.mocked(acpReadAllConfig).mockReturnValueOnce(reload.promise);

    const pending = context!.setExtensionEnabled('developer', false);

    await waitFor(() => expect(invalidateContextReportsForConfigChange).toHaveBeenCalledTimes(1));
    expect(setConfigExtensionEnabled).toHaveBeenCalledWith('developer', false);
    expect(acpReadAllConfig).toHaveBeenCalledTimes(2);

    reload.resolve({});
    await act(async () => {
      await pending;
    });
  });

  it('invalidates context reports before follow-up config reads finish after upserting a config value', async () => {
    const reload = deferred<Record<string, unknown>>();
    vi.mocked(acpReadAllConfig).mockReturnValueOnce(reload.promise);

    const pending = context!.upsert('GOOSE_MODE', 'auto', false);

    await waitFor(() => expect(invalidateContextReportsForConfigChange).toHaveBeenCalledTimes(1));
    expect(acpUpsertConfig).toHaveBeenCalledWith('GOOSE_MODE', 'auto', false);
    expect(acpReadAllConfig).toHaveBeenCalledTimes(2);

    reload.resolve({});
    await act(async () => {
      await pending;
    });
  });

  it('invalidates context reports before follow-up config reads finish after removing a config value', async () => {
    const reload = deferred<Record<string, unknown>>();
    vi.mocked(acpReadAllConfig).mockReturnValueOnce(reload.promise);

    const pending = context!.remove('GOOSE_MODE', false);

    await waitFor(() => expect(invalidateContextReportsForConfigChange).toHaveBeenCalledTimes(1));
    expect(acpRemoveConfig).toHaveBeenCalledWith('GOOSE_MODE', false);
    expect(acpReadAllConfig).toHaveBeenCalledTimes(2);

    reload.resolve({});
    await act(async () => {
      await pending;
    });
  });
});