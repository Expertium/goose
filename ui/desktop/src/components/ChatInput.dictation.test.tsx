import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { useState } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { AppEvents } from '../constants/events';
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
  steer?: (input: UserInput) => Promise<boolean>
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
          onSteerQueuedMessage={steer}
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
    expect(input).toHaveValue('typed while pending');
    await waitFor(() => expect(screen.getAllByAltText(/Pasted image/)).toHaveLength(2));
  });

  it('clears an untouched recipe prompt when initialValue becomes empty', () => {
    const { rerender } = renderComposer('Run the recipe');
    const input = screen.getByRole('textbox');
    rerender(ChatState.Idle, undefined, '');
    expect(input).toHaveValue('');
  });

  it.each([
    [true, ['stop', 'continue', 'stop']],
    [false, ['stop', 'continue']],
  ])('keeps queued interruption state when resuming send is %s', async (accepted, expected) => {
    const results = accepted ? [false, true, false] : [false, false];
    const { handleSubmit, input, rerender } = renderComposer(
      '',
      () => results.shift() ?? false,
      undefined,
      ChatState.Streaming
    );
    fireEvent.change(input, { target: { value: 'stop' } });
    fireEvent.submit(input.closest('form')!);
    rerender(ChatState.Idle);
    await act(async () => {});
    fireEvent.change(input, { target: { value: 'continue' } });
    fireEvent.submit(input.closest('form')!);
    await act(async () => {});
    rerender(ChatState.Streaming);
    rerender(ChatState.Idle);
    await act(async () => {});
    expect(handleSubmit.mock.calls.map(([submitted]) => submitted.msg)).toEqual(expected);
  });

  it('allows explicit send-after-stop for a requeued interruption', async () => {
    const results = [false, true];
    const { handleSubmit, input, rerender } = renderComposer(
      '',
      () => results.shift() ?? false,
      undefined,
      ChatState.Streaming
    );
    fireEvent.change(input, { target: { value: 'stop' } });
    fireEvent.submit(input.closest('form')!);
    rerender(ChatState.Idle);
    await act(async () => {});
    rerender(ChatState.Streaming);
    fireEvent.click(screen.getByTitle('Stop current processing and send this message now'));
    await act(async () => {});
    rerender(ChatState.Idle);
    await act(async () => {});
    expect(handleSubmit.mock.calls.map(([submitted]) => submitted.msg)).toEqual(['stop', 'stop']);
  });

  it.each(['queued', 'steered'])('clears pending initial message on %s accept', async (mode) => {
    const dispatch = vi.spyOn(window, 'dispatchEvent');
    const steer = mode === 'steered' ? vi.fn().mockResolvedValue(true) : undefined;
    const { input, rerender } = renderComposer(
      '',
      () => true,
      undefined,
      ChatState.Streaming,
      'test-session',
      undefined,
      steer
    );
    fireEvent.change(input, { target: { value: 'queued' } });
    fireEvent.submit(input.closest('form')!);
    if (steer) {
      fireEvent.click(screen.getByTitle('Stop current processing and send this message now'));
    } else {
      rerender(ChatState.Idle);
    }
    await act(async () => {});
    expect(dispatch).toHaveBeenCalledWith(
      expect.objectContaining({ type: AppEvents.CLEAR_INITIAL_MESSAGE })
    );
    dispatch.mockRestore();
  });

  it.each([
    ['accepted', true, 'first'],
    ['refused', false, 'first\nsecond'],
  ])(
    'preserves earlier refused drafts and attachments when the second submission is %s',
    async (_label, secondAccepted, expected) => {
      let resolveFirst!: (ok: boolean) => void;
      let resolveSecond!: (ok: boolean) => void;
      const first = new Promise<boolean>((r) => (resolveFirst = r));
      const second = new Promise<boolean>((r) => (resolveSecond = r));
      const handleSubmit = vi.fn().mockReturnValueOnce(first).mockReturnValueOnce(second);
      function Harness() {
        const [dropped, setDropped] = useState<DroppedFile[]>([
          { id: 'f1', path: '/tmp/a.txt', name: 'a.txt', type: 'text/plain', isImage: false },
        ]);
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
        resolveSecond(secondAccepted);
        await second;
      });
      await act(async () => {
        resolveFirst(false);
        await first;
      });
      expect(screen.getByRole('textbox')).toHaveValue(expected);
      expect(screen.getByText('a.txt')).toBeInTheDocument();
    }
  );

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
