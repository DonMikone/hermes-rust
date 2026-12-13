#!/bin/sh
# Python ↔ Rust interop on a throwaway HERMES_HOME (local only; needs the upstream venv).
#   HERMES_PY   upstream venv               (default /tmp/hermes-py)
#   UPSTREAM    upstream checkout @ pin     (default /tmp/hermes-upstream)
#   HERMES_RS   hermes-rs binary            (default target/release/hermes-rs)
# Builds hermes-rs and the mock provider in release mode when missing. Exit 0 = all checks passed.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
PY=${HERMES_PY:-/tmp/hermes-py}/bin
UPSTREAM=${UPSTREAM:-/tmp/hermes-upstream}
RS=${HERMES_RS:-$root/target/release/hermes-rs}
MOCK=$root/target/release/examples/mock_provider
PORT=${MOCK_PORT:-18081}
[ -x "$PY/hermes" ] || { echo "interop: upstream venv missing at $PY" >&2; exit 2; }
[ -x "$RS" ] || (cd "$root" && cargo build --release)
[ -x "$MOCK" ] || (cd "$root" && cargo build --release -p hermes-agent --example mock_provider)

HERMES_HOME=$(mktemp -d)
export HERMES_HOME
pids=
cleanup() { for p in $pids; do kill "$p" 2>/dev/null || true; done; rm -rf "$HERMES_HOME"; }
trap cleanup EXIT INT TERM
cd "$HERMES_HOME"
fail() { echo "interop: FAIL: $*" >&2; exit 1; }
ok() { echo "interop: ok: $*"; }
pyrun() { (cd "$UPSTREAM" && "$PY/python" -W ignore - "$@"); }

# 1. Python writes config, memory and a session.
"$PY/hermes" config set agent.max_turns 7 >/dev/null
pyrun <<'EOF'
from hermes_state import SessionDB
from tools.memory_tool_store import MemoryStore
db = SessionDB()
sid = db.create_session("py-interop-1", "cli")
db.set_session_title(sid, "from python")
db.append_message(sid, "user", "hello from python")
db.append_message(sid, "assistant", "hi from python")
db.close()
m = MemoryStore()
assert m.add("memory", "Python wrote this entry")["success"]
assert m.add("memory", "Second fact § with a section sign")["success"]
assert m.add("user", "User likes Rust")["success"]
EOF
cp "$HERMES_HOME/memories/MEMORY.md" mem0
cp "$HERMES_HOME/memories/USER.md" user0

# 2. hermes-rs reads them.
[ "$("$RS" config get agent.max_turns)" = 7 ] || fail "hermes-rs config get agent.max_turns"
ok "hermes-rs reads Python config"
"$RS" sessions list | grep -q 'py-interop-1' || fail "hermes-rs sessions list misses the Python session"
ok "hermes-rs lists the Python session"
"$RS" memory backend okf --import >/dev/null
n=$(find "$HERMES_HOME/memories/wiki/memory" "$HERMES_HOME/memories/wiki/user" -name '*.md' ! -name index.md | wc -l | tr -d ' ')
[ "$n" = 3 ] || fail "okf import produced $n articles, want 3"
ok "hermes-rs imports Python memory into okf (3 articles)"

# 3. hermes-rs writes; Python reads.
"$RS" memory backend builtin --import >/dev/null
cmp -s mem0 "$HERMES_HOME/memories/MEMORY.md" || fail "MEMORY.md bytes differ after okf → builtin"
cmp -s user0 "$HERMES_HOME/memories/USER.md" || fail "USER.md bytes differ after okf → builtin"
ok "MEMORY.md/USER.md byte-identical after builtin → okf → builtin"
pyrun <<'EOF'
from tools.memory_tool_store import MemoryStore
m = MemoryStore(); m.load_from_disk()
assert m.memory_entries == ["Python wrote this entry", "Second fact § with a section sign"], m.memory_entries
assert m.user_entries == ["User likes Rust"], m.user_entries
EOF
ok "Python reads the memory hermes-rs wrote"

"$MOCK" --port "$PORT" --answer "interop mock answer" >/dev/null 2>&1 &
pids="$pids $!"
"$RS" config set agent.max_turns 9 >/dev/null
"$RS" config set model.provider custom >/dev/null
"$RS" config set model.base_url "http://127.0.0.1:$PORT/v1" >/dev/null
"$RS" config set model.default mock-model >/dev/null
printf 'OPENAI_API_KEY=sk-interop\n' >>"$HERMES_HOME/.env"
for _ in 1 2 3 4 5 6 7 8 9 10; do curl -fs "http://127.0.0.1:$PORT/v1/models" >/dev/null 2>&1 && break; sleep 0.2; done
"$RS" chat -Q -q hello 2>/dev/null | grep -q 'interop mock answer' || fail "hermes-rs chat -q against the mock provider"
[ "$(sqlite3 "$HERMES_HOME/state.db" 'select version from schema_version')" = 35 ] || fail "state.db schema version"
[ "$("$PY/hermes" config get agent.max_turns 2>/dev/null | tail -1)" = 9 ] || fail "Python config get agent.max_turns"
ok "Python reads hermes-rs config"
"$PY/hermes" sessions list 2>/dev/null | grep -q 'py-interop-1' || fail "Python sessions list after hermes-rs wrote"
pyrun <<'EOF'
import os, sqlite3
from hermes_state import SessionDB
ids = [r[0] for r in sqlite3.connect(os.path.join(os.environ["HERMES_HOME"], "state.db"))
       .execute("select id from sessions where id != 'py-interop-1'")]
assert len(ids) == 1, ids
msgs = SessionDB(read_only=True).get_messages(ids[0])
assert [m["role"] for m in msgs] == ["user", "assistant"], msgs
assert msgs[1]["content"] == "interop mock answer", msgs[1]
EOF
ok "Python reads the session hermes-rs wrote"

# hermes-rs chat started a Rust owner; stop it so the Python gateway can take the profile.
"$RS" gateway stop >/dev/null 2>&1 || true
i=0
while [ -f "$HERMES_HOME/gateway.pid" ]; do i=$((i + 1)); [ $i -lt 40 ] || fail "hermes-rs owner did not stop"; sleep 0.25; done
# 4. A running Python gateway owns the profile → hermes-rs refuses with exit 3.
"$PY/hermes" gateway run >/dev/null 2>&1 &
gw=$!
pids="$pids $gw"
i=0
until [ -f "$HERMES_HOME/gateway.pid" ]; do i=$((i + 1)); [ $i -lt 60 ] || fail "Python gateway did not start"; sleep 0.5; done
set +e
"$RS" chat -q x >/dev/null 2>err
rc=$?
set -e
want="hermes-rs: a Python Hermes gateway (pid $gw) owns this profile ($HERMES_HOME). Stop it first (hermes gateway stop) or use another profile (-p)."
[ "$rc" = 3 ] || fail "exit $rc with a Python owner, want 3"
[ "$(cat err)" = "$want" ] || fail "refusal text: $(cat err)"
ok "Python owner → hermes-rs exits 3 with the exact message"
echo "interop: all checks passed"
