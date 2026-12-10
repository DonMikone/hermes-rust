"""Dump upstream agent-loop string constants -> crates/hermes-agent/tests/fixtures/session_rules.json.

For each module, every top-level UPPER_CASE (optionally `_`-prefixed) name assigned in that module's
source whose value is JSON-representable (str/int/float/bool/None, tuple/list/set of those, dict of
those) or a compiled regex (dumped as {"regex": pattern, "flags": int}).
Usage: python dump_session_rules.py <out.json>
"""
import ast
import importlib
import json
import logging
import os
import re
import sys
import tempfile

UPSTREAM = os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream")
sys.path.insert(0, UPSTREAM)
logging.disable(logging.CRITICAL)

MODULES = [
    "session_rules.turns", "agent.context_compressor", "agent.conversation_compression", "agent.compression_marker",
    "agent.conversation_loop", "agent.turn_iteration_prep", "agent.background_review", "agent.verify_hooks",
    "agent.verification_stop", "agent.turn_recovery", "agent.agent_runtime_helpers",
]
NAME = re.compile(r"^_*[A-Z][A-Z0-9_]*$")
PRIM = (str, int, float, bool, type(None))


def encode(v):
    if isinstance(v, PRIM):
        return v, True
    if isinstance(v, re.Pattern):
        return {"regex": v.pattern, "flags": int(v.flags)}, True
    if isinstance(v, (tuple, list, set, frozenset)):
        items = [encode(x) for x in v]
        if all(ok for _, ok in items):
            vals = [x for x, _ in items]
            return (sorted(vals, key=json.dumps) if isinstance(v, (set, frozenset)) else vals), True
        return None, False
    if isinstance(v, dict) and all(isinstance(k, str) for k in v):
        items = {k: encode(x) for k, x in v.items()}
        if all(ok for _, ok in items.values()):
            return {k: x for k, (x, _) in items.items()}, True
    return None, False


def top_level_names(path):
    names = []
    for node in ast.parse(open(path, encoding="utf-8").read()).body:
        targets = node.targets if isinstance(node, ast.Assign) else [node.target] if isinstance(node, ast.AnnAssign) else []
        names += [t.id for t in targets if isinstance(t, ast.Name) and NAME.match(t.id)]
    return names


def main():
    out = os.path.abspath(sys.argv[1])
    home = tempfile.mkdtemp()
    os.environ.update(HERMES_HOME=home, HOME=home)
    result = {}
    for mod in MODULES:
        m = importlib.import_module(mod)
        consts = {}
        for name in top_level_names(os.path.join(UPSTREAM, *mod.split(".")) + ".py"):
            val, ok = encode(getattr(m, name, None))
            if ok:
                consts[name] = val
        result[mod] = dict(sorted(consts.items()))
    with open(out, "w") as f:
        json.dump(result, f, indent=1, ensure_ascii=False)
        f.write("\n")
    print(f"session_rules: {sum(map(len, result.values()))} constants -> {out}")


if __name__ == "__main__":
    main()
