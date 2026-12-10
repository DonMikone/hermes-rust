// Browser client for the owner's canonical `hermes-gateway-v1` JSON-RPC socket (`/api/ws`).
// Wire: JSON-RPC 2.0 text frames; one message may carry several newline-separated frames (coalesced
// stream tokens, tui_gateway/ws.py:215). Events are `{method:"event", params:{type, session_id,
// payload, seq, replay_epoch, execution_generation?}}` (gateway/session_events.py:159). Auth: the
// loopback `?token=` or a one-use ticket offered as the `hermes-gateway-ticket.<t>` subprotocol beside
// `hermes-gateway-v1` (hermes_cli/web_server_boundary.py:182, hermes_cli/gateway_client.py:44).

export const GATEWAY_PROTOCOL = "hermes-gateway-v1";
export const TICKET_PROTOCOL_PREFIX = "hermes-gateway-ticket.";

export interface GatewayEvent {
  type: string;
  session_id?: string;
  payload?: Record<string, unknown>;
  seq?: number;
  replay_epoch?: string;
  execution_generation?: number | null;
  [key: string]: unknown;
}

export class GatewayRpcError extends Error {
  readonly code: number | null;
  readonly data: Record<string, unknown>;
  constructor(message: string, code: number | null, data?: Record<string, unknown>) {
    super(message);
    this.name = "GatewayRpcError";
    this.code = code;
    this.data = data ?? {};
  }
}

export type ConnectionState = "idle" | "connecting" | "open" | "closed";

export interface Target {
  url: string;
  protocols?: string[];
}

/** `ws(s)://host<base>/api/ws` plus auth: token query (loopback) or ticket subprotocol (gated). */
export function gatewayTarget(location: Location, basePath: string, cred: { token?: string; ticket?: string }): Target {
  const scheme = location.protocol === "https:" ? "wss:" : "ws:";
  const url = `${scheme}//${location.host}${basePath}/api/ws`;
  if (cred.ticket) return { url, protocols: [GATEWAY_PROTOCOL, TICKET_PROTOCOL_PREFIX + cred.ticket] };
  return { url: `${url}?token=${encodeURIComponent(cred.token ?? "")}` };
}

interface Pending {
  resolve: (value: unknown) => void;
  reject: (err: Error) => void;
  timer: ReturnType<typeof setTimeout>;
}

export interface GatewayClientOptions {
  target: () => Promise<Target>;
  createSocket?: (url: string, protocols?: string[]) => WebSocket;
  timeoutMs?: number;
}

export class GatewayClient {
  state: ConnectionState = "idle";
  private ws: WebSocket | null = null;
  private nextId = 0;
  private pending = new Map<string, Pending>();
  private listeners = new Set<(ev: GatewayEvent) => void>();
  private closeListeners = new Set<(code: number) => void>();
  private readonly opts: Required<GatewayClientOptions>;

  constructor(opts: GatewayClientOptions) {
    this.opts = {
      createSocket: (url, protocols) => new WebSocket(url, protocols),
      timeoutMs: 30_000,
      ...opts,
    };
  }

  /** Open the socket; resolves with the `gateway.ready` payload (the owner's first frame). */
  async connect(): Promise<Record<string, unknown>> {
    if (this.ws) throw new Error("gateway already connected");
    const target = await this.opts.target();
    this.state = "connecting";
    const ws = this.opts.createSocket(target.url, target.protocols);
    this.ws = ws;
    const { promise, resolve, reject } = Promise.withResolvers<Record<string, unknown>>();
    let ready = false;
    const offReady = this.onEvent((ev) => {
      if (ev.type !== "gateway.ready") return;
      ready = true;
      offReady();
      this.state = "open";
      resolve(ev.payload ?? {});
    });
    ws.onopen = () => {
      // A ticket dial must come back on exactly the public protocol (gateway_client.py:404).
      if (target.protocols && ws.protocol !== GATEWAY_PROTOCOL) ws.close(4400, "protocol mismatch");
    };
    ws.onmessage = (msg) => this.receive(typeof msg.data === "string" ? msg.data : "");
    ws.onclose = (ev) => {
      this.ws = null;
      this.state = "closed";
      offReady();
      for (const p of this.pending.values()) {
        clearTimeout(p.timer);
        p.reject(new Error("Gateway disconnected; turn outcome is unknown."));
      }
      this.pending.clear();
      if (!ready) reject(new Error(`WebSocket closed (${ev.code}${ev.reason ? `: ${ev.reason}` : ""})`));
      for (const fn of this.closeListeners) fn(ev.code);
    };
    return promise;
  }

  close(): void {
    this.ws?.close(1000);
  }

  onEvent(fn: (ev: GatewayEvent) => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  onClose(fn: (code: number) => void): () => void {
    this.closeListeners.add(fn);
    return () => this.closeListeners.delete(fn);
  }

  request<R>(method: string, params: object = {}): Promise<R> {
    const ws = this.ws;
    if (!ws || this.state !== "open") return Promise.reject(new Error("gateway not connected"));
    const id = `w${++this.nextId}`;
    const { promise, resolve, reject } = Promise.withResolvers<R>();
    const timer = setTimeout(() => {
      this.pending.delete(id);
      reject(new Error(`${method} timed out`));
    }, this.opts.timeoutMs);
    this.pending.set(id, { resolve: (v) => resolve(v as R), reject, timer });
    ws.send(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
    return promise;
  }

  private receive(data: string): void {
    for (const line of data.split("\n")) {
      if (!line.trim()) continue;
      let frame: Record<string, unknown>;
      try {
        frame = JSON.parse(line);
      } catch {
        continue; // a torn frame is the owner's bug; never take the socket down for it
      }
      this.dispatch(frame);
    }
  }

  private dispatch(frame: Record<string, unknown>): void {
    const { id, method } = frame;
    if (method === "event") {
      const params = frame.params;
      if (params && typeof params === "object") for (const fn of [...this.listeners]) fn(params as GatewayEvent);
      return;
    }
    if (typeof method === "string" && id !== undefined) {
      // A server→client request (sudo, secret, device.*): this UI answers none of them.
      // ponytail: refuse instead of rendering; add handlers if canonical sessions start asking the web UI.
      this.ws?.send(JSON.stringify({ jsonrpc: "2.0", id, error: { code: -32601, message: `unsupported: ${method}` } }));
      return;
    }
    if (typeof id !== "string") return;
    const p = this.pending.get(id);
    if (!p) return;
    this.pending.delete(id);
    clearTimeout(p.timer);
    const error = frame.error;
    if (error && typeof error === "object") {
      const code = "code" in error && typeof error.code === "number" ? error.code : null;
      const message = "message" in error && typeof error.message === "string" ? error.message : "rpc error";
      const data = "data" in error && error.data && typeof error.data === "object" ? error.data : undefined;
      p.reject(new GatewayRpcError(message, code, data as Record<string, unknown> | undefined));
    } else {
      p.resolve(frame.result);
    }
  }
}
