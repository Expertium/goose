import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { useAudioRecorder } from '../hooks/useAudioRecorder';
import type { DroppedFile } from '../hooks/useFileDrop';
import { IntlTestWrapper } from '../i18n/test-utils';
import { ChatState } from '../types/chatState';
import type { UserInput } from '../types/message';
import { LocalMessageStorage } from '../utils/localMessageStorage';
import ChatInput from './ChatInput';
import { invalidateContextReportsForConfigChange, prefetchContextReport } from '../acp/contextReport';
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
vi.mock('../acp/contextReport', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../acp/contextReport')>();
  return { ...actual, prefetchContextReport: vi.fn() };
});

let nextSessionId = 0;
const throwRefusal = () => {
  throw new Error('no');
};
let queueBlockedForTest = false;
const NON_SUBMIT_DICTATION =
  'do not submit|should I submit?|submit?|submit!|"submit"|(do not) submit|please submit|submit once ready|ordinary dictation';
function renderComposer(
  draft: string,
  result?: () => boolean | void | Promise<boolean | void>,
  droppedFiles?: DroppedFile[],
  sessionId: string | null = `test-session-${++nextSessionId}`,
  restoredInput?: UserInput,
  draftRef?: { current: string },
  onFilesRestored?: (files: DroppedFile[]) => void,
  chatState = ChatState.Idle
) {
  const handleSubmit = vi.fn((_input: UserInput) => result?.());
  const renderWithState = (restored = restoredInput, value = draft, state = chatState) => (
    <IntlTestWrapper>
      <TooltipProvider>
        <ChatInput
          sessionId={sessionId}
          handleSubmit={handleSubmit}
          hasActiveRun={false}
          chatState={state}
          queueProcessingBlocked={queueBlockedForTest}
          initialValue={value}
          restoredInput={restored}
          setView={vi.fn()}
          workingDir="/tmp"
          onWorkingDirChange={vi.fn()}
          droppedFiles={droppedFiles}
          onFilesRestored={onFilesRestored}
          draftRef={draftRef}
        />
      </TooltipProvider>
    </IntlTestWrapper>
  );
  const { rerender, unmount } = render(renderWithState());

  const transcribe = (text: string) => {
    const [options] = vi.mocked(useAudioRecorder).mock.lastCall!;
    act(() => options.onTranscription(text));
  };

  return {
    handleSubmit,
    transcribe,
    input: screen.getAllByRole('textbox').pop()!,
    rerender: (restored = restoredInput, value = draft, state = chatState) =>
      rerender(renderWithState(restored, value, state)),
    unmount,
  };
}

const imageFile = () => new File([], 'a', { type: 'image/png' });
const submitDraft = (input: Element, value?: string) => {
  if (value !== undefined) fireEvent.change(input, { target: { value } });
  fireEvent.submit(input.closest('form')!);
};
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

  it('prefetches the context report only for the active session', () => {
    vi.mocked(prefetchContextReport).mockClear();
    const renderWithActive = (isActiveSession: boolean) => (
      <IntlTestWrapper>
        <TooltipProvider>
          <ChatInput
            sessionId="session-1"
            isActiveSession={isActiveSession}
            handleSubmit={vi.fn()}
            hasActiveRun={false}
            chatState={ChatState.Idle}
            initialValue=""
            setView={vi.fn()}
            totalTokens={1500}
            workingDir="/repo"
            onWorkingDirChange={vi.fn()}
          />
        </TooltipProvider>
      </IntlTestWrapper>
    );

    const { rerender, unmount } = render(renderWithActive(false));
    expect(prefetchContextReport).not.toHaveBeenCalled();

    rerender(renderWithActive(true));
    expect(prefetchContextReport).toHaveBeenCalledWith('session-1', 1500, expect.any(String));

    act(() => {
      invalidateContextReportsForConfigChange();
    });
    expect(prefetchContextReport).toHaveBeenCalledTimes(2);
    unmount();
  });

  it.each(['submit', 'submit.', ' \nSuBmIt.\t '])('sends the current draft for %j', (text) => {
    const { handleSubmit, transcribe } = renderComposer('existing draft');
    transcribe(text);
    expect(handleSubmit).toHaveBeenCalledExactlyOnceWith({ msg: 'existing draft', images: [] });
  });
  it.each([
    ['sync false', () => false],
    ['sync throw', throwRefusal],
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
    rerender(restoredInput, restoredInput.msg);
    expect(input).toHaveValue('Run more');
    await waitFor(() => expect(screen.getAllByAltText(/Pasted image/)).toHaveLength(2));
  });
  it.each([
    ['b', 'abc', 'b\nabc'],
    ['old\nnew', 'new', 'old\nnew\nnew'],
    ['hello world', 'hello', 'hello world\nhello'],
    ['same', 'same', 'same'],
    ['hello', '', 'hello'],
  ])('merges refused draft with newer text', async (draft, current, expected) => {
    let resolve!: (ok: boolean) => void;
    const { input } = renderComposer(draft, () => new Promise<boolean>((r) => (resolve = r)));
    void submitDraft(input);
    if (!current) fireEvent.change(input, { target: { value: 'x' } });
    fireEvent.change(input, { target: { value: current } });
    await act(async () => resolve(false));
    expect(input).toHaveValue(expected);
    localStorage.setItem('goose-chat-history', `[{"content":"older","timestamp":${Date.now()}}]`);
    fireEvent.keyDown(input, { key: 'ArrowUp', ctrlKey: true });
    expect(input).toHaveValue(expected);
  });

  it('restores merged text, images and files after refused session submits while unmounted', async () => {
    const resolvers: ((ok: boolean) => void)[] = [];
    const pending = () => new Promise<boolean>((resolve) => resolvers.push(resolve));
    const parent: DroppedFile = { id: 'p', path: '/p', name: 'p', type: 't', isImage: false };
    const newer: DroppedFile = { ...parent, id: 'n', path: '/n', name: 'n' };
    const restored = vi.fn();
    const args = [undefined, undefined, restored] as const;
    const { input, unmount } = renderComposer('draft', pending, [parent], 's1', ...args);
    fireEvent.paste(input, { clipboardData: { files: [imageFile()] } });
    await waitFor(() => expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument());
    void (submitDraft(input), submitDraft(input, 'second'), unmount());
    await act(async () => (resolvers[0](false), resolvers[1](false)));
    localStorage.setItem('goose-chat-history', `[{"content":"x","timestamp":${Date.now()}}]`);
    expect(LocalMessageStorage.addMessage('x')).toEqual({ id: expect.any(String), created: false });
    const first = LocalMessageStorage.addMessage('older');
    expect(LocalMessageStorage.addMessage('older')).toEqual({ id: first?.id, created: false });
    const next = renderComposer('', pending, [newer], 's1', ...args);
    fireEvent.keyDown(next.input, { key: 'ArrowUp', ctrlKey: true });
    expect(next.input).toHaveValue('draft\nsecond');
    expect(restored).toHaveBeenCalledWith([parent, newer]);
    expect(screen.getByAltText(/Pasted image/)).toBeInTheDocument();
  });
  it('orders unmounted refused drafts and restores late failures after remount', async () => {
    const resolvers: ((ok: boolean) => void)[] = [];
    const pending = () => new Promise<boolean>((resolve) => resolvers.push(resolve));
    const { input, unmount } = renderComposer('first', pending, undefined, 's');
    void (submitDraft(input), submitDraft(input, 'second'));
    void (fireEvent.change(input, { target: { value: 'third' } }), unmount());
    await act(async () => (resolvers[0](false), resolvers[1](false)));
    expect(renderComposer('', undefined, undefined, 's').input).toHaveValue('first\nsecond\nthird');
    const late = renderComposer('late', pending, undefined, 's3');
    void (submitDraft(late.input), late.unmount());
    const next = renderComposer('', pending, undefined, 's3');
    fireEvent.change(next.input, { target: { value: 'second' } });
    await act(async () => resolvers[2](false));
    expect(next.input).toHaveValue('late\nsecond');
  });
  it('resubmits a queued message after a replay blocker clears', async () => {
    const pending = vi.fn().mockReturnValueOnce(false).mockReturnValueOnce(true);
    const { input, rerender } = renderComposer('queued', pending);
    rerender(undefined, 'queued', ChatState.Streaming);
    fireEvent.submit(input.closest('form')!);
    rerender(undefined, '', ChatState.Idle);
    await waitFor(() => expect(pending).toHaveBeenCalledTimes(1));
    queueBlockedForTest = true;
    rerender(undefined, '', ChatState.Idle);
    queueBlockedForTest = false;
    rerender(undefined, '', ChatState.Idle);
    await waitFor(() => expect(pending).toHaveBeenCalledTimes(2));
  });
  it('keeps shared history and refused draft identity across identical submits', async () => {
    const resolvers: ((ok: boolean) => void)[] = [];
    const pending = () => new Promise<boolean>((r) => resolvers.push(r));
    const { input, rerender } = renderComposer('hello', pending);
    void (submitDraft(input), submitDraft(input, 'hello'));
    await act(async () => (resolvers[0](false), resolvers[1](true)));
    expect(LocalMessageStorage.getRecentMessages()).toContain('hello');
    rerender(undefined, 'queued', ChatState.Streaming);
    fireEvent.submit(input.closest('form')!);
    rerender(undefined, '', ChatState.Idle);
    await act(async () => {});
    submitDraft(input, 'queued');
    await act(async () => (resolvers[2](false), resolvers[3](true)));
    expect(LocalMessageStorage.getRecentMessages()).toContain('queued');
    const dup = renderComposer('same', pending);
    void (submitDraft(dup.input), submitDraft(dup.input, 'same'));
    await act(async () => (resolvers[4](false), resolvers[5](false)));
    expect(dup.input).toHaveValue('same');
    const rev = renderComposer('first', pending);
    void (submitDraft(rev.input), submitDraft(rev.input, 'second'));
    for (const i of [7, 6]) await act(async () => resolvers[i](false));
    expect(rev.input).toHaveValue('first\nsecond');
  });
  it.each([
    { sent: 'old', draft: 'new', expected: 'old\nnew' },
    { sent: 'old\nnew', draft: 'new', expected: 'old\nnew\nnew', edited: true },
  ])('unmounted Hub failure merges draft $draft', async ({ sent, draft, expected, edited }) => {
    let resolve!: (ok: boolean) => void;
    const draftRef = { current: '' };
    const pending = () => new Promise<boolean>((r) => (resolve = r));
    const { input, unmount } = renderComposer('', pending, undefined, null, undefined, draftRef);
    submitDraft(input, sent);
    if (edited) fireEvent.change(input, { target: { value: draft } });
    unmount();
    draftRef.current = draft;
    await act(async () => resolve(false));
    expect(draftRef.current).toBe(expected);
    draftRef.current = 'newer';
    const next = renderComposer('', pending, undefined, null, undefined, draftRef);
    expect(next.input).toHaveValue(`${expected}\nnewer`);
  });
  it.each(NON_SUBMIT_DICTATION.split('|'))('leaves %j in the draft', (text) => {
    const { handleSubmit, transcribe, input } = renderComposer('existing draft');
    transcribe(text);
    expect(input).toHaveValue(`existing draft ${text}`);
    expect(handleSubmit).not.toHaveBeenCalled();
  });
  it('keeps remounted drafts without duplicating prefilled or loading images', async () => {
    const first = renderComposer('Run', undefined, undefined, 'pf');
    void (fireEvent.change(first.input, { target: { value: 'Run more' } }), first.unmount());
    const edited = renderComposer('Run', undefined, undefined, 'pf');
    expect(edited.input).toHaveValue('Run more');
    void (fireEvent.change(edited.input, { target: { value: 'Run' } }), edited.unmount());
    expect(renderComposer('Run', undefined, undefined, 'pf').input).toHaveValue('Run');
    const c = renderComposer('old', undefined, undefined, 'r', { msg: 'old', images: [] });
    c.rerender(undefined, '');
    void (fireEvent.paste(c.input, { clipboardData: { files: [imageFile()] } }), c.unmount());
    const next = renderComposer('', undefined, undefined, 'r');
    expect(next.input).toHaveValue('old');
    expect(document.querySelector('.animate-spin')).not.toBeInTheDocument();
    fireEvent.submit(next.input.closest('form')!);
    expect(next.handleSubmit).toHaveBeenCalledWith({ msg: 'old', images: [] });
    renderComposer('prefilled', undefined, undefined, 'prefilled').unmount();
    LocalMessageStorage.addMessage('older');
    const history = renderComposer('prefilled', undefined, undefined, 'prefilled');
    fireEvent.keyDown(history.input, { key: 'ArrowUp', ctrlKey: true });
    expect(history.input).toHaveValue('older');

    const u = renderComposer('u', () => Promise.resolve(false), undefined, 'h0');
    await act(async () => (fireEvent.submit(u.input.closest('form')!), u.unmount()));
    expect(renderComposer('', undefined, undefined, 'h0').input).toHaveValue('u');
  });
  it('leaves an empty draft empty when asked to submit', () => {
    const { handleSubmit, transcribe, input } = renderComposer('');
    transcribe('submit');
    expect(input).toHaveValue('');
    expect(handleSubmit).not.toHaveBeenCalled();
  });
  it('merges a rejected draft with newer typing', async () => {
    let reject!: (ok: boolean) => void;
    const { handleSubmit, input } = renderComposer('direct');
    handleSubmit.mockReturnValueOnce(new Promise<boolean>((r) => (reject = r)));
    fireEvent.submit(input.closest('form')!);
    fireEvent.change(input, { target: { value: 'new' } });
    reject(false);
    await waitFor(() => expect(input).toHaveValue('direct\nnew'));
  });
});
