export const ACP_REQUEST_TIMEOUT_MS = 10_000;

export function withAcpRequestTimeout<T>(request: Promise<T>, label: string): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => {
      reject(new Error(`${label} timed out after ${ACP_REQUEST_TIMEOUT_MS}ms`));
    }, ACP_REQUEST_TIMEOUT_MS);

    request.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      }
    );
  });
}
