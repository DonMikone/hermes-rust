"""Dump upstream tool schemas + schema-rewrite constants -> crates/hermes-tools/src/schemas.json.

The Rust registry embeds this file (include_str!) so every advertised name, description and
parameter is byte-identical to upstream @ pin. Dynamic parts (terminal file-tools hint, V4A patch
layer, macOS search note, delegate_task limits) are rebuilt in Rust from the constants below.
Usage: python dump_tool_schemas.py <out.json>
"""
import json
import os
import sys
import tempfile

sys.path.insert(0, os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream"))
home = tempfile.mkdtemp()
os.environ.update(HERMES_HOME=home)

TOOLS = ["web_search", "web_extract", "terminal", "process_manage", "read_file", "write_file", "patch",
         "search_files", "todo_list", "session_search", "clarify", "delegate_task", "cronjob_manage"]


def main():
    out = sys.argv[1]
    from tools.registry import registry, discover_builtin_tools
    discover_builtin_tools()
    from tools import file_tools as ft, terminal_tool as tt, delegate_task_tool as dt
    from terminal_backends import local_env_policy as lep

    schemas = {}
    for name in TOOLS:
        entry = registry.get_entry(name)
        assert entry is not None, name
        schemas[name] = {**entry.schema, "name": name}
    # search_files: the macOS note is appended at import on darwin only; store the bare form.
    sf = dict(schemas["search_files"])
    sf["description"] = sf["description"].replace(ft._MACOS_SEARCH_NOTE, "") if ft._MACOS_SEARCH_NOTE else sf["description"]
    schemas["search_files"] = sf
    macos_note = (" On macOS, broad searches above the user home automatically skip TCC-protected folders (Desktop, "
                  "Documents, Downloads, Library, Movies, Music, Pictures); target one directly when access is intentional.")
    assert not ft._MACOS_SEARCH_NOTE or ft._MACOS_SEARCH_NOTE == macos_note

    consts = {
        "terminal_file_tools_hint": tt.TERMINAL_FILE_TOOLS_HINT,
        "search_files_macos_note": macos_note,
        "patch_v4a_description": ft._PATCH_V4A_DESCRIPTION,
        "patch_v4a_param": ft._PATCH_V4A_PARAM,
        "delegate_description_head": dt._DESCRIPTION_HEAD,
        "delegate_description_delivery": dt._DESCRIPTION_DELIVERY,
        "delegate_delivery_joined": dt._DELIVERY_JOINED,
        "delegate_delivery_independent": dt._DELIVERY_INDEPENDENT,
        "delegate_oneshot_delivery": dt._ONESHOT_DESCRIPTION_DELIVERY,
        "delegate_description_tail": dt._DESCRIPTION_TAIL,
        # Hermes-managed provider/tool/adapter credentials: never passed through to children.
        "provider_env_blocklist": sorted(lep._HERMES_PROVIDER_ENV_BLOCKLIST),
    }
    with open(out, "w") as f:
        json.dump({"schemas": schemas, "consts": consts}, f, indent=1, ensure_ascii=False)
        f.write("\n")


if __name__ == "__main__":
    main()
