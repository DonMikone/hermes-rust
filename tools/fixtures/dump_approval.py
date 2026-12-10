"""Dump upstream dangerous-command verdicts -> crates/hermes-tools/tests/fixtures/approval_parity.json.

Corpus = Go port approval parity commands + every command upstream's approval tests feed into the
detectors (collected by running those tests with the detectors wrapped, see `collect`).
Usage: python dump_approval.py <out.json> [--go-corpus parity.json]
"""
import json
import os
import subprocess
import sys
import tempfile

UPSTREAM = os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream")
TEST_GLOBS = ["tests/approval", "tests/tools/test_approval_lifecycle_guard_parity.py",
              "tests/tools/test_approval_sensitive_home_writes.py", "tests/tools/test_approval_provenance.py"]
MAX_LEN = 2000  # budget/backtracking tests build megabyte commands; not useful as fixtures

PLUGIN = r'''
import json, os
from approval.detection import patterns, sudo_stdin
_out = open(os.environ["HERMES_FIXTURE_SINK"], "a")
def _wrap(mod, name):
    orig = getattr(mod, name)
    def w(command, *a, **k):
        if isinstance(command, str):
            _out.write(json.dumps(command) + "\n"); _out.flush()
        return orig(command, *a, **k)
    setattr(mod, name, w)
for n in ("detect_hardline_command", "detect_dangerous_command"):
    _wrap(patterns, n)
_wrap(sudo_stdin, "check_sudo_stdin_guard")
'''


def collect() -> set:
    with tempfile.TemporaryDirectory() as d:
        open(os.path.join(d, "fixture_collect.py"), "w").write(PLUGIN)
        sink = os.path.join(d, "sink.jsonl")
        env = dict(os.environ, HERMES_FIXTURE_SINK=sink, PYTHONPATH=d + os.pathsep + UPSTREAM)
        subprocess.run([sys.executable, "-m", "pytest", "-q", "--no-header", "-p", "fixture_collect",
                        "-p", "no:cacheprovider", "-o", "addopts=", *TEST_GLOBS],
                       cwd=UPSTREAM, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        cmds = set()
        if os.path.exists(sink):
            for line in open(sink):
                cmds.add(json.loads(line))
    # tmp paths differ per run -> not deterministic
    return {c for c in cmds if len(c) <= MAX_LEN and "pytest-" not in c and "/tmp" not in c
            and "/private/var" not in c and tempfile.gettempdir() not in c and os.path.expanduser("~") not in c}


def main():
    out = sys.argv[1]
    go = sys.argv[sys.argv.index("--go-corpus") + 1] if "--go-corpus" in sys.argv else None
    cmds = set(collect())
    if go:
        cmds |= {c["command"] for c in json.load(open(go))}
    # Deterministic home folding: fixed HOME / HERMES_HOME, no sudo password.
    os.environ.update(HOME="/home/user", HERMES_HOME="/home/user/.hermes")
    os.environ.pop("SUDO_PASSWORD", None)
    sys.path.insert(0, UPSTREAM)
    from approval.detection import patterns
    rows = []
    for c in sorted(cmds):
        hard, hdesc = patterns.detect_hardline_command(c)
        dang, key, ddesc = patterns.detect_dangerous_command(c)
        sudo, sdesc = patterns._check_sudo_stdin_guard(c)
        rows.append({"command": c, "hardline": bool(hard), "hardline_description": hdesc,
                     "dangerous": bool(dang), "pattern_key": key, "description": ddesc,
                     "sudo_stdin_blocked": bool(sudo), "sudo_stdin_description": sdesc})
    with open(out, "w") as f:
        json.dump({"upstream": "b071c23b08aaf0a03b78b010df03ebee072cc793",
                   "env": {"HOME": "/home/user", "HERMES_HOME": "/home/user/.hermes"}, "cases": rows},
                  f, indent=1, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    print(f"approval: {len(rows)} cases -> {out}")


if __name__ == "__main__":
    main()
