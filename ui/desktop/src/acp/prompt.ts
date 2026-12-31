import { methods, type ContentBlock, type PromptResponse } from '@agentclientprotocol/sdk/unstable';
import type {
  SteerSessionRequest_unstable,
  SteerSessionResponse_unstable,
} from '@aaif/goose-acp-client';
import type { Message } from '../types/message';
import { getAcpClient } from './acpConnection';
import type { GooseAcpClient } from './gooseAcpClient';
import { AcpClientAcquireError } from './errors';
const requireAcpClient = () =>
  getAcpClient().catch((error) => Promise.reject(new AcpClientAcquireError(error)));

/** Waits until a connected ACP client is available before a prompt is dispatched. */
export function acquireAcpPromptClient(): Promise<GooseAcpClient> {
  return requireAcpClient();
}

export async function acpPromptSession(
  sessionId: string,
  message: Message
): Promise<PromptResponse> {
  const client = await requireAcpClient();
  return client.connection.agent.request(methods.agent.session.prompt, {
    sessionId,
    prompt: messageToAcpPromptContent(message),
  });
}

export async function acpCancelPrompt(
  sessionId: string,
  activeRunId?: string | null
): Promise<void> {
  const client = await getAcpClient();
  await client.connection.agent.notify(methods.agent.session.cancel, {
    sessionId,
    ...(activeRunId ? { _meta: { goose: { activeRunId } } } : {}),
  });
}

export async function acpSteerSession(
  sessionId: string,
  message: Message,
  expectedRunId: string
): Promise<SteerSessionResponse_unstable> {
  const client = await requireAcpClient();
  return client.goose.sessionSteer_unstable({
    sessionId,
    expectedRunId,
    prompt: messageToAcpPromptContent(message) as unknown as SteerSessionRequest_unstable['prompt'],
  });
}

export function messageToAcpPromptContent(message: Message): ContentBlock[] {
  const prompt: ContentBlock[] = [];

  for (const content of message.content) {
    switch (content.type) {
      case 'text':
        if (content.text.trim()) {
          prompt.push({
            type: 'text',
            text: content.text,
          });
        }
        break;
      case 'image':
        prompt.push({
          type: 'image',
          data: content.data,
          mimeType: content.mimeType,
          ...(content._meta ? { _meta: content._meta } : {}),
          ...(content.annotations ? { annotations: content.annotations } : {}),
        });
        break;
    }
  }

  return prompt;
}
