# hermes-rs vertical: state.db persistence, memory files, skills on disk, cron jobs.json, MCP client

**Summary**
- Upstream at the pin has moved all session storage out of `hermes_state*.py` into `persistence/` (the backend-neutral interface) and `persistence/sqlite/` (the SQLite backend).
  - `hermes_state.py` is now only a deprecation shim, removed in v0.27.0 (`U/hermes_state.py:1-7`).
  - `hermes_state_common.py` only keeps a text marker and the title constants (`U/hermes_state_common.py:1-17`).
- `SCHEMA_VERSION = 35` (`U/persistence/sqlite/_schema_ddl.py:124`). v33–v35 are data-only `model_config` JSON fixes; v32 added no new data migration.
- The CJK loadable-extension index (`messages_fts_cjk`) is **retired**. Python drops it on every writable open, so the Go port's CJK spike no longer applies. CJK search now goes through the trigram index plus LIKE.
- Upstream accepts a newer schema without refusing it. Migrations are additive and idempotent, and run only inside Python's writable open.
- Memory now has a threat scan, a `.lock` sidecar file lock, a drift guard, a write-approval gate and a per-turn failure cap.
- MCP adds Streamable HTTP with an SSE fallback, the MCP 2026-07-28 `server/discover` and `input_required` flow, sampling, elicitation, OAuth (browser, device and CIMD), experimental `events/*` tools backed by webhooks, per-server trust and cost policy, and lazy servers backed by a schema cache.
- Methods I could not use: no shell, so no SQLite introspection, no test runs, and no dumping of `sqlite_master` from a real DB. Everything below comes from reading source.

Paths: `U` = `/tmp/hermes-upstream`, `G` = `/tmp/hermes-go-port`.

---

## 1. Upstream entry points

| Area | Path:line | Role |
|---|---|---|
| DDL | `U/persistence/sqlite/_schema_ddl.py:124` (`SCHEMA_VERSION`), `:140` (`FTS_STORAGE_VERSION=3`), `:150` (`FTS_TOOL_CONTENT_PREFIX_CHARS=8_192`), `:179-514` (`SCHEMA_SQL`), `:524-545` (state_meta value indexes), `:551-583` (list-revision triggers), `:586-~760` (`DEFERRED_INDEX_SQL`), `:772-857` (`FTS_SQL`), `:879-952` (`FTS_TRIGRAM_SQL`), `:963-967` (stale/deferral keys), `:980-1040` (legacy inline FTS) | The whole schema |
| Init and migrations | `U/persistence/sqlite/_schema.py:1062` `_init_schema`, `:843` `_reconcile_columns`, `:1211-1348` `_run_data_migrations`, `:1351` message_uid backfill, `:1171` `_stamp_settled_fts_layout`, `:1463` `_init_fts`, `:1779-1825` CJK retirement, `:75` `next_title_in_lineage` | Runs on every writable open |
| Connection holder | `U/persistence/sqlite/_holder.py:94` (`_READ_BUSY_TIMEOUT_S=5.0`), `:256-271` (write patience and retry), `:410-466` (writer open), `:468-511` (read-only open), `:546-569` (writer connection pragmas), `:584-606` (lock patience), `:1113-1150` (file generation stamp) | Opening, locking, WAL |
| Journal and pragma policy | `U/sqlite_support.py:39-41,98-129,320-420,729-808` | WAL with fallbacks; the `database.*` keys |
| Search | `U/persistence/sqlite/conversation/_store/search.py:363-397` (sanitize), `:689-845` (`search_messages`), `:919` (search by session id) | FTS5, trigram, LIKE |
| Titles | `U/persistence/sqlite/conversation/_store/titles.py` (all) | Sanitize, uniqueness, provenance, `resolve_session_by_title` |
| Lineage | `U/persistence/sqlite/conversation/_store/sessions.py:43-69` (`_LINEAGE_CTE_SQL`), `U/.../_store/compression.py:728-760` (tip and chain), `U/.../_schema_ddl.py:40-90` (edge predicates) | Compression lineage |
| Message write | `U/.../_store/messages_sql.py:22-28` (`_INSERT_MESSAGE_SQL`), `U/.../_store/messages.py:62-90` (content codec), `:136-205` (write guards), `:1067-1095` (display identity) | Append path |
| session_search tool | `U/tools/session_search_tool.py:999-1048` (entry), `:1058-1195` (schema), `:423-460` (title match), `:36` (hidden sources), `:68` (exclude cap 20), `:775` (cross-profile) | Tool |
| Memory | `U/tools/memory_tool.py:38-40,222-300,376-478`, `U/tools/memory_tool_store.py` (all), `U/approval/threat_patterns.py` (all), `U/approval/write_approval.py:35-240` | Memory tool, store, scan, gate |
| Skills | `U/agent/skill_utils.py:22-36,71-91,301-386,873-905`, `U/tools/skill_manager_tool.py:128-135`, `U/tools/skill_usage.py:1-110`, `U/tools/skill_ledger.py:1-120`, `U/skills/AGENTS.md` | Layout and frontmatter |
| Cron | `U/cron/jobs.py:98-114` (paths), `:113` (lock timeout), `:1566-1576` (envelope), `:1781-1919` (`create_job`), `:3326-3331` (retention); `U/cron/scheduler.py:1286` (`.tick.lock`) | jobs.json |
| MCP | `U/tools/mcp/models.py:75-100,166-180`, `connection.py:600-900,1039-1065,1131-1330`, `schema.py:163-470`, `handlers.py:455-520,960-1040,1141-1205`, `elicitation.py:441-640`, `events.py` (all), `transport.py:888-955,1299-1415`, `auth/storage.py:174-277`, `auth/flows.py:649-790`, `policy.py:30-160`; config loading in `U/hermes_cli/mcp_config.py` | Client |

How the storage pieces connect: `persistence_assembly.open_persistence(scope)` → `StoreHolder(<home>/state.db)` (`U/persistence_assembly.py:215`) → `_open_writer` → `_connect_and_init` → `_init_schema`. The repositories under `persistence/sqlite/conversation/_store/*` read through a bounded read-only pool and write through a single writer connection under a lock.

---

## 2. Feature checklist

### 2a. state.db: open, locking, versions
- **Path:** `<HERMES_HOME>/state.db`, one per profile home (`U/persistence_assembly.py:215`). Files are created with mode 0600 (`U/sqlite_support.py:938,966`).
- **Journal mode:** config `database.journal_mode` takes `wal` (default) or `delete`; any other value means `wal` (`sqlite_support.py:~330-342`, defaults at `U/hermes_cli/config_defaults.py:34-39`).
  - Never live-downgrade: if the on-disk header says WAL, or cannot be read, keep WAL (`sqlite_support.py:350-420`).
  - Fall back to DELETE on WAL errors containing `locking protocol`, `not authorized` or `disk i/o error` (`:39`).
  - Refuse to enable WAL on virtiofs/9p mounts; new stores on NFS/CIFS/SMB/sshfs start in DELETE unless the mode is configured explicitly (`:208-250`).
  - WAL-reset bug gate: never enable WAL on a non-WAL file with SQLite 3.7.0–3.51.2, except the 3.50.7 and 3.44.6 backports (`:801-808`).
- **WAL companions:** `PRAGMA journal_size_limit=67108864`; on macOS also `checkpoint_fullfsync=1` and `synchronous=FULL` (`:41,98-129`).
- **Optional `database.*` keys:** `cache_size`, `mmap_size`, `temp_store`, `wal_autocheckpoint`, `journal_size_limit`, and `synchronous` (OFF/NORMAL/FULL/EXTRA or 0–3; macOS refuses anything below FULL) (`:767-797`). The `wal_autocheckpoint` and `journal_size_limit` defaults are None.
- **Writer connection:** busy timeout 1 s, autocommit with explicit `BEGIN IMMEDIATE`, and `PRAGMA foreign_keys=ON` (`_holder.py:546-565`).
  - Application-level jittered retry: 20–150 ms for the first 2 s, then 250 ms–1 s.
  - Patience: 20 s for ordinary writes, 60 s for transcript writes, 0.5 s for activity writes (`:256-271`). The open itself waits up to 20 s (`:584-606`).
  - On timeout it logs the write-lock holders, and the error text contains "database is locked".
  - It runs a PASSIVE checkpoint every 50 writes, and an FTS `merge` every 1000 writes (500 pages × 4 commands) (`:273-277`).
- **Readers:** a `mode=ro` pool with a 5 s busy timeout, used only when WAL is confirmed on disk (`:94,486,611-640`).
- **File generation stamp:** `state_meta.db_file_generation` (a uuid hex) plus `PRAGMA application_id = int(token[:8],16) & 0x7FFFFFFF`, written only while the id is 0 (`_holder.py:1113-1150`; key name at `_state/errors.py:119`). Python uses it to detect a replaced file (`:1171-1184`).
- **Fresh store** (`_schema.py:1146-1157`): `INSERT schema_version(35)` plus `state_meta` rows `store_instance_id` (uuid4), `store_created_at_utc` (ISO UTC), `message_uid_backfill=1`, `legacy_refusal_repair=1` (`legacy_refusal.py:30`). Later `fts_storage_version=3` is stamped once the layout is settled (`:1171-1196`).
- **Version policy:**
  - A version below 35 runs data migrations v16, v18, v20, v22, v23 (sets the `fts_optimize_available` flag), v25, v33, v34, v35, the uid backfill, and the v29/v30 trigram rebuild. Then `UPDATE schema_version` (`_schema.py:1211-1348`).
  - A version above 35 is simply used: no refusal, no downgrade stamp.
  - A missing or empty table or column is healed declaratively on writable open: `executescript(SCHEMA_SQL)` plus `ALTER TABLE ADD COLUMN` (`_schema.py:1085,843-860`).
- **Read-only drift probe:** `SELECT "t"."c",... FROM t LIMIT 0` per declared table (`_schema.py:212-245`).
- **Data migrations a non-Python writer must not race or reimplement** (all are idempotent UPDATEs):
  - v33 sets `$._delegate_from` on `source='subagent'` rows.
  - v34 sets `$._chat_adopted`.
  - v35 rebinds `_delegate_from` (`_schema.py:1265-1322`).
- **CJK retirement** on writable open: drop triggers `messages_fts_cjk_{insert,delete,update}` and view `messages_fts_cjk_src`; delete the `fts_cjk_*` meta keys; remove the table via `writable_schema`; rename shadow tables into the FTS trash. Warning text: "Removed the retired messages_fts_cjk index; CJK search now uses the trigram index…" (`_schema.py:1086-1092,1766-1825`).
- **Other open-time heals:**
  - `UPDATE messages SET active=1 WHERE active IS NULL`, only if such a row exists (`:1124-1134`).
  - The FTS5 probe uses `CREATE VIRTUAL TABLE temp._hermes_fts5_probe USING fts5(x)` (`:285-296`). Without FTS5, triggers are dropped and the version is not advanced.
  - `fts_stale` present → FTS triggers are dropped and search answers from LIKE (`:1136-1141`).
- **Delete guard:** trigger `sessions_runtime_ledger_delete_guard` raises ABORT "Refused to delete a session that has gateway runtime history…" when `session_admissions` or `worker_executions` reference the session (`_schema_ddl.py:586-596`).
- **Transcript write guards:** appends do not check `compression_locks`. Destructive mutations reject a live `session_turn_leases` or `compression_locks` row and reclaim stale or dead-holder ones. A session whose `end_reason='compression'` refuses appends (`CompressionSessionClosedError`) (`messages.py:136-196`).

### 2b. Tables, columns, indexes, triggers
All `CREATE TABLE` statements are at `_schema_ddl.py:180-493`.
- **Conversation core:**
  - `schema_version(version)`, `system_prompts(hash PK = sha256 hex of the prompt, prompt)` (`_holder.py:285-293`).
  - `sessions`: about 70 columns (list at `:189-259`). New since the Go schema: `prompt_cache_clock`, `project_id`.
  - `messages`: AUTOINCREMENT id plus 30 columns (`:261-292`).
  - `session_model_usage`: primary key (session_id, model, billing_provider, billing_base_url, billing_mode, task).
  - `state_meta(key, value)`.
- **Runtime and gateway ledger:** `runtime_epoch`, `session_admissions` (intent in queue/steer/redirect; status in queued/started/unknown/terminal), `worker_executions` (kind in cron/child/compute/kanban), `worker_receipts`, `gateway_routing`, `gateway_hygiene_state`, `conversation_generations`, `gateway_heartbeats`, `compression_locks`, `session_turn_leases`, `async_delegations`. `resumable_subagents` is new since Go (`:482-493`).
- **Indexes:**
  - `SCHEMA_SQL` indexes at `:495-514`.
  - Deferred indexes, created after reconcile: `idx_messages_session_active`, `idx_messages_display_page`, `idx_messages_display_backfill`, `idx_messages_display_identity`, `idx_messages_active_null`, `idx_messages_session_uid`, `idx_sessions_session_key`, `idx_sessions_gateway_peer`, `idx_sessions_handoff_state`, `idx_sessions_system_prompt_hash`, `idx_sessions_tool_names`, `idx_sessions_effective_activity`, `idx_sessions_local_created_started`, `idx_sessions_project_id` (new), `idx_sessions_model_config_key_live` (new; the cron inbox) (`:586-760`).
  - state_meta expression indexes: `idx_state_meta_local_lineage`, `idx_state_meta_local_policy_target`, `idx_state_meta_local_target` (`:524-545`).
- **Triggers:**
  - `sessions_list_revision_{insert,delete,update}` bump `state_meta.sessions_list_revision` (`:551-583`).
  - `messages_transcript_revision_update`, `messages_display_revision_update` (new), `messages_message_uid_insert` (`lower(hex(randomblob(16)))`), `messages_display_order_insert`, `messages_display_visibility_update`, `messages_display_identity_update`, `messages_display_identity_delete` (`:586-700`).
- **FTS, current layout v3:**
  - View `messages_fts_src`: tool rows truncated with `substr(...,1,8192)`.
  - `messages_fts USING fts5(content, tool_name, tool_calls, content='messages_fts_src', content_rowid='id')`.
  - Triggers `messages_fts_{insert,delete,update}` (UPDATE OF content, tool_name, tool_calls, role), gated by `fts_rebuild_high_water` and `fts_rebuild_progress` (`:772-857`).
  - Trigram: view `messages_fts_trigram_src(id, role, content, tool_name)` excludes `role='tool'`, sessions with `source IN ('cron','subagent')`, and sessions with `$._delegate_from` set. Table `messages_fts_trigram USING fts5(content, tool_name, content='messages_fts_trigram_src', content_rowid='id', tokenize='trigram')` plus three triggers (`:879-952`).
  - Legacy inline layout (installs from before v23 that have not opted in): `messages_fts(content)` holding `content||' '||tool_name||' '||tool_calls`, with an untruncated trigram (`:980-1040`).
  - Opt-in upgrade: `hermes sessions optimize-storage` / `hermes db optimize`.
- **FTS rebuild lock:** `<db>.fts_rebuild.lock` (`_state/common.py:334-375`).
- **Content codec:** list or dict content is stored as `"\x00json:" + json.dumps(...)`. A literal string that starts with that prefix is JSON-wrapped (`messages.py:62-90`, `core.py:184`).
- **`display_identity`:** `sha256(repr(python_tuple))` (`messages.py:1093-1095`). Python lazily backfills NULLs (`messages_sql.py:76-77`, `messages.py:1488`), so a non-Python writer should write NULL. That NULL policy is my inference, not verified.

### 2c. Search, titles, lineage
- **Query sanitizer** (`search.py:363-397`):
  1. Cap the query at 2048 chars (`sql_common.py:189`).
  2. Hold balanced `"…"` phrases aside; turn a stray quote into a space.
  3. Strip the specials `+{}():"^@/#&|~[]<>,;!?$=\'`. Strip `%` too unless the query contains CJK.
  4. Collapse repeated `*`; drop a leading `*`.
  5. Drop a leading or trailing AND/OR/NOT.
  6. Quote dotted, hyphenated or underscored terms in one pass.
- **Routing** (`:689-845`):
  - `role_filter` containing `tool` → LIKE scan of the full content.
  - `fts_stale` → LIKE fallback.
  - CJK (ranges at `:102-105`) → trigram when every token has ≥3 CJK chars and no excluded rows are wanted, otherwise LIKE.
  - Otherwise `messages_fts MATCH` with `snippet(t,-1,'>>>','<<<','...',40)`, ordered by `rank`, or by timestamp DESC/ASC for `sort`.
  - Gap supplement while a rebuild is pending.
  - On zero hits: retry trigram with quoted tokens when every token has ≥3 chars, then an OR-relaxed retry.
  - Visibility filter: `(active=1 OR compacted=1)` and `display_kind <> 'hidden'`.
  - Result fields: id, session_id, role, snippet, timestamp, tool_name, source, model, session_started, context (±1 message, 200 chars).
  - Slow-search log threshold `sessions.search_slow_ms` (1000) or env `HERMES_SEARCH_SLOW_MS`.
- **Titles** (`titles.py`):
  - Sanitize: strip control and invisible characters, collapse whitespace, max 100 chars, error `"Title too long (N chars, max 100)"`.
  - Unique index `idx_sessions_title_unique` with `WHERE title IS NOT NULL` (`_schema.py:~150`).
  - Provenance `title_source`: derived < llm < user.
  - Conflict error: `"Title '…' is already in use by session …"`.
  - "Bot Chat" is a canonical title with special rules.
  - `resolve_session_by_title` prefers the newest `"<title> #N"`; `next_title_in_lineage` adds `#N`.
- **Lineage:** a compression edge means `parent.end_reason='compression'` and no `_branched_from`, `_delegate_from` or `_reset_from` marker equal to the parent, and the child's `source <> 'tool'` (`_schema_ddl.py:33-42`; CTE at `sessions.py:43-69`). The tip comes from `compression.py:728`.
- **`session_search` tool:**
  - Five shapes; `limit` max 10 (default 3 for discovery, 10 for browse); `window` 1–20 (default 5); `detail` adaptive or full; `after`/`before` as ISO dates or `7d/24h/2w`; `exclude_session_ids` up to 20.
  - `profile` gives a read-only cross-profile open; `@session:<profile>/<id>` links are split.
  - Title match is tried first (`matched_role:"session_title"`).
  - Hidden sources are `kanban`, `subagent`, `tool` (`session_search_tool.py:36`).

### 2d. Memory (Go's "no threat scan, no file lock" limitations lifted)
- **Files:** `<home>/memories/MEMORY.md` and `USER.md` (`memory_tool.py:38-40`, `memory_tool_store.py:306-308`).
  - Delimiter `"\n§\n"` (`:24`).
  - Read as `utf-8-sig` with strict decoding; split on the full delimiter, strip, drop empties, de-duplicate keeping order (`:663-707`).
  - Written atomically through a temp file with prefix `.mem_`.
- **Lock:** a separate `<file>.lock` (so `MEMORY.md.lock`), opened with `O_RDWR|O_CREAT|O_NOFOLLOW`, mode 0600, `fchmod` 0600, `flock(LOCK_EX)` (msvcrt on Windows) (`:255-304`).
- **Write cycle:** take the lock, re-read the file, refuse if it exists but cannot be read, run the mutation, write (`_mutate`, `:353-404`).
- **Limits:** counted in characters of the joined string. `memory.memory_char_limit` 2200, `memory.user_char_limit` 1375, `memory_enabled` true, `user_profile_enabled` true, `write_approval` false, `nudge_interval` 10, `provider` "" (`config_defaults.py:1259-1276`).
- **Load warning:** if a file is already over its limit, log "…exceeds its char limit on load…" and keep it.
- **Drift guard:** an entry longer than the whole limit refuses the write and writes the backup `<file>.bak.<unix>[.<n>]` with an exclusive create (`:57-68,681-726`).
- **Threat scan, `strict` scope:**
  - Patterns and IDs are in `threat_patterns.py:67-151`.
  - Invisible-character set at `:157-161`; the subdivision flags gbeng, gbsct and gbwls are exempt.
  - Text is NFKC-normalized and whitespace-collapsed, scanned in 64 KiB chunks with 4096 overlap; negated "forget" is masked.
  - Blocked writes return `"Blocked: content matches threat pattern '<id>'. …"` or `"Blocked: content contains invisible unicode character U+XXXX (possible injection)."` (`:256-265`).
  - On load, hits are replaced in the prompt snapshot only by `[BLOCKED: <file> entry contained threat pattern(s): …]` (`memory_tool_store.py:218-234`).
- **Tool schema:** `memory{target: memory|user, operations[{action: add|patch|remove, content?, old_text?}]}` (`memory_tool.py:376-445`).
  - The flat single-op form `action/content/old_text/new_text` is still accepted.
  - `replace` returns the `_REPLACE_REMOVED` error.
  - The target enum narrows to the enabled stores.
- **Matching:** whole-entry exact match first, then substring, then typography-folded substring (`_MATCH_FOLD`).
- **Errors:** ambiguous matches return a `matches` list; no match returns `closest_entries` for scores ≥0.3. A patch span must occur exactly once.
- **Batch:** all-or-nothing, budget checked on the final result, and refuses to empty a store with "Refusing to empty …" (`:589-604`).
- **Failure cap:** `_MAX_CONSOLIDATION_FAILURES_PER_TURN = 3`, after which a terminal `done:true` result is returned (`:191-209`).
- **Success payload:** `{success, done:true, target, usage:"NN% — a/b chars", entry_count, message?, …extra, note:"Write saved. This update is complete — do not repeat it."}` (`:650-659`).
- **Prompt block:** 46 × `═`, then `"MEMORY (your personal notes)"` or `"USER PROFILE (who the user is)"` plus `[usage]`, then 46 × `═`, then the entries. It is a snapshot frozen at load (`:20-22,661-667`).
- **Write approval:** `memory.write_approval` and `skills.write_approval`.
  - Staged records go to `<home>/pending/{memory,skills}/<8hex>.json` as `{id, subsystem, action, summary, origin, created_at, payload}`.
  - Memory in the foreground prompts inline, otherwise stages. Skills always stage.
  - Messages at `write_approval.py:41-240`.
- **Background review:** forks may not `patch` or `remove`; those operations are staged (`memory_tool.py:180-220`).

### 2e. Skills on disk
- **Roots, in precedence order:** trusted project (`<git root>/.hermes/skills`, `.agents/skills`, only if listed in `skills.trusted_project_dirs`) > `<home>/skills` > `skills.create_dir` > `skills.external_dirs` (`skill_utils.py:368-386,478`).
  - Two different skills with the same name in one tier are refused with "Ambiguous skill name …".
  - Identical copies resolve by SKILL.md versus flat file first, then by depth.
- **Walk:** `os.walk` following symlinks with loop pruning. Excluded directories: `.git .github .hub .archive .curator_backups .locks .hermes-dist .venv venv node_modules site-packages __pycache__ .tox .nox .pytest_cache .mypy_cache .ruff_cache`. The support dirs `references templates assets scripts` are not descended into when a SKILL.md is present (`:28-36,873-905`). There is no depth cap; the Go "max 6" no longer applies.
- **Frontmatter parse:** strip BOM, file starts with `---`, closing fence `\n---\s*\n`, YAML with a `key: value` fallback (`:71-91`).
- **Frontmatter fields:**
  - `name`: ≤64 chars matching `^[a-z0-9][a-z0-9._-]*$`.
  - `description`: ≤1024 chars.
  - Body ≤100,000 chars; supporting files ≤1 MiB (`skill_manager_tool.py:128-133`).
  - `version`, `author`, `license`.
  - `platforms` (macos/linux/windows).
  - `environments` (kanban/docker/s6; unknown values fail open).
  - `requires_apps`.
  - `required_environment_variables`, `required_credential_files`.
  - `deps`, `compatibility`.
  - `metadata.hermes.{tags, category, related_skills, config[{key, description, default, prompt}], fallback_for_toolsets, requires_toolsets, fallback_for_tools, requires_tools, session_platforms}` (`skill_utils.py:691-730`, `skills/AGENTS.md`).
- **Config:** `skills.disabled`, `skills.platform_disabled.<platform>`; `hermes-agent` cannot be disabled (`:240-256`). `index_desc_limit` 60, `inline_shell` false, `write_approval` false, `ledger` true (`config_defaults.py:1397-1434`).
- **Bookkeeping files:**
  - `skills/.usage.json`, locked through `.usage.json.lock`. Fields: `use_count`, `view_count`, `patch_count`, `last_*_at`, `state`, `pinned`, `created_by` (`skill_usage.py`).
  - `skills/.bundled_manifest` (`name:hash` lines).
  - `skills/.curator_ledger.jsonl` with blobs under `<home>/.curator_backups/blobs/`, locked through `skills/.locks/ledger.lock`; `skills.ledger_max_bytes` default 5 MB (`skill_ledger.py:1-120`).
  - `skills/.archive/`.

### 2f. cron/jobs.json
- **Paths:** `<home>/cron/jobs.json`, `cron/output/` (`jobs.py:98-114`). Cross-process `cron/.jobs.lock` with a 30 s timeout (`:113,258`). `cron/.tick.lock` (`scheduler.py:1286`).
- **Envelope:** `{"jobs":[…], "updated_at": <iso>}`, written with `indent=2, ensure_ascii=False` to a temp file `.jobs_*.tmp`, fsynced, atomically replaced, then the directory is fsynced and the file secured (`:1566-1620`).
- **Concurrent writers:** a shrink-merge keeps jobs found on disk but missing from the payload, up to 5 rounds (`:1542-1620`).
- **Job record:** as in the Go doc, plus optional keys written only when set: `timezone`, `grace_minutes`, `catch_up`, `wrap_response` (all new), alongside `attach_to_session`, `reasoning_effort`, `failure_deliver`, `interpreter` (`:1868-1913`).
  - New `paused` and `pinned` creation arguments.
  - `paused_reason` default: "Created paused; awaiting operator approval."
- **Output retention:** `cron.output_retention` default 50 (`:3326`).

### 2g. MCP client
- **Config:** `mcp_servers.<name>` keys, with defaults where stated:
  - `command`, `args`, `env` (`${VAR}`, `${env:VAR}`, plus `${userHome}`, `${workspaceFolder}`, `${workspaceFolderBasename}`, `${pathSeparator}`; `transport.py:901-918,1299-1325`), `cwd`.
  - `url`, `headers`, `transport` (`sse` forces SSE), `protocol` (`auto`/`stateless`/`modern`/`2026-07-28`, or `legacy`/`handshake`; `connection.py:1042-1049`).
  - `timeout`: tool call, default **300** (`models.py:166-180`). The example file says 120 but the code wins.
  - `connect_timeout` 60, `keepalive_interval` (HTTP 180, stdio off, minimum 5), `skip_preflight`, `ssl_verify` true, `client_cert`, `client_key`, `strict_redirect_headers`, `identity_header`.
  - `enabled`/`disabled`, `lazy` false, `single_instance`, `lifecycle.{idle_timeout_seconds, max_lifetime_seconds}`, `supports_parallel_tool_calls` false.
  - `tools.{include, exclude, resources: true, prompts: true}`. Exact names or fnmatch globs; `include` wins; `include: []` registers nothing (`handlers.py:1196-1205`).
  - `sampling.{enabled: true, model, max_tokens_cap: 4096, timeout: 30, max_rpm: 10, allowed_models: [], max_tool_rounds: 5, expose_client_tools: false, log_level: info}`.
  - `elicitation.{enabled: true, timeout: 300}`.
  - `auth: oauth` plus `oauth.{flow: browser|device, client_id, client_secret, client_name, token_endpoint_auth_method, scope, redirect_uri, redirect_port, redirect_host: 127.0.0.1, timeout: 300, cimd, client_metadata_url, user_agent}`.
  - `trust: full|untrusted` (None means full; an unknown value means untrusted).
  - `tool_costs`, `spend_limit`, `cost_unit`.
  - `events` false.
  - `connect_timeout`, `keepalive_interval` and `oauth.timeout` log a deprecation warning.
- **Stdio environment:** only `PATH HOME USER LANG LC_ALL TERM SHELL TMPDIR`, `XDG_*`, the Windows set, secret-source vars, `HERMES_HOME` and the config's own `env` are passed (`transport.py:888-955`). The child's stderr goes to `logs/mcp-stderr.log`.
  - Supply-chain gate: OSV malware check (`MAL-*` IDs) for npx/uvx packages via `OSV_ENDPOINT` (default `https://api.osv.dev/v1/query`) (`:333-640`).
  - Suspicious configs are skipped with "Skipping suspicious MCP server …" (`:1409-1421`).
  - URL or headers still containing an unresolved `${VAR}` fail closed (`:1331-1346`).
- **HTTP transport:** Streamable HTTP with read timeout ≥300 s and a 10 MiB body cap (`errors.py:471`).
  - Content-type preflight unless the transport is sse, `skip_preflight` is set, or auth is oauth.
  - On 400/405/406/411 or -32603 "server returned an error response" before the first connect, retry over SSE and latch it. Error text: "both Streamable HTTP and SSE transports failed…" (`connection.py:1282-1330`, `errors.py:160-176`).
  - Configured-header credentials answered with 401/403 park the server until the credentials change.
- **Reconnect** (`models.py:75-93`, `connection.py:690-900`):
  - Initial connect: 3 retries with backoff starting at 1 s, ×2 up to 60 s, ±20% jitter.
  - Reconnect: 5 retries. A permanent error parks immediately.
  - Parked servers self-probe after 300 s, doubling to 3600 s. `single_instance` parks quietly.
  - Circuit breaker opens after 3 errors, 60 s cooldown.
  - Keepalive `ping` with a 30 s timeout, falling back to `list_tools` on -32601.
- **Tool naming:** `mcp__<server>__<tool>`, characters outside `[A-Za-z0-9_]` replaced with `_`, names over 64 chars become the first 55 chars + `_` + the first 8 hex of `sha256(full)` (`schema.py:163-193`).
  - Toolset `mcp-<server>`.
  - Descriptions and schemas are stripped of TAG and bidi characters (`:209-243`).
  - Annotations (`readOnlyHint` and friends) drive retry safety; untrusted servers count as write-capable (`policy.py:56-76`).
- **Utility tools:** `list_resources`, `read_resource{uri}`, `list_prompts`, `get_prompt{name, arguments}`, gated by the advertised capability and the `tools.resources`/`tools.prompts` config. A native tool name wins over a utility name (`schema.py:245-301`, `handlers.py:1141-1170`).
- **Events tools** (`list_event_types`, `subscribe_event{name, arguments, instructions≤2000, deliver, deliver_chat_id}`, `unsubscribe_event`) need `events: true` (`events.py`).
  - JSON-RPC methods `events/list` (≤20 pages), `events/subscribe`, `events/unsubscribe`, with `delivery: {mode: "webhook", url: <public_url>/webhooks/<route>, secret: "whsec_"+b64(32B)}`, `ttlMs` 86,400,000 and `cursor`.
  - Route name: `mcp-<slug≤32>-<sha256[:12]>`. Refresh at 80% of the TTL (minimum 30 s, maximum 3600 s).
  - Terminal codes: -32024, -32023, -32026, -32602.
  - Subscribing always asks the user for consent.
  - Needs `platforms.webhook.extra.public_url` starting with https plus the gateway's webhook adapter. State lives in `<home>/mcp_event_subscriptions.json` and the webhook store's `webhook_subscriptions.json`.
- **Sampling:** rate limit per minute and `allowed_models` check. The LLM call goes through the auxiliary client with `task="mcp"`. Tool loops are capped. Stop reasons map stop→endTurn, length→maxTokens, tool_calls→toolUse (`elicitation.py:441-640`).
- **Elicitation:** forms go through clarify; URL mode is declined.
- **`input_required`:** at most 10 rounds (`handlers.py:461-505`).
- **OAuth token files:** `<home>/mcp-tokens/<safe_name>.json` (tokens plus `expires_at` and `hermes_issuer`), `.client.json`, `.meta.json`, `.cimd-off`, `.client-binding.json` and `.lock` (`auth/storage.py:174-277`).
  - Callback URL `http://<redirect_host>:<port>/callback`.
  - CIMD URL `https://nousresearch.github.io/hermes-agent/docs/oauth/client-metadata.json` (`flows.py:649-786`).
  - User-facing hint: "re-authenticate with `hermes mcp login <name>`".
- **Schema cache:** `<home>/cache/mcp_schema_cache.json`, `{server: {fingerprint (sha256[:16] of command/args/url/transport/include/exclude), tools, utility_tools, ttl_ms?, written_at?, cache_scope?}}`, mode 0600 (`schema.py:400-470`).
- **Reconcile notice:** a system-reminder text block (`schema.py:383-397`).

---

## 3. Formats and hazards when sharing `~/.hermes` with a running Python hermes
1. **Python owns DDL and migrations.** Rust should not stamp `schema_version` (my inference).
   - On an existing DB, Rust only reads and writes rows.
   - On a fresh DB, Rust may create `SCHEMA_SQL`, the deferred SQL, `FTS_SQL` and the meta rows exactly as Python does at v35.
   - For any version, writing rows is safe because migrations and heals are idempotent.
   - The retired CJK triggers must be dropped (port the retirement), or Rust must refuse writes: their tokenizer is missing, so every `messages` insert fails.
2. **Never live-downgrade the journal mode.** Use `BEGIN IMMEDIATE` with short busy timeouts plus jittered retry. Never `open()`/`close()` state.db, `-wal` or `-shm` outside SQLite in the same process while a connection is live: closing any fd drops POSIX locks (upstream guards this with OFD locks, `_holder.py:463-466`). Rust must link SQLite ≥3.51.3 with FTS5, trigram and JSON1, or it falls into the WAL-reset gate.
3. **Do not change `application_id`** if it is nonzero, and keep `db_file_generation`. Python treats a mismatch as a replaced file.
4. **Write `display_identity` and `display_order` as NULL** (triggers and Python backfill them). Mint `message_uid` as 32 lowercase hex, or leave it NULL for the trigger. Use the `\x00json:` content codec. Bind every column in `_INSERT_MESSAGE_SQL`. `active=1`.
5. **Honor `session_turn_leases`** (holder string and `expires_at`, TTL 300) on destructive mutations. Deletes must clear `session_admissions` and `worker_executions` rows first, or the trigger aborts. Never GC `conversation_generations`.
6. **FTS layout varies** (inline legacy, v1/v2, v3). The search code must probe the layout and must not run `rebuild` without `<db>.fts_rebuild.lock`. Respect `fts_stale`.
7. **Memory:** use the same `.lock` sidecar and atomic rename, otherwise concurrent adds are lost (#119668 in the source comment).
8. **jobs.json:** hold `.jobs.lock` with `flock`, preserve unknown keys, apply the shrink-merge.
9. **MCP token files** are shared per profile and use the same `.client-binding.lock`.

---

## 4. Delta vs the Go port (`G/docs/PARITY.md`, `WIRE_FORMATS.md`)

**Moves and renames**
- DDL moved from `hermes_state_common.py` (now a stub) to `persistence/sqlite/_schema_ddl.py`. `hermes_state_fts.py` is gone.
- MCP code moved from `tools/mcp_tool*.py` to the `tools/mcp/` package.

**Changed behavior and new features in scope**

| Item | Verdict |
|---|---|
| v32→v35 data migrations (`_delegate_from`, `_chat_adopted` markers) | Rust reads the markers; does not run the migrations |
| New columns `sessions.prompt_cache_clock` and `project_id`, table `resumable_subagents`, trigger `messages_display_revision_update`, indexes `idx_sessions_project_id`, `idx_sessions_model_config_key_live`, `idx_state_meta_local_target` (missing from `G/internal/state/schema.sql`) | port (fresh-DB DDL) |
| CJK index retired → trigram routing for CJK | port the routing plus the retirement drop; the loadable extension stays out |
| Title-match discovery, lineage search, `exclude_session_ids`, `after`/`before`, `detail`, cross-profile `profile` | port (lifts Go's limitations) |
| FTS query cap 2048 chars and OR-relaxed retry | port; regenerate the `sanitize.json` fixture |
| Memory: `patch` action, `replace` removed, batch `operations`, threat scan, `.lock`, drift `.bak`, failure cap, `write_approval` staging, background delete gate | port |
| Skills: no depth cap (symlink-loop pruning instead), tiered precedence and ambiguity refusal, `requires_apps`, `environments`, `.hermes-dist` exclusion | port. `requires_apps` is **skip**: it depends on the Python `hermes_platform` declaration registry |
| `skill_manage` write gate, ledger, linter (Go limitations) | port |
| Cron keys `timezone`, `grace_minutes`, `catch_up`, `wrap_response`, `pinned`; shrink-merge | port (format) |
| MCP sampling, OAuth (browser, device, CIMD, issuer binding) | port |
| MCP event tools | port the tools, but they depend on the webhook gateway platform (see Q1) |
| MCP elicitation and `input_required` (2026-07-28 `server/discover`, SEP-2322) | port |
| `structuredContent`/`outputSchema` tolerant revalidation | port |
| MCP trust gate (`trust: untrusted` prompts before write-capable calls) and cost policy (`tool_costs`/`spend_limit`) | port |
| Lazy servers plus schema cache | port |
| OSV malware preflight for npx/uvx | port (network call, best-effort) |
| Portable plugin MCP servers | skip: needs the Python plugin system (out of scope) |
| Hosted-mode `host_feature_enabled` gates | skip: hosted/Desktop runtime only |
| Startup watchdog leases, `/proc` fd scans, psutil holder attribution | skip: Python runtime diagnostics |

---

## 5. Tests

**Upstream (file counts; glob results capped at 200)**

| Area | Count | Contract (translate to Rust) | Internal (do not translate) |
|---|---|---|---|
| `tests/persistence_sqlite/core` | ~135 | `test_schema_parity`, `test_schema_init`, `test_schema_read_probe`, `test_fts_layout*`, `test_fts_trigram_{cron,subagent}_exclusion`, `test_fts_tool_write_bounds`, `test_fts_update_of_narrowing`, `test_fts_cjk_index_retirement`, `test_delegate_marker_*_v3x`, `test_journal_mode_config`, `test_database_pragmas`, `test_state_synchronous_pragma`, `test_sqlite_wal_reset_gate`, `test_wal_fallback`, `test_network_fs_journal_default`, `test_cross_vm_fs_wal_refusal`, `test_downgrade_delete_guard`, `test_state_db_file_identity`, `test_write_lock_patience`, `test_transcript_revision_trigger_skew` (~35) | holder, pool, leak-sweep, `/proc` and Darwin fd tests (~100) |
| `tests/persistence_sqlite/conversation` + `conversation_store` | 58 + 47 | `test_search*`, `test_message_search`, `test_session_titles`, `test_session_title_validation`, `test_message_uid`, `test_get_messages_around`, `test_get_anchored_view`, `test_compression_chain_projection`, `test_compression_lineage_guard`, `test_append_message_after_close`, `test_reasoning_roundtrip` (~40) | the rest |
| `tests/persistence_sqlite/{housekeeping,workers,gateway,hosted,authority,admin,coordination}` | ~110 | `test_downgrade_delete_guard`, `test_ledger_delete_consistency` | the rest; these are mostly out of scope (gateway, runtime) |
| `tests/contracts/**` | >200 | Interface contracts with an in-memory reference backend (`tests/contracts/conftest.py`). Use `conversation/test_search_contract.py`, `test_lineage*.py`, `test_messages_contract.py`, `test_sessions_contract.py`, `core/test_stored_instant_convention.py` as behavioral specs | backend-registration harness |
| `tests/conformance/persistence` | 4 cells | crash, resume and SIGKILL: cells 1 and 3 | — |
| Memory: `tests/tools/test_memory_tool.py`, `test_memory_patch_action.py`, `test_memory_target_contract.py`, `test_memory_tool_schema.py`, `test_threat_patterns_forget.py`; `tests/approval/test_threat_patterns.py`, `test_threat_patterns_chunk_edges.py` | 7 | all except `test_memory_tool_import_fallback.py` | 1 |
| MCP: `tests/tools/mcp/*.py` + `tests/tools/test_mcp_liveness_catalog.py` | 17 | `test_mcp_pure_contracts`, `test_mcp_trust_and_capabilities`, `test_mcp_elicitation_and_events`, `test_mcp_input_required`, `test_mcp_keepalive_probe`, `test_mcp_http_lifecycle`, `test_mcp_oauth_and_device_flow`, `test_mcp_oauth_configured_client` (8) | stdio lifecycle, races, multiplex (9) |
| Skills: `tests/tools/test_skill*.py`, `test_skills*.py` | 41 | `test_skill_manager_tool`, `test_skill_manage_batch`, `test_skill_size_limits`, `test_skill_view_dedup`, `test_skill_view_traversal`, `test_skills_tool`, `test_skill_create_dir`, `test_skill_ledger`, `test_skill_linter`, `test_skill_usage` (~10) | hub, sync, curator (out of scope) |
| Cron: `tests/cron/test_jobs*.py`, `test_jobs_crossprocess_lock.py`, `test_jobs_shrink_merge.py`, `test_jobs_file_ownership.py`, `test_per_job_timezone.py`, `test_timezone.py` | >200 total | listed ones (~8) | delivery, relay, worker |

**Go files to translate**
- `G/internal/state/{store,catalog,rewind}_test.go`.
  - Fixtures `testdata/upstream_v32.db` and `sanitize.json` must be **regenerated at v35 with the pin**. No dump script exists in the repo; the only one is `G/internal/hooks/testdata/dump_upstream.py`, for hooks.
- `G/internal/tools/memory/memory_test.go` with `testdata/{cases,upstream}.json` (regenerate: the patch action and new messages change them).
- `G/internal/skills/{skills,manage}_test.go` with `testdata/upstream.json` and `testdata/home/**`.
- `G/internal/tools/mcpclient/{mcpclient,reconnect,utility}_test.go` (21 tests).
- `G/internal/cron/{schedule,store,ticker}_test.go`.

---

## 6. External dependencies and protocols
- **SQLite:** ≥3.51.3 bundled, with FTS5 (trigram, unicode61), JSON1 (`json_extract`, `json_valid`, `json_set`, `json_patch`), recursive CTEs and partial or expression indexes.
- **MCP JSON-RPC:**
  - Methods: `initialize`, `server/discover`, `ping`, `tools/list` (paginated, ≤50 pages), `tools/call` (with `_meta.progressToken`, `input_responses`, `request_state`), `resources/list`, `resources/read`, `prompts/list`, `prompts/get`, `sampling/createMessage` (server to client), `elicitation/create`, `notifications/tools/list_changed`, logging notifications, `events/list|subscribe|unsubscribe`.
  - Headers: `mcp-protocol-version` (legacy mode), `Mcp-Session-Id` (handled by the SDK; UNVERIFIED for a Rust SDK).
  - SSE transport: GET endpoint plus a POST to the endpoint event.
- **OAuth 2.1 + PKCE:** RFC 9728 protected-resource metadata, RFC 8414 server metadata, dynamic client registration or CIMD, device authorization (`device_code`, `user_code`, `verification_uri`), loopback `/callback`.
- **Webhooks:** the Standard Webhooks signing family (`signature: "generic"`), `whsec_` secrets. Endpoint `https://api.osv.dev/v1/query`.
- **Rust crate support** for the 2026-07-28 MCP features (`discover`, `input_required`): UNVERIFIED.

---

## 7. Open questions for the product owner
1. **MCP event tools** only work through the gateway webhook adapter (`platforms.webhook`), which the Go port marks `out`. Should the webhook platform be brought in to support them, or should the event tools stay registered but return their "need the gateway's webhook listener" error?
2. **Gateway and runtime ledger tables** stay `out`. Upstream's `/v1/runs` and admission queueing use `session_admissions` and `worker_executions`. Confirm that Rust only preserves these tables (never writes them) while still porting the Go `/v1/runs` features.
3. **Shared-home write enablement** (Go OPEN_QUESTIONS Owner 2): should Rust write to a Python-owned `state.db` by default, or only behind an opt-in flag?
4. **Legacy FTS layout:** should Rust offer the `optimize-storage` migration itself, or leave it to Python (read and search only)?

### Critical Files for Implementation
- `/tmp/hermes-upstream/persistence/sqlite/_schema_ddl.py` — the full v35 DDL, FTS triggers and views, deferred indexes and guard triggers
- `/tmp/hermes-upstream/persistence/sqlite/_schema.py` — open-time init and heal order, migrations, CJK retirement, version policy
- `/tmp/hermes-upstream/persistence/sqlite/conversation/_store/search.py` — FTS sanitize and routing (with `titles.py` and `messages.py` for writes)
- `/tmp/hermes-upstream/tools/memory_tool_store.py` — memory byte format, lock, drift and limits (with `approval/threat_patterns.py`)
- `/tmp/hermes-upstream/tools/mcp/connection.py` — transports, SSE fallback, reconnect and park, protocol negotiation (with `schema.py`, `handlers.py`, `events.py`, `auth/storage.py`)