// Chat transcript state for one canonical session: built from a `session.create`/`session.resume`
// snapshot (CanonicalSnapshot) and advanced by `event` frames. Pure functions; the Chat page wraps
// them in a store. Event names/payloads: tui_gateway/contracts/events.py, approval/clarify prompts:
// gateway/session_pending_controls.py:19-77.
import type { GatewayEvent } from "./client";
import type { CanonicalPendingPrompt, CanonicalSnapshot, TranscriptMessage } from "./contract";

export interface ToolCall {
  id: string;
  name: string;
  context?: string;
  preview?: string;
  progress?: string;
  summary?: string;
  result?: string;
  durationS?: number;
  done: boolean;
}

export type Part = { type: "text"; text: string } | { type: "tool"; tool: ToolCall };

export type ChatItem =
  | { kind: "user"; text: string }
  | {
      kind: "assistant";
      parts: Part[];
      reasoning: string;
      streaming: boolean;
      status?: string;
      error?: string;
    }
  | { kind: "notice"; text: string; level: "info" | "error" };

export interface ChatState {
  sessionId: string;
  title: string;
  model: string;
  items: ChatItem[];
  running: boolean;
  generation: number;
  prompts: CanonicalPendingPrompt[];
  status: string;
  /** Last event sequence seen; a reconnect replays from here (`session.events.since`). */
  lastSeq: number;
  replayEpoch: string;
  /** The owner dropped frames for us: the page must re-read the snapshot (`session.resume`). */
  needsResync: boolean;
}

function str(v: unknown): string {
  return typeof v === "string" ? v : "";
}

function contentText(m: TranscriptMessage): string {
  if (typeof m.text === "string") return m.text;
  if (typeof m.content === "string") return m.content;
  if (Array.isArray(m.content)) {
    return m.content
      .map((p: unknown) => (p && typeof p === "object" && "text" in p && typeof p.text === "string" ? p.text : ""))
      .join("");
  }
  return "";
}

/** Fold the stored transcript into chat items: tool rows attach to the preceding assistant turn. */
export function transcriptItems(messages: TranscriptMessage[]): ChatItem[] {
  const items: ChatItem[] = [];
  const lastAssistant = () => {
    const last = items.at(-1);
    if (last?.kind === "assistant") return last;
    const fresh: ChatItem = { kind: "assistant", parts: [], reasoning: "", streaming: false };
    items.push(fresh);
    return fresh;
  };
  for (const m of messages) {
    const text = contentText(m);
    if (m.role === "user") {
      items.push({ kind: "user", text });
    } else if (m.role === "assistant") {
      const a = lastAssistant();
      if (m.reasoning) a.reasoning += m.reasoning;
      if (text) a.parts.push({ type: "text", text });
    } else if (m.role === "tool") {
      lastAssistant().parts.push({
        type: "tool",
        tool: {
          id: str(m.tool_call_id),
          name: str(m.name) || "tool",
          context: str(m.context) || undefined,
          result: text || undefined,
          done: true,
        },
      });
    }
  }
  return items;
}

export function fromSnapshot(snap: CanonicalSnapshot): ChatState {
  return {
    sessionId: snap.session_id,
    title: snap.info?.title ?? "",
    model: snap.info?.model ?? "",
    items: transcriptItems(snap.display_messages ?? snap.messages),
    running: snap.running,
    generation: snap.execution_generation,
    prompts: [...snap.prompts],
    status: "",
    lastSeq: snap.last_sequence,
    replayEpoch: snap.replay_epoch,
    needsResync: false,
  };
}

export function emptyState(): ChatState {
  return {
    sessionId: "",
    title: "",
    model: "",
    items: [],
    running: false,
    generation: 0,
    prompts: [],
    status: "",
    lastSeq: 0,
    replayEpoch: "",
    needsResync: false,
  };
}

/** The user's own submitted text, shown before the owner admits it. */
export function withUserMessage(state: ChatState, text: string): ChatState {
  return { ...state, items: [...state.items, { kind: "user", text }] };
}

type Assistant = Extract<ChatItem, { kind: "assistant" }>;

/** The streaming assistant turn, opened on demand (a delta may arrive without message.start). */
function current(items: ChatItem[]): Assistant {
  const last = items.at(-1);
  if (last?.kind === "assistant" && last.streaming) return last;
  const fresh: Assistant = { kind: "assistant", parts: [], reasoning: "", streaming: true };
  items.push(fresh);
  return fresh;
}

function appendText(a: Assistant, text: string): void {
  const last = a.parts.at(-1);
  if (last?.type === "text") last.text += text;
  else a.parts.push({ type: "text", text });
}

/** Copy-on-write lookup: the assistant item holding tool `id` is replaced by a clone; returns its tool. */
function ownTool(items: ChatItem[], id: string): ToolCall | undefined {
  for (let i = items.length - 1; i >= 0; i--) {
    const item = items[i];
    if (item.kind !== "assistant") continue;
    for (let j = 0; j < item.parts.length; j++) {
      const part = item.parts[j];
      if (part.type !== "tool" || part.tool.id !== id) continue;
      const tool = { ...part.tool };
      const parts = [...item.parts];
      parts[j] = { type: "tool", tool };
      items[i] = { ...item, parts };
      return tool;
    }
  }
  return undefined;
}

/** Copy-on-write: items/parts touched by an event are cloned so stores see a new value. */
function cloneTail(items: ChatItem[]): ChatItem[] {
  const next = [...items];
  const last = next.at(-1);
  if (last?.kind === "assistant") {
    next[next.length - 1] = {
      ...last,
      parts: last.parts.map((p) => (p.type === "tool" ? { type: "tool", tool: { ...p.tool } } : { ...p })),
    };
  }
  return next;
}

export function applyEvent(state: ChatState, ev: GatewayEvent): ChatState {
  if (ev.session_id && state.sessionId && ev.session_id !== state.sessionId) return state;
  const p = ev.payload ?? {};
  const s: ChatState = { ...state, items: cloneTail(state.items) };
  if (typeof ev.seq === "number") s.lastSeq = ev.seq;
  if (ev.replay_epoch) s.replayEpoch = ev.replay_epoch;
  if (typeof ev.execution_generation === "number") s.generation = ev.execution_generation;

  switch (ev.type) {
    case "message.start":
      s.running = true;
      s.status = "";
      current(s.items);
      break;
    case "message.delta": {
      const a = current(s.items);
      // null text = segment boundary: the next chunk starts a new text block.
      if (p.text === null) a.parts.push({ type: "text", text: "" });
      else appendText(a, str(p.text));
      break;
    }
    case "message.interim":
      if (!p.already_streamed) appendText(current(s.items), str(p.text));
      current(s.items).parts.push({ type: "text", text: "" });
      break;
    case "reasoning.delta":
    case "thinking.delta":
      current(s.items).reasoning += str(p.text);
      break;
    case "reasoning.available": {
      const a = current(s.items);
      if (!a.reasoning) a.reasoning = str(p.text);
      break;
    }
    case "tool.generating":
      s.status = str(p.name);
      break;
    case "tool.start":
      current(s.items).parts.push({
        type: "tool",
        tool: {
          id: str(p.tool_id),
          name: str(p.name),
          context: str(p.context) || undefined,
          preview: str(p.preview) || str(p.args_text) || undefined,
          done: false,
        },
      });
      break;
    case "tool.progress": {
      const tool = ownTool(s.items, str(p.tool_id));
      if (tool) tool.progress = str(p.message) || (typeof p.percent === "number" ? `${Math.round(p.percent)}%` : "");
      break;
    }
    case "tool.complete": {
      let tool = ownTool(s.items, str(p.tool_id));
      if (!tool) {
        tool = { id: str(p.tool_id), name: str(p.name), done: true };
        current(s.items).parts.push({ type: "tool", tool });
      }
      tool.done = true;
      tool.summary = str(p.summary) || undefined;
      tool.result = str(p.result_text) || (typeof p.result === "string" ? p.result : undefined);
      tool.durationS = typeof p.duration_s === "number" ? p.duration_s : undefined;
      break;
    }
    case "message.complete": {
      const a = current(s.items);
      a.parts = a.parts.filter((part) => part.type !== "text" || part.text);
      const streamed = a.parts.some((part) => part.type === "text");
      if (!streamed && typeof p.text === "string" && p.text) a.parts.push({ type: "text", text: p.text });
      if (!a.reasoning && typeof p.reasoning === "string") a.reasoning = p.reasoning;
      a.streaming = false;
      a.status = str(p.status) || undefined;
      a.error = str(p.error) || undefined;
      s.running = false;
      s.status = "";
      break;
    }
    case "approval.request":
    case "clarify.request": {
      if (typeof p.prompt_id !== "string") break;
      // The owner's PendingControls prompt dict (gateway/session_pending_controls.py:25-52).
      const prompt = p as unknown as CanonicalPendingPrompt;
      s.prompts = [...s.prompts.filter((x) => x.prompt_id !== prompt.prompt_id), prompt];
      break;
    }
    case "approval.settled":
    case "clarify.settled":
      s.prompts = s.prompts.filter((x) => x.prompt_id !== p.prompt_id);
      break;
    case "approval.cancelled":
      s.prompts = s.prompts.filter((x) => x.kind !== "approval");
      break;
    case "session.title":
      s.title = str(p.title);
      break;
    case "session.info":
      if (typeof p.title === "string") s.title = p.title;
      if (typeof p.model === "string") s.model = p.model;
      if (typeof p.running === "boolean") s.running = p.running;
      break;
    case "status.update":
      s.status = str(p.text);
      break;
    case "notice":
      s.items.push({ kind: "notice", text: str(p.message), level: "info" });
      break;
    case "error":
      s.items.push({ kind: "notice", text: str(p.message), level: "error" });
      break;
    case "session.replay_gap":
      s.needsResync = true;
      break;
    default:
      // Unrendered event types still advance the replay cursor.
      return { ...state, lastSeq: s.lastSeq, generation: s.generation, replayEpoch: s.replayEpoch };
  }
  return s;
}

/** Plain text of an assistant turn (copy button). */
export function assistantText(item: ChatItem): string {
  if (item.kind !== "assistant") return item.text;
  return item.parts.map((p) => (p.type === "text" ? p.text : "")).join("");
}
