# Upstream fixtures

Generated from upstream hermes-agent @ b071c23b via its own code. Never edit outputs by hand; rerun `./run_all.sh`.

Setup: `uv venv -p 3.14 /tmp/hermes-py && (cd /tmp/hermes-upstream && UV_PROJECT_ENVIRONMENT=/tmp/hermes-py uv sync --frozen --group dev)`.

- `run_all.sh`: regenerates everything below (`HERMES_PY`, `HERMES_UPSTREAM` override paths).
- `dump_config.py <out.json>`: `DEFAULT_CONFIG` + `_config_version` → `hermes-core/tests/fixtures/config_defaults.json`.
- `dump_yaml11.py <out.json>`: `hermes_yaml.safe_load` over YAML 1.1 scalar forms and docs → `hermes-core/tests/fixtures/yaml11_cases.json`.
- `dump_i18n.py <out.json>`: resolved en/de strings, language normalization, TUI sample → `hermes-core/tests/fixtures/i18n.json`.
- `dump_memory.py <dir>`: builtin memory tool replay → `hermes-memory/tests/fixtures/{cases,upstream}.json`.
- `dump_skills.py <skills_home> <out.json>`: skills_list/skill_view/index over `skills_home` (from Go testdata) → `hermes-tools/tests/fixtures/skills_upstream.json`.
- `dump_hooks.py <out.json>`: shell-hook result evaluation, config parsing, payloads → `hermes-agent/tests/fixtures/hooks_upstream.json`.
- `dump_session_rules.py <out.json>`: agent-loop/compressor string constants → `hermes-agent/tests/fixtures/session_rules.json`.
- `dump_agent_strings.py <out.json>`: prompt-builder, loop-nudge, review, title, subagent and context-length constants → `hermes-agent/src/upstream.json`.
- `dump_state_db.py <out.db>`: state.db written through upstream `SessionDB` (asserts `schema_version` = 35) → `hermes-state/tests/fixtures/upstream_v35.db`.
- `dump_tool_schemas.py <out.json>`: in-scope tool schemas + schema-rewrite constants → `hermes-tools/src/schemas.json` (embedded by the registry).
- `dump_approval.py <out.json> --go-corpus go_approval_corpus.json`: detection verdicts for the Go corpus + commands collected from upstream approval tests (slow) → `hermes-tools/tests/fixtures/approval_parity.json`.
- `dump_approval_aux.py <out.json>`: approval helper verdicts (comment strip, allowlist operator check, remote writes, content keys, deny rules) for inputs collected from upstream approval tests (slow) → `hermes-tools/tests/fixtures/approval_aux.json`.
- `dump_approval_patterns.py <out.json>`: the approval detector's regex sources and rule tables → `hermes-tools/src/approval/patterns.json` (embedded by the detector).
