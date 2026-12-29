import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useAudioRecorder } from '../hooks/useAudioRecorder';
import type { DroppedFile } from '../hooks/useFileDrop';
import { IntlTestWrapper } from '../i18n/test-utils';
import { ChatState } from '../types/chatState';
import type { UserInput } from '../types/message';
import ChatInput from './ChatInput';
import { TooltipProvider } from './ui/Tooltip';

vi.mock('../hooks/useAudioRecorder', () => ({
  useAudioRecorder: vi.fn(() => ({
    isEnabled: true,
    dictationProvider: 'local',
    isRecording: false,
    isTranscribing: false,
    startRecording: vi.fn(),
    stopRecording: vi.fn(),
  })),
}));
vi.mock('./ModelAndProviderContext', () => ({ useModelAndProvider: () => ({}) }));
vi.mock('../utils/conversionUtils', () => ({
  errorMessage: (error: unknown) => String(error),
  compressImageDataUrl: (dataUrl: string) => Promise.resolve(dataUrl),
}));
vi.mock('./settings/models/bottom_bar/ModelsBottomBar', () => ({ default: () => null }));
vi.mock('./bottom_menu/DirSwitcher', () => ({ DirSwitcher: () => null }));
vi.mock('./GitBranchIndicator', () => ({ GitBranchIndicator: () => null }));
vi.mock('./bottom_menu/BottomMenuExtensionSelection', () => ({
  BottomMenuExtensionSelection: () => null,
}));

function renderComposer(
  draft: string,
  result?: () => boolean | void | Promise<boolean | void>,
  droppedFiles?: DroppedFile[],
  chatState = ChatState.Idle,
  sessionId: string | null = 'test-session',
  restoredInput?: UserInput,
  steer?: (input: UserInput) => Promise<boolean>,
  draftRef?: { current: string },
  onFilesRestored?: (files: DroppedFile[]) => void
) {
  const handleSubmit = vi.fn((_input: UserInput) => result?.());
  const renderWithState = (state: ChatState, restored = restoredInput, value = draft) => (
    <IntlTestWrapper>
      <TooltipProvider>
        <ChatInput
          sessionId={sessionId}
          handleSubmit={handleSubmit}
          chatState={state}
          hasActiveRun={false}
          initialValue={value}
          restoredInput={restored}
          setView={vi.fn()}
          workingDir="/tmp"
          onWorkingDirChange={vi.fn()}
          droppedFiles={droppedFiles}
          onFilesRestored={onFilesRestored}
          onSteerQueuedMessage={steer}
          draftRef={draftRef}
        />
      </TooltipProvider>
    </IntlTestWrapper>
  );
  const { rerender, unmount } = render(renderWithState(chatState));

  const transcribe = (text: string) => {
    const [options] = vi.mocked(useAudioRecorder).mock.lastCall!;
    act(() => options.onTranscription(text));
  };

  return {
    handleSubmit,
    transcribe,
    input: screen.getByRole('textbox'),
    rerender: (state: ChatState, restored = restoredInput, value = draft) =>
      rerender(renderWithState(state, restored, value)),
    unmount,
  };
}

const renderHub = (result: () => Promise<boolean>, draftRef: { current: string }) =>
  renderComposer('', result, undefined, ChatState.Idle, null, undefined, undefined, draftRef);
describe('ChatInput dictation', () => {
  beforeEach(() => {
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        disconnect() {}
      }
    );
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it.each(['submit', 'submit.', ' \nSuBmIt.\t '])(
    'sends the current draft for %j',
    async (text) => {
      const { handleSubmit, transcribe } = renderComposer('existing draft');
      transcribe(text);
      await act(async () => {});

      expect(handleSubmit).toHaveBeenCalledExactlyOnceWith({ msg: 'existing draft', images: [] });
    }
  );
  it.each([
    ['sync false', () => false],
    [
      'sync throw',
      () => {
        throw new Error('no');
      },
    ],
    ['async false', () => Promise.resolve(false)],
    ['rejection', () => Promise.reject(new Error('no'))],
  ])('keeps the draft when submit is refused (%s)', async (_label, result) => {
    const { transcribe, input } = renderComposer('existing draft', result);
    transcribe('submit');
    await act(async () => {});
    expect(input).toHaveValue('existing draft');
  });
  it('keeps a typed draft and pasted image when a refusal restores input', async () => {
    const restoredInput = { msg: 'Run', images: [{ mimeType: 'image/png', data: 'AAAA' }] };
    const { rerender } = renderComposer('');
    const input = screen.getByRole('textbox');
    fireEvent.change(input, { target: { value: 'typed while pending' } });
    fireEvent.paste(input, {
      clipboardData: { files: [new File([], 'a', { type: 'image/png' })] },
    });
    await waitFor(() => expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument());
    rerender(ChatState.Idle, restoredInput, restoredInput.msg);
    expect(input).toHaveValue('Run\ntyped while pending');
    await waitFor(() => expect(screen.getAllByAltText(/Pasted image/)).toHaveLength(2));
  });
  it.each([
    ['fails', false, 'more', 'Hub draft\nmore'],
    ['starts', true, 'more', 'more'],
    ['contains', false, 'Hub draft more', 'Hub draft more'],
  ])(
    'clears a Hub submission and keeps only text typed while pending (%s)',
    async (_label, accepted, typed, expected) => {
      let resolve!: (ok: boolean) => void;
      const draftRef = { current: '' };
      const pending = () => {
        expect(draftRef.current).toBe('Hub draft');
        return new Promise<boolean>((r) => (resolve = r));
      };
      const { input } = renderHub(pending, draftRef);
      fireEvent.change(input, { target: { value: 'Hub draft' } });
      fireEvent.submit(input.closest('form')!);
      expect(input).toHaveValue('');
      fireEvent.change(input, { target: { value: typed } });
      await act(async () => resolve(accepted));
      expect(input).toHaveValue(expected);
    }
  );
  it('preserves an earlier refused draft when the next submission is refused', async () => {
    let resolveFirst!: (ok: boolean) => void;
    let resolveSecond!: (ok: boolean) => void;
    const first = new Promise<boolean>((r) => (resolveFirst = r));
    const second = new Promise<boolean>((r) => (resolveSecond = r));
    const results = [first, second];
    const { input } = renderComposer('first', () => results.shift()!);
    const form = input.closest('form')!;
    fireEvent.submit(form);
    fireEvent.change(input, { target: { value: 'second' } });
    fireEvent.submit(form);
    await act(async () => {
      resolveSecond(false);
      await second;
    });
    await act(async () => {
      resolveFirst(false);
      await first;
    });
    expect(input).toHaveValue('first\nsecond');
  });
  it('restores text, images and files after a refused session submit while unmounted', async () => {
    let resolve!: (ok: boolean) => void;
    const pending = () => new Promise<boolean>((r) => (resolve = r));
    const parent: DroppedFile = { id: 'p', path: '/p', name: 'p', type: 't', isImage: false };
    const restored = vi.fn();
    const args = [undefined, undefined, undefined, restored] as const;
    const { input, unmount } = renderComposer(
      'draft',
      pending,
      [parent],
      ChatState.Idle,
      's1',
      ...args
    );
    fireEvent.paste(input, {
      clipboardData: { files: [new File(['img'], 'a.png', { type: 'image/png' })] },
    });
    await waitFor(() => expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument());
    fireEvent.submit(input.closest('form')!);
    unmount();
    await act(async () => resolve(false));
    const next = renderComposer('', pending, [], ChatState.Idle, 's1', ...args);
    expect(next.input).toHaveValue('draft');
    expect(restored).toHaveBeenCalledWith([parent]);
    expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument();
  });

  it.each([
    ['new', 'new'],
    ['', 'old'],
  ])('unmounted Hub failure keeps draft %j', async (draft, expected) => {
    let resolve!: (ok: boolean) => void;
    const draftRef = { current: '' };
    const pending = () => new Promise<boolean>((r) => (resolve = r));
    const { input, unmount } = renderHub(pending, draftRef);
    fireEvent.change(input, { target: { value: 'old' } });
    fireEvent.submit(input.closest('form')!);
    unmount();
    draftRef.current = draft;
    await act(async () => resolve(false));
    expect(draftRef.current).toBe(expected);
  });

  it('leaves an empty draft empty when asked to submit', () => {
    const { handleSubmit, transcribe, input } = renderComposer('');
    transcribe('submit');

    expect(input).toHaveValue('');
    expect(handleSubmit).not.toHaveBeenCalled();
  });
});
