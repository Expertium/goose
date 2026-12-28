import { act, fireEvent, render, screen } from '@testing-library/react';
import { useState } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useAudioRecorder } from '../hooks/useAudioRecorder';
import type { DroppedFile } from '../hooks/useFileDrop';
import { IntlTestWrapper } from '../i18n/test-utils';
import { ChatState } from '../types/chatState';
import type { UserInput } from '../types/message';
import { LocalMessageStorage } from '../utils/localMessageStorage';
import ChatInput from './ChatInput';
import { TooltipProvider } from './ui/Tooltip';

vi.mock('../hooks/useAudioRecorder', () => ({
  useAudioRecorder: vi.fn(() => ({
    isEnabled: true,
    dictationProvider: 'local',
    isRecording: true,
    isTranscribing: false,
    startRecording: vi.fn(),
    stopRecording: vi.fn(),
  })),
}));
vi.mock('./ModelAndProviderContext', () => ({ useModelAndProvider: () => ({}) }));
vi.mock('./settings/models/bottom_bar/ModelsBottomBar', () => ({ default: () => null }));
vi.mock('./bottom_menu/DirSwitcher', () => ({ DirSwitcher: () => null }));
vi.mock('./GitBranchIndicator', () => ({ GitBranchIndicator: () => null }));
vi.mock('./bottom_menu/BottomMenuExtensionSelection', () => ({
  BottomMenuExtensionSelection: () => null,
}));

const loadingFile: DroppedFile = {
  id: 'f1',
  path: '/tmp/a.txt',
  name: 'a.txt',
  type: 'text/plain',
  isImage: false,
  isLoading: true,
};

function renderComposer(
  draft: string,
  result?: () => boolean | void | Promise<boolean | void>,
  droppedFiles?: DroppedFile[],
  chatState = ChatState.Idle,
  sessionId: string | null = 'test-session',
  restoredInput?: UserInput
) {
  const handleSubmit = vi.fn(result);
  const renderWithState = (state: ChatState, restored = restoredInput) => (
    <IntlTestWrapper>
      <TooltipProvider>
        <ChatInput
          sessionId={sessionId}
          handleSubmit={handleSubmit}
          chatState={state}
          hasActiveRun={false}
          initialValue={draft}
          restoredInput={restored}
          setView={vi.fn()}
          workingDir="/tmp"
          onWorkingDirChange={vi.fn()}
          droppedFiles={droppedFiles}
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
    rerender: (state: ChatState, restored = restoredInput) =>
      rerender(renderWithState(state, restored)),
    unmount,
  };
}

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
      const { handleSubmit, transcribe, input } = renderComposer('existing draft');
      transcribe(text);
      await act(async () => {});

      expect(handleSubmit).toHaveBeenCalledExactlyOnceWith({ msg: 'existing draft', images: [] });
      expect(input).toHaveValue('');
    }
  );

  it.each([
    ['sync false', () => false],
    ['async false', () => Promise.resolve(false)],
    ['rejection', () => Promise.reject(new Error('no'))],
  ])('keeps the draft when submit is refused (%s)', async (_label, result) => {
    const { transcribe, input } = renderComposer('existing draft', result);
    transcribe('submit');
    await act(async () => {});

    expect(input).toHaveValue('existing draft');
  });

  it('clears the draft before a pending submit settles and restores it on refusal', async () => {
    LocalMessageStorage.clearHistory();
    LocalMessageStorage.addMessage('older message');
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const { transcribe, input } = renderComposer('', () => pending);
    fireEvent.change(input, { target: { value: 'existing draft' } });
    transcribe('submit');
    expect(input).toHaveValue('');

    await act(async () => {
      resolve(false);
      await pending;
    });
    expect(input).toHaveValue('existing draft');
    fireEvent.keyDown(input, { key: 'ArrowUp', ctrlKey: true });
    expect(input).toHaveValue('existing draft');
    LocalMessageStorage.clearHistory();
  });

  it('restores an initial message after remount when auto-submit is refused', () => {
    LocalMessageStorage.clearHistory();
    LocalMessageStorage.addMessage('older message');
    const restoredInput = { msg: 'Run the recipe', images: [] };
    const first = renderComposer(
      '',
      () => true,
      undefined,
      ChatState.Idle,
      'test-session',
      restoredInput
    );
    expect(first.input).toHaveValue('Run the recipe');
    fireEvent.keyDown(first.input, { key: 'ArrowUp', ctrlKey: true });
    expect(first.input).toHaveValue('Run the recipe');
    first.unmount();
    const remounted = renderComposer(
      '',
      () => true,
      undefined,
      ChatState.Idle,
      'test-session',
      restoredInput
    );
    expect(remounted.input).toHaveValue('Run the recipe');
    LocalMessageStorage.clearHistory();
  });

  it('merges restored images with the current draft images', async () => {
    const inputFor = (data: string) => ({
      msg: 'Run',
      images: [{ mimeType: 'image/png', data }],
    });
    const { handleSubmit, transcribe, rerender } = renderComposer(
      '',
      () => true,
      undefined,
      ChatState.Idle,
      'test-session',
      inputFor('AAAA')
    );
    rerender(ChatState.Idle, inputFor('BBBB'));
    transcribe('submit');
    await act(async () => {});
    const images = (handleSubmit.mock.lastCall as unknown as [UserInput])[0].images;
    expect(images).toHaveLength(2);
    expect(images).toEqual(
      expect.arrayContaining([
        { data: 'AAAA', mimeType: 'image/png' },
        { data: 'BBBB', mimeType: 'image/png' },
      ])
    );
  });

  it('restores refused attachments while keeping text typed during the submit', async () => {
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const files: DroppedFile[] = [
      { id: 'f1', path: '/tmp/a.txt', name: 'a.txt', type: 'text/plain', isImage: false },
    ];
    function Harness() {
      const [dropped, setDropped] = useState(files);
      return (
        <IntlTestWrapper>
          <TooltipProvider>
            <ChatInput
              sessionId="test-session"
              handleSubmit={() => pending}
              chatState={ChatState.Idle}
              hasActiveRun={false}
              initialValue="check this"
              setView={vi.fn()}
              workingDir="/tmp"
              onWorkingDirChange={vi.fn()}
              droppedFiles={dropped}
              onFilesProcessed={() => setDropped([])}
              onFilesRestored={setDropped}
            />
          </TooltipProvider>
        </IntlTestWrapper>
      );
    }
    render(<Harness />);
    fireEvent.submit(screen.getByRole('textbox').closest('form')!);
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'new draft' } });
    await act(async () => {
      resolve(false);
      await pending;
    });
    expect(screen.getByRole('textbox')).toHaveValue('new draft');
    expect(screen.getByText('a.txt')).toBeInTheDocument();
  });

  it('leaves an empty draft empty when asked to submit', () => {
    const { handleSubmit, transcribe, input } = renderComposer('');
    transcribe('submit');

    expect(input).toHaveValue('');
    expect(handleSubmit).not.toHaveBeenCalled();
  });

  it('does not queue while a dropped file is loading', () => {
    const { handleSubmit, input } = renderComposer(
      'check this',
      undefined,
      [loadingFile],
      ChatState.Streaming
    );
    fireEvent.keyDown(input, { key: 'Enter' });
    fireEvent.submit(input.closest('form')!);

    expect(handleSubmit).not.toHaveBeenCalled();
    expect(input).toHaveValue('check this');
    expect(screen.getByText('a.txt')).toBeInTheDocument();
  });
});
