export enum ChatState {
  Idle = 'idle',
  Thinking = 'thinking',
  Streaming = 'streaming',
  WaitingForUserInput = 'waitingForUserInput',
  Compacting = 'compacting',
  LoadingConversation = 'loadingConversation',
  RestartingAgent = 'restartingAgent',
}

export function isTurnRunning(chatState: ChatState): boolean {
  return (
    chatState === ChatState.Thinking ||
    chatState === ChatState.Streaming ||
    chatState === ChatState.Compacting
  );
}
