"""Dump upstream skills_list / skill_view / skills index -> crates/hermes-tools/tests/fixtures/skills_upstream.json.

Input tree: crates/hermes-tools/tests/fixtures/skills_home (copied from the Go port's skills testdata),
used as HERMES_HOME with skills.disabled [disabled-one] and skills.external_dirs [ext].
Paths under the temp home are replaced by "@HOME@".
Usage: python dump_skills.py <skills_home_dir> <out.json>
"""
import json
import os
import shutil
import sys
import tempfile

sys.path.insert(0, os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream"))

LIST = [None, "coding", "nope"]
VIEW = [("code-review", None), ("coding/review", None), ("review", None), ("code-review", "references/checklist.md"),
        ("code-review", "nope.md"), ("code-review", "../x"), ("code-review", "scripts/run.sh"), ("deploy", None),
        ("twin", None), ("dup/a/x", None), ("mac-only", None), ("disabled-one", None), ("missing", None),
        ("/abs", None), ("a/../b", None), ("extra", None), ("flat", None), ("broken", None), ("bom", None),
        ("notes", None), ("needs-web", None)]


def main():
    src, out = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
    home = os.path.realpath(tempfile.mkdtemp())
    shutil.copytree(src, home, dirs_exist_ok=True)
    with open(os.path.join(home, "config.yaml"), "w") as f:
        f.write(f"skills:\n  disabled: [disabled-one]\n  external_dirs: [{json.dumps(os.path.join(home, 'ext'))}]\n")
    os.environ.update(HERMES_HOME=home, HOME=home)
    os.environ.pop("HERMES_SINGLE_QUERY_SESSION", None)
    os.chdir(home)

    from tools import skills_tool as st
    from agent import prompt_builder as pb

    def norm(s):
        return json.loads(s.replace(home, "@HOME@")) if isinstance(s, str) else s

    lst = [{"category": c, "out": norm(st.skills_list(category=c))} for c in LIST]
    view = [{"name": n, "file_path": p, "out": norm(st.skill_view(n, file_path=p, preprocess=False))} for n, p in VIEW]
    index = {}
    for label, tools, oneshot in [("web", {"web_search", "terminal", "skill_view"}, False),
                                  ("no_web", {"terminal", "skill_view"}, False),
                                  ("oneshot", {"web_search", "terminal", "skill_view"}, True)]:
        if oneshot:
            os.environ["HERMES_SINGLE_QUERY_SESSION"] = "1"
        st.clear_skills_cache()
        pb.clear_skills_system_prompt_cache(clear_snapshot=True)
        index[label] = pb.build_skills_system_prompt(available_tools=tools).replace(home, "@HOME@")
        os.environ.pop("HERMES_SINGLE_QUERY_SESSION", None)

    with open(out, "w") as f:
        json.dump({"platform": sys.platform, "list": lst, "view": view, "index": index},
                  f, indent=1, ensure_ascii=False)
        f.write("\n")
    print(f"skills: {len(lst)} list, {len(view)} view, {len(index)} index -> {out}")


if __name__ == "__main__":
    main()
