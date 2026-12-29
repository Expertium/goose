interface StoredMessage {
  id: string;
  content: string;
  timestamp: number;
}

const STORAGE_KEY = 'goose-chat-history';
const MAX_MESSAGES = 500;
const EXPIRY_DAYS = 30;

export class LocalMessageStorage {
  private static getStoredMessages(): StoredMessage[] {
    try {
      const stored = localStorage.getItem(STORAGE_KEY);
      if (!stored) return [];

      const storedMessages = JSON.parse(stored) as StoredMessage[];
      const missingId = storedMessages.some((msg) => !msg.id);
      const messages = storedMessages.map((msg) =>
        msg.id ? msg : { ...msg, id: globalThis.crypto.randomUUID() }
      );
      const now = Date.now();
      const expiryTime = now - EXPIRY_DAYS * 24 * 60 * 60 * 1000;

      // Filter out expired messages and limit to max count
      const validMessages = messages
        .filter((msg) => msg.timestamp > expiryTime)
        .slice(-MAX_MESSAGES);

      // If we filtered any messages, update storage
      if (missingId || validMessages.length !== messages.length) {
        this.setStoredMessages(validMessages);
      }

      return validMessages;
    } catch (error) {
      console.error('Error reading message history:', error);
      return [];
    }
  }

  private static setStoredMessages(messages: StoredMessage[]) {
    try {
      localStorage.setItem(STORAGE_KEY, JSON.stringify(messages));
    } catch (error) {
      console.error('Error saving message history:', error);
    }
  }

  static addMessage(content: string): { id: string; created: boolean } | null {
    if (!content.trim()) return null;

    const messages = this.getStoredMessages();
    const last = messages[messages.length - 1];
    // Don't add duplicate of last message
    if (last?.content === content) return { id: last.id, created: false };
    const id = globalThis.crypto.randomUUID();
    messages.push({ id, content, timestamp: Date.now() });

    // Keep only the most recent MAX_MESSAGES
    const validMessages = messages.slice(-MAX_MESSAGES);

    this.setStoredMessages(validMessages);
    return { id, created: true };
  }
  static removeMessage(id: string) {
    const messages = this.getStoredMessages();
    const index = messages.findIndex((message) => message.id === id);
    if (index === -1) return;
    messages.splice(index, 1);
    this.setStoredMessages(messages);
  }

  static getRecentMessages(): string[] {
    const contents: string[] = [];
    for (const message of this.getStoredMessages().reverse()) {
      if (contents[contents.length - 1] !== message.content) contents.push(message.content);
    }
    return contents;
  }

  static clearHistory() {
    localStorage.removeItem(STORAGE_KEY);
  }
}
