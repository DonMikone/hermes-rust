// Dashboard HTTP plumbing, mirroring upstream web/src/lib/api.ts::fetchJSON, api-error.ts,
// api-conditional.ts and api-request-scope.ts.
import { hasMessage, translate } from "../i18n";

export const SESSION_HEADER = "X-Hermes-Session-Token";
export const NOT_MODIFIED = Symbol("HTTP 304 Not Modified");

/** Process-wide auth/scope state, filled by `bootstrap()` (auth.ts). */
export const auth = {
  /** URL prefix the SPA is served under ("" = host root), no trailing slash. */
  basePath: "",
  /** Loopback session token (`X-Hermes-Session-Token`); "" in gated mode (cookies). */
  token: "",
  /** Gated mode: non-loopback bind, cookie session + one-use WS tickets. */
  authRequired: false,
  /** Management profile appended as `?profile=` to profile-scoped families ("" = server's own). */
  profile: "",
};

/** Called when the server refuses our credential (401): the shell shows login / relaunch. */
let onUnauthorized: (gated: boolean) => void = () => {};
export function setUnauthorizedHandler(fn: (gated: boolean) => void): void {
  onUnauthorized = fn;
}

// upstream web/src/lib/api-request-scope.ts:7 (families this UI calls).
const PROFILE_SCOPED_PREFIXES = [
  "/api/status", "/api/gateway", "/api/analytics", "/api/skills", "/api/tools/toolsets", "/api/config",
  "/api/env", "/api/mcp", "/api/messaging/platforms", "/api/model/info", "/api/model/set",
  "/api/model/auxiliary", "/api/model/options", "/api/pairing", "/api/memory", "/api/webhooks", "/api/ops",
  "/api/logs",
];

export function withProfile(url: string, profile = auth.profile): string {
  if (!profile || /[?&]profile=/.test(url)) return url;
  const path = url.split("?")[0];
  if (!PROFILE_SCOPED_PREFIXES.some((p) => path.startsWith(p))) return url;
  return `${url}${url.includes("?") ? "&" : "?"}profile=${encodeURIComponent(profile)}`;
}

export class ApiError extends Error {
  readonly status: number;
  readonly body: string;
  readonly url: string;
  constructor(message: string, init: { status: number; body: string; url: string }) {
    super(message);
    this.name = "ApiError";
    this.status = init.status;
    this.body = init.body;
    this.url = init.url;
  }
}

/** First human-readable `detail`/`message`/`error` of a FastAPI/axum error body (upstream api-error.ts). */
export function extractDetail(body: string): string | null {
  const text = body.trim();
  if (!text) return null;
  if (text.startsWith("{") || text.startsWith("[")) {
    try {
      const parsed: unknown = JSON.parse(text);
      if (!parsed || typeof parsed !== "object") return null;
      const record = parsed as Record<string, unknown>;
      for (const key of ["detail", "message", "error"]) {
        const value = record[key];
        if (typeof value === "string" && value.trim()) return value.trim();
        if (Array.isArray(value)) {
          const msgs = value
            .map((item: unknown) => (item && typeof item === "object" && "msg" in item ? item.msg : null))
            .filter((m): m is string => typeof m === "string");
          if (msgs.length) return msgs.join("; ");
        } else if (value && typeof value === "object" && "message" in value) {
          const message = value.message;
          if (typeof message === "string" && message.trim()) return message.trim();
        }
      }
    } catch {
      /* not JSON after all */
    }
    return null;
  }
  if (text.startsWith("<")) return null; // proxy HTML error page
  return text.length <= 300 ? text : null;
}

export function humanizeStatus(status: number): string {
  const key = `http.${status}`;
  return hasMessage(key) ? translate(key) : translate("http.other", { status });
}

function sameOrigin(url: string): string {
  const target = `${auth.basePath}${url}`;
  if (new URL(target, window.location.href).origin !== window.location.origin) {
    throw new Error(`Refusing to send the Hermes session to ${url}`);
  }
  return target;
}

function authHeaders(init?: RequestInit): Headers {
  const headers = new Headers(init?.headers);
  if (auth.token && !headers.has(SESSION_HEADER)) headers.set(SESSION_HEADER, auth.token);
  return headers;
}

/** Authenticated raw fetch (downloads); no body parsing, no throw on non-2xx. */
export function authedFetch(url: string, init?: RequestInit): Promise<Response> {
  return fetch(sameOrigin(withProfile(url)), {
    ...init,
    headers: authHeaders(init),
    credentials: "include",
    mode: "same-origin",
  });
}

export interface FetchOptions {
  ifNoneMatch?: string;
  onEtag?: (etag: string | null) => void;
  /** Keep a 401 local (identity probes) instead of signalling the shell. */
  allowUnauthorized?: boolean;
}

export async function fetchJSON<T>(url: string, init?: RequestInit, options: FetchOptions = {}): Promise<T> {
  url = withProfile(url);
  const headers = authHeaders(init);
  if (options.ifNoneMatch) headers.set("If-None-Match", options.ifNoneMatch);
  const target = sameOrigin(url);
  let res: Response;
  try {
    res = await fetch(target, { ...init, headers, credentials: "include", mode: "same-origin" });
  } catch (cause) {
    const body = cause instanceof Error ? `${cause.name}: ${cause.message}` : String(cause);
    throw new ApiError(translate("http.unreachable"), { status: 0, body, url });
  }
  if (res.status === 304) return NOT_MODIFIED as T;
  if (res.status === 401 && !options.allowUnauthorized) {
    let body: { error?: string } = {};
    try {
      body = await res.clone().json();
    } catch {
      /* non-JSON 401 */
    }
    // Gated: {error: unauthenticated|session_expired, login_url}. Loopback: the token rotated.
    const gated = body.error === "unauthenticated" || body.error === "session_expired";
    if (gated || !auth.authRequired) onUnauthorized(gated);
  }
  if (!res.ok) {
    const text = await res.text().catch(() => "");
    throw new ApiError(extractDetail(text) ?? humanizeStatus(res.status), { status: res.status, body: text, url });
  }
  options.onEtag?.(res.headers.get("etag"));
  if (res.status === 204) return undefined as T;
  return res.json() as Promise<T>;
}

export function jsonBody(method: string, body: unknown): RequestInit {
  return { method, headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
}

/** ETag revalidation for list reads (upstream api-conditional.ts): 304 → cached value. */
export function createConditionalGet(maxEntries = 32) {
  const entries = new Map<string, { etag: string; value: unknown }>();
  return {
    async get<T>(url: string): Promise<T> {
      const cached = entries.get(url);
      let etag: string | null = null;
      const result = await fetchJSON<T>(url, undefined, {
        ifNoneMatch: cached?.etag,
        onEtag: (value) => (etag = value),
      });
      if ((result as unknown) === NOT_MODIFIED) {
        if (cached) return cached.value as T;
        throw new Error(`Unexpected 304 Not Modified without cached payload for ${url}`);
      }
      if (etag) {
        entries.delete(url);
        entries.set(url, { etag, value: result });
        if (entries.size > maxEntries) entries.delete(entries.keys().next().value as string);
      }
      return result;
    },
    reset: () => entries.clear(),
  };
}
