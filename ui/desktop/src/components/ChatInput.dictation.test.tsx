import { act, fireEvent, render, screen } from '@testing-library/react';
import { useState } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useAudioRecorder } from '../hooks/useAudioRecorder';
import type { DroppedFile } from '../hooks/useFileDrop';
import { IntlTestWrapper } from '../i18n/test-utils';
import { ChatState } from '../types/chatState';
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
  chatState = ChatState.Idle
) {
  const handleSubmit = vi.fn(result);
  const renderWithState = (state: ChatState) => (
    <IntlTestWrapper>
      <TooltipProvider>
        <ChatInput
          sessionId="test-session"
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
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const { transcribe, input } = renderComposer('existing draft', () => pending);
    transcribe('submit');
    expect(input).toHaveValue('');

    await act(async () => {
      resolve(false);
      await pending;
    });
    expect(input).toHaveValue('existing draft');
  });

  it('keeps newly typed text when a pending submit is refused', async () => {
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const { transcribe, input } = renderComposer('existing draft', () => pending);
    transcribe('submit');
    fireEvent.change(input, { target: { value: 'new draft' } });
    await act(async () => {
      resolve(false);
      await pending;
    });
    expect(input).toHaveValue('new draft');
  });

  it('keeps the draft cleared when a pending cancelled submit resolves accepted', async () => {
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const { transcribe, input } = renderComposer('existing draft', () => pending);
    transcribe('submit');
    await act(async () => {
      resolve(true);
      await pending;
    });
    expect(input).toHaveValue('');
  });

  it('restores a refused draft after another message was queued', async () => {
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const { transcribe, input, rerender } = renderComposer('first', () => pending);
    transcribe('submit');
    rerender(ChatState.Streaming);
    fireEvent.change(input, { target: { value: 'second' } });
    fireEvent.keyDown(input, { key: 'Enter' });
    await act(async () => {
      resolve(false);
      await pending;
    });
    expect(input).toHaveValue('first');
  });

  it('restores dropped files and images when a submit is refused', async () => {
    const files: DroppedFile[] = [
      { id: 'f1', path: '/tmp/a.txt', name: 'a.txt', type: 'text/plain', isImage: false },
      {
        id: 'f2',
        path: '/tmp/b.png',
        name: 'b.png',
        type: 'image/png',
        isImage: true,
        dataUrl: 'data:image/png;base64,AA==',
      },
    ];
    const restored = vi.fn();
    function Harness() {
      const [dropped, setDropped] = useState(files);
      return (
        <IntlTestWrapper>
          <TooltipProvider>
            <ChatInput
              sessionId="test-session"
              handleSubmit={() => Promise.resolve(false)}
              chatState={ChatState.Idle}
              hasActiveRun={false}
              initialValue="check this"
              setView={vi.fn()}
              workingDir="/tmp"
              onWorkingDirChange={vi.fn()}
              droppedFiles={dropped}
              onFilesProcessed={() => setDropped([])}
              onFilesRestored={(next) => {
                restored(next);
                setDropped(next);
              }}
            />
          </TooltipProvider>
        </IntlTestWrapper>
      );
    }
    render(<Harness />);
    expect(screen.getByText('a.txt')).toBeInTheDocument();
    fireEvent.submit(screen.getByRole('textbox').closest('form')!);
    expect(screen.queryByText('a.txt')).not.toBeInTheDocument();
    await act(async () => {});
    expect(restored).toHaveBeenCalledWith(files);
    expect(screen.getByText('a.txt')).toBeInTheDocument();
    expect(screen.getByRole('textbox')).toHaveValue('check this');
  });

  it('keeps attachments added while a submit is pending when the submit is refused', async () => {
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const submitted: DroppedFile[] = [
      { id: 'f1', path: '/tmp/a.txt', name: 'a.txt', type: 'text/plain', isImage: false },
    ];
    const added: DroppedFile = {
      id: 'f3',
      path: '/tmp/c.txt',
      name: 'c.txt',
      type: 'text/plain',
      isImage: false,
    };
    function Harness() {
      const [dropped, setDropped] = useState(submitted);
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
            <button onClick={() => setDropped((prev) => [...prev, added])}>add</button>
          </TooltipProvider>
        </IntlTestWrapper>
      );
    }
    render(<Harness />);
    fireEvent.submit(screen.getByRole('textbox').closest('form')!);
    expect(screen.queryByText('a.txt')).not.toBeInTheDocument();
    fireEvent.click(screen.getByText('add'));
    await act(async () => {
      resolve(false);
      await pending;
    });
    expect(screen.getByText('a.txt')).toBeInTheDocument();
    expect(screen.getByText('c.txt')).toBeInTheDocument();
    expect(screen.getByRole('textbox')).toHaveValue('check this');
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

  it('ignores Enter and form submit while a dropped file is loading', () => {
    const files: DroppedFile[] = [
      {
        id: 'f1',
        path: '/tmp/a.txt',
        name: 'a.txt',
        type: 'text/plain',
        isImage: false,
        isLoading: true,
      },
    ];
    const { handleSubmit, input } = renderComposer('check this', undefined, files);
    fireEvent.keyDown(input, { key: 'Enter' });
    fireEvent.submit(input.closest('form')!);
    expect(handleSubmit).not.toHaveBeenCalled();
    expect(screen.getByText('a.txt')).toBeInTheDocument();
  });

  it('pauses the queue instead of retrying a refused queued message', async () => {
    const handleSubmit = vi.fn(() => false);
    const ui = (chatState: ChatState) => (
      <IntlTestWrapper>
        <TooltipProvider>
          <ChatInput
            sessionId="test-session"
            handleSubmit={handleSubmit}
            chatState={chatState}
            hasActiveRun={false}
            initialValue="queued draft"
            setView={vi.fn()}
            workingDir="/tmp"
            onWorkingDirChange={vi.fn()}
          />
        </TooltipProvider>
      </IntlTestWrapper>
    );
    const { rerender } = render(ui(ChatState.Streaming));
    fireEvent.submit(screen.getByRole('textbox').closest('form')!);
    expect(screen.getByText('queued draft')).toBeInTheDocument();

    rerender(ui(ChatState.Idle));
    await act(async () => {});
    expect(handleSubmit).toHaveBeenCalledTimes(1);
    expect(screen.getByText('Queue Paused')).toBeInTheDocument();

    rerender(ui(ChatState.Streaming));
    rerender(ui(ChatState.Idle));
    await act(async () => {});
    expect(handleSubmit).toHaveBeenCalledTimes(1);
  });

  it.each([
    'do not submit',
    'should I submit?',
    'submit?',
    'submit!',
    '"submit"',
    '(do not) submit',
    'please submit',
    'submit once ready',
    'ordinary dictation',
  ])('leaves %j in the draft', (text) => {
    const { handleSubmit, transcribe, input } = renderComposer('existing draft');
    transcribe(text);

    expect(input).toHaveValue(`existing draft ${text}`);
    expect(handleSubmit).not.toHaveBeenCalled();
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

  it('does not auto-submit dictation while an attachment is loading', async () => {
    const { handleSubmit, transcribe, input } = renderComposer('existing draft', undefined, [
      loadingFile,
    ]);
    transcribe('submit');
    await act(async () => {});

    expect(handleSubmit).not.toHaveBeenCalled();
    expect(input).toHaveValue('existing draft');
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

  it('records history before a pending submit resolves', () => {
    LocalMessageStorage.clearHistory();
    const { transcribe } = renderComposer('pending draft', () => new Promise<boolean>(() => {}));
    transcribe('submit');
    expect(LocalMessageStorage.getRecentMessages()).toContain('pending draft');
    LocalMessageStorage.clearHistory();
  });

  it.each([
    [false, 1],
    [undefined, 0],
  ])('removes history when a submit is refused (%s)', async (result, removals) => {
    const add = vi.spyOn(LocalMessageStorage, 'addMessage').mockReturnValue(42);
    const remove = vi.spyOn(LocalMessageStorage, 'removeMessage').mockImplementation(() => {});
    const { transcribe } = renderComposer('existing draft', () => result);
    transcribe('submit');
    expect(add).toHaveBeenCalledTimes(1);
    await act(async () => {});
    expect(remove).toHaveBeenCalledTimes(removals);
    add.mockRestore();
    remove.mockRestore();
  });

  it('removes history when a queued message is refused', async () => {
    const add = vi.spyOn(LocalMessageStorage, 'addMessage').mockReturnValue(42);
    const remove = vi.spyOn(LocalMessageStorage, 'removeMessage').mockImplementation(() => {});
    const { input, rerender } = renderComposer(
      'queued draft',
      () => false,
      undefined,
      ChatState.Streaming
    );
    fireEvent.submit(input.closest('form')!);
    rerender(ChatState.Idle);
    await act(async () => {});
    expect(add).toHaveBeenCalledTimes(1);
    expect(remove).toHaveBeenCalledTimes(1);
    add.mockRestore();
    remove.mockRestore();
  });
});
