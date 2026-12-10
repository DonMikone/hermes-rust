"""Dump upstream approval regex sources -> crates/hermes-tools/src/approval/patterns.json.

The approval detector is ~250 composed regexes; the Rust port compiles these exact sources
(translated to fancy-regex syntax at load) instead of re-composing them by hand.
Usage: python dump_approval_patterns.py <out.json>
"""
import json
import os
import re
import sys

UPSTREAM = os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream")
sys.path.insert(0, UPSTREAM)

MODULES = [
    "approval.detection.parser_budget", "approval.detection.ansi_c", "approval.detection.patterns",
    "approval.detection.wrappers", "approval.detection.fetch_exec", "approval.detection.shell_heredoc",
    "approval.detection.env_split", "approval.detection.git_options", "approval.detection.pipe_launchers",
    "approval.detection.config_set", "approval.detection.hermes_store", "approval.detection.home_fold",
    "approval.detection.quoted_args", "approval.detection.windows_hardline", "approval.detection.wmic",
    "approval.detection.sudo_stdin", "approval.detection.applescript", "approval.detection.remote_vcs",
    "approval.detection.variation_selectors", "approval.floors", "approval.context",
    "cron.lifecycle_guard", "utils.text",
]


def pat(p):
    return {"re": p.pattern, "flags": p.flags & (re.IGNORECASE | re.MULTILINE | re.DOTALL | re.VERBOSE)}


def main():
    import importlib
    out = {}
    for name in MODULES:
        mod = importlib.import_module(name)
        short = name.rsplit(".", 1)[-1]
        for attr, value in sorted(vars(mod).items()):
            if attr.startswith("__"):
                continue
            if isinstance(value, re.Pattern) and isinstance(value.pattern, str):
                out[f"{short}.{attr}"] = pat(value)
            elif isinstance(value, str):
                out[f"{short}.{attr}"] = value
    from approval.detection import patterns as p, remote_vcs, fetch_exec
    out["hardline"] = [[r.pattern, d, q] for r, d, q in p.HARDLINE_PATTERNS_COMPILED]
    out["hardline_no_whatif"] = [[r.pattern, d, q] for r, d, q in p._HARDLINE_PATTERNS_NO_WHATIF]
    out["dangerous"] = [[x.pattern if isinstance(x, re.Pattern) else None, d] for x, d in p.DANGEROUS_PATTERNS_COMPILED]
    out["remote_writes"] = [[r.pattern, d] for r, d in remote_vcs._COMPILED]
    m = fetch_exec.DownloadThenRunMatcher(p._SHELL_NAMES_RE)
    out["fetch_exec.run_re"] = pat(m._run_re)
    out["fetch_exec.read_run_re"] = pat(m._read_run_re)
    out["pattern_key_aliases"] = {k: sorted(v) for k, v in sorted(p._PATTERN_KEY_ALIASES.items())}
    with open(sys.argv[1], "w") as f:
        json.dump({"upstream": "b071c23b08aaf0a03b78b010df03ebee072cc793", "patterns": out}, f,
                  indent=0, ensure_ascii=False, sort_keys=True)
        f.write("\n")
    print(f"approval patterns: {len(out)} entries -> {sys.argv[1]}")


if __name__ == "__main__":
    main()
