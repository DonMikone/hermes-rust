import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { auth } from "../src/lib/api/http";
import { bootstrap, dropLaunchSession, launchSessionKey, readBasePath, redeemLaunchFragment } from "../src/lib/auth";

const TICKET = "A".repeat(43);

function at(path: string) {
  window.history.replaceState(null, "", path);
}

beforeEach(() => {
  sessionStorage.clear();
  delete window.__HERMES_BASE_PATH__;
  delete window.__HERMES_SESSION_TOKEN__;
  delete window.__HERMES_AUTH_REQUIRED__;
  Object.assign(auth, { basePath: "", token: "", authRequired: false, profile: "" });
  at("/");
});
afterEach(() => vi.unstubAllGlobals());

describe("readBasePath", () => {
  it("derives the prefix from the served directory", () => {
    at("/");
    expect(readBasePath()).toBe("");
    at("/p/work/");
    expect(readBasePath()).toBe("/p/work");
    at("/p/work/index.html");
    expect(readBasePath()).toBe("/p/work");
  });

  it("prefers the server-injected prefix and normalises it", () => {
    window.__HERMES_BASE_PATH__ = "hermes/";
    at("/elsewhere/");
    expect(readBasePath()).toBe("/hermes");
  });
});

describe("launch fragment", () => {
  it("spends a one-use ticket, stores the token and strips the fragment", async () => {
    at(`/p/work/#ticket=${TICKET}&query=?profile=work`);
    const fetchMock = vi.fn(async () => new Response(JSON.stringify({ token: "sess-1" }), { status: 200 }));
    vi.stubGlobal("fetch", fetchMock);
    expect(await redeemLaunchFragment("/p/work")).toBe(true);
    expect(fetchMock).toHaveBeenCalledWith("/p/work/webapp/window-session", {
      method: "POST",
      credentials: "same-origin",
      headers: { "X-Hermes-Window-Ticket": TICKET },
    });
    expect(sessionStorage.getItem(launchSessionKey("/p/work"))).toBe("sess-1");
    expect(window.location.hash).toBe("");
    expect(window.location.pathname + window.location.search).toBe("/p/work/?profile=work");
  });

  it("never sends a malformed ticket but still strips it from the URL", async () => {
    at("/#ticket=short");
    const fetchMock = vi.fn();
    vi.stubGlobal("fetch", fetchMock);
    expect(await redeemLaunchFragment("")).toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
    expect(window.location.hash).toBe("");
  });

  it("reports an expired ticket", async () => {
    at(`/#ticket=${TICKET}`);
    vi.stubGlobal("fetch", vi.fn(async () => new Response("", { status: 403 })));
    expect(await redeemLaunchFragment("")).toBe(false);
    expect(sessionStorage.length).toBe(0);
  });

  it("ignores ordinary hash routes", async () => {
    at("/#/sessions");
    expect(await redeemLaunchFragment("")).toBe(false);
    expect(window.location.hash).toBe("#/sessions");
  });
});

describe("bootstrap", () => {
  const status = (auth_required: boolean) =>
    new Response(JSON.stringify({ auth_required, version: "0.1.0" }), { status: 200 });

  it("loopback with a stored token is ready and uses it", async () => {
    sessionStorage.setItem(launchSessionKey(""), "stored");
    vi.stubGlobal("fetch", vi.fn(async () => status(false)));
    expect(await bootstrap()).toBe("ready");
    expect(auth.token).toBe("stored");
    expect(auth.authRequired).toBe(false);
  });

  it("loopback without a token asks for a new launch link", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => status(false)));
    expect(await bootstrap()).toBe("relaunch");
  });

  it("gated mode without a session cookie shows the login form", async () => {
    const fetchMock = vi.fn(async (url: string) =>
      url.endsWith("/api/status") ? status(true) : new Response('{"detail":"Unauthorized"}', { status: 401 }),
    );
    vi.stubGlobal("fetch", fetchMock);
    expect(await bootstrap()).toBe("login");
    expect(auth.authRequired).toBe(true);
  });

  it("gated mode with a valid cookie is ready; the injected flag skips the status probe", async () => {
    window.__HERMES_AUTH_REQUIRED__ = true;
    const fetchMock = vi.fn(async (_url: string) => new Response(JSON.stringify({ user_id: "u", provider: "basic" }), { status: 200 }));
    vi.stubGlobal("fetch", fetchMock);
    expect(await bootstrap()).toBe("ready");
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock.mock.calls[0][0]).toBe("/api/auth/me");
  });

  it("dropLaunchSession forgets the refused credential", () => {
    sessionStorage.setItem(launchSessionKey(""), "stale");
    auth.token = "stale";
    dropLaunchSession();
    expect(auth.token).toBe("");
    expect(sessionStorage.getItem(launchSessionKey(""))).toBeNull();
  });
});
