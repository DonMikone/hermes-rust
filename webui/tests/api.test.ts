import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "../src/lib/api/client";
import { ApiError, auth, extractDetail, fetchJSON, setUnauthorizedHandler, withProfile } from "../src/lib/api/http";
import { setLang } from "../src/lib/i18n";

type Call = { url: string; init: RequestInit };
let calls: Call[];

function respond(...responses: Array<Response | (() => Response)>) {
  const queue = [...responses];
  calls = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit) => {
      calls.push({ url, init });
      const next = queue.shift();
      if (!next) throw new Error(`unexpected fetch ${url}`);
      return typeof next === "function" ? next() : next;
    }),
  );
}

const json = (body: unknown, init: ResponseInit = {}) =>
  new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" }, ...init });

const header = (c: Call, name: string) => new Headers(c.init.headers).get(name);

beforeEach(() => {
  Object.assign(auth, { basePath: "", token: "", authRequired: false, profile: "" });
  setLang("en");
  api.resetSessionCache();
});
afterEach(() => vi.unstubAllGlobals());

describe("request building", () => {
  it("prefixes the base path and sends the session token header same-origin with credentials", async () => {
    Object.assign(auth, { basePath: "/p/work", token: "tok-123" });
    respond(json({ version: "0.1.0" }));
    await api.getStatus();
    expect(calls[0].url).toBe("/p/work/api/status");
    expect(header(calls[0], "X-Hermes-Session-Token")).toBe("tok-123");
    expect(calls[0].init.credentials).toBe("include");
    expect(calls[0].init.mode).toBe("same-origin");
  });

  it("sends no token header in gated mode (cookie session)", async () => {
    respond(json({}));
    await api.getConfig();
    expect(header(calls[0], "X-Hermes-Session-Token")).toBeNull();
  });

  it("scopes profile-scoped families and leaves others and explicit profiles alone", () => {
    expect(withProfile("/api/config", "work")).toBe("/api/config?profile=work");
    expect(withProfile("/api/logs?file=agent", "work")).toBe("/api/logs?file=agent&profile=work");
    expect(withProfile("/api/cron/jobs?profile=all", "work")).toBe("/api/cron/jobs?profile=all");
    expect(withProfile("/api/profiles", "work")).toBe("/api/profiles");
    expect(withProfile("/api/config", "")).toBe("/api/config");
  });

  it("sends JSON bodies with the upstream field names", async () => {
    auth.profile = "work";
    respond(json({ ok: true, deleted: 2 }), json({ ok: true }), json({ id: "j1" }));
    await api.bulkDeleteSessions(["a", "b"]);
    await api.saveConfigRaw("model: x\n");
    await api.updateCronJob("j1", { schedule: "every 5m" }, "work");
    expect(calls[0].url).toBe("/api/sessions/bulk-delete");
    expect(JSON.parse(String(calls[0].init.body))).toEqual({ ids: ["a", "b"], profile: "work" });
    expect(calls[1].url).toBe("/api/config/raw?profile=work");
    expect(calls[1].init.method).toBe("PUT");
    expect(JSON.parse(String(calls[1].init.body))).toEqual({ yaml_text: "model: x\n" });
    expect(calls[2].url).toBe("/api/cron/jobs/j1?profile=work");
    expect(JSON.parse(String(calls[2].init.body))).toEqual({ updates: { schedule: "every 5m" } });
  });

  it("encodes path segments", async () => {
    respond(json({ content: "", exists: false }));
    await api.getProfileSoul("a b/c");
    expect(calls[0].url).toBe("/api/profiles/a%20b%2Fc/soul");
  });

  it("refuses to send the session to another origin", async () => {
    respond();
    await expect(fetchJSON("//evil.example/api/x")).rejects.toThrow(/Refusing/);
    expect(calls).toHaveLength(0);
  });
});

describe("session mutations", () => {
  const snapshot = { session_id: "s1", exists: true, runtime_revision: 7, runtime_generation: 3, project_id: null };

  it("rename reads the mutation snapshot, then PATCHes with request identity", async () => {
    respond(json(snapshot), json({ ok: true, title: "New" }));
    await api.renameSession("s1", "New");
    expect(calls[0].url).toBe("/api/sessions/s1/mutation-snapshot");
    expect(calls[1].url).toBe("/api/sessions/s1");
    expect(calls[1].init.method).toBe("PATCH");
    const body = JSON.parse(String(calls[1].init.body));
    expect(body).toMatchObject({ title: "New", expected_revision: 7, expected_generation: 3 });
    expect(body.request_id).toMatch(/^[0-9a-f-]{36}$/);
  });

  it("delete carries the identity as query parameters", async () => {
    auth.profile = "work";
    respond(json(snapshot), json({ ok: true }));
    await api.deleteSession("s1");
    expect(calls[0].url).toBe("/api/sessions/s1/mutation-snapshot?profile=work");
    const url = new URL(calls[1].url, "http://x");
    expect(url.pathname).toBe("/api/sessions/s1");
    expect(calls[1].init.method).toBe("DELETE");
    expect(url.searchParams.get("expected_revision")).toBe("7");
    expect(url.searchParams.get("expected_generation")).toBe("3");
    expect(url.searchParams.get("profile")).toBe("work");
    expect(url.searchParams.get("request_id")).toBeTruthy();
  });

  it("import posts to /api/sessions/import anchored on the first session, without expected_generation", async () => {
    respond(json({ ...snapshot, exists: false, runtime_revision: 0, runtime_generation: null }), json({ ok: true, imported: 1 }));
    await api.importSessions([{ id: "s9", messages: [] }]);
    expect(calls[0].url).toBe("/api/sessions/s9/mutation-snapshot");
    expect(calls[1].url).toBe("/api/sessions/import");
    const body = JSON.parse(String(calls[1].init.body));
    expect(body).toMatchObject({ sessions: [{ id: "s9", messages: [] }], expected_revision: 0 });
    expect(body).not.toHaveProperty("expected_generation");
  });

  it("import without a session id fails before any request", async () => {
    respond();
    await expect(api.importSessions([{}])).rejects.toThrow("session id is required");
    expect(calls).toHaveLength(0);
  });
});

describe("conditional GET", () => {
  it("revalidates with If-None-Match and serves the cached body on 304", async () => {
    const page = { sessions: [{ id: "a" }], total: 1, limit: 20, offset: 0 };
    respond(json(page, { headers: { ETag: '"v1"' } }), new Response(null, { status: 304 }));
    expect(await api.getSessions()).toEqual(page);
    expect(await api.getSessions()).toEqual(page);
    expect(header(calls[0], "If-None-Match")).toBeNull();
    expect(header(calls[1], "If-None-Match")).toBe('"v1"');
  });
});

describe("error mapping", () => {
  it("prefers the server's detail", async () => {
    respond(json({ detail: "Unknown log file: x" }, { status: 400 }));
    const err = await api.getLogs({ file: "x" }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ApiError);
    expect((err as ApiError).status).toBe(400);
    expect((err as ApiError).message).toBe("Unknown log file: x");
  });

  it("falls back to a localized status sentence for HTML or empty bodies", async () => {
    setLang("de");
    respond(new Response("<html>bad gateway</html>", { status: 502 }), new Response("", { status: 418 }));
    await expect(api.getStatus()).rejects.toThrow("Der Dashboard-Proxy erreicht den Hermes-Dienst nicht.");
    await expect(api.getStatus()).rejects.toThrow("unerwarteten Fehler (418)");
  });

  it("maps a network failure to status 0", async () => {
    vi.stubGlobal("fetch", vi.fn().mockRejectedValue(new TypeError("Failed to fetch")));
    const err = (await api.getStatus().catch((e: unknown) => e)) as ApiError;
    expect(err.status).toBe(0);
    expect(err.body).toBe("TypeError: Failed to fetch");
  });

  it("extracts FastAPI validation lists and nested messages", () => {
    expect(extractDetail('{"detail":[{"msg":"a"},{"msg":"b"}]}')).toBe("a; b");
    expect(extractDetail('{"error":{"message":"nested"}}')).toBe("nested");
    expect(extractDetail("plain text")).toBe("plain text");
    expect(extractDetail("x".repeat(301))).toBeNull();
  });
});

describe("401 handling", () => {
  it("signals a gated re-login for the structured envelope", async () => {
    const handler = vi.fn();
    setUnauthorizedHandler(handler);
    auth.authRequired = true;
    respond(json({ error: "session_expired", login_url: "/login" }, { status: 401 }));
    await expect(api.getConfig()).rejects.toBeInstanceOf(ApiError);
    expect(handler).toHaveBeenCalledWith(true);
  });

  it("signals a relaunch when the loopback token was rotated", async () => {
    const handler = vi.fn();
    setUnauthorizedHandler(handler);
    respond(new Response("", { status: 401 }));
    await expect(api.getConfig()).rejects.toBeInstanceOf(ApiError);
    expect(handler).toHaveBeenCalledWith(false);
  });

  it("keeps identity probes local", async () => {
    const handler = vi.fn();
    setUnauthorizedHandler(handler);
    respond(new Response("", { status: 401 }));
    await expect(api.getAuthMe()).rejects.toBeInstanceOf(ApiError);
    expect(handler).not.toHaveBeenCalled();
  });

  it("ignores domain 401s in gated mode", async () => {
    const handler = vi.fn();
    setUnauthorizedHandler(handler);
    auth.authRequired = true;
    respond(json({ detail: "no permission" }, { status: 401 }));
    await expect(api.getConfig()).rejects.toThrow("no permission");
    expect(handler).not.toHaveBeenCalled();
  });
});
