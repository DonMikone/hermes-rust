"""Dump upstream approval helper verdicts -> crates/hermes-tools/tests/fixtures/approval_aux.json.

Inputs are collected by running upstream's approval tests with the helpers wrapped (as
dump_approval.py does for the detectors): smart._strip_shell_comments,
floors._has_allowlist_shell_operator, remote_vcs.detect_remote_writes,
patterns.detect_content_rule_keys and floors._match_user_deny_rule (with the deny globs in force).
Usage: python dump_approval_aux.py <out.json>
"""
import json
import os
import subprocess
import sys
import tempfile

UPSTREAM = os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream")
TEST_GLOBS = ["tests/approval", "tests/tools/test_approval_provenance.py",
              "tests/tools/test_approval_answer_allowlist.py"]
MAX_LEN = 2000

PLUGIN = r'''
import json, os
from approval import smart, floors, context
from approval.detection import remote_vcs, patterns
_out = open(os.environ["HERMES_FIXTURE_SINK"], "a")
def _wrap(mod, name, kind, extra=None):
    orig = getattr(mod, name)
    def w(command, *a, **k):
        if isinstance(command, str):
            rec = {"kind": kind, "command": command}
            if extra:
                try:
                    rec.update(extra())
                except Exception:
                    return orig(command, *a, **k)
            _out.write(json.dumps(rec) + "\n"); _out.flush()
        return orig(command, *a, **k)
    setattr(mod, name, w)
_wrap(smart, "_strip_shell_comments", "strip")
_wrap(floors, "_has_allowlist_shell_operator", "allowlist_op")
_wrap(remote_vcs, "detect_remote_writes", "remote")
_wrap(patterns, "detect_content_rule_keys", "content")
def _globs():
    cfg = context._get_approval_config()
    deny = cfg.get("deny") or []
    if not isinstance(deny, list) or not all(isinstance(x, str) for x in deny):
        raise ValueError
    return {"deny": deny}
_wrap(floors, "_match_user_deny_rule", "deny", _globs)
'''


def collect() -> list:
    with tempfile.TemporaryDirectory() as d:
        open(os.path.join(d, "fixture_aux_collect.py"), "w").write(PLUGIN)
        sink = os.path.join(d, "sink.jsonl")
        env = dict(os.environ, HERMES_FIXTURE_SINK=sink, PYTHONPATH=d + os.pathsep + UPSTREAM)
        subprocess.run([sys.executable, "-m", "pytest", "-q", "--no-header", "-p", "fixture_aux_collect",
                        "-p", "no:cacheprovider", "-o", "addopts=", *TEST_GLOBS],
                       cwd=UPSTREAM, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        recs = {}
        if os.path.exists(sink):
            for line in open(sink):
                r = json.loads(line)
                c = r["command"]
                if len(c) > MAX_LEN or "pytest-" in c or "/tmp" in c or "/private/var" in c \
                        or tempfile.gettempdir() in c or os.path.expanduser("~") in c:
                    continue
                recs[json.dumps(r, sort_keys=True)] = r
    return list(recs.values())


def main():
    out = sys.argv[1]
    recs = collect()
    os.environ.update(HOME="/home/user", HERMES_HOME="/home/user/.hermes")
    os.environ.pop("SUDO_PASSWORD", None)
    sys.path.insert(0, UPSTREAM)
    from approval import smart, floors, context
    from approval.detection import remote_vcs, patterns
    rows = []
    for r in sorted(recs, key=lambda r: json.dumps(r, sort_keys=True)):
        c, kind = r["command"], r["kind"]
        if kind == "strip":
            r["result"] = smart._strip_shell_comments(c)
        elif kind == "allowlist_op":
            r["result"] = floors._has_allowlist_shell_operator(c)
        elif kind == "remote":
            r["result"] = remote_vcs.detect_remote_writes(c)
        elif kind == "content":
            r["result"] = patterns.detect_content_rule_keys(c)
        elif kind == "deny":
            deny = r["deny"]
            context._get_approval_config = lambda deny=deny: {"deny": deny}
            r["result"] = floors._match_user_deny_rule(c)
        rows.append(r)
    with open(out, "w") as f:
        json.dump({"upstream": "b071c23b08aaf0a03b78b010df03ebee072cc793",
                   "env": {"HOME": "/home/user", "HERMES_HOME": "/home/user/.hermes"}, "cases": rows},
                  f, indent=1, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    print(f"approval aux: {len(rows)} cases -> {out}")


if __name__ == "__main__":
    main()
