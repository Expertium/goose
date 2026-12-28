import { act, fireEvent, render, screen } from '@testing-library/react';
import { useState } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useAudioRecorder } from '../hooks/useAudioRecorder';
import type { DroppedFile } from '../hooks/useFileDrop';
import { IntlTestWrapper } from '../i18n/test-utils';
import { ChatState } from '../types/chatState';
import { AppEvents } from '../constants/events';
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
  sessionId: string | null = 'test-session'
) {
  const handleSubmit = vi.fn(result);
  const renderWithState = (state: ChatState) => (
    <IntlTestWrapper>
      <TooltipProvider>
        <ChatInput
          sessionId={sessionId}
          handleSubmit={handleSubmit}
          chatState={state}
          hasActiveRun={false}
          initialValue={draft}
          setView={vi.fn()}
          workingDir="/tmp"
          onWorkingDirChange={vi.fn()}
          droppedFiles={droppedFiles}
        />
      </TooltipProvider>
    </IntlTestWrapper>
  );
  const { rerender } = render(renderWithState(chatState));

  const transcribe = (text: string) => {
    const [options] = vi.mocked(useAudioRecorder).mock.lastCall!;
    act(() => options.onTranscription(text));
  };

  return {
    handleSubmit,
    transcribe,
    input: screen.getByRole('textbox'),
    rerender: (state: ChatState) => rerender(renderWithState(state)),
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

  it('puts an initial message back in the composer when auto-submit is refused', () => {
    LocalMessageStorage.clearHistory();
    LocalMessageStorage.addMessage('older message');
    const { input } = renderComposer('', () => true);
    act(() => {
      window.dispatchEvent(
        new CustomEvent(AppEvents.RESTORE_INITIAL_MESSAGE, {
          detail: { sessionId: 'test-session', input: { msg: 'Run the recipe', images: [] } },
        })
      );
    });
    expect(input).toHaveValue('Run the recipe');
    fireEvent.keyDown(input, { key: 'ArrowUp', ctrlKey: true });
    expect(input).toHaveValue('Run the recipe');
    LocalMessageStorage.clearHistory();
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

  it('does not restore a failed submit after a later submit clears the input', async () => {
    let resolveFirst!: (ok: boolean) => void;
    const first = new Promise<boolean>((r) => (resolveFirst = r));
    const { handleSubmit, transcribe, input } = renderComposer('first');
    handleSubmit.mockImplementationOnce(() => first).mockResolvedValueOnce(undefined);
    transcribe('submit');
    fireEvent.change(input, { target: { value: 'second' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await act(async () => {});
    expect(handleSubmit).toHaveBeenLastCalledWith({ msg: 'second', images: [] });
    await act(async () => {
      resolveFirst(false);
      await first;
    });
    expect(input).toHaveValue('');
  });

  it('does not restore a cleared hub draft when session creation fails', async () => {
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const { transcribe, input } = renderComposer(
      'hub draft',
      () => pending,
      undefined,
      ChatState.Idle,
      null
    );
    transcribe('submit');
    fireEvent.change(input, { target: { value: '' } });
    await act(async () => {
      resolve(false);
      await pending;
    });
    expect(input).toHaveValue('');
  });

  it('keeps accepted duplicate history when the refused entry is removed', () => {
    LocalMessageStorage.clearHistory();
    const first = LocalMessageStorage.addMessage('hello');
    const second = LocalMessageStorage.addMessage('hello');
    expect(first).not.toBe(second);
    LocalMessageStorage.removeMessage(first!);
    expect(LocalMessageStorage.getRecentMessages()).toEqual(['hello']);
    LocalMessageStorage.clearHistory();
  });

  it.each([
    [false, 1],
    [undefined, 0],
  ])('removes history when a submit is refused (%s)', async (result, removals) => {
    const add = vi.spyOn(LocalMessageStorage, 'addMessage').mockReturnValue('42');
    const remove = vi.spyOn(LocalMessageStorage, 'removeMessage').mockImplementation(() => {});
    const { transcribe } = renderComposer('existing draft', () => result);
    transcribe('submit');
    expect(add).toHaveBeenCalledTimes(1);
    await act(async () => {});
    expect(remove).toHaveBeenCalledTimes(removals);
    add.mockRestore();
    remove.mockRestore();
  });
});
