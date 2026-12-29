import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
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

let nextSessionId = 0;
function renderComposer(
  draft: string,
  result?: () => boolean | void | Promise<boolean | void>,
  droppedFiles?: DroppedFile[],
  chatState = ChatState.Idle,
  sessionId: string | null = `test-session-${++nextSessionId}`,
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

const imageFile = () => new File([], 'a', { type: 'image/png' });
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

  it.each(['submit', 'submit.', ' \nSuBmIt.\t '])('sends the current draft for %j', (text) => {
    const { handleSubmit, transcribe } = renderComposer('existing draft');
    transcribe(text);
    expect(handleSubmit).toHaveBeenCalledExactlyOnceWith({ msg: 'existing draft', images: [] });
  });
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
    const { rerender, input } = renderComposer('');
    fireEvent.change(input, { target: { value: 'Run more' } });
    fireEvent.paste(input, { clipboardData: { files: [imageFile()] } });
    await waitFor(() => expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument());
    rerender(ChatState.Idle, restoredInput, restoredInput.msg);
    expect(input).toHaveValue('Run more');
    await waitFor(() => expect(screen.getAllByAltText(/Pasted image/)).toHaveLength(2));
  });
  it('merges a refused draft that is only a substring of newer text', async () => {
    let resolve!: (ok: boolean) => void;
    const { input } = renderComposer('b', () => new Promise<boolean>((r) => (resolve = r)));
    fireEvent.submit(input.closest('form')!);
    fireEvent.change(input, { target: { value: 'abc' } });
    await act(async () => resolve(false));
    expect(input).toHaveValue('b\nabc');
  });
  it('restores merged text, images and files after refused session submits while unmounted', async () => {
    const resolvers: ((ok: boolean) => void)[] = [];
    const pending = () => new Promise<boolean>((resolve) => resolvers.push(resolve));
    const parent: DroppedFile = { id: 'p', path: '/p', name: 'p', type: 't', isImage: false };
    const restored = vi.fn();
    const args = [undefined, undefined, undefined, restored] as const;
    const { input, unmount } = renderComposer('draft', pending, [parent], undefined, 's1', ...args);
    fireEvent.paste(input, { clipboardData: { files: [imageFile()] } });
    await waitFor(() => expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument());
    const form = input.closest('form')!;
    fireEvent.submit(form);
    fireEvent.change(input, { target: { value: 'second' } });
    fireEvent.submit(form);
    unmount();
    await act(async () => resolvers[0](false));
    await act(async () => resolvers[1](false));
    localStorage.setItem('goose-chat-history', `[{"content":"x","timestamp":${Date.now()}}]`);
    const legacy = LocalMessageStorage.addMessage('x');
    expect(legacy).toEqual({ id: expect.any(String), created: false });
    LocalMessageStorage.removeMessage(legacy!.id);
    const first = LocalMessageStorage.addMessage('older');
    const retry = LocalMessageStorage.addMessage('older');
    expect(retry).toEqual({ id: first?.id, created: false });
    if (retry?.created) LocalMessageStorage.removeMessage(retry.id);
    const next = renderComposer('', pending, [], ChatState.Idle, 's1', ...args);
    fireEvent.keyDown(next.input, { key: 'ArrowUp', ctrlKey: true });
    expect(next.input).toHaveValue('draft\nsecond');
    expect(restored).toHaveBeenCalledWith([parent]);
    expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument();
  });
  it('orders an unmounted refused draft before newer typed text', async () => {
    let resolve!: (ok: boolean) => void;
    const wait = () => new Promise<boolean>((r) => (resolve = r));
    const { input, unmount } = renderComposer('first', wait, undefined, undefined, 's2');
    fireEvent.submit(input.closest('form')!);
    fireEvent.change(input, { target: { value: 'second' } });
    unmount();
    await act(async () => resolve(false));
    const next = renderComposer('', undefined, undefined, ChatState.Idle, 's2');
    expect(next.input).toHaveValue('first\nsecond');
  });
  it.each([
    ['new', 'old\nnew'],
    ['', 'old'],
  ])('unmounted Hub failure merges draft %j', async (draft, expected) => {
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
    draftRef.current = 'newer';
    const next = renderHub(pending, draftRef);
    expect(next.input).toHaveValue(`${expected}\nnewer`);
  });
  it.each(
    'do not submit|should I submit?|submit?|submit!|"submit"|(do not) submit|please submit|submit once ready|ordinary dictation'.split(
      '|'
    )
  )('leaves %j in the draft', (text) => {
    const { handleSubmit, transcribe, input } = renderComposer('existing draft');
    transcribe(text);
    expect(input).toHaveValue(`existing draft ${text}`);
    expect(handleSubmit).not.toHaveBeenCalled();
  });
  it('does not duplicate an edited prefilled draft on remount', () => {
    const first = renderComposer('Run', undefined, undefined, undefined, 'pf');
    fireEvent.change(first.input, { target: { value: 'Run more' } });
    first.unmount();
    const next = renderComposer('Run', undefined, undefined, undefined, 'pf');
    expect(next.input).toHaveValue('Run more');
  });
  it('keeps a restored input and drops loading images on remount', () => {
    const restored = { msg: 'old', images: [] };
    const c = renderComposer('old', undefined, undefined, ChatState.Idle, 'r', restored);
    c.rerender(ChatState.Idle, undefined, '');
    fireEvent.paste(c.input, { clipboardData: { files: [imageFile()] } });
    c.unmount();
    const next = renderComposer('', undefined, undefined, ChatState.Idle, 'r');
    expect(next.input).toHaveValue('old');
    fireEvent.submit(next.input.closest('form')!);
    expect(next.handleSubmit).toHaveBeenCalledWith({ msg: 'old', images: [] });
  });
  it('leaves an empty draft empty when asked to submit', () => {
    const { handleSubmit, transcribe, input } = renderComposer('');
    transcribe('submit');

    expect(input).toHaveValue('');
    expect(handleSubmit).not.toHaveBeenCalled();
  });
});
