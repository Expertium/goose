export const ACP_REQUEST_TIMEOUT_MS = 10_000;

/**
 * Rejects if an ACP request does not settle within the timeout. The SDK request
 * itself is not aborted, so its late result is ignored and its rejection consumed.
 */
export function withAcpRequestTimeout<T>(request: Promise<T>, label: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${label} timed out`)), ACP_REQUEST_TIMEOUT_MS);
  });
  return Promise.race([request, timeout]).finally(() => {
    if (timer !== undefined) clearTimeout(timer);
  });
}