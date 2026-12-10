// Dashboard credential bootstrap: upstream web/src/lib/launch-session.ts. The launch link's handoff
// page (hermes_cli/web_routers/webapp.py:416-442) leaves the token in sessionStorage; the SPA also
// spends a `#ticket=…` fragment on its own URL with the same exchange.
import { api } from "./api/client";
import { auth } from "./api/http";

declare global {
  interface Window {
    __HERMES_SESSION_TOKEN__?: string;
    __HERMES_BASE_PATH__?: string;
    __HERMES_AUTH_REQUIRED__?: boolean;
  }
}

const TICKET_RE = /^[A-Za-z0-9_-]{43}$/;

/** URL prefix: server-injected `__HERMES_BASE_PATH__`, else the directory index.html was served from. */
export function readBasePath(win: Window = window): string {
  const injected = win.__HERMES_BASE_PATH__;
  const raw = injected ?? win.location.pathname.replace(/\/[^/]*$/, "");
  if (!raw) return "";
  return (raw.startsWith("/") ? raw : `/${raw}`).replace(/\/+$/, "");
}

export function launchSessionKey(basePath: string, origin = window.location.origin): string {
  return `hermes.webapp.session.v1:${JSON.stringify([origin, basePath])}`;
}

function storedToken(basePath: string): string {
  try {
    return window.sessionStorage.getItem(launchSessionKey(basePath)) || "";
  } catch {
    return ""; // blocked storage: this tab keeps no credential
  }
}

/** Forget a credential the backend refused: only a new launch link helps. */
export function dropLaunchSession(): void {
  auth.token = "";
  try {
    window.sessionStorage.removeItem(launchSessionKey(auth.basePath));
  } catch {
    /* nothing kept */
  }
}

/** Spend a one-use `#ticket=…&query=…` launch fragment; true when this tab now holds a token. */
export async function redeemLaunchFragment(basePath: string): Promise<boolean> {
  const params = new URLSearchParams(window.location.hash.slice(1));
  const ticket = params.get("ticket");
  if (ticket === null) return false;
  window.history.replaceState(null, "", `${basePath}/${params.get("query") || ""}`);
  if (!TICKET_RE.test(ticket)) return false;
  const res = await fetch(`${basePath}/webapp/window-session`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "X-Hermes-Window-Ticket": ticket },
  });
  if (!res.ok) return false;
  const body: unknown = await res.json();
  const token = body && typeof body === "object" && "token" in body ? body.token : null;
  if (typeof token !== "string" || !token) return false;
  window.sessionStorage.setItem(launchSessionKey(basePath), token);
  return true;
}

export type BootState = "ready" | "login" | "relaunch";

/** Resolve base path, credential and auth mode; tells the shell what to render first. */
export async function bootstrap(): Promise<BootState> {
  auth.basePath = readBasePath();
  await redeemLaunchFragment(auth.basePath).catch(() => false);
  auth.token = window.__HERMES_SESSION_TOKEN__ || storedToken(auth.basePath);
  let required = window.__HERMES_AUTH_REQUIRED__;
  if (required === undefined) required = (await api.getStatus().catch(() => null))?.auth_required ?? false;
  auth.authRequired = required;
  if (required) return (await api.getAuthMe().then(() => true, () => false)) ? "ready" : "login";
  return auth.token ? "ready" : "relaunch";
}
