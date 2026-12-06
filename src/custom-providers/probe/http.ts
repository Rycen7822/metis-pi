import http from "node:http";
import https from "node:https";
import { Readable } from "node:stream";

export const PROBE_TIMEOUT_MS = 10_000;
export const PROBE_CONCURRENCY = 6;
const MAX_REDIRECTS = 5;
const DEFAULT_BODY_TIMEOUT_MS = 30_000;
const REDIRECT_STATUSES = new Set([301, 302, 303, 307, 308]);
const FETCH_BLOCKED_PORTS = new Set([
  1, 7, 9, 11, 13, 15, 17, 19, 20, 21, 22, 23, 25, 37, 42, 43, 53, 69, 77, 79, 87, 95, 101, 102, 103, 104, 109,
  110, 111, 113, 115, 117, 119, 123, 135, 137, 139, 143, 161, 179, 389, 427, 465, 512, 513, 514, 515, 526, 530,
  531, 532, 540, 548, 554, 556, 563, 587, 601, 636, 989, 990, 993, 995, 1719, 1720, 1723, 2049, 3659, 4045, 4190,
  5060, 5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697, 10080,
]);

export type HttpErrorKind = "timeout" | "dns" | "connect" | "abort";

export class HttpError extends Error {
  readonly kind: HttpErrorKind;
  readonly url: string;
  readonly code?: string;
  constructor(kind: HttpErrorKind, url: string, message: string, code?: string) {
    super(message);
    this.name = "HttpError";
    this.kind = kind;
    this.url = url;
    this.code = code;
  }
}

export interface ProbeHttpResponse {
  ok: boolean;
  status: number;
  statusText: string;
  url: string;
  body: string;
  credentialsWithheldFrom?: string;
}

export interface ProbeRequestOptions {
  method?: string;
  headers?: Record<string, string>;
  body?: string;
  timeoutMs?: number;
  bodyTimeoutMs?: number;
  signal?: AbortSignal;
  stripHeadersOnCrossOrigin?: readonly string[];
}

function defaultPort(url: URL): string {
  return url.port || (url.protocol === "https:" ? "443" : "80");
}

export function mayForwardCredentials(from: URL, to: URL): boolean {
  if (from.hostname.toLowerCase() !== to.hostname.toLowerCase()) return false;
  if (from.protocol === to.protocol) return defaultPort(from) === defaultPort(to);
  return from.protocol === "http:" && to.protocol === "https:" && defaultPort(from) === "80" && defaultPort(to) === "443";
}

function sendWithNodeHttp(
  url: URL,
  init: { method: string; headers: Record<string, string>; body?: string; signal: AbortSignal },
): Promise<Response> {
  return new Promise((resolve, reject) => {
    const transport = url.protocol === "https:" ? https : http;
    const req = transport.request(
      url,
      {
        method: init.method,
        headers: { ...init.headers, "accept-encoding": "identity" },
        signal: init.signal,
        agent: false,
      },
      (res) => {
        const headers = new Headers();
        for (const [name, value] of Object.entries(res.headers)) {
          for (const item of Array.isArray(value) ? value : value === undefined ? [] : [value]) {
            headers.append(name, item);
          }
        }
        const status = res.statusCode ?? 502;
        const bodiless = status === 204 || status === 205 || status === 304;
        if (bodiless) res.resume();
        try {
          resolve(
            new Response(bodiless ? null : (Readable.toWeb(res) as ReadableStream), {
              status,
              statusText: res.statusMessage ?? "",
              headers,
            }),
          );
        } catch (error) {
          res.destroy();
          reject(error);
        }
      },
    );
    req.on("error", reject);
    req.end(init.body);
  });
}

function sendOnce(
  url: string,
  init: { method: string; headers: Record<string, string>; body?: string; signal: AbortSignal },
): Promise<Response> {
  const target = new URL(url);
  if (target.port && FETCH_BLOCKED_PORTS.has(Number(target.port))) return sendWithNodeHttp(target, init);
  return fetch(url, { ...init, redirect: "manual" });
}

function extractErrorCode(error: unknown): string | undefined {
  const seen = new Set<unknown>();
  let current: unknown = error;
  while (current && typeof current === "object" && !seen.has(current)) {
    seen.add(current);
    const rec = current as { code?: unknown; errors?: unknown[]; cause?: unknown };
    if (typeof rec.code === "string" && rec.code) return rec.code;
    if (Array.isArray(rec.errors) && rec.errors.length > 0) {
      const nested = extractErrorCode(rec.errors[0]);
      if (nested) return nested;
    }
    current = rec.cause;
  }
  return undefined;
}

function toHttpError(error: unknown, url: string, timedOut: boolean, timeoutMs: number, callerAborted: boolean): HttpError {
  if (callerAborted) return new HttpError("abort", url, "Request cancelled", "ABORT_ERR");
  const code = extractErrorCode(error);
  if (timedOut || code === "UND_ERR_CONNECT_TIMEOUT" || code === "ETIMEDOUT" || code === "UND_ERR_HEADERS_TIMEOUT") {
    return new HttpError("timeout", url, `timed out after ${timeoutMs / 1000}s: ${url}`, code);
  }
  if (code === "ENOTFOUND" || code === "EAI_AGAIN") {
    let host = url;
    try {
      host = new URL(url).hostname;
    } catch {
      // Keep raw URL.
    }
    return new HttpError("dns", url, `cannot resolve host "${host}" (${code})`, code);
  }
  const msg = error instanceof Error ? error.message : String(error);
  const detail = [code, msg && msg !== "fetch failed" && msg !== code ? msg : ""].filter(Boolean).join(" — ");
  return new HttpError("connect", url, `could not connect to ${url}${detail ? ` (${detail})` : ""}`, code);
}

export async function probeRequest(url: string, options: ProbeRequestOptions = {}): Promise<ProbeHttpResponse> {
  const timeoutMs = options.timeoutMs ?? PROBE_TIMEOUT_MS;
  const bodyTimeoutMs = options.bodyTimeoutMs ?? DEFAULT_BODY_TIMEOUT_MS;
  const controller = new AbortController();
  let timedOut = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let bodyTimer: ReturnType<typeof setTimeout> | undefined;

  const onCallerAbort = () => controller.abort(options.signal?.reason);
  if (options.signal) {
    if (options.signal.aborted) throw new HttpError("abort", url, "Request cancelled", "ABORT_ERR");
    options.signal.addEventListener("abort", onCallerAbort, { once: true });
  }

  const armHeaderTimer = () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      timedOut = true;
      controller.abort();
    }, timeoutMs);
    timer.unref?.();
  };

  let currentUrl = url;
  let method = options.method ?? "GET";
  let body = options.body;
  let headers: Record<string, string> = { ...(options.headers ?? {}) };
  let credentialsWithheldFrom: string | undefined;
  const stripSet = new Set((options.stripHeadersOnCrossOrigin ?? []).map((h) => h.toLowerCase()));

  try {
    let response: Response | undefined;
    for (let hop = 0; hop <= MAX_REDIRECTS; hop++) {
      armHeaderTimer();
      response = await sendOnce(currentUrl, { method, headers, body, signal: controller.signal });
      if (!REDIRECT_STATUSES.has(response.status)) break;
      const location = response.headers.get("location");
      if (!location || hop === MAX_REDIRECTS) break;
      await response.body?.cancel().catch(() => {});
      const prevUrl = new URL(currentUrl);
      const nextUrl = new URL(location, prevUrl);
      if (nextUrl.protocol !== "http:" && nextUrl.protocol !== "https:") break;
      if (stripSet.size > 0 && !mayForwardCredentials(prevUrl, nextUrl)) {
        const filtered: Record<string, string> = {};
        let stripped = false;
        for (const [key, value] of Object.entries(headers)) {
          if (stripSet.has(key.toLowerCase())) stripped = true;
          else filtered[key] = value;
        }
        headers = filtered;
        if (stripped) credentialsWithheldFrom = nextUrl.origin;
      }
      if (response.status === 303 || ((response.status === 301 || response.status === 302) && method === "POST")) {
        method = "GET";
        body = undefined;
      }
      currentUrl = nextUrl.toString();
    }
    clearTimeout(timer);
    if (!response) throw new HttpError("connect", currentUrl, `no response from ${currentUrl}`);
    bodyTimer = setTimeout(() => {
      timedOut = true;
      controller.abort();
    }, bodyTimeoutMs);
    bodyTimer.unref?.();
    const text = await response.text();
    return {
      ok: response.ok,
      status: response.status,
      statusText: response.statusText,
      url: currentUrl,
      body: text,
      ...(credentialsWithheldFrom ? { credentialsWithheldFrom } : {}),
    };
  } catch (error) {
    if (error instanceof HttpError) throw error;
    throw toHttpError(error, currentUrl, timedOut, timeoutMs, options.signal?.aborted === true);
  } finally {
    clearTimeout(timer);
    clearTimeout(bodyTimer);
    options.signal?.removeEventListener("abort", onCallerAbort);
  }
}

export async function authedRequest(
  url: string,
  apiKey: string | undefined,
  options: ProbeRequestOptions = {},
  authOptions: { allowAlternative?: boolean } = {},
): Promise<ProbeHttpResponse> {
  const baseHeaders = { ...(options.headers ?? {}) };
  const authHeaders: Record<string, string> = apiKey
    ? { ...baseHeaders, authorization: `Bearer ${apiKey}` }
    : baseHeaders;
  const first = await probeRequest(url, {
    ...options,
    headers: authHeaders,
    stripHeadersOnCrossOrigin: ["authorization", "x-api-key", "x-goog-api-key"],
  });
  if (first.ok || !apiKey || !authOptions.allowAlternative || (first.status !== 401 && first.status !== 403)) {
    return first;
  }
  const altHeaders = url.includes("googleapis.com")
    ? { ...baseHeaders, "x-goog-api-key": apiKey }
    : { ...baseHeaders, "x-api-key": apiKey, "anthropic-version": "2023-06-01" };
  const second = await probeRequest(url, {
    ...options,
    headers: altHeaders,
    stripHeadersOnCrossOrigin: ["authorization", "x-api-key", "x-goog-api-key"],
  });
  return second.ok ? second : first;
}

export function parseJsonBody(body: string): { value: unknown } | null {
  const trimmed = body.trim();
  if (!trimmed || (trimmed[0] !== "{" && trimmed[0] !== "[")) return null;
  try {
    return { value: JSON.parse(trimmed) };
  } catch {
    return null;
  }
}

export function bodySnippet(body: string, maxLen = 120): string {
  const clean = body.replace(/\s+/g, " ").trim();
  return clean.length > maxLen ? `${clean.slice(0, maxLen - 1)}…` : clean;
}
