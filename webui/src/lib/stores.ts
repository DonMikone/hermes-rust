// App-wide stores: hash route, toasts, status strip, management profile.
import { writable } from "svelte/store";
import { auth } from "./api/http";
import type { StatusResponse } from "./api/types";

export interface Route {
  /** First path segment ("sessions", "chat", …). */
  page: string;
  /** Remaining decoded segments (e.g. a session id). */
  params: string[];
}

export const DEFAULT_PAGE = "sessions";

/** `#/sessions/abc%20d` → {page: "sessions", params: ["abc d"]}. */
export function parseHash(hash: string): Route {
  const [page, ...params] = hash.replace(/^#\/?/, "").split("/").filter(Boolean).map(decodeURIComponent);
  return { page: page || DEFAULT_PAGE, params };
}

export function href(page: string, ...params: string[]): string {
  return `#/${[page, ...params].map(encodeURIComponent).join("/")}`;
}

export const route = writable<Route>(parseHash(typeof window === "undefined" ? "" : window.location.hash));
if (typeof window !== "undefined") {
  window.addEventListener("hashchange", () => route.set(parseHash(window.location.hash)));
}

export interface Toast {
  id: number;
  text: string;
  level: "info" | "error";
}

export const toasts = writable<Toast[]>([]);
let toastId = 0;

export function toast(text: string, level: Toast["level"] = "info", ttlMs = 5000): void {
  const id = ++toastId;
  toasts.update((list) => [...list, { id, text, level }]);
  setTimeout(() => toasts.update((list) => list.filter((x) => x.id !== id)), ttlMs);
}

/** Error toast for a failed action; returns undefined so callers can `.catch(fail)`. */
export function fail(err: unknown): undefined {
  toast(err instanceof Error ? err.message : String(err), "error", 8000);
  return undefined;
}

export const status = writable<StatusResponse | null>(null);

/** Profile the management pages read/write (`?profile=`); "" = the server's own. */
export const profile = writable("");
profile.subscribe((name) => (auth.profile = name));
