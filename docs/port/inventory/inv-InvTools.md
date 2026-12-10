# Vertical report: tool registry and core tools (upstream pin `b071c23b`, compared with the Go port at `bda3a363e9`)

## Summary
- Upstream moved most of this code. Many old paths are now ~1.6 KB auto-generated shims:
  - `toolsets.py` → `tools/toolsets.py`
  - `model_tools.py` → `tools/schemas.py` and `tools/calls.py`
  - `tools/approval*.py` → the `approval/` package
  - `tools/environments/*` → `terminal_backends/*`
  - `tools/tool_output_limits.py` → `tools/results.py`
  - delegation code → `agent/subagents/*`
- Some tools were renamed. The old names are still accepted at dispatch (`tools/calls.py:69-72`): `todo`→`todo_list`, `process`→`process_manage`, `cronjob`→`cronjob_manage`.
- Big behaviour changes since the Go port:
  - **Approvals:** the default `approvals.mode` is now `"smart"` (`hermes_cli/config_defaults.py:1625`). Detection grew into a 25-module engine: `approval/detection/patterns.py` alone is 121 KB, with parser budgets and "scan incomplete, human-only" findings.
  - **`clarify`:** takes a `questions[]` array. The Go port already matches this.
  - **`terminal`:** gained `pty`, `notify`, `heartbeat` and `persist_on_release`. The Go schema has none of them.
  - **`delegate_task`:** has `action` = spawn/list/steer/stop/continue, delivered in the background.
  - **`memory`:** batches go through `operations[]`, with a threat scan and a file lock.
  - **`skill_manage`:** is an `operations[]` batch, with a staged write gate, a ledger and a linter.
  - **Web:** 11 web-provider plugins plus a keyless free-tier ring.
- I had no shell, so I ran no code, counted lines only from reads and globs, and generated no fixtures.

---

## 1. Upstream entry points

| Concern | Location |
|---|---|
| Registry (register, dispatch, `check_fn` cache, error bounding) | `tools/registry.py`: `ToolRegistry` :531, `register` :778, `tool_error` :1162, `_MAX_TOOL_ERROR_CHARS=2048` :50, `_CHECK_FN_TTL_SECONDS=30.0` :208 |
| Discovery list `_TOOL_MODULES`, schema build, `_DYNAMIC_SCHEMA_REWRITERS` | `tools/registry.py` (`discover_builtin_tools` :129), `tools/schemas.py` (UNVERIFIED in detail) |
| Call path, aliases, hooks | `tools/calls.py`: `_AGENT_LOOP_TOOLS={"todo_list","memory","session_search","delegate_task"}` :64; `_LEGACY_TOOL_ALIASES` :69 |
| Toolsets, selection, platform resolver | `tools/toolsets.py`: `_HERMES_CORE_TOOLS` :33-57, `TOOLSETS` :91-251, `resolve_toolset` :404, `_LEGACY_TOOLSET_MAP` :604, `_select_tool_names` :648, `CONFIGURABLE_TOOLSETS`, `_DEFAULT_OFF_TOOLSETS` :730, `_get_platform_tools` :977 |
| Batch toolset distributions | `toolset_distributions.py` (whole file; `DISTRIBUTIONS`, `sample_toolsets_from_distribution`) |
| Inline (agent-level) tools | `agent/inline_tool_executors.py` (per `tools/AGENTS.md`; not read) |
| File tools | `tools/file_tools.py` (schemas :1274-1420, handlers :1424-1527, `read_file_tool` :668); `tools/file_operations.py` (`patch_replace` :1652); `tools/file_operations_search.py` (`_search_with_rg` :1504); `tools/fuzzy_match.py`; `tools/patch_parser.py`; `tools/file_tools_write_guards.py`; `tools/file_operations_common.py` |
| Terminal | `tools/terminal_tool.py` (schema :1800, handler :1857, env config `_get_env_config` :969-1042); `tools/terminal_tool_result.py` (`finalize_foreground_result` :236); `tools/terminal_tool_background.py`; `terminal_backends/{local,docker,env_passthrough,config,lifecycle,process_registry*}.py` |
| Process tool | `tools/process_manage_tool.py`; `terminal_backends/process_registry.py`; `terminal_backends/process_registry_results.py` |
| Todo | `tools/todo_tool.py` |
| Clarify | `tools/clarify_tool.py` |
| Delegation | `tools/delegate_task_tool.py`, `tools/delegate_tool_tasks.py`, `agent/subagents/{spawn,batch,background,registry,child_run,results,config,toolsets,live_log,auto_resume,resumable,continuation,routes}.py` |
| Session search | `tools/session_search_tool.py` |
| Memory | `tools/memory_tool.py`, `tools/memory_tool_store.py`, `approval/threat_patterns.py`, `approval/write_approval.py` |
| Skills | `tools/skills_tool.py`, `tools/skill_manager_tool.py` (+ `_batch`, `_guards`, `_scan`), `tools/skill_ledger.py`, `tools/skill_linter.py`, `tools/skill_usage.py`, `agent/skill_utils.py` |
| Web | `tools/web_tools.py`, `tools/web_tools_{extract,truncate,rescue}.py`, `tools/web_result_cache.py`, `agent/web_search_registry.py`, `plugins/web/*` |
| Output limits and spill | `tools/results.py` |
| Approvals | `approval/gate.py` (`check_all_command_guards` :1478, `_command_guards` :1487, `_ask_human` :1079, `_run_approval_gate` :1274, `request_tool_approval` :1416); `approval/{context,floors,smart,prompt,yolo,gateway_wait,write_approval}.py`; `approval/detection/*` |

**How a tool call flows.**
1. `registry.register()` runs when each tool module is imported.
2. `tools/schemas.get_tool_definitions()` filters names through `_select_tool_names`, then the `check_fn` results, then applies each tool's `dynamic_schema_overrides`.
3. The agent loop intercepts the tools in `_AGENT_LOOP_TOOLS`. Everything else goes through `tools/calls.handle_function_call`, then the registry handler, which returns a JSON string.
4. The result goes through `results.maybe_persist_tool_result` (per-result cap), then `enforce_turn_budget`.

**How a terminal command is gated.** `terminal_tool` calls `approval.gate.check_all_command_guards` in this order:
1. Floors: hardline, runtime self-delete, `sudo -S` guard, `approvals.deny`.
2. Bypass: yolo or `mode: off`.
3. Permanent allowlist.
4. Presence check: CLI, gateway or ask; otherwise unattended modes.
5. Detection findings.
6. Session/permanent grants.
7. Smart guardian LLM.
8. Human prompt.

---

## 2. Feature checklist

### 2.1 Registry and toolsets
- **Core tools list** (`_HERMES_CORE_TOOLS`, `tools/toolsets.py:33-57`), in order: web_search, web_extract, terminal, process_manage, read_file, write_file, patch, search_files, vision_analyze, image_generate, skills_list, skill_view, skill_manage, browser_exec, browser_cdp, browser_dialog, browser_vault, text_to_speech, todo_list, memory, session_search, clarify, execute_code, delegate_task, cronjob_manage, the 13 kanban_* tools, computer_use, manage_connections.
  - Tools that are out of scope resolve to nothing in Rust because they are never registered. Upstream's `check_fn` does the same filtering.
- **`hermes-cli`** = the core bundle (:215). Same for `hermes-telegram`, `hermes-cron` and the other `hermes-*` platforms.
  - `hermes-discord` adds `discord` and `discord_admin` (:221).
  - `hermes-api-server` = core minus `text_to_speech`, `clarify`, `computer_use` (:210).
  - `hermes-acp` = coding tools minus `clarify`.
  - `hermes-webhook` = `["web_search","web_extract","vision_analyze","clarify"]`.
  - `hermes-gateway` includes every messaging bundle.
  - `coding` = core minus `image_generate`, `text_to_speech`, `cronjob_manage`, `computer_use` and all kanban tools; `posture=True`.
- **Basic toolsets:**

  | Toolset | Tools |
  |---|---|
  | `web` | web_search, web_extract |
  | `search` | web_search |
  | `terminal` | terminal, process_manage |
  | `file` | read_file, write_file, patch, search_files |
  | `skills` | skills_list, skill_view, skill_manage |
  | `todo` | todo_list |
  | `memory` | memory |
  | `session_search` | session_search |
  | `clarify` | clarify |
  | `delegation` | delegate_task |
  | `debugging` | terminal, process_manage, includes `web` and `file` |
  | `safe` | includes `web`, `vision`, `image_gen` |

- **Toolsets restricted to session platforms** (`TOOLSET_SESSION_PLATFORMS`, e.g. `catalog` and `onboarding` → desktop) are left out of `all`/`*` and out of the "no enabled list" default.
- **Retired bundles** (`RETIRED_CORE_BUNDLES`: `hermes-weixin`, `hermes-qqbot`) still resolve to the core tools.
- **Selection rules** (`_select_tool_names`):
  - `enabled=None` means the union of every toolset.
  - Disabled toolsets are subtracted **last** (issue #17309).
  - Disabling a `hermes-*` bundle or a posture toolset removes only its non-core extra tools, and logs `agent.disabled_toolsets contains platform-bundle name '%s'…`.
  - Unknown names print `⚠️  Unknown toolset: {name}`.
  - Legacy `*_tools` names map through `_LEGACY_TOOLSET_MAP`.
- **Platform resolver** config keys:
  - `platform_toolsets.<platform>` — a YAML list; a list-literal string is also accepted.
  - `known_plugin_toolsets.<platform>`
  - `toolsets`
  - `agent.disabled_toolsets` — a global subtraction applied last.
  - `_DEFAULT_OFF_TOOLSETS = {spotify, discord, discord_admin, video, video_gen, x_search, a2a, kanban}`.
- **`check_fn`** results are cached for 30 s, keyed by profile home. `@no_cache_check_fn` opts a tool out (memory uses it).
- **Errors:**
  - `tool_error` returns `{"error": msg, **extra}`, with the message capped at 2048 chars plus `… [truncated]`.
  - `_bound_json_error_result` caps raw `{"error":…}` results at the dispatch boundary.
- **Alias and compat arguments.** Legacy aliases are as listed in the Summary. `compat_args` are accepted but not advertised: `write_file.cross_profile`; `patch.{mode, patch, cross_profile}`; `terminal.{code, notify_on_complete, watch_patterns}`.
- **`toolset_distributions.py`:** the `DISTRIBUTIONS` table (default, image_gen, research, … , mixed_tasks). A "+" compound key rolls once for all its members. If nothing is rolled, the highest-probability entry is used. Unknown name → `ValueError("Unknown distribution: …")`.
  - Verdict: **port only if batch generation is in scope.** It is used by `batch_runner.py`, i.e. the RL/trajectories feature the Go port marks out. Owner decision.

### 2.2 `read_file` (schema at `tools/file_tools.py:1274`; full text there)
- **Schema:** `path` (required); `offset` (default 1; a negative value reads the last N lines); `limit` (default `DEFAULT_READ_LIMIT=2000`, max 2000).
- **Output:** `LINE_NUM|CONTENT`. Cap of ~100,000 chars (`_DEFAULT_MAX_READ_CHARS`, :59), cut on a line boundary, with `next_offset` set.
- **Pagination clamp:** `tool_output.max_lines`. Each line is capped at `tool_output.max_line_length=2000`.
- **Directory input:** returns an `ls -la` style listing (`directory_listing`, `file_operations_common.py:367`). Capped at 500 entries with a `hint`. Shape: `{path, is_directory:true, total_entries, content, truncated?, hint?}`.
- **Guard order** (:668 docstring): NT/device namespace → blocked devices → FIFO/socket (`{"success":false,"note":…}`) → internal denylist → document extraction → binary extension (`Cannot read binary file '…' (.ext). Use vision_analyze…`) → negative-result cache → dedup stub → real read.
- **Repeat-read handling:**
  - Identical re-read of an unchanged file: `{"status":"unchanged","message":…,"path","dedup":true,"content_returned":false}`.
  - Third time: `BLOCKED: You have called read_file on this exact region N times…`.
  - Three consecutive reads: a `_warning`. Four: `BLOCKED: You have read this exact file region {count} times in a row…`.
- **Other result fields:**
  - Secrets are redacted (`redact_sensitive_text(file_read=True)`).
  - `conflict_blocks` plus `_hint` when merge-conflict markers are present.
  - A large-file `_hint` above 512,000 bytes.
- **Document extraction** for .ipynb, Office, PDF, ODF, RTF, EPUB and SQLite (`tools/read_extract.py`): see Open questions.
- `PINNED_THRESHOLDS = {"read_file": inf}`, so read_file output is never spilled.

### 2.3 `write_file`
- **Schema:** `{path, content}`, both required; description at :1296.
- **Handler errors:**
  - `write_file: missing required field 'path'…`
  - `…'content'…dropped-arg bug…`
  - `'content' must be a string, got X.`
- **Guards** (`file_tools_write_guards.py` docstring): sensitive path hard deny (`/etc/`, `/boot/`, `/usr/lib/systemd/`, `/private/etc/`, `/private/var/db/`, `/private/var/root/`, `docker.sock`) → binary document → protected instruction files (`security.protected_instruction_files: true`, plus `protected_instruction_extra_patterns`; always asks, even under yolo) → approval-required write → cross-profile mirror → stale overwrite.
  - The **stale-overwrite blocker** refuses when this task has no current full read/write baseline, or the file changed on disk since.
- **After a successful write:**
  - Syntax/lint delta: only newly introduced errors are reported (`file_operations_lint.py`).
  - `verified:true` once the content hash is confirmed.
  - BOM and CRLF are preserved.
  - A whole-file rewrite hint is added when the file is ≥ 20,000 chars and ≥ 80 % unchanged (cap 400,000).
  - LSP diagnostics are optional (config `lsp:`).

### 2.4 `patch` (schema at :1314)
- **Base schema:** `path`, `old_string`, `new_string`, `replace_all` (default false); `path`, `old_string` and `new_string` are required.
- **V4A layer:** a `patch` string is advertised only for OpenAI-family main models (`_is_openai_family_main`, :1347). The handler accepts V4A from any model.
  - Format: `*** Begin Patch` / `*** Update File:` / `@@` / `*** End Patch`, with add, delete and move. See `tools/patch_parser.py`.
- **Matching:** 10 fuzzy strategies, tried in order (`fuzzy_match.STRATEGIES`): exact, line_trimmed, whitespace_normalized, indentation_flexible, escape_normalized, trimmed_boundary, unicode_normalized, whitespace_collapsed, block_anchor, context_aware.
  - The description still says "9 strategies". The two similarity strategies are banned under `replace_all`.
  - The similarity threshold is 0.80.
- **`boundary_note`** (`fuzzy_match.py:332`) — this lifts a Go limitation. When a similarity strategy matched, the result's `note` is: `"Non-exact match (strategy: …){where}. The edit span was located approximately, not matched to {target} literal boundaries — review the diff below…"`.
  - Single-edit patch: target `old_string's`.
  - V4A: target `the hunk's`, where `" in {file_path}"`.
  - `note` also joins any escape-drift correction notes (`file_operations.py:1690`).
- **Other behaviour:**
  - `IDENTICAL_STRINGS_ERROR` when old and new are the same.
  - `is_already_applied` gives a success-shaped no-op.
  - Post-write verification error: `Post-write verification failed for {path}…`.
  - The result includes a unified diff.

### 2.5 `search_files` (schema at :1403; this lifts the "rg semantics" limitation)
- **Schema:** `pattern` (required); `target` content|files (default content; legacy `grep`/`find` mapped); `path` (default `"."`; blank or null becomes `"."`); `file_glob`; `limit` (50); `offset` (0); `order` discovery|modified; `output_mode` content|files_only|count; `context` (0).
  - On macOS the description gets an extra TCC note.
- An empty content-search pattern returns the error `search_files is missing required argument(s): pattern…`.
- **Content search with rg** (`file_operations_search.py:1504`):
  - Command: `rg --line-number --no-heading --with-filename`, plus `--max-columns 2000 --max-columns-preview` (except in files_only/count), `--multiline` when the regex contains `\n` (with a note), `-C n`, protected-dir `--glob '!x/**'` exclusions, `--glob file_glob`, the mode flag, `-e pattern -- path`.
  - rg's defaults apply: .gitignore is respected and hidden files are skipped.
  - When there are 0 visible matches, a second probe runs with `--hidden --no-ignore`, and the result says "`0 matches in visible files, but N match(es) in M…`".
  - Long-line windowing kicks in above 500 chars of preview.
  - **Fallback:** `grep -rnHE --exclude-dir='.*'`, or `find -H … -prune -exec grep` when the root is under a hidden dir.
- **File search:** `rg --files [--sortr=modified] -g glob`, plus matching directories; falls back to `find`.
- macOS TCC-protected home dirs (`Desktop`, `Documents`, `Downloads`, `Library`, `Movies`, `Music`, `Pictures`) are pruned when the search root is above home.
- **Result shape:** `SearchResult.to_dict` in `file_operations_common.py` (not read in full; UNVERIFIED field list).

### 2.6 `terminal` (schema at `terminal_tool.py:1800`; description at :183)
- **Description:** `"Run shell commands on the OS/shell/backend named in your environment section. The cwd and env persist between calls… Trust the result's "cwd" after a cd."`
  - When the session has the file tools, `TERMINAL_FILE_TOOLS_HINT` is appended (:192). `TERMINAL_EXECUTE_CODE_HINT` is appended only if execute_code exists (it is out of scope, so the Rust port never appends it).
- **Parameters:**
  - `command` (required)
  - `background` (bool, false)
  - `timeout` (int ≥ 1; default `TERMINAL_TIMEOUT=180`; foreground cap `TERMINAL_MAX_FOREGROUND_TIMEOUT=600`). Above 600 the command is promoted to a tracked background process with notify_on_complete.
  - `workdir`
  - `pty` (background only, local backend only)
  - `notify` (true, or a list of patterns)
  - `heartbeat` (int; minimum effective value `HEARTBEAT_MIN_SECONDS=60`; implies notify)
  - `persist_on_release`
- **Handler errors, verbatim (:1857-1910):**
  - `terminal received a 'code' parameter…`
  - `notify only applies to background commands…`
  - `pty requires background=true…`
  - `persist_on_release only applies to background commands…`
  - `heartbeat must be a whole number of seconds…`
  - `notify must be true/false… or a list of strings…`
  - A foreground `heartbeat` is silently zeroed.
- **Foreground result** (`terminal_tool_result.py:277`): `{output, exit_code, error}`, plus optional keys in this order: `cwd` (only when it changed), `environment_recreated`, `cwd_fallback`, `output_total_chars`, `full_output_path`, `truncation_note`, `verification_evidence`, `approval`, `exit_code_meaning`, `hint`, `sudo_auth_failed`, `sudo_cache_cleared`.
  - Output is head/tail truncated at `tool_output.max_bytes=50000`: 40 % head, 60 % tail, with `\n\n... [OUTPUT TRUNCATED - N chars omitted out of T total] ...\n\n`.
  - ANSI codes are stripped and secrets redacted.
- **Background result:** `{"output":"Background process started","session_id","pid","exit_code":0,"error":null}`, plus `notify_on_complete` and related fields (`terminal_tool_background.py:189`).
- **Local backend** (`terminal_backends/local.py:1`): `"spawn-per-call with session snapshot"`. Exported env persists through an `export -p` snapshot file (`TERMINAL_LOCAL_PERSISTENT` default true). cwd persists through a stdout marker. Each session's cwd is recorded under its session key (`terminal_tool.py:265-330`). The temp dir is `HERMES_HOME/cache/terminal`, pruned after 24 h idle.
- **Docker backend:**
  - Default image `nousresearch/hermes-sandbox:desktop` (`config_defaults.py:15`).
  - Started with `docker run -d [--init] --name hermes-<8hex> --label … -w <cwd> <args> <image> sleep infinity`, then commands run via `docker exec`.
  - Security args: `--cap-drop ALL --cap-add DAC_OVERRIDE --cap-add CHOWN --cap-add FOWNER --tmpfs /tmp:rw,nosuid,size=512m --tmpfs /var/tmp:rw,noexec,nosuid,size=256m --security-opt no-new-privileges` (dropped under `docker_snap_compat`), `/run` tmpfs, and `SETUID`/`SETGID` unless running as the host user.
  - Resource args `--pids-limit 2048 --cpus --memory` only when cgroups are available. `--shm-size 1g`. `--storage-opt size=` only if a probe succeeds. `--network=none` when `docker_network` is false.
  - Labels: `hermes-agent=1`, `hermes-environment`, `hermes-workspace`.
  - The orphan reaper removes exited containers older than `max(60, lifetime)*2`.
  - `TERMINAL_*` env vars:

    | Variable | Default |
    |---|---|
    | `TERMINAL_ENV` | `local` |
    | `TERMINAL_CWD` | — |
    | `TERMINAL_TIMEOUT` | 180 |
    | `TERMINAL_LIFETIME_SECONDS` | 300 |
    | `TERMINAL_DOCKER_IMAGE` | (default image above) |
    | `TERMINAL_DOCKER_IMAGE_PINNED` | — |
    | `TERMINAL_DOCKER_FORWARD_ENV` | `[]` (JSON) |
    | `TERMINAL_DOCKER_VOLUMES` | `[]` |
    | `TERMINAL_DOCKER_ENV` | `{}` |
    | `TERMINAL_DOCKER_EXTRA_ARGS` | `[]` |
    | `TERMINAL_DOCKER_SHM_SIZE` | `1g` |
    | `TERMINAL_DOCKER_MOUNT_CWD_TO_WORKSPACE` | false |
    | `TERMINAL_DOCKER_RUN_AS_HOST_USER` | false |
    | `TERMINAL_DOCKER_SNAP_COMPAT` | false |
    | `TERMINAL_DOCKER_NETWORK` | true |
    | `TERMINAL_DOCKER_PERSIST_ACROSS_PROCESSES` | true |
    | `TERMINAL_DOCKER_SHARED_CONTAINER_KEY` | — |
    | `TERMINAL_DOCKER_ORPHAN_REAPER` | true |
    | `TERMINAL_CONTAINER_CPU` | 1 |
    | `TERMINAL_CONTAINER_MEMORY` | 5120 |
    | `TERMINAL_CONTAINER_DISK` | 51200 |
    | `TERMINAL_CONTAINER_PERSISTENT` | true |

    These are bridged from config `terminal.*` (`backend`, `cwd`, `timeout`, `lifetime_seconds`, `docker_*`, `container_*`, `home_mode` auto|real|profile, `process_wait_auto_notify` true, `client_env_passthrough` [], `persistent_shell` true) — see `cli-config.yaml.example:437-560`.
  - When the cwd is mounted, the host cwd is bind-mounted at `/workspace`.
  - Docker without host bind mounts **skips the dangerous-command prompts** (`gate.py:1351`). Only `approvals.deny` still applies there.
- **Environment passthrough** (`terminal_backends/env_passthrough.py`): names come from skills' `required_environment_variables` and from config `terminal.env_passthrough`. Hermes provider credentials are refused (GHSA-rhgp-j443-p4rf). Values resolve through the profile's secret scope.
- **Sudo:** `SUDO_PASSWORD` in `.env`; the legacy `terminal.sudo_password` still works as a fallback; the interactive prompt times out after 45 s.

### 2.7 `process_manage` (`tools/process_manage_tool.py`)
- **Actions:** list, poll, log, wait, kill, write, submit, close, handoff.
- **Fields:** `session_id` (unique-prefix match; ints are coerced to string); `data`; `timeout` (≥ 1, capped by `TERMINAL_TIMEOUT`); `offset` (default: last 200 lines); `acknowledge`; `limit`.
- **Errors:** `session_id is required for {action}`; `Unknown process action: …`; not found → `{"status":"not_found","error":"No process with ID …"}`.
- `handoff` (children only) transfers the process to the parent agent.
- **Completion receipts:** stored at `HERMES_HOME/logs/process-results/proc_*.json`, kept 7 days, newest 64. The `_RESULT_FIELDS` list is at `process_registry_results.py:22`; the output is redacted.
- **Rolling buffer:** `MAX_OUTPUT_CHARS=200_000`.
- **Watch-pattern rate limits:** 15 s spacing per session, 3 strikes, 8 hits for the lifetime of a process; globally 15 per 10 s with a 30 s cooldown.
- **Heartbeat** minimum is 60 s.
- **Crash checkpoint:** `HERMES_HOME/processes.json`.

### 2.8 `todo_list` (`tools/todo_tool.py`)
- **Schema:** `{todos?: [{id, content, status: pending|in_progress|completed|cancelled, parent?}], merge?: bool}`; nothing is required. Calling with no arguments reads the list.
- **Caps:** 4000 chars per item (truncated with `… [truncated]`); 256 items.
- **Writes:**
  - Duplicate ids: the last occurrence wins.
  - An `in_progress` item is lifted ahead of the first pending one, but only for flat lists.
  - Dangling parent references and cycles are cleaned up.
  - Empty content raises `Todo item '{id}' has empty or missing content…`.
- **Result:** `{todos, revision, summary:{total, pending, in_progress, completed, cancelled}}`.
- **After compression:** a block is injected with the header `[Your active task list was preserved across context compression]` and footer `[End of preserved task list]`. Status markers are `[x] [>] [ ] [~]`.

### 2.9 `clarify` (`tools/clarify_tool.py`)
- **Limits:** `MAX_QUESTIONS=5`, `MAX_CHOICES=4`, `MAX_CHOICE_CHARS=8000`.
- The first choice gets the suffix ` (Recommended)`; the UI adds an "Other" row.
- Each normalized entry carries `qid` = `q<index>`.
- **Result:** `{responses:[{question, choices_offered, status: answered|skipped|unanswered, user_response}], outcome: submitted|cancelled|timed_out|undelivered, notice?}`.
- When no callback is available: `Clarify tool is not available in this execution context.`
- The displayed copy is redacted, but the result echoes the raw text.
- The Go port already matches this schema.

### 2.10 `delegate_task` (full feature; `tools/delegate_task_tool.py`, `agent/subagents/*`)
- **Schema:**
  - `tasks[]`: each item has `goal` (required), `context`, `output_schema`, `images` (max 8), `group`.
  - `action`: spawn|list|steer|stop|continue (default spawn).
  - `subagent_id`, `message`.
  - The legacy top-level `goal`/`context`/`images`/`output_schema` are still accepted.
- **Description is rebuilt** on every `get_definitions()` (`_build_dynamic_schema_overrides`):
  - `tasks.maxItems` = `delegation.max_concurrent_children` (default 10, floor 1).
  - `group` is required when `independent_completions` is on; otherwise the property is removed.
  - One-shot and inline-gateway sessions get the variant without `action`/`group` (`oneshot_delegate_function`).
- **Validation** (`delegate_tool_tasks.py`), each with its exact error text:
  - A JSON-string `tasks` value is recovered.
  - Too many tasks.
  - Placeholder goals (`todo`, `task N`), template markers, and goals shorter than 10 chars in a batch of 2 or more.
- **Dispatch:**
  - Top-level spawns run in the background: `{"status":"dispatched","mode":"background","count","delegation_id","goals","note", units?, subagent_ids?, control_hint?, refused?, live_transcripts?, live_transcripts_hint?}` (`batch.py:400`).
  - Depth > 0 is synchronous.
  - When the pool is full, the call falls back to synchronous.
- **Control actions** (`registry.py:285-420`):
  - `list` → `{action:"list", count, subagents:[{subagent_id, parent_id, goal, model, status, running_seconds, accepting_steer, live_transcript}]}`, plus a note when empty.
  - `steer` → `queued`; `stop` → `interrupt_requested`, or `dismissed`/`stop_recorded`.
  - Each has its exact error text there.
  - `continue` (`agent/subagents/continuation.py`) resumes a finished child — UNVERIFIED in detail.
- **Children's toolsets:**
  - `DELEGATE_BLOCKED_TOOLS = delegate_task, clarify, memory, send_message, cronjob_manage, desktop_project`.
  - The `orchestrator` role keeps `delegate_task`, gated by `max_spawn_depth` (default 1) and `orchestrator_enabled` (default true). Kanban is always disabled for children.
  - Default toolsets are `terminal`, `file`, `web`. Requested toolsets are intersected with the parent's composite-expanded set. `inherit_mcp_toolsets` defaults to true.
- **Each child gets its own terminal session.** The parent's background processes are killed or handed off. A child's leftover processes are reported as `orphaned_processes` and `unread_completions`.
- **Result entry** (`child_run.py:752`):

  | Field | Notes |
  |---|---|
  | `task_index` | |
  | `status` | completed / failed / interrupted / timeout |
  | `summary` | |
  | `api_calls` | |
  | `duration_seconds` | |
  | `model` | |
  | `exit_reason` | completed / max_iterations / error / interrupted |
  | `truncated` | |
  | `tokens` | `{input, output}` |
  | `tool_trace` | |
  | `cost_usd` | rounded to 6 places |
  | `cost_status` | |
  | `route?` | |
  | `error?` | |
  | `failure_reason?` | |
  | `failure_resets_at?` | |
  | `usage_limit?` | |
  | `schema_valid`, `schema_errors`, `schema_note` | only with `output_schema` |

  - Child cost is rolled into the parent's `session_estimated_cost_usd` (`results.py:395`). This is the per-child **cost estimate** the Go port lacked.
- **Summary spill** (`results.py:174-290`):
  - Cap = min(`delegation.max_summary_chars`, default 24000) and a dynamic budget of 50 % of the parent's remaining context headroom, split per summary, floor 2000, ~4 chars/token.
  - Over the cap: 75 % head / 25 % tail plus a footer `─×8 [SUMMARY TRUNCATED] ─×8`, `Full subagent output saved to: …`, and `To read the omitted middle: read_file path="…" offset=N limit=200…`.
  - File: `HERMES_HOME/cache/delegation/subagent-summary-{idx}-{YYYYmmdd_HHMMSS_ffffff}.txt`.
  - Entry flags: `summary_truncated`, `summary_full_path`.
- **Live transcripts:** `HERMES_HOME/cache/delegation/live/<delegation_id>/task-<n>.log`, redacted, kept 7 days (`live_log.py`).
- **Config keys** (`config_defaults.py:1276-1320`): `backend`, `backends`, `model`, `provider`, `fallback_providers`, `base_url`, `api_key`, `api_mode`, `request_overrides`, `compression_threshold_tokens`, `inherit_mcp_toolsets`, `max_iterations` (null), `max_summary_chars`, `child_timeout_seconds` (0; floor 30), `reasoning_effort`, `max_concurrent_children`, `prefix_stagger_seconds`, `independent_completions`, `gateway_mode` (auto), `max_spawn_depth`, `orchestrator_enabled`, `oneshot_max_children` (2), `subagent_auto_approve` (false; auto-deny logs `Subagent auto-denied dangerous command…`), `worktree_isolation`.

### 2.11 `session_search` (`tools/session_search_tool.py:1058`)
- **Five shapes, picked by arguments:** discovery (`query`), scroll (`session_id` + `around_message_id`), search-in-lineage (`query` + `session_id`), read (`session_id` alone), browse (no arguments).
- **Parameters:** `query`; `limit` (max 10; default 3 for discovery, 10 for browse); `sort` newest|oldest; `detail` adaptive|full; `after`/`before` (ISO date or `Nh|Nd|Nw`); `exclude_session_ids` (≤ 20); `session_id`; `around_message_id`; `window` (1-20, default 5); `role_filter` (default `user,assistant`); `profile`.
- **Hidden and demoted sources:** sources `kanban`, `subagent`, `tool` are hidden; `cron` is demoted.
- **Caps:** read 2000 chars per message, head 20 / tail 10; scroll 1500 for tool rows / 8000 for text, with the anchor returned whole; the FTS scan limit is 300.
- **Lineage:** results are deduplicated by lineage. A scroll whose anchor is still in the caller's live context is rejected (`scroll rejected: anchor lives in the current session lineage…`). A parent → child lineage rebind and snap-to-nearest add a `warning`.
- **Cross-profile:**
  - An `@session:<profile>/<id>` link is split on `/`.
  - The other profile's store is opened read-only.
  - A routed non-default profile is confined: `PermissionError("this profile may only search its own sessions…")`.
  - `profile '{x}' does not exist`.
  - A bare id never scans other profiles: `session_id not found in this profile: …`.
- `_RESUME_HINT` text is at :47. This tool overlaps the State vertical.

### 2.12 `memory` (`tools/memory_tool.py:376`)
- **Schema:** `{target: memory|user, operations:[{action: add|patch|remove, content?, old_text?}]}`, both required.
  - Legacy accepted shapes: flat `action`/`content`/`old_text`/`new_text`. `replace` is refused with `_REPLACE_REMOVED`.
  - The `target` enum narrows when only one store is enabled (`_SINGLE_TARGET_TEXT`).
- **Files:** `HERMES_HOME/memories/MEMORY.md` and `USER.md`. Entries are joined by `"\n§\n"`.
- **Limits:** `memory.memory_char_limit=2200`, `user_char_limit=1375` (`config_defaults.py:1267`). Flags `memory_enabled` and `user_profile_enabled`.
- **File lock:** a separate `<file>.lock`, mode 0600, opened with `O_NOFOLLOW`, then `fchmod` and `flock(LOCK_EX)` (`memory_tool_store.py:261`). Each mutation re-reads the file from disk under the lock and writes atomically.
- **Threat scan:**
  - On write, `approval/threat_patterns.first_threat_message(scope="strict")` runs. Scopes are cumulative: all ⊂ context ⊂ strict. Scanning is capped at `MAX_SCAN_CHARS=65536` with 4096-char overlapping chunks. Invisible Unicode is reported as `invisible_unicode_U+XXXX`.
  - On load, threat hits are replaced in the prompt snapshot by `[BLOCKED: {file} entry contained threat pattern(s): …]`.
- **Matching:** whole-entry exact match first, then substring, then a quote/dash/whitespace-folded match.
- **Errors carry hints:** `closest_entries`; `current_entries` plus `usage` on overflow; the drift guard (#26045) creates a `.bak` snapshot.
- **Retry cap:** more than 3 failed consolidations per turn returns a terminal `{"success":false,"done":true,…}`.
- **Write approval** (`memory.write_approval`, default false): an inline CLI prompt, or a staged record under `pending/memory/<id8>.json`.
- **Background-review forks** cannot patch or remove; those writes are staged.
- **Success response:** `_success_response` (UNVERIFIED shape; `memory_tool_store.py` ~ :680, `MEMORY_BLOCK_HEADERS`).

### 2.13 Skills
- **`skills_list`:** `{category?}`.
- **`skill_view`:** `{name (required; "plugin:skill" for plugin skills), file_path?}`.
  - Result fields: `linked_files`, `usage_hint`, readiness (`setup_needed`, `setup_skipped`, `readiness_status`, …), `compatibility`, `metadata`.
  - Disabled: `Skill '{x}' is disabled. Enable it with `hermes skills`…`. Wrong platform: `…is not supported on this platform.`
  - Repeat views get a dedup stub. Each view bumps `view_count` and `use_count` in `skills/.usage.json`.
- **Discovery tiers** (`agent/skill_utils.py:363-385`): trusted project > local > `skills.create_dir` > `skills.external_dirs`.
  - Project skills come from `<git root>/.hermes/skills` and `.agents/skills`, only if the root is listed in `skills.trusted_project_dirs` and `skills.project_discovery` is not false.
  - Project skills are scanned by `skills_guard`; a "dangerous" verdict quarantines them.
  - Config: `skills.disabled`, `skills.platform_disabled.<platform>`.
- **`skill_manage`** (`skill_manager_tool.py:919`):
  - Schema: `{operations:[anyOf per-action shapes with additionalProperties:false]}`.
  - Actions: create(`content`, `category?`), patch(`old_string`, `new_string`, `replace_all?`, `file_path?`) or patch(`content`), write_file(`file_path`, `file_content`), remove_file(`file_path`), delete(`absorbed_into?`).
  - Batches are atomic and roll back on failure.
  - The description's limit follows `skills.index_desc_limit`.
  - Constants: `MAX_NAME_LENGTH=64`, `MAX_DESCRIPTION_LENGTH=1024`, `MAX_SKILL_CONTENT_CHARS=100_000`, `MAX_SKILL_FILE_BYTES=1 MiB`, `VALID_NAME_RE=^[a-z0-9][a-z0-9._-]*$`, `ALLOWED_SUBDIRS={references, templates, scripts, assets}`.
  - Locks: `skills/.locks/<sha256(basename)>.lock`, plus a target lock at `<root>/skills/.locks/targets/<sha>.lock`.
  - **Staged write gate:** with `skills.write_approval=true`, every write is staged to `pending/skills/<id>.json`. The result is `{"success":true,"staged":true,"pending_id","gist","message":"Staged for approval (skills.write_approval is on). Not yet saved — review with /skills pending."}` (`write_approval.py:178`). Gist templates are in `skill_gist`.
  - **Ledger:** `skills/.curator_ledger.jsonl` rows are `{id(12 hex), ts, actor(curator|agent|user), action, skill, evidence, before[], after[]}`. Manifest items are `{path, sha256}`. Blobs go to `.curator_backups/blobs/<sha256>`. Lock: `skills/.locks/ledger.lock`. Config: `skills.ledger` (true) and `ledger_max_bytes` (5 MiB).
  - **Linter** (`tools/skill_linter.py`, whole file): advisory `lint_warnings:[{severity, rule, message}]` plus `lint_hint`. On a patch, only newly introduced rules are reported.
    - Rules: name-format, name-dir-mismatch, description-length, description-marketing, missing-metadata, author-caps, platforms-value, oversized-body (> 24,000), shell-utility-reference, missing-section, incident-log-shape, dangling-reference, platforms-gating, forbidden-file, references-sprawl (> 60).
  - Optional security scan: `skills.guard_agent_created` (false).

### 2.14 `web_search` / `web_extract` (`tools/web_tools.py:528-586`)
- **Schemas:**
  - `web_search {query (required), limit 1-100 (default 5)}` → `{"success":true,"data":{"web":[{title|url, url, description, position}]}}`.
  - `web_extract {urls (≤ 5), char_limit ≥ 2000}` → `{"results":[…]}`.
  - Empty query: `web_search needs a non-empty 'query' string.`
- **Backend selection:**
  - Search: `web.search_backend` > `web.backend` > autodetect. Extract uses `web.extract_backend` in the same way. `nous` = the managed gateway.
  - Autodetect order (:123): tavily (`TAVILY_API_KEY`), perplexity, exa, parallel, keenable, firecrawl (`FIRECRAWL_API_KEY`/`_URL`), firecrawl (managed gateway), searxng (`SEARXNG_URL`), brave-free (`BRAVE_SEARCH_API_KEY`), ddgs (package installed), then plugin providers, then the keyless ring, then `firecrawl`.
  - Keyless ring: `exa`, `parallel`, `firecrawl`, `keenable`, rotating. Config `web.keyless_fallback` (true), `web.keyless_rescue` (true), `web.provider_tier.<vendor>` free|paid.
- **Cache:** `web.cache_enabled` (true), `cache_ttl_minutes` (20, clamped 1–1440), limit buckets (10, 20, 50, 100), `cache_exempt_hosts`.
- **Extract truncation:** `web.extract_char_limit=15000`. Over the limit, head+tail with the full text saved to `cache/web`.
- **SSRF:** blocked URLs get `"Blocked: URL targets a private or internal network address"` (`security.allow_private_urls`).
- **Backends:** see §6.

### 2.15 Tool output limits and spill (`tools/results.py`)
- **Limits:** `DEFAULT_RESULT_SIZE_CHARS=100_000`, `DEFAULT_TURN_BUDGET_CHARS=200_000`, preview 1500, MCP 50,000 (`tool_budget.mcp_result_size_chars`).
- **Scaling by context window:** 15 % per result, 30 % per turn, floors 8,000 and 16,000, using `CHARS_PER_TOKEN`.
- **Spill location:** `HERMES_HOME/cache/spillover/{id}.txt`, kept 24 h.
- **`<persisted-output>` block text** (:951):

  ```
  <persisted-output>
  This tool result was too large ({N:,} characters, {x.y KB|MB}).
  Full output saved to: {path}
  Use the read_file tool with offset and limit to access specific sections of this output.
  Recovery: …

  Preview (first {n} chars):
  …
  </persisted-output>
  ```

- Inline fallback: `[Truncated: tool response was N chars. Full output could not be saved to sandbox.]`.
- **Config:** `tool_output.{max_bytes: 50000, max_lines: 2000, max_line_length: 2000}`.

### 2.16 Approvals
- **Config** (`config_defaults.py:1609-1645`):

  | Key | Default |
  |---|---|
  | `approvals.mode` | **smart** (manual / smart / off; YAML `off` parses as a bool, which is handled; unknown values warn and fall back to manual) |
  | `timeout` | 300 |
  | `discord_prompt_timeout` | 300 |
  | `cron_mode` | deny |
  | `single_query_mode` | deny |
  | `unattended_mode` | deny |
  | `smart_policy` | "" |
  | `denial_breaker_threshold` | 3 |
  | `deny` | [] |
  | `approvers` | ["*"] |
  | `approvers_only` | false |
  | `command_allowlist` | [] |
  | `security.approval.transport` | builtin |
  | `security.approval.transport_fallback` | — |

  - Env: `HERMES_YOLO_MODE` (frozen at import), `HERMES_INTERACTIVE`, `HERMES_GATEWAY_SESSION`, `HERMES_EXEC_ASK`, `HERMES_SESSION_PLATFORM`, `HERMES_CRON_SESSION`, `HERMES_SINGLE_QUERY_SESSION`.
- **Floors** (`floors.py`; never bypassable): hardline patterns (`patterns.py:177`, plus the Windows hardline rules), runtime self-delete, the `sudo -S` guard, and `approvals.deny`.
  - `approvals.deny` is case-insensitive `fnmatch` over normalized and deobfuscated variants. An unreadable config blocks every command (`_POLICY_UNVERIFIED_DESCRIPTION`).
  - Exact block messages: `BLOCKED (hardline): …`, the user-deny message, `BLOCKED: … Do not pipe passwords to 'sudo -S'…`.
  - When the parser limit is hit, the payload is saved to `cache/blocked-scripts/blocked-<ts>-<8hex>.sh` (kept 7 days).
- **Detection:**
  - `detect_dangerous_command` returns the first `(is, key, desc)`. `detect_content_rule_keys` finds the 3 content-level rules.
  - `_SCAN_INCOMPLETE_DESCRIPTION = "command too complex to scan fully; review before running"` is human-only and one-shot.
  - `_PARSER_LIMIT_DESCRIPTION = "command parser limit exceeded"`.
  - Legacy approval-key aliases are kept (`_approval_key_aliases`).
  - `SMART_MANUAL_ONLY_DESCRIPTIONS` (osascript) skip the guardian.
- **Allowlist:**
  - `command_allowlist` holds pattern keys or command text/globs. Globs never apply to compound commands (`_has_allowlist_shell_operator`).
  - On-disk hand edits are re-synced on every check. Saves merge: on-disk entries plus this process's new grants (`gate.py:575`).
  - Under a routed profile there is one allowlist per profile home.
- **Consent:** only `once`, `session`, `always` count. Aliases `approve`, `approved`, `allow` → `once`. Anything else gets `_UNRECOGNIZED_ANSWER`.
  - Session and always grants persist every key in one combined prompt.
- **Smart gate** (`approval/smart.py`):
  - Auxiliary task `approval`, temperature 0, `max_tokens=16`, `reasoning {"enabled":false}` unless configured.
  - The system prompt is verbatim at :17 plus the operator policy. The command is wrapped in `<command>` after comment stripping. Verdict: APPROVE|DENY|ESCALATE; anything else escalates.
  - On approve, the denial tally resets.
  - On deny with a human present, the owner may override (once/deny only). With no human: `BLOCKED by smart approval: {desc}. … Do NOT retry.{breaker}`.
- **Denial breaker:** text at `gate.py:117`, capped at 256 sessions.
- **Message templates:** in `_COMMAND_GATE` (`gate.py:981`).
- **Approval plugin hooks:**
  - `pre_approval_request` and `post_approval_response` (with `choice` and `decided_by`), with the payload `{command, description, pattern_key, pattern_keys, session_key, surface}`.
  - They fire from the CLI prompt, the gateway wait, the plugin transport and the smart gate (`approval/context.py:63`, `gate.py:1217`, `smart.py:244`).
  - Plugin approval transports: `hermes_cli/plugins.py:670`.
- **Other entry points:**
  - `request_tool_approval` (plugin `pre_tool_call` escalation) uses the `plugin_rule:<tool>:<sha12>` key and fails closed when no human is present.
  - `check_preconfirmed_command_guards` for `force`.
  - Unattended contexts resolve instantly from `*_mode`.
  - Isolated docker skips all guards except deny.
- **Write approval:** see memory (§2.12) and skills (§2.13).

---

## 3. Wire and on-disk formats; hazards when sharing `~/.hermes` with a running Python hermes

| Path | Format | Hazard |
|---|---|---|
| `memories/{MEMORY,USER}.md` + `.md.lock` | `§`-delimited entries | Must use the same `flock` on the same `.lock` file. Python holds the system-prompt snapshot frozen, so a Rust write does not reach a live Python session's prompt. |
| `config.yaml` `command_allowlist` | sorted list of strings | Use the merge-save algorithm (on disk ∪ this process's grants − baseline). A naive write-back resurrects entries the user removed. |
| `pending/{memory,skills}/<id8>.json` | `{id, subsystem, action, summary, origin, created_at, payload}` | The payload must be replayable by Python's `/memory approve` and `/skills approve`. Destructive memory operations need `matched_entry`. |
| `skills/.usage.json` | map name → `{created_by, use_count, view_count, last_used_at, last_viewed_at, patch_count, patch_generation, …}` | Cross-process lock (`skill_usage.py:100`; path UNVERIFIED). |
| `skills/.curator_ledger.jsonl`, `.curator_backups/blobs/` | JSONL rows as in §2.13 | `skills/.locks/ledger.lock` must be shared. Size maintenance rewrites the file. |
| `skills/.locks/<sha>.lock`, `.locks/targets/<sha>.lock` | lock files | Python and Rust must lock the same paths. |
| `processes.json` | crash checkpoint of running processes | **Hazard:** both processes write the same checkpoint. Recommend Rust uses its own file, or never writes this one (owner decision). |
| `logs/process-results/proc_*.json` | receipt fields in §2.7 | Each producer writes its own file, and both processes prune it. |
| `cache/spillover/`, `cache/delegation/`, `cache/web/`, `cache/terminal/`, `cache/blocked-scripts/` | text | Both processes sweep these (24 h / 7 d). Harmless. |
| Docker containers labelled `hermes-agent=1` plus profile | — | The **orphan reaper** in either process may remove the other's exited containers. Persist-across-processes reuse attaches to the same labelled container. |

---

## 4. Delta vs the Go port

| Item | Upstream now | Verdict |
|---|---|---|
| Module moves (approval → `approval/`, `terminal_backends/`, `agent/subagents/`, `tools/schemas.py` + `calls.py`) | Paths changed | n/a; update citations |
| `approvals.mode` default | `smart` | **port** (match the default) |
| Detection engine | Parser budgets, scan-incomplete, content-rule keys, Windows/PowerShell/AppleScript/remote VCS/self-repo/fetch-exec/heredoc/ANSI-C modules | **port** (regenerate the parity fixture) |
| `boundary_note`, 10 strategies, V4A for OpenAI-family models | §2.4 | **port** |
| rg-semantics search, hidden/ignored probe, multiline auto `-U`, macOS TCC pruning | §2.5 | **port** |
| terminal `pty` / `notify` / `heartbeat` / `persist_on_release`, result spill fields, `exit_code_meaning`, `hint` | §2.6 | **port**. `verification_evidence`: port if `agent/verification_evidence` is in scope (UNVERIFIED) |
| `process_manage` handoff/acknowledge/close, durable receipts, watch rate limits | §2.7 | **port** |
| delegate background / list / steer / stop / continue, nesting, units/groups, cost, spill, live transcripts | §2.10 | **port**. Delegation backends/routes plugins (`delegation.backend`): **skip** — the Python plugin system is out. Auto-resume and resumable persistence: **port** (UNVERIFIED depth) |
| session_search lineage + cross-profile | §2.11 | **port** |
| memory threat scan + lock + write_approval | §2.12 | **port** |
| skill_manage staged gate, ledger, linter; skill project tier + quarantine | §2.13 | **port** the gate, ledger and linter. Quarantine needs the `skills_guard` scanner (80 KB) → open question |
| Web: tavily, perplexity, exa, parallel, keenable, firecrawl, searxng, brave-free, ddgs, xai, openai-native, keyless ring, cache, rescue | §2.14 | **port** tavily/perplexity/searxng/brave-free/keenable/firecrawl (REST)/keyless ring/cache/rescue. exa and parallel: **port over REST** (upstream uses Python SDKs; REST endpoints UNVERIFIED). xai: **port with the XAI_API_KEY path only** (OAuth is out). openai-native: **skip** (needs the Codex Responses transport, which is out). ddgs: **skip** (Python-only package, runs as a subprocess). Nous managed gateway (`nous`, `TOOL_GATEWAY_*`): **skip** (OAuth is out) |
| Approval plugin hooks | Python plugin hooks | **port as shell-hook events** `pre_approval_request` / `post_approval_response`, if the shell-hooks vertical accepts them. Plugin approval *transports*: **skip** (Python plugins) |
| `read_file` document extraction (anydoc) | Python library | open question |
| Approval `approvers` / `approvers_only` / slash confirm / gateway coalescing | gateway | belongs to the gateway vertical |

---

## 5. Tests
- **Upstream `tests/approval/`: 90 files.**
  - ~55 are detection-corpus tests: the `hardline_*`, `heredoc_*` and `approval_*` detection/quoting/git/carrier/windows/pipe/fetch/applescript/sql/reverse_shell files. **Contract** — harvest their command corpora into a fixture.
  - Gate-flow contract tests: `test_command_guards`, `test_denial_circuit_breaker`, `test_smart_approval_{comments,injection,multiline,policy,reasoning}`, `test_permanent_allowlist_{live_reload,reconcile}`, `test_allowlist_*`, `test_approval_deny_rules`, `test_cron_approval_mode`, `test_single_query_approval_mode`, `test_approval_user_summary`, `test_approval_scan_incomplete_human_only`, `test_threat_patterns*`, `test_approval_config_readonly`.
  - **Internal** (do not translate): gateway-wait races, `detached_fork`, `launchctl_performance`, `translate_execute_context`, `hook_session_id`.
- **Upstream `tests/tools/`** (relevant subset, counted from globs; the glob hit its 200-result cap, so these are partial):
  - write 5, search 20, read 12, patch 6, fuzzy 2, file_* 21, terminal_* ~42, process_* ~13, todo 3, clarify 1, delegate ~26, session_search 6, memory 5, skill_* ~25 (hub/sync are out), web_* ~28, toolsets 2, tool_output/result 4, registry 2, model_tools 1, env_passthrough 1, local_env 7, docker ~10.
  - **Contract:** schema/format and behaviour tests, e.g. `test_todo_tool`, `test_clarify_tool`, `test_fuzzy_match`, `test_patch_parser`, `test_skill_linter`, `test_skill_ledger`, `test_memory_tool`, `test_tool_output_truncate`, `test_tool_result_storage`, `test_web_tools_truncate`, `test_web_result_cache`, `test_toolsets`, `test_toolset_distributions`, `test_search_native_rg`, `test_terminal_tool`.
  - **Internal:** `*_import_fallback`, `*_lazy_restore`, plugin-strip, vault, the multiplex-scope tests.
- **`tests/terminal_backends/`: ~70 files.** For local/docker translate: `test_local_*` (~16), `test_docker_*` (~6), `test_process_registry_*` (~14). Skip ssh, modal, daytona, vercel and file_sync.
- **`tests/skills/`:** content of bundled skills. Out.
- **Go files to translate:**
  - `internal/tools/registry_test.go`
  - `approval/{approval,detect,smart,smart_gate}_test.go` + `testdata/parity.json` (116 rows of `{command, hardline, dangerous, sudo}`). **Must be regenerated** at the pin; descriptions have changed.
  - `files/files_test.go`
  - `terminal/{terminal,docker}_test.go`
  - `todo`, `clarify`, `delegate`, `sessionsearch`, `web` tests (web is Tavily only)
  - `memory/memory_test.go` + `testdata/{cases,upstream}.json`
  - `skills/{skills,manage}_test.go` + `testdata/upstream.json` + `testdata/home/**`
- **Dump scripts:** none exist in the Go repo. `patterns.go:14` mentions generating from `tools/approval_detection.py`, which is the old path. A new Python dump script is needed. It should import `approval.detection.patterns` and `approval.floors` and dump `detect_hardline_command`, `detect_dangerous_command`, `detect_content_rule_keys`, `_check_sudo_stdin_guard`, `hardline_scan_incomplete`, `_has_allowlist_shell_operator`, `_match_user_deny_rule`, and `smart._strip_shell_comments`.
- **Regex hazard** [INFERENCE]: the patterns use possessive quantifiers, lookarounds and `(?-i:…)`. These need `fancy-regex` or `pcre2`, not the `regex` crate.

## 6. External dependencies and protocols

| Provider | Endpoint and auth |
|---|---|
| Tavily | `POST {TAVILY_BASE_URL or https://api.tavily.com}/search` and `/extract`. Header `X-Client-Name: hermes-agent`, plus `Authorization: Bearer` or `X-Tavily-Access-Mode: keyless`. Search body `{query, max_results ≤ 20, include_raw_content: false, include_images: false}`. Timeout 60 s |
| Perplexity | `POST {PERPLEXITY_BASE_URL or https://api.perplexity.ai}/search` and `/sdk/content/snippets`. Headers: Bearer, `HTTP-Referer: https://hermes-agent.nousresearch.com`, `X-Title: Hermes Agent`, `X-Pplx-Integration: hermes-agent`. Max 20 results |
| Brave free | `GET https://api.search.brave.com/res/v1/web/search` with `X-Subscription-Token` |
| SearXNG | `GET {SEARXNG_URL}/search?q=&format=json&pageno=1`, timeout 15 s, results sorted by score |
| Firecrawl | `POST {FIRECRAWL_API_URL or https://api.firecrawl.dev}/v2/search` and scrape (keyless: no auth header); keyed via SDK |
| Keenable | `https://api.keenable.ai`, Bearer optional |
| Keyless MCP | JSON-RPC `tools/call`. `https://mcp.exa.ai/mcp` (tools `web_search_exa`, `web_fetch_exa`; SSE `data:` lines) and `https://search.parallel.ai/mcp` (`web_search`, `web_fetch`; random per-process `session_id`). Header `Accept: application/json, text/event-stream`, timeout 30 s |
| xAI | `POST {base}/responses` with `tools:[{"type":"web_search"}]`, default model `grok-build-0.1`, timeout 90 s |
| Exa SDK, Parallel SDK | REST endpoints UNVERIFIED |
| Smart approval | Auxiliary LLM chat call (task `approval`) |
| Docker | Docker CLI |
| Search | `rg` binary; `grep`/`find` fallback |

## 7. Open questions for the product owner
1. Should `read_file` document extraction (Office, PDF, EPUB, SQLite via firecrawl-anydoc) be ported with Rust crates, or should those reads return an error?
2. Port the `skills_guard` scanner, which project-skill quarantine and `skills.guard_agent_created` depend on? The skills hub itself is out.
3. Should `processes.json` be shared with Python, or should the Rust port keep its own checkpoint?
4. Is `toolset_distributions` / batch generation in scope? It goes with RL/trajectories, which are out.
5. ddgs (a Python package) and Nous managed-gateway routing: confirm skipping them.

### Critical Files for Implementation
- `/tmp/hermes-upstream/tools/toolsets.py` — toolset definitions, selection and the platform resolver
- `/tmp/hermes-upstream/approval/gate.py` (+ `approval/detection/patterns.py`, `floors.py`, `smart.py`, `context.py`) — the full approval flow
- `/tmp/hermes-upstream/tools/file_tools.py` (+ `file_operations.py`, `file_operations_search.py`, `fuzzy_match.py`) — file tools
- `/tmp/hermes-upstream/tools/terminal_tool.py` (+ `terminal_backends/{local,docker,process_registry}.py`, `tools/results.py`) — terminal, processes and output limits
- `/tmp/hermes-upstream/tools/delegate_task_tool.py` (+ `agent/subagents/{batch,registry,child_run,results,config,toolsets}.py`) — delegation