"""Dump upstream compressor behaviour @ pin into compress_upstream.json.

Run from the upstream checkout with its venv:
  cd /tmp/hermes-upstream && /tmp/hermes-py/bin/python \
    /Users/mike/Development/hermes-rust/crates/hermes-agent/tests/fixtures/dump_compress.py
"""

import copy
import json
import os
import sys
import tempfile
from unittest import mock

# Never touch the real home; byte-exact archive offload is not ported (ponytail), so it is disabled.
os.environ["HERMES_HOME"] = tempfile.mkdtemp(prefix="hermes-dump-")

import agent.context_compressor as cc
import tools.results
from agent.model_metadata import estimate_messages_tokens_rough

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "compress_upstream.json")
BIG = "x" * 4000
TODAY = "2026-10-24"


def conversation(rounds, start=0, system=True):
    msgs = [{"role": "system", "content": "SYS"}] if system else []
    for i in range(start, start + rounds):
        cid = f"c{i}"
        msgs += [
            {"role": "user", "content": f"task {i} see src/app/main.rs and #1234 {BIG}"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": cid, "type": "function", "function": {
                "name": "terminal", "arguments": '{"command": "ls -la", "timeout": 5}'}}]},
            {"role": "tool", "tool_call_id": cid, "content": f"error {i}: {BIG}"},
            {"role": "assistant", "content": f"done {i} {BIG}"},
        ]
    return msgs


def no_user_conversation(rounds):
    msgs = [{"role": "system", "content": "cron job system"}]
    for i in range(rounds):
        cid = f"n{i}"
        msgs += [
            {"role": "assistant", "content": f"step {i}", "tool_calls": [{"id": cid, "type": "function", "function": {
                "name": "read_file", "arguments": json.dumps({"path": f"/tmp/f{i}.txt"})}}]},
            {"role": "tool", "tool_call_id": cid, "content": f"line {i} " + BIG},
        ]
    msgs.append({"role": "assistant", "content": "all steps done " + BIG})
    return msgs


def run(compressor, msgs, reply=None, error=None, focus=None):
    calls = []

    def fake(**kw):
        calls.append(copy.deepcopy(kw["messages"]))
        if error is not None:
            raise error
        return {"choices": [{"message": {"role": "assistant", "content": reply}, "finish_reason": "stop"}]}

    with mock.patch.object(cc, "call_llm", fake), mock.patch.object(cc, "_today_for_prompt", lambda: TODAY), \
            mock.patch.object(tools.results, "_archive_backend", lambda: None):
        out = compressor.compress(copy.deepcopy(msgs), focus_topic=focus)
    return {"input": msgs, "requests": calls, "output": out}


def comp(**kw):
    kw.setdefault("config_context_length", 40000)
    return cc.ContextCompressor(model="m", quiet_mode=True, provider="custom", **kw)


cases = {}
c = comp()
cases["lean"] = run(c, conversation(10), reply="<think>scratch</think>## Goal\nship it")
cases["lean_iterative"] = run(c, cases["lean"]["output"] + conversation(6, start=10)[1:], reply="## Goal\nship it again")
cases["legacy"] = run(comp(tail_mode="legacy"), conversation(10), reply="## Goal\nlegacy")
c = comp()
c._session_id = "sess-1"
cases["focus_session"] = run(c, conversation(10), reply="## Goal\nfocused", focus="database")
cases["fallback"] = run(comp(), conversation(10), error=Exception("boom"))
cases["no_user"] = run(comp(), no_user_conversation(12),
                       reply="## Historical Task Snapshot\nNone. This session contains no user-authored turns.\n\n## Goal\ncron")
for case in cases.values():
    case["input_tokens"] = estimate_messages_tokens_rough(case["input"])

thresholds = []
for ctx, max_tokens, pct in [(256_000, 0, 0.5), (1_000_000, 0, 0.5), (32_000, 0, 0.5), (200_000, 40_000, 0.5), (64_000, 0, 0.5), (8_000, 0, 0.5)]:
    t = cc.ContextCompressor(model="m", threshold_percent=pct, config_context_length=ctx, max_tokens=max_tokens or None, quiet_mode=True)
    thresholds.append({"ctx": ctx, "max_tokens": max_tokens, "pct": pct, "threshold": t.threshold_tokens,
                       "tail_budget": t.tail_token_budget, "max_summary_tokens": t.max_summary_tokens})

tool_summaries = []
for name, args, content in [
    ("terminal", {"command": "make test", "timeout": 5}, json.dumps({"output": "a\nb\nFAILED x", "exit_code": 2})),
    ("terminal", {"command": "ls"}, json.dumps({"output": "a\nb", "exit_code": 0})),
    ("read_file", {"path": "src/x.rs", "offset": 10}, "y" * 5000),
    ("write_file", {"path": "a.txt", "content": "1\n2\n3"}, '{"success": true}'),
    ("write_file", {"path": "a.txt", "content": "1"}, '{"error": "stale write"}'),
    ("search_files", {"pattern": "foo", "path": "src"}, '{"total_count": 7}'),
    ("patch", {"path": "a.rs", "old_string": "x", "new_string": "y"}, "z" * 300),
    ("web_search", {"query": "rust"}, "r" * 900),
    ("web_extract", {"urls": ["https://a.example", "https://b.example"]}, "e" * 900),
    ("skill_view", {"name": "deploy"}, "body " * 100),
    ("memory", {"action": "add", "target": "user"}, '{"success": true}'),
    ("clarify", {}, json.dumps({"responses": [{"status": "answered", "user_response": "blue"}]})),
    ("process_manage", {"action": "poll", "session_id": "p1"}, json.dumps({"exit_code": 3})),
    ("custom_tool", {"alpha": "one", "beta": [1, 2]}, "q" * 400),
    ("terminal", {"command": "rm -rf /"}, json.dumps({"status": "blocked", "error": "BLOCKED: user did NOT consent"})),
]:
    tool_summaries.append({"name": name, "args": json.dumps(args), "content": content,
                           "summary": cc._summarize_tool_result(name, json.dumps(args), content)})

text = json.dumps({"cases": cases, "thresholds": thresholds, "tool_summaries": tool_summaries}, ensure_ascii=False, indent=1)
# The 4,000-char filler is stored as a placeholder the Rust test expands.
assert "@BIG@" not in text
with open(OUT, "w") as f:
    f.write(text.replace(BIG, "@BIG@"))
print("wrote", OUT, file=sys.stderr)
