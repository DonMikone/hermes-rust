import { describe, expect, it } from "vitest";
import { applyEvent, assistantText, emptyState, fromSnapshot, transcriptItems, withUserMessage, type ChatState } from "../src/lib/gateway/chat";
import type { GatewayEvent } from "../src/lib/gateway/client";
import type { CanonicalSnapshot } from "../src/lib/gateway/contract";

const snapshot = (over: Partial<CanonicalSnapshot> = {}): CanonicalSnapshot => ({
  session_id: "live-1",
  stored_session_id: "20260101_x",
  messages: [],
  message_count: 0,
  running: false,
  authority_epoch: 1,
  replay_epoch: "ep",
  last_sequence: 4,
  subscription_id: "sub",
  revision: 1,
  execution_generation: 2,
  pending: [],
  prompts: [],
  info: { desktop_protocol: "hermes-gateway-v1", title: "Hello", model: "gpt-x" },
  ...over,
});

const ev = (type: string, payload: Record<string, unknown> = {}, extra: Partial<GatewayEvent> = {}): GatewayEvent => ({
  type,
  session_id: "live-1",
  payload,
  ...extra,
});

function run(state: ChatState, ...events: GatewayEvent[]): ChatState {
  return events.reduce(applyEvent, state);
}

describe("snapshot", () => {
  it("adopts ids, cursor, generation and title/model from the canonical snapshot", () => {
    const s = fromSnapshot(snapshot());
    expect(s).toMatchObject({ sessionId: "live-1", title: "Hello", model: "gpt-x", lastSeq: 4, generation: 2, replayEpoch: "ep" });
  });

  it("folds stored tool rows into the preceding assistant turn and prefers display_messages", () => {
    const items = transcriptItems([
      { role: "user", content: "list files" },
      { role: "assistant", content: "", reasoning: "think" },
      { role: "tool", name: "terminal", context: "ls", tool_call_id: "c1", content: "a.txt" },
      { role: "assistant", content: [{ type: "text", text: "Found " }, { type: "text", text: "a.txt" }] },
      { role: "system", content: "ignored" },
    ]);
    expect(items).toEqual([
      { kind: "user", text: "list files" },
      {
        kind: "assistant",
        reasoning: "think",
        streaming: false,
        parts: [
          { type: "tool", tool: { id: "c1", name: "terminal", context: "ls", result: "a.txt", done: true } },
          { type: "text", text: "Found a.txt" },
        ],
      },
    ]);
    const s = fromSnapshot(snapshot({ messages: [{ role: "user", text: "raw" }], display_messages: [{ role: "user", text: "shown" }] }));
    expect(s.items).toEqual([{ kind: "user", text: "shown" }]);
  });
});

describe("streaming turn", () => {
  it("streams deltas, honours segment boundaries and keeps reasoning apart", () => {
    const s = run(
      withUserMessage(fromSnapshot(snapshot()), "hi"),
      ev("message.start", {}, { seq: 5, execution_generation: 3 }),
      ev("reasoning.delta", { text: "Let me " }),
      ev("thinking.delta", { text: "think." }),
      ev("message.delta", { text: "Hel" }),
      ev("message.delta", { text: "lo" }),
      ev("message.delta", { text: null }),
      ev("message.delta", { text: "Second" }, { seq: 9 }),
    );
    const last = s.items.at(-1)!;
    expect(s.running).toBe(true);
    expect(s.generation).toBe(3);
    expect(s.lastSeq).toBe(9);
    expect(last).toMatchObject({ kind: "assistant", streaming: true, reasoning: "Let me think." });
    expect(last.kind === "assistant" && last.parts).toEqual([
      { type: "text", text: "Hello" },
      { type: "text", text: "Second" },
    ]);
  });

  it("tracks tool calls from start through progress to completion", () => {
    const s = run(
      emptyState(),
      ev("message.start"),
      ev("tool.start", { tool_id: "t1", name: "read_file", context: "README.md" }),
      ev("tool.progress", { tool_id: "t1", name: "read_file", progress: 1, percent: 49.6 }),
    );
    const mid = s.items[0];
    expect(mid.kind === "assistant" && mid.parts[0]).toEqual({
      type: "tool",
      tool: { id: "t1", name: "read_file", context: "README.md", preview: undefined, progress: "50%", done: false },
    });
    const done = applyEvent(s, ev("tool.complete", { tool_id: "t1", name: "read_file", summary: "12 lines", duration_s: 0.2, result_text: "# hi" }));
    const item = done.items[0];
    expect(item.kind === "assistant" && item.parts[0]).toMatchObject({
      tool: { done: true, summary: "12 lines", result: "# hi", durationS: 0.2 },
    });
    // copy-on-write: the earlier state still shows the running tool
    expect(mid.kind === "assistant" && mid.parts[0].type === "tool" && mid.parts[0].tool.done).toBe(false);
  });

  it("message.complete seals the turn and uses the final text only when nothing streamed", () => {
    const streamed = run(emptyState(), ev("message.delta", { text: "abc" }), ev("message.delta", { text: null }), ev("message.complete", { text: "abc", status: "complete" }));
    expect(streamed.items[0]).toEqual({
      kind: "assistant",
      parts: [{ type: "text", text: "abc" }],
      reasoning: "",
      streaming: false,
      status: "complete",
      error: undefined,
    });
    expect(streamed.running).toBe(false);

    const silent = run(emptyState(), ev("message.start"), ev("message.complete", { text: "final", reasoning: "r", status: "error", error: "boom" }));
    expect(silent.items[0]).toMatchObject({ parts: [{ type: "text", text: "final" }], reasoning: "r", status: "error", error: "boom" });
    expect(assistantText(silent.items[0])).toBe("final");
  });

  it("interim commentary that was not streamed becomes its own block", () => {
    const s = run(emptyState(), ev("message.interim", { text: "Checking…", already_streamed: false }), ev("message.delta", { text: "Done" }));
    const a = s.items[0];
    expect(a.kind === "assistant" && a.parts.filter((p) => p.type === "text" && p.text)).toEqual([
      { type: "text", text: "Checking…" },
      { type: "text", text: "Done" },
    ]);
  });
});

describe("prompts and session events", () => {
  const approval = { kind: "approval", prompt_id: "p1", execution_generation: 3, command: "rm -rf build", choices: ["once", "deny"] };

  it("opens approval/clarify prompts and closes them when settled or cancelled", () => {
    let s = run(emptyState(), ev("approval.request", approval), ev("clarify.request", { kind: "clarify", prompt_id: "q1", execution_generation: 3, question: "Which?", choices: [] }));
    expect(s.prompts.map((p) => p.prompt_id)).toEqual(["p1", "q1"]);
    s = applyEvent(s, ev("approval.request", { ...approval, command: "rm -rf dist" }));
    expect(s.prompts.map((p) => [p.prompt_id, p.command])).toEqual([["q1", undefined], ["p1", "rm -rf dist"]]);
    s = applyEvent(s, ev("clarify.settled", { prompt_id: "q1", execution_generation: 3 }));
    expect(s.prompts.map((p) => p.prompt_id)).toEqual(["p1"]);
    s = applyEvent(s, ev("approval.cancelled", { reason: "interrupt", cancelled_count: 1, request_ids: ["p1"] }));
    expect(s.prompts).toEqual([]);
  });

  it("ignores frames for another session", () => {
    const s = fromSnapshot(snapshot());
    expect(applyEvent(s, { ...ev("message.delta", { text: "x" }), session_id: "other" })).toBe(s);
  });

  it("applies title, info, status, notices and errors", () => {
    const s = run(
      fromSnapshot(snapshot()),
      ev("session.title", { session_id: "live-1", title: "Renamed" }),
      ev("session.info", { model: "claude", running: true }),
      ev("status.update", { kind: "compress", text: "Compressing…" }),
      ev("notice", { message: "caps refreshed" }),
      ev("error", { message: "model switch failed" }),
    );
    expect(s).toMatchObject({ title: "Renamed", model: "claude", running: true, status: "Compressing…" });
    expect(s.items.slice(-2)).toEqual([
      { kind: "notice", text: "caps refreshed", level: "info" },
      { kind: "notice", text: "model switch failed", level: "error" },
    ]);
  });

  it("flags a replay gap and still advances the cursor on unrendered events", () => {
    let s = applyEvent(fromSnapshot(snapshot()), ev("todo.updated", {}, { seq: 11 }));
    expect(s.lastSeq).toBe(11);
    expect(s.items).toEqual([]);
    s = applyEvent(s, ev("session.replay_gap", { replay_epoch: "ep2", latest_seq: 40 }));
    expect(s.needsResync).toBe(true);
  });
});
