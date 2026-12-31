import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { acpGetPrompt, acpListPrompts, acpResetPrompt, acpSavePrompt } from '../../acp/prompts';
import { invalidateContextReportsForConfigChange } from '../../acp/contextReport';
import { IntlTestWrapper } from '../../i18n/test-utils';
import PromptsSettingsSection from './PromptsSettingsSection';

vi.mock('../../acp/prompts', () => ({
  acpListPrompts: vi.fn(),
  acpGetPrompt: vi.fn(),
  acpSavePrompt: vi.fn(),
  acpResetPrompt: vi.fn(),
}));
vi.mock('../../acp/contextReport', () => ({
  invalidateContextReportsForConfigChange: vi.fn(),
}));
vi.mock('react-toastify', () => ({ toast: { success: vi.fn(), error: vi.fn() } }));

function renderSection() {
  return render(
    <IntlTestWrapper>
      <PromptsSettingsSection />
    </IntlTestWrapper>
  );
}

async function openFirstPrompt() {
  renderSection();
  await waitFor(() => expect(acpListPrompts).toHaveBeenCalled());
  fireEvent.click(await screen.findByRole('button', { name: 'Edit' }));
  await waitFor(() => expect(screen.getByRole('textbox')).toHaveValue('custom content'));
}

describe('PromptsSettingsSection context report invalidation', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(acpListPrompts).mockResolvedValue([
      { name: 'system', description: 'System prompt', isCustomized: true },
    ] as Awaited<ReturnType<typeof acpListPrompts>>);
    vi.mocked(acpGetPrompt).mockResolvedValue({
      content: 'custom content',
      defaultContent: 'default content',
      isCustomized: true,
    } as Awaited<ReturnType<typeof acpGetPrompt>>);
    vi.mocked(acpSavePrompt).mockResolvedValue(undefined);
    vi.mocked(acpResetPrompt).mockResolvedValue(undefined);
    vi.spyOn(window, 'confirm').mockReturnValue(true);
  });

  it('invalidates cached context reports after saving a prompt', async () => {
    await openFirstPrompt();
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'edited content' } });

    fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(acpSavePrompt).toHaveBeenCalledWith('system', 'edited content'));
    await waitFor(() => expect(invalidateContextReportsForConfigChange).toHaveBeenCalledTimes(1));
  });

  it('invalidates cached context reports after resetting a prompt to default', async () => {
    await openFirstPrompt();

    fireEvent.click(screen.getByRole('button', { name: /Reset to Default/i }));

    await waitFor(() => expect(acpResetPrompt).toHaveBeenCalledWith('system'));
    await waitFor(() => expect(invalidateContextReportsForConfigChange).toHaveBeenCalledTimes(1));
  });
});