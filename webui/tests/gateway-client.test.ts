import { describe, expect, it, vi } from "vitest";
import { GATEWAY_PROTOCOL, GatewayClient, GatewayRpcError, gatewayTarget, type GatewayEvent } from "../src/lib/gateway/client";

/** Minimal stand-in for the browser WebSocket: records sends, lets the test push frames. */
class MockSocket {
  sent: Array<Record<string, unknown>> = [];
  protocol = "";
  closed: { code?: number; reason?: string } | null = null;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;
  constructor(
    readonly url: string,
    readonly protocols?: string[],
  ) {}
  send(data: string) {
    this.sent.push(JSON.parse(data));
  }
  close(code = 1000, reason = "") {
    this.closed = { code, reason };
    this.onclose?.({ code, reason });
  }
  open(protocol = "") {
    this.protocol = protocol;
    this.onopen?.();
  }
  push(...frames: object[]) {
    this.onmessage?.({ data: frames.map((f) => JSON.stringify(f)).join("\n") });
  }
  event(type: string, payload: object = {}, extra: object = {}) {
    this.push({ jsonrpc: "2.0", method: "event", params: { type, payload, ...extra } });
  }
}

/** A client whose socket factory resolves `created` with the mock it hands out. */
function harness(target: { url: string; protocols?: string[] } = { url: "ws://h/api/ws?token=t" }) {
  const { promise: created, resolve } = Promise.withResolvers<MockSocket>();
  const client = new GatewayClient({
    target: async () => target,
    createSocket: (url, protocols) => {
      const socket = new MockSocket(url, protocols);
      resolve(socket);
      return socket as unknown as WebSocket;
    },
    timeoutMs: 50,
  });
  return { client, created };
}

async function connected() {
  const { client, created } = harness();
  const ready = client.connect();
  const socket = await created;
  socket.open();
  socket.event("gateway.ready", { replay_epoch: "e1", change_events: true });
  await ready;
  return { client, socket };
}

describe("gatewayTarget", () => {
  const loc = { protocol: "https:", host: "example.org:9119" } as Location;

  it("loopback: session token as query parameter, no subprotocol", () => {
    expect(gatewayTarget(loc, "/p/a", { token: "a b" })).toEqual({ url: "wss://example.org:9119/p/a/api/ws?token=a%20b" });
  });

  it("gated: one-use ticket as subprotocol beside hermes-gateway-v1", () => {
    expect(gatewayTarget({ ...loc, protocol: "http:" }, "", { ticket: "T1" })).toEqual({
      url: "ws://example.org:9119/api/ws",
      protocols: ["hermes-gateway-v1", "hermes-gateway-ticket.T1"],
    });
  });
});

describe("GatewayClient", () => {
  it("resolves connect with the gateway.ready payload", async () => {
    const { client, created } = harness();
    const ready = client.connect();
    (await created).event("gateway.ready", { replay_epoch: "e9" });
    await expect(ready).resolves.toEqual({ replay_epoch: "e9" });
    expect(client.state).toBe("open");
  });

  it("frames requests as JSON-RPC 2.0 with string ids and resolves the matching result", async () => {
    const { client, socket } = await connected();
    const first = client.request<{ session_id: string }>("session.create", { source: "gui" });
    const second = client.request("session.interrupt", { session_id: "s", execution_generation: 2 });
    expect(socket.sent).toEqual([
      { jsonrpc: "2.0", id: "w1", method: "session.create", params: { source: "gui" } },
      { jsonrpc: "2.0", id: "w2", method: "session.interrupt", params: { session_id: "s", execution_generation: 2 } },
    ]);
    socket.push({ jsonrpc: "2.0", id: "w2", result: { execution_state: "idle" } });
    socket.push({ jsonrpc: "2.0", id: "w1", result: { session_id: "s1" } });
    await expect(first).resolves.toEqual({ session_id: "s1" });
    await expect(second).resolves.toEqual({ execution_state: "idle" });
  });

  it("maps owner refusals to GatewayRpcError with code and data", async () => {
    const { client, socket } = await connected();
    const p = client.request("prompt.submit", { session_id: "s", text: "x" });
    socket.push({ jsonrpc: "2.0", id: "w1", error: { code: 4001, message: "invalid_params", data: { reason: "invalid_params" } } });
    const err = (await p.catch((e: unknown) => e)) as GatewayRpcError;
    expect(err).toBeInstanceOf(GatewayRpcError);
    expect(err.message).toBe("invalid_params");
    expect(err.code).toBe(4001);
    expect(err.data).toEqual({ reason: "invalid_params" });
  });

  it("splits newline-coalesced frames and delivers events in order", async () => {
    const { client, socket } = await connected();
    const seen: GatewayEvent[] = [];
    client.onEvent((ev) => seen.push(ev));
    socket.onmessage?.({
      data:
        JSON.stringify({ jsonrpc: "2.0", method: "event", params: { type: "message.delta", seq: 1, payload: { text: "He" } } }) +
        "\n" +
        JSON.stringify({ jsonrpc: "2.0", method: "event", params: { type: "message.delta", seq: 2, payload: { text: "llo" } } }) +
        "\n{torn",
    });
    expect(seen.map((e) => [e.type, e.seq, e.payload?.text])).toEqual([
      ["message.delta", 1, "He"],
      ["message.delta", 2, "llo"],
    ]);
  });

  it("refuses server→client requests it cannot answer instead of leaving the owner waiting", async () => {
    const { socket } = await connected();
    socket.push({ jsonrpc: "2.0", id: "srq-1", method: "sudo", params: { session_id: "s" } });
    expect(socket.sent.at(-1)).toEqual({
      jsonrpc: "2.0",
      id: "srq-1",
      error: { code: -32601, message: "unsupported: sudo" },
    });
  });

  it("rejects in-flight requests when the socket closes and reports the close code", async () => {
    const { client, socket } = await connected();
    const codes: number[] = [];
    client.onClose((code) => codes.push(code));
    const p = client.request("session.resume", { session_id: "s" });
    socket.close(1006);
    await expect(p).rejects.toThrow(/turn outcome is unknown/);
    expect(codes).toEqual([1006]);
    expect(client.state).toBe("closed");
    await expect(client.request("x")).rejects.toThrow("gateway not connected");
  });

  it("times out an unanswered request", async () => {
    const { client } = await connected();
    vi.useFakeTimers();
    try {
      const timedOut = expect(client.request("session.info", { session_id: "s" })).rejects.toThrow("session.info timed out");
      vi.advanceTimersByTime(50);
      await timedOut;
    } finally {
      vi.useRealTimers();
    }
  });

  it("rejects connect when the socket closes before gateway.ready", async () => {
    const { client, created } = harness();
    const ready = client.connect();
    (await created).close(4401, "auth");
    await expect(ready).rejects.toThrow("WebSocket closed (4401: auth)");
  });

  it("drops a ticket dial the server did not answer with hermes-gateway-v1", async () => {
    const { client, created } = harness({ url: "ws://x", protocols: [GATEWAY_PROTOCOL, "hermes-gateway-ticket.T"] });
    const ready = client.connect();
    const socket = await created;
    expect(socket.protocols).toEqual(["hermes-gateway-v1", "hermes-gateway-ticket.T"]);
    socket.open("hermes-gateway-ticket.T");
    await expect(ready).rejects.toThrow("protocol mismatch");
  });
});
