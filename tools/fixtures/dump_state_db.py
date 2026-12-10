"""Create a state.db through the upstream writer -> crates/hermes-state/tests/fixtures/upstream_v35.db.

Sessions (CLI chat with tool calls + title, a compression parent/child pair, a delegate subagent) are
written via upstream `hermes_state.SessionDB` in a temp HERMES_HOME, then copied to a single file with
`VACUUM INTO` (no WAL sidecars). Timestamps come from upstream (wall clock), so bytes differ per run;
schema and row content do not.
Usage: python dump_state_db.py <out.db>
"""
import json
import os
import sqlite3
import sys
import tempfile
import warnings

sys.path.insert(0, os.environ.get("HERMES_UPSTREAM", "/tmp/hermes-upstream"))
warnings.simplefilter("ignore")


def main():
    out = os.path.abspath(sys.argv[1])
    home = tempfile.mkdtemp()
    os.environ.update(HERMES_HOME=home, HOME=home)
    import hermes_state
    from persistence.conversation.sessions import SessionLineageKind

    db = hermes_state.SessionDB()
    db.create_session("20260101_000000_aaaaaa", "cli", model="anthropic/claude-sonnet-4", cwd="/work")
    db.append_message("20260101_000000_aaaaaa", "user", "List the files in /work")
    db.append_message("20260101_000000_aaaaaa", "assistant", "", reasoning="Need a listing.", tool_calls=[
        {"id": "call_1", "type": "function", "function": {"name": "terminal", "arguments": json.dumps({"command": "ls /work"})}}],
        finish_reason="tool_calls")
    db.append_message("20260101_000000_aaaaaa", "tool", json.dumps({"output": "a.txt\nb.txt", "exit_code": 0}),
                      tool_name="terminal", tool_call_id="call_1")
    db.append_message("20260101_000000_aaaaaa", "assistant", "There are two files: a.txt and b.txt.",
                      finish_reason="stop", token_count=12)
    db.set_session_title("20260101_000000_aaaaaa", "Listing work files")
    db.end_session("20260101_000000_aaaaaa", "user_exit")

    db.create_session("20260102_000000_bbbbbb", "telegram", model="openai/gpt-5", user_id="42", chat_id="42", chat_type="dm")
    db.append_message("20260102_000000_bbbbbb", "user", "Remember the deploy steps")
    db.append_message("20260102_000000_bbbbbb", "assistant", "Noted: build, test, ship.")
    db.set_session_title("20260102_000000_bbbbbb", "Deploy steps")
    db.end_session("20260102_000000_bbbbbb", "compression")
    db.create_session("20260102_000100_cccccc", "telegram", model="openai/gpt-5", user_id="42", chat_id="42",
                      chat_type="dm", parent_session_id="20260102_000000_bbbbbb")
    db.append_message("20260102_000100_cccccc", "user", "Summary of earlier conversation: deploy steps.",
                      _compressed_summary=True)
    db.append_message("20260102_000100_cccccc", "user", "And the rollback?")
    db.append_message("20260102_000100_cccccc", "assistant", "Revert the tag and redeploy.")
    db.set_session_title("20260102_000100_cccccc", db.get_next_title_in_lineage("Deploy steps"))

    db.create_session("20260103_000000_dddddd", "subagent", parent_session_id="20260101_000000_aaaaaa",
                      lineage_kind=SessionLineageKind.DELEGATE)
    db.append_message("20260103_000000_dddddd", "user", "Count lines in a.txt")
    db.append_message("20260103_000000_dddddd", "assistant", "3 lines.")
    db.end_session("20260103_000000_dddddd", "completed")
    db.close()

    if os.path.exists(out):
        os.remove(out)
    con = sqlite3.connect(os.path.join(home, "state.db"))
    con.execute("VACUUM INTO ?", (out,))
    con.close()
    con = sqlite3.connect(out)
    # Upstream tracks the schema in table schema_version (PRAGMA user_version stays 0).
    uv = con.execute("SELECT version FROM schema_version").fetchone()[0]
    n = con.execute("SELECT count(*) FROM sessions").fetchone()[0]
    con.close()
    if uv != 35:
        sys.exit(f"state: schema_version {uv} != 35")
    print(f"state: schema_version {uv}, {n} sessions -> {out}")


if __name__ == "__main__":
    main()
