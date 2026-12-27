export const API_BASE = '';

/** fetch with a hard timeout so a hung request can't stall a polling loop. */
export async function fetchWithTimeout(url: string, init: RequestInit = {}, timeoutMs = 10_000): Promise<Response> {
  return fetch(url, { ...init, signal: AbortSignal.timeout(timeoutMs) });
}

export function parseErrorMessage(text: string, fallback: string): string {
  try {
    const json = JSON.parse(text);
    if (json.error) return json.error;
  } catch {}
  return text || fallback;
}
