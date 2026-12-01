import { keyStore } from "@/lib/auth/key-store";

/** Where the API lives. Empty means the same origin as the console. */
const BASE = process.env.NEXT_PUBLIC_API_BASE ?? "";

export class ApiError extends Error {
  constructor(
    readonly status: number,
    message: string,
    readonly type?: string,
  ) {
    super(message);
    this.name = "ApiError";
  }

  get unauthorized() {
    return this.status === 401;
  }

  get forbidden() {
    return this.status === 403;
  }
}

interface RequestOptions {
  method?: "GET" | "POST" | "PUT" | "DELETE";
  /** Sent as JSON, unless it is a string, which is sent as is (NDJSON). */
  body?: unknown;
  signal?: AbortSignal;
}

export async function request<T>(path: string, options: RequestOptions = {}): Promise<T> {
  const headers: Record<string, string> = {};
  const key = keyStore.get();
  if (key) headers.Authorization = `Bearer ${key}`;
  let body: string | undefined;
  if (options.body !== undefined) {
    headers["Content-Type"] = "application/json";
    body = typeof options.body === "string" ? options.body : JSON.stringify(options.body);
  }

  let response: Response;
  try {
    response = await fetch(`${BASE}${path}`, { method: options.method ?? "GET", headers, body, signal: options.signal });
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") throw cause;
    throw new ApiError(0, "Could not reach the node. Check that it is running.");
  }

  const text = await response.text();
  let data: unknown = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    // A non-JSON body is only expected on gateway errors; fall through.
  }
  if (!response.ok) {
    const error = (data as { error?: { reason?: string; type?: string } } | null)?.error;
    throw new ApiError(response.status, error?.reason ?? `Request failed with status ${response.status}`, error?.type);
  }
  return data as T;
}

/** Index names come from user input; keep them from changing the path. */
export const segment = (value: string) => encodeURIComponent(value);
