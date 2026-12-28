import { act, fireEvent, render, screen } from '@testing-library/react';
import { useState } from 'react';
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

function renderComposer(
  draft: string,
  result?: () => boolean | void | Promise<boolean | void>,
  droppedFiles?: DroppedFile[],
  chatState = ChatState.Idle,
  sessionId: string | null = 'test-session',
  restoredInput?: UserInput
) {
  const handleSubmit = vi.fn((_input: UserInput) => result?.());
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

  it('keeps a pending draft through BaseChat prompt toggles on refusal', async () => {
    let resolve!: (ok: boolean) => void;
    const pending = new Promise<boolean>((r) => (resolve = r));
    const restoredInput = {
      msg: 'Run the recipe',
      images: [{ mimeType: 'image/png', data: 'AAAA' }],
    };
    function Harness() {
      const [count, setCount] = useState(0);
      const prompt = count === 0 ? restoredInput.msg : '';
      return (
        <IntlTestWrapper>
          <TooltipProvider>
            <ChatInput
              sessionId="test-session"
              handleSubmit={() => {
                setCount(1);
                return pending.then((accepted) => {
                  if (accepted === false) setCount(0);
                  return accepted;
                });
              }}
              chatState={ChatState.Idle}
              hasActiveRun={false}
              initialValue={prompt}
              initialPrompt={prompt}
              restoredInput={restoredInput}
              setView={vi.fn()}
              workingDir="/tmp"
              onWorkingDirChange={vi.fn()}
            />
          </TooltipProvider>
        </IntlTestWrapper>
      );
    }
    render(<Harness />);
    const input = screen.getByRole('textbox');
    fireEvent.change(input, { target: { value: 'newer draft' } });
    fireEvent.submit(input.closest('form')!);
    expect(input).toHaveValue('');
    fireEvent.change(input, { target: { value: 'typed while pending' } });
    await act(async () => {
      resolve(false);
      await pending;
    });
    expect(input).toHaveValue('typed while pending');
    expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument();
  });

  it('restores the interruption marker after a queued interruption is refused', async () => {
    const results = [Promise.resolve(false), Promise.resolve(true), Promise.resolve(false)];
    const { handleSubmit, input, rerender } = renderComposer(
      '',
      () => results.shift()!,
      undefined,
      ChatState.Streaming
    );
    fireEvent.change(input, { target: { value: 'stop' } });
    fireEvent.submit(input.closest('form')!);
    rerender(ChatState.Idle);
    await act(async () => {});
    expect(handleSubmit).toHaveBeenCalledTimes(1);
    fireEvent.change(input, { target: { value: 'continue' } });
    fireEvent.submit(input.closest('form')!);
    await act(async () => {});
    rerender(ChatState.Streaming);
    rerender(ChatState.Idle);
    await act(async () => {});
    expect(handleSubmit.mock.calls.map(([submitted]) => submitted.msg)).toEqual([
      'stop',
      'continue',
      'stop',
    ]);
  });

  it('restores earlier refused attachments without overwriting the newer draft', async () => {
    let resolveFirst!: (ok: boolean) => void;
    let resolveSecond!: (ok: boolean) => void;
    const first = new Promise<boolean>((r) => (resolveFirst = r));
    const second = new Promise<boolean>((r) => (resolveSecond = r));
    const handleSubmit = vi.fn().mockReturnValueOnce(first).mockReturnValueOnce(second);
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
              handleSubmit={handleSubmit}
              chatState={ChatState.Idle}
              hasActiveRun={false}
              initialValue="first"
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
    const form = screen.getByRole('textbox').closest('form')!;
    fireEvent.submit(form);
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'second' } });
    fireEvent.submit(form);
    await act(async () => {
      resolveFirst(false);
      await first;
    });
    expect(screen.getByText('a.txt')).toBeInTheDocument();
    expect(screen.getByRole('textbox')).toHaveValue('');
    await act(async () => {
      resolveSecond(false);
      await second;
    });
    expect(screen.getByRole('textbox')).toHaveValue('second');
    expect(screen.getByText('a.txt')).toBeInTheDocument();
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
});
