#!/bin/sh
# Regenerate every upstream fixture. Needs the upstream checkout (HERMES_UPSTREAM, default
# /tmp/hermes-upstream) and its venv (HERMES_PY, default /tmp/hermes-py/bin/python), set up with:
#   uv venv -p 3.14 /tmp/hermes-py
#   (cd /tmp/hermes-upstream && UV_PROJECT_ENVIRONMENT=/tmp/hermes-py uv sync --frozen --group dev)
set -eu
cd "$(dirname "$0")/../.."
PY=${HERMES_PY:-/tmp/hermes-py/bin/python}
export HERMES_UPSTREAM=${HERMES_UPSTREAM:-/tmp/hermes-upstream}
D=tools/fixtures
mkdir -p crates/hermes-tools/tests/fixtures crates/hermes-memory/tests/fixtures crates/hermes-state/tests/fixtures \
  crates/hermes-core/tests/fixtures crates/hermes-agent/tests/fixtures

"$PY" $D/dump_config.py crates/hermes-core/tests/fixtures/config_defaults.json
"$PY" $D/dump_yaml11.py crates/hermes-core/tests/fixtures/yaml11_cases.json
"$PY" $D/dump_i18n.py crates/hermes-core/tests/fixtures/i18n.json
"$PY" $D/dump_memory.py crates/hermes-memory/tests/fixtures
"$PY" $D/dump_skills.py crates/hermes-tools/tests/fixtures/skills_home crates/hermes-tools/tests/fixtures/skills_upstream.json
"$PY" $D/dump_hooks.py crates/hermes-agent/tests/fixtures/hooks_upstream.json
"$PY" $D/dump_session_rules.py crates/hermes-agent/tests/fixtures/session_rules.json
"$PY" $D/dump_agent_strings.py crates/hermes-agent/src/upstream.json
"$PY" $D/dump_state_db.py crates/hermes-state/tests/fixtures/upstream_v35.db
# Slow (runs upstream approval tests to collect their commands). The Go corpus is committed as input.
"$PY" $D/dump_approval.py crates/hermes-tools/tests/fixtures/approval_parity.json \
  --go-corpus $D/go_approval_corpus.json
"$PY" $D/dump_tool_schemas.py crates/hermes-tools/src/schemas.json
"$PY" $D/dump_approval_aux.py crates/hermes-tools/tests/fixtures/approval_aux.json
HOME=/home/user HERMES_HOME=/home/user/.hermes "$PY" $D/dump_approval_patterns.py crates/hermes-tools/src/approval/patterns.json
