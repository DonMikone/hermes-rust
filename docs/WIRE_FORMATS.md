# Wire formats to keep compatible

On-disk and on-wire formats hermes-rs reads and writes so a user can run it
and upstream Python Hermes against the same Hermes home. Citations point at
upstream `NousResearch/hermes-agent` @ `b071c23b08aaf0a03b78b010df03ebee072cc793`.
Adapted from the Go port's `docs/WIRE_FORMATS.md` (pinned there at `bda3a363e9`)
and updated to the pin.

## Compatibility policy

| Format | hermes-rs stance |
|---|---|
| Hermes home resolution, profiles | Exactly as upstream, incl. tombstones, identity markers, `active_profile`. |
| `config.yaml` | YAML 1.1 read, duplicate keys are an error; comment-preserving atomic save (0600), defaults stripped, `_config_version` kept, unknown keys kept. Rust-only keys live under `hermes_rs:`. |
| `.env` | python-dotenv grammar read and write. |
| `state.db` | Schema v35, exact upstream DDL. Other versions open read-only. No migrations. |
| `memories/*.md` | Byte-compatible (`builtin` backend; mirrored by `okf`/`sqlite`). |
| `skills/**/SKILL.md` | Read-compatible; agent-created skills written as upstream. |
| `cron/` | `jobs.json` read/write with unknown keys preserved; same lock files. |
| Gateway runtime files, pairing, control socket | Exactly as upstream (owner model). |

**Golden rule:** unknown keys and columns are preserved, never dropped.

## 1. Hermes home and profiles

- **Resolution:** context override, then `HERMES_HOME`, then the platform default (`hermes_constants.py:57`, `:249`).
- **Platform default** (`hermes_constants.py:75-80`): Windows `%LOCALAPPDATA%\hermes<suffix>`, else `~/.hermes<suffix>`; `<suffix>` = `HERMES_DATA_DIR_SUFFIX`.
- **Named profile:** `<root>/profiles/<name>/`, name `^[a-z0-9][a-z0-9_-]{0,63}$` (`hermes_constants.py:465`); `default` is the root.
- **Active profile:** `<root>/active_profile`; deleted profiles leave tombstones under `profiles/.deleted`.
- **Skeleton dirs** (`hermes_cli/profiles.py:46`): `memories sessions skills skins logs plans workspace cron home`.

## 2. `config.yaml`

- **Path:** `<home>/config.yaml`. Defaults: `DEFAULT_CONFIG` (`hermes_cli/config_defaults.py:22`).
- **Version:** `_config_version: 57` (`config_defaults.py:2663`). Older files → warning `config.yaml is version <N>; current is 57. Run upstream 'hermes' once to migrate.`; hermes-rs never migrates.
- **Parsing:** `hermes_yaml.py` — YAML 1.1 plain scalars (`on/off/yes/no/y/n` are bools, legacy octal, sexagesimal), duplicate keys raise.
- **Load:** deep-merge over defaults, env-ref expansion, `None` over a dict ignored, `utf-8-sig`, top level must be a mapping; corrupt file → backup + abort unless `HERMES_IGNORE_USER_CONFIG=1`.
- **Save:** atomic, mode 0600, defaults stripped, `${VAR}` templates restored, write guards (`hermes_cli/config.py`); last good copy in `backups/config/*.good`.

### Key sections

| Key | Line in `config_defaults.py` | Notes |
|---|---|---|
| `model`, `providers`, `fallback_providers` | 23-25 | Provider resolution. |
| `toolsets` | 31 | Default `["hermes-cli"]`. |
| `database` | 34 | `journal_mode: wal`. |
| `agent` | 64 | Loop limits, gateway timeout. |
| `terminal` | 285 | `backend: local`, `docker`. |
| `tool_output` | 542 | `max_bytes: 50000`, `max_lines: 2000`, `max_line_length: 2000`. |
| `compression` | 564 | `threshold`, `target_ratio`, `protect_last_n`, `in_place`. |
| `dashboard` | 982 | `basic_auth` etc. |
| `stt` | 1138 | Cloud and command providers. |
| `memory` | 1259 | `memory_char_limit: 2200`, `user_char_limit: 1375`. |
| `skills` | 1396 | `external_dirs`, `creation_nudge_interval`. |
| `discord`, `telegram` | 1485, 1570 | Platform settings. |
| `approvals`, `command_allowlist`, `security` | 1609, 1645, 1711 | Approval mode (`smart` default). |
| `cron` | 1742 | Delivery, quotas, retention. |
| `gateway`, `streaming` | 2051, 2198 | Incl. `multiplex_profiles`. |
| `mcp_servers` | not in defaults | `{<name>: {command, args, env, url, headers, sampling, …}}`. |
| `hermes_rs` | Rust-only | `webui`, `memory`, `agent.concise`, `stt.quant`, `gateway.operators`, `gateway.hide_dirs`, `approvals.cli_rules`. |

## 3. `.env`

- **Path:** `<home>/.env`; secrets only.
- **Grammar** (`hermes_cli/dotenv_parser.py`): bare, `'single'`, `"double"` values, multi-line quotes, `${VAR}` and `${VAR:-default}`, UTF-16 BOM, NUL strip, latin-1 fallback.
- `config set` routes `UPPER_SNAKE` keys to `.env`.

## 4. `state.db` (SQLite)

- **Path:** `<home>/state.db`. DDL: `persistence/sqlite/_schema_ddl.py`; open policy `_schema.py`, `_holder.py`.
- **Versions:** `SCHEMA_VERSION = 35` (`_schema_ddl.py:124`) in the single-row `schema_version` table (not `PRAGMA user_version`); `FTS_STORAGE_VERSION = 3` (`_schema_ddl.py:140`) in `state_meta`.
- **Version policy:** missing file → created with the exact v35 DDL; `schema_version` ≠ 35 → read-only with `hermes-rs: state.db schema v<N> differs from supported v35; opened read-only. Run upstream hermes once to migrate.`
- **Pragmas:** WAL (or `database.journal_mode: delete`), `foreign_keys=ON`, per-connection `busy_timeout`.
- **Core tables:** `schema_version`, `system_prompts`, `sessions` (~70 columns; INSERT only known columns, defaults fill the rest), `messages`, `session_model_usage`, `state_meta`; runtime ledger tables (`session_admissions`, `worker_executions`, `worker_receipts`, …) used by the owner.
- **Triggers relied upon:** ledger delete guard, `transcript_revision` bump, `message_uid` fill, `display_*` maintenance.

### FTS5

- **`messages_fts`** (`_schema_ddl.py:784`): `fts5(content, tool_name, tool_calls, content='messages_fts_src', content_rowid='id')`; tool content truncated in the source view.
- **`messages_fts_trigram`** (`_schema_ddl.py:898-910`): `fts5(content, tool_name, content='messages_fts_trigram_src', content_rowid='id', tokenize='trigram')`. The view skips `role='tool'` rows and sessions whose `source` is `cron`/`subagent` or whose `model_config` carries `_delegate_from`.
- **CJK loadable extension:** retired upstream; not used.
- Trigger gating via `state_meta` keys `fts_rebuild_high_water` / `fts_rebuild_progress` is honoured.

## 5. Memory

- **Files:** `<home>/memories/MEMORY.md` and `USER.md`; entries joined by `"\n§\n"` (`tools/memory_tool_store.py:25`). Read `utf-8-sig`, split, strip, drop empties; atomic temp-file write.
- **Limits:** characters of the joined string (`memory_tool_store.py:317`), `memory.memory_char_limit` / `memory.user_char_limit`.
- **Locking:** `.lock` file + `flock`, compatible with `fcntl.flock`.
- **Rust-only backends** (`hermes_rs.memory.backend`):
  - `okf`: OKF v0.3 bundle `memories/wiki/` (`index.md`, `memory/`, `user/`, `log.md`, `.usage.json`).
  - `sqlite`: `memories/memory.db`, table `articles` + FTS5 `articles_fts`, `PRAGMA user_version=1`.
  - Both mirror into `MEMORY.md`/`USER.md`; mirror hashes in `memories/.mirror-state.json`.
- **Persona:** `<home>/SOUL.md`.

## 6. Skills

- **Layout:** `<home>/skills/[<category>/…]<skill>/SKILL.md`, support dirs `references/ templates/ assets/ scripts/`, scan depth ≤ 6 (`agent/skill_utils.py`).
- **Frontmatter:** BOM stripped, `---` fences, YAML with `key: value` fallback.
- **Validation** (`tools/skill_manager_tool.py`): `name` ≤ 64 chars `^[a-z0-9][a-z0-9._-]*$`, `description` ≤ 1024, file ≤ 100,000 chars.
- **Bookkeeping:** `skills/.usage.json`; hub/bundled files left alone (hub out of scope).

## 7. Cron

- **Path:** `<home>/cron/jobs.json`, envelope `{"jobs": [...], "updated_at": "<ISO>"}` (`cron/jobs.py:1571`).
- **Locks:** `cron/.jobs.lock` (`cron/jobs.py:258`), `.tick.lock`, `.fire-*.lock`, all `flock`.
- **Databases:** `executions.db`, `deliveries.db`, `notepad.db` under `cron/`.
- **Output:** `cron/output/<job_id>/<timestamp>.md`, pruned to `cron.output_retention`.
- Unknown and runtime-added job keys are preserved.

## 8. Gateway runtime and owner

- **Files:** `gateway.lock`, `gateway.pid` (JSON, `kind: "hermes-gateway"`), `gateway_state.json`, `processes.json` (`gateway/status.py`).
- **Control socket** (`gateway/control_socket.py:33-55`): POSIX `$HERMES_HOME/gateway.sock`, or a temp-dir socket plus `gateway.sock.path` pointer; Windows named pipe `\\.\pipe\hermes-gateway-<sha256(home)[:16]>`. Verbs `identify`, `status`, `session-ticket`; hermes-rs adds `"implementation": "hermes-rs"` to `identify`.
- **Python owner:** a live `gateway.pid` whose `argv[0]` basename is not `hermes-rs` makes hermes-rs exit 3 with `hermes-rs: a Python Hermes gateway (pid <PID>) owns this profile (<HOME>). Stop it first (hermes gateway stop) or use another profile (-p).`
- **Pairing:** `platforms/pairing/{platform}-pending.json`, `{platform}-approved.json` (`gateway/pairing.py:59`, `:365-368`).

## 9. `hermes-gateway-v1` WebSocket

`/api/ws` with ticket subprotocol; canonical methods and events from
`tui_gateway/contracts/` (handshake, `session.*`, receipts/admissions,
`session.events.since` replay, `session.mutate`). Served by the owner; used by
the CLI, TUI and the web UI. Multiplexed profiles live at `/p/<profile>/api/ws`.

## 10. OpenAI-compatible API server

- **Port:** 8642 (`gateway/platforms/api_server.py:172`). Key `API_SERVER_KEY` or `platforms.api_server.extra.key`, ≥ 16 chars, else no start.
- **Routes:** `/v1/chat/completions`, `/v1/models`, `/v1/responses`, `/v1/runs` (incl. approval, clarify, steer, resolve-unknown, `Idempotency-Key`), `/v1/capabilities`, `/v1/skills`, `/v1/toolsets`, `/health*`, `/api/model/options`, `/api/sessions*`, `/api/jobs*`.
- **Errors:** OpenAI envelope `{"error":{"message","type","code"}}`.
- **Streaming:** SSE `data: {...}` chunks then `data: [DONE]`.
- **Sessions:** response header `X-Hermes-Session-Id`.

## 11. Logs

Rotating files under `<home>/logs/` (`hermes_logging.py:424-430`):

| File | Level | Max size | Backups |
|---|---|---|---|
| `agent.log` | `logging.level` (INFO) | `logging.max_size_mb` (5 MB) | `logging.backup_count` (3) |
| `errors.log` | WARNING+ | 2 MB | 2 |
| `gateway.log` | INFO+ (gateway mode) | 5 MB | 3 |

## 12. Out of scope

`auth.json`, `.anthropic_oauth.json` and credential pools (provider OAuth is out).
