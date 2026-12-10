"""Dump upstream shell-hook semantics -> crates/hermes-agent/tests/fixtures/hooks_upstream.json.

Ported from the Go port's internal/hooks/testdata/dump_upstream.py and extended with the event lists,
constants, config-entry parsing, per-event stdout parsing and stdin payload serialization.
Usage: python dump_hooks.py <out.json>
"""
import json
import logging
import os
import shlex
import sys
import tempfile

sys.path.insert(0, os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream"))
logging.disable(logging.CRITICAL)


def split_win(line):
    out = []
    for tok in shlex.split(line, posix=False):
        if len(tok) >= 2 and tok[0] == tok[-1] and tok[0] in ("'", '"'):
            tok = tok[1:-1]
        out.append(tok)
    return out


def safe(f, x):
    try:
        return f(x)
    except ValueError:
        return None


def r(code=0, out="", err="", timed=False, error=None):
    return {"returncode": code, "stdout": out, "stderr": err, "timed_out": timed, "elapsed_seconds": 0.1, "error": error}


RESULTS = [
    ("ok_empty", r()), ("exit2_plain", r(2)), ("exit2_stderr", r(2, err="  nope \n")),
    ("exit2_json", r(2, out='{"decision":"block","reason":"why"}')), ("exit2_json_other", r(2, out='{"context":"c"}', err="e")),
    ("exit1", r(1)), ("exit1_block", r(1, out='{"action":"block","message":"m"}')),
    ("garbage", r(0, out="Traceback")), ("garbage_exit1", r(1, out="Traceback")),
    ("list", r(0, out="[1]")), ("timeout", r(None, timed=True)), ("error", r(None, error="command not found")),
    ("block_action", r(0, out='{"action":"block","message":"m","reason":"r"}')),
    ("block_empty_msg", r(0, out='{"action":"block","message":"","reason":"r"}')),
    ("block_nonstr", r(0, out='{"action":"block","message":5}')),
    ("block_none", r(0, out='{"action":"block"}')),
    ("decision_block", r(0, out='{"decision":"block","reason":"r","message":"m"}')),
    ("modify", r(0, out='{"action":"modify","args":{"a":1}}')),
    ("modify_cc", r(0, out='{"decision":"modify","tool_input":{"b":2}}')),
    ("modify_bad", r(0, out='{"action":"modify","args":[1]}')),
    ("approve", r(0, out='{"action":"approve","message":" m ","rule_key":" k "}')),
    ("approve_bare", r(0, out='{"action":"approve"}')),
    ("context", r(0, out='{"context":"hello"}')), ("context_blank", r(0, out='{"context":"  "}')),
    ("long_stderr", r(2, err="x" * 500)),
    ("verify_continue", r(0, out='{"action":"continue","message":" go on "}')),
    ("verify_cc_block", r(0, out='{"decision":"block","reason":"tests fail"}')),
    ("verify_no_msg", r(0, out='{"action":"continue"}')),
]

CONFIG_ENTRIES = [
    {"command": "hook.sh"}, {"command": "  hook.sh  ", "matcher": "^terminal$"}, {"command": ""}, {}, "hook.sh",
    {"command": "h", "matcher": 5}, {"command": "h", "timeout": "x"}, {"command": "h", "timeout": 0},
    {"command": "h", "timeout": 999}, {"command": "h", "fail_closed": True}, {"command": "h", "failClosed": True},
    {"command": "h", "fail_closed": "yes"}, {"command": "h", "fail_closed": False, "failClosed": True},
]

PAYLOADS = [
    ("pre_tool_call", {"tool_name": "terminal", "args": {"command": "ls"}, "session_id": "s1", "task_id": "t"}),
    ("post_tool_call", {"tool_name": "read_file", "args": "notadict", "parent_session_id": "p1", "result": "ok"}),
    ("on_session_start", {"session_id": "s2", "platform": "cli"}),
    ("pre_llm_call", {"session_id": "", "user_message": "hi", "conversation_history": []}),
]


def main():
    out = os.path.abspath(sys.argv[1])
    home = tempfile.mkdtemp()
    os.environ.update(HERMES_HOME=home, HOME=home)
    from agent import shell_hooks as sh
    from hermes_cli import plugins
    from hermes_cli._subprocess_compat import split_command_line

    lines = ['a b  c', 'echo "hi there" x', "it's", "'a b'c", '"a b"c', r'C:\Users\me\x.sh --f', r'a\ b', r'"a\"b"',
             r"'a\b'", 'x "unterminated', 'end' + chr(92), '~/hooks/x.sh', r'"C:\Program Files\x.exe" arg', 'a"b c"d']
    split = [{"line": l, "posix": safe(shlex.split, l), "windows": safe(split_win, l),
              "upstream": safe(split_command_line, l)} for l in lines]

    def spec(event, fc):
        return sh.ShellHookSpec(event=event, command="hook.sh", timeout=60, fail_closed=fc)

    evaluate = []
    for ev in ["pre_tool_call", "post_tool_call", "pre_verify", "pre_llm_call"]:
        for fc in [False, True]:
            for name, res in RESULTS:
                evaluate.append({"event": ev, "fail_closed": fc, "name": name, "result": res,
                                 "want": sh._evaluate_result(spec(ev, fc), res)})

    def spec_json(s):
        return None if s is None else {"event": s.event, "command": s.command, "matcher": s.matcher,
                                       "timeout": s.timeout, "fail_closed": s.fail_closed}

    entries = []
    for ev in ["pre_tool_call", "on_session_start"]:
        for raw in CONFIG_ENTRIES:
            entries.append({"event": ev, "raw": raw, "spec": spec_json(sh._parse_single_entry(ev, 0, raw))})
    blocks = []
    for cfg in [None, [], {}, {"pre_tool_call": None}, {"pre_tool_call": "x"}, {"pre_tool_cal": [{"command": "h"}]},
                {"output_spill": {"x": 1}, "post_tool_call": [{"command": "a"}, {"bad": 1}]}]:
        specs, complete = sh._parse_hooks(cfg)
        blocks.append({"config": cfg, "specs": [spec_json(s) for s in specs], "complete": complete})

    os.chdir(home)
    payloads = []
    for ev, kw in PAYLOADS:
        payloads.append({"event": ev, "kwargs": kw,
                         "stdin": json.loads(sh._serialize_payload(ev, kw).replace(os.path.realpath(home), "@CWD@")
                                             .replace(home, "@CWD@"))})

    consts = {k: getattr(sh, k) for k in ("DEFAULT_TIMEOUT_SECONDS", "MAX_TIMEOUT_SECONDS", "ALLOWLIST_FILENAME",
                                           "_DEFAULT_BLOCK_MESSAGE", "BLOCK_EXIT_CODE", "_STDERR_MESSAGE_LIMIT")}
    consts.update(_BLOCKING_EVENTS=sorted(sh._BLOCKING_EVENTS), _TOOL_EVENTS=sorted(sh._TOOL_EVENTS))
    with open(out, "w") as f:
        json.dump({"valid_hooks": sorted(plugins.VALID_HOOKS),
                   "shell_unsupported_hooks": sorted(plugins.SHELL_UNSUPPORTED_HOOKS),
                   "constants": consts, "split": split, "evaluate": evaluate, "entries": entries,
                   "blocks": blocks, "payloads": payloads}, f, indent=1, ensure_ascii=False)
        f.write("\n")
    print(f"hooks: {len(evaluate)} evaluate cases -> {out}")


if __name__ == "__main__":
    main()
