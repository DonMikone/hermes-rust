# Vertical inventory: CLI REPL, slash commands, TUI gateway (`hermes-gateway-v1`), API server, cron

## Summary

- **The classic CLI is now a thin client of the gateway.** Bare `hermes` still launches the prompt_toolkit REPL by default; the Ink TUI is opt-in. But upstream's classic CLI no longer runs its own agent. Every turn goes to a per-profile gateway daemon (the "owner"), and that daemon is the only process that writes `state.db`. The CLI finds it through `<home>/gateway.sock`, gets a one-time ticket, and dials the `/api/ws` WebSocket using `hermes-gateway-v1`. This is the biggest change since the Go port's upstream ref (`bda3a363e9`), and it decides the `~/.hermes` sharing design.
- **The API server changed in ways the Go port did not track:**
  - Default port is 8642, not 8787.
  - The key is `API_SERVER_KEY` (`platforms.api_server.extra.key`), not `HERMES_API_KEY` / `api_server.api_key`.
  - The server refuses to start without a key of at least 16 characters, even on loopback.
  - `/v1/chat/completions` keeps a stable session derived from a fingerprint of the conversation, so it is no longer one session per request.
  - Under the session authority, `/v1/runs` controls go through durable admissions.
  - New routes: `/v1/capabilities`, `/v1/skills`, `/v1/toolsets`, `/health*`, `/api/model/options`, `/api/sessions/{id}/messages/{mid}`, `/api/jobs*`.
- **Cron execution moved into the gateway.** Fires go through the owner (`cron.submit`). New on-disk state: `cron/executions.db` (occurrence ledger), `deliveries.db`, `notepad.db`, `.fire-*.lock`. Delivery targets are a token language. "Quotas" in Go's wording most plausibly means the provider quota hold (`quota_hold.py`) plus `max_parallel_jobs` [INFERENCE: Go never defines "quotas" or "threads"]. "Threads" most plausibly means `thread_id` targets and continuable seeded threads.
- **Not done:** I could not run anything (no shell), so test counts past the 200-file glob cap are not exact. The i18n catalog (for example the `commands.retired` text) is not in the sparse checkout, so those strings are UNVERIFIED.

## 1. Upstream entry points

| Area | Location | Role |
|---|---|---|
| Launch decision | `hermes_cli/main.py:196-216` (`_wants_tui_early`), `hermes_cli/main_tui_launch.py:581-610` (`_resolve_use_tui`) | Precedence: `--cli` → `--tui`/`--native`/`--tui-native` → no TTY means classic → `HERMES_TUI=1` → `display.interface` (default `"cli"`, `config_defaults.py:823-824`) |
| REPL | `cli.py` (`HermesCLI`, `_SLASH_DISPATCH` `cli.py:1130-1146`, `process_command` `:1162-1213`, unregistered fallthrough `:1215-1240`, quick commands `:1252-1300`, prefix expansion `:1372-1404`); mixins `hermes_cli/cli_*_mixin.py` | REPL loop and slash dispatch |
| Keybindings / input | `hermes_cli/cli_tui_mixin.py:1867-1931` (`_tui_build_key_bindings`), `:2170-2200` (input area) | Key table, history, completion |
| History file | `hermes_cli/cli_init_mixin.py:435` | `<HERMES_HOME>/.hermes_history`, prompt_toolkit `FileHistory` |
| CLI ↔ gateway | `hermes_cli/cli_init_mixin.py:440-500` (`_init_session_store`, `_ensure_gateway_session`); `cli_agent_setup_mixin.py:651` (`GatewayAgent as AIAgent`, unconditional); `gateway_session_store.py:63,718`; `gateway_client.py:1-60,298-325`; `gateway_side.py`; `gateway_cli_commands.py` (`/diff session`, `/reload`, `/handoff` answered by the owner) | The CLI as a gateway client |
| Slash registry | `hermes_cli/commands.py:44-87` (`CommandDef`), `:89-353` (`COMMAND_REGISTRY`), `:403-430` (`RETIRED_COMMANDS`), `:440-447` (`resolve_command`, `_`→`-`), `:540-544` (`GATEWAY_KNOWN_COMMANDS`) | Single source of command definitions |
| Owner discovery | `gateway/control_socket.py:1-40,203-219,447-476` | Control socket: `identify`, `status`, `session-ticket` verbs |
| WebSocket upgrade / auth | `gateway/run_api.py:526-683` (`GatewayRuntimeAPI`) | Ticket check and authority binding |
| Socket session | `tui_gateway/ws.py:854-963` (`handle_ws`) | Ready frame, `gateway.ping`, parse errors |
| Canonical dispatch | `gateway/session_controls.py:276-454` (`AuthorityConnection.handlers`/`dispatch`) | Method routing and error shapes |
| Wire contracts | `tui_gateway/contracts/{registry,canonical,canonical_sessions,canonical_projections,canonical_hello,canonical_stored_reads,server_requests,events}.py` | Pydantic models for every method, request and event |
| API server | `gateway/platforms/api_server.py` (routes `:1547-1588`, auth `:1388-1432`, constants `:177-195`, startup guard `:3840-3870`); `api_server_openai_routes.py` (chat `:867-1060`, SSE `:1153-1252`, responses `:1372-1560`); `api_server_runs.py`; `api_server_authority_runs.py`; `api_server_response_store.py`; `api_server_run_idempotency.py`; `api_server_cron_jobs.py`; env bridge `gateway/config_env.py:121-129` | |
| Cron | `cron/jobs.py` (store, parsing, output); `cron/scheduler.py` (tick, run, locks); `cron/scheduler_delivery.py` (targets); `cron/quota_hold.py`; `cron/executions.py`; `cron/delivery_queue.py`; CLI `hermes_cli/subcommands/cron.py` | |

**How they connect:**
1. `hermes` → `HermesCLI` → `GatewaySessionStore` → `GatewayConnection`.
2. The connection asks `gateway.sock` for `identify`, then `session-ticket`.
3. It opens the WebSocket at `api_origin` + `/api/ws` with subprotocols `["hermes-gateway-v1", "hermes-gateway-ticket.<t>"]`.
4. `AuthorityConnection` then serves `session.create`, `prompt.submit`, and the rest.
5. The API server (an adapter inside the same gateway process) admits its turns into the same session authority FIFO.
6. The cron ticker runs inside the gateway too.

## 2. Feature checklist

### 2a. CLI REPL

- **Default interface:** classic prompt_toolkit REPL. `display.interface: "cli"|"tui"`, `display.cli_layout: "modern"|"classic"` (`config_defaults.py:823-824`).
  - `display.tui_native: false`, `display.tui_auto_resume_recent: false`, env `HERMES_TUI_RESUME=<id>` (`:827-831`).
  - `display.busy_input_mode: "interrupt"` (interrupt | queue | steer) (`:816`).
  - `display.cli_multiline_shortcuts: true` (`:818-822`).
  - `display.bell_on_complete: false`, `display.bell_on_prompt: false`, `display.show_reasoning: true`, `display.reasoning_full: false` (`:834-843`).
- **Keys** (`cli_tui_mixin.py:1885-1929`). Registration order matters.

  | Key | Action |
  |---|---|
  | Enter | Submit (`_bind_prompt_submit_keys`) |
  | Alt+Enter | Newline |
  | Ctrl+J | Newline when multiline shortcuts are on |
  | Up / Down | History when no modal is open |
  | Ctrl+L | Clear / redraw |
  | Ctrl+C | Interrupt |
  | Ctrl+Q, Ctrl+D | Quit paths |
  | Esc | Closes a modal prompt |
  | Esc Esc | Rewind / backtrack (`cli_backtrack.py:360-385`) |
  | Ctrl+Z | Suspend |
  | Voice-record key | Voice recording (Voice is OUT) |
  | Bracketed paste | Paste; large pastes collapse to a file placeholder (`:2205-2209`) |
  | Ctrl+V, Alt+V | Clipboard |
  | Ctrl+T, F6 | Subagent monitor |
  | Ctrl+R, F7 | Process dock |
  | Ctrl+G, Alt+G | Open `$EDITOR` |
  | Ctrl+S | Prompt stash panel (Up/Down/Enter/d/Esc inside it) |
  | Tab | Completion / queue (`cli_modern_layout.py:382`) |
  | Shift+Enter | Reported distinctly |
  | Trailing `\` + Enter | Continues the line |

- **Autocomplete:** `ThreadedCompleter(cli_slash_completer)`, `complete_while_typing=True`, `SlashCommandAutoSuggest` with history suggestions (`:2190-2194`). `SUBCOMMANDS` comes from `subcommands` or from `a|b|c` patterns in `args_hint` (`commands.py:512-520`).
- **History:** `FileHistory(<home>/.hermes_history)` (`cli_init_mixin.py:435`, `cli_tui_mixin.py:2188`). The file format is prompt_toolkit's (`\n# <timestamp>\n+line`) [INFERENCE: library behaviour, not in the repo].
- **Input height:** `Dimension(min=1, max=8)`; the editor tempfile suffix is `.md` (`:2181,2197`).
- **Dispatch order for `/x`** (`cli.py:1167-1240`):
  1. Normalize (lowercase, `_`→`-`) and resolve the alias.
  2. A retired name prints only its notice.
  3. Disarm a pending bare-`/resume` numeric selection.
  4. Gateway setting commands.
  5. `pre_command` hook.
  6. Owner-routed commands (`diff session`, bare `reload`, `handoff`).
  7. Handler.
  8. Unregistered names: quick_commands → plugin commands → skill bundles → skill commands → unique-prefix expansion. On a tie the shortest unique match wins, otherwise the output reads "ambiguous" / "did you mean".
  9. A `gateway_only` name prints the "messaging only" line (`cli.py:1377-1381`).
- **quick_commands** (config): `{type: alias, target}` re-dispatches; `{type: exec, command}` runs `shell=True` with a 30 s timeout, a sanitized environment and redacted output (`cli.py:1258-1298`).
- **Single-query mode** (`-q`): clarify is answered headlessly (`cli_agent_setup_mixin.py:685-691`). Exit codes are in `hermes_cli/cli_single_query.py` (UNVERIFIED details).

### 2b. Slash registry

`CommandDef` fields (`commands.py:44-82`): `name`, `description`, `category`, `aliases`, `args_hint`, `folded_hints`, `subcommands`, `cli_only`, `gateway_only`, `gateway_config_gate`, `busy_policy` (`dispatch` | `reject` | `interrupt_then_dispatch`, default `reject`), `busy_handler`, `execute`, `argument_mode`, `desktop`, `desktop_subcommands`.

Commands in scope (registry order; args from `args_hint`; `co` = `cli_only`, `go` = `gateway_only`, `busy` = `busy_policy`):

| Command | Aliases | Args | Flags / notes |
|---|---|---|---|
| start | | | go, busy dispatch |
| new | reset | `[name]` | busy interrupt_then_dispatch |
| topic | | `[off\|help\|session-id]` | go (Telegram topics) |
| clear | | | co |
| redraw | | | co |
| history | | | co |
| save | | `<json\|md\|html> [filename] [redact]` | |
| retry | | | |
| prompt | compose | `[initial text]` | co |
| undo | | `[N]` | |
| rewind | | `[N \| fork N]` | co |
| title | | `[name]` | |
| handoff | | `<platform>` | co |
| branch | fork | `[--here] [name]` | |
| worktree | | `new [name] \| list \| prune [--dry-run]` | co |
| compress | compact | `[here [N] \| focus topic \| --preview\|--dry-run]` | |
| rollback | | `[number] [--all]` | |
| backup | | snapshot / export / import (see row) | co |
| stop | | | busy interrupt_then_dispatch |
| discard | | | busy dispatch |
| pause | | `[reason \| off]` | busy dispatch |
| approve | | `[session\|always]` | go |
| deny | | `[all] [reason]` | go |
| bg | | `<prompt>` | busy dispatch |
| btw | | `<question>` | busy dispatch |
| agents | tasks | | busy dispatch |
| journey | learning, memory-graph | | co |
| queue | q | list / edit / rm / move / clear / add | busy dispatch |
| steer | s | `<prompt>` | busy dispatch |
| goal | | (many subforms) | busy dispatch |
| refine | | | |
| review | | | |
| loop | | `[interval] <prompt> [--times N] [--forever] [--later] [--until …] \| status\|pause\|resume\|stop` | |
| plan | | | |
| moa | | | |
| status | | | busy dispatch |
| context | ctx | `[all]` | |
| whoami | | | |
| profile | | | |
| sethome | | | go |
| resume | | `[name\|id\|number \| all \| full \| search <q>]` | |
| config | | | co |
| model | | `[model\|reset] [--provider] [--reasoning] [--global\|--session] [--refresh] \| --runtime …` | busy reject + handler |
| personality | | | |
| statusbar | sb | battery / indicator | co |
| timestamps | ts | | co |
| diff | | `[staged\|all\|session] [--stat] [path...]` | |
| verbose | | `off\|new\|all\|verbose` (+ focus) | co, gate `display.tool_progress_command` |
| footer | | | |
| mute | | | go |
| yolo | | | |
| approvals | | `manual\|smart\|off` | |
| reasoning | | levels none…ultra, show / hide / full / clamp, `--global` | |
| fast | | `normal\|fast\|auto\|cold\|ultrafast\|status [--global]` | |
| skin | | | co |
| voice | | | |
| wake | | | co |
| busy | | `queue\|steer\|interrupt\|status` | |
| autoprune | | | |
| tools | | `[list\|disable\|enable] [name...]` | co |
| mcp | | | co |
| toolsets | | | co |
| skills | | search, browse, inspect, install, audit, pending, approve, reject, diff, approval | co, gate `skills.write_approval` |
| memory | | `pending\|approve\|reject\|approval` | |
| bundles | | | |
| pet | | | co |
| learn | | | |
| init | | | |
| cron | | list, add, create, edit, pause, resume, run, remove | co |
| suggestions | suggest | | |
| blueprint | bp | | |
| curator | | | |
| kanban | | | |
| reload | | `[mcp\|skills]` | |
| browser | | | co |
| plugins | | | co |
| help | | `[<page>\|skills\|<filter>]` | |
| palette | | | co |
| restart | | | go |
| usage | | `[reset [--force]]` | |
| login | | | |
| billing | | | |
| insights | | `[days]` | |
| platforms | | `list\|pause\|resume` | |
| copy | | `[number]` | co |
| paste | | | co |
| image | | `<path>` | co |
| update | | | |
| version | v | | |
| debug | | `[upload\|nous upload\|local]` | |
| quit | exit | `[--delete]` | co |

- **Retired names** answer a rename notice and run nothing (`commands.py:403-430`): `set-home`, `platform`, `gateway`, `snapshot`, `snap`, `export`, `import`, `sessions`, `session`, `switch`, `reload-mcp`, `reload-skills`, `focus`, `battery`, `indicator`, `egress`, `codex-runtime`, `hatch`, `generate-pet`, `subgoal`, `commands`, `topup`, `subscription`, `upgrade`, `heartbeat`, `hb`, `proactive`.
- **Busy behaviour:** every resolvable or retired command bypasses the active-session queue (`:563-581`).
- **Help:** `HELP_SESSION_SUBGROUPS` groups help output (`:524-528`); `gateway_help_lines` is at `:614-637`.

**Out-dependent commands (stay out):**

| Command | Out feature it depends on |
|---|---|
| `/kanban` | Kanban |
| `/browser` | Browser automation |
| `/voice`, `/wake` | Voice/TTS (media) |
| `/login`, `/billing` | Nous OAuth (OAuth flows) |
| `/usage reset` | Codex limit reset (Codex transport) |
| `/curator`; `/skills search\|browse\|inspect\|install\|audit` | Skills hub / curator |
| `/plugins` | Python plugin system |
| `/image`, `/paste` | Vision is out [verdict: owner decision, see §7] |

Possibly out (no parity row at all, so owner decision): `/moa`, `/pet`, `/journey`, `/suggestions`, `/blueprint`, `/update`, `/debug upload`, `/backup`, `/worktree`, `/rollback`, `/insights`, `/goal`, `/loop`, `/learn`, `/init`, `/refine`, `/review`.

### 2c. TUI gateway (canonical `hermes-gateway-v1`)

**Discovery and auth**
- Control socket at `<home>/gateway.sock`. If the path is longer than `sun_path` (100 bytes), the socket lives elsewhere and `gateway.sock.path` points to it (`control_socket.py:33-40,77-82`). Windows uses the pipe `\\.\pipe\hermes-gateway-<sha256(home)[:16]>`.
- Wire: one JSON line in, one line out. Requests up to 64 KiB, responses up to 512 KiB, timeout 2 s, request shape `{"protocol":1,"verb",...,"id"}`.
- `session-ticket` params: `{profile_id, instance_id, purpose, scope?, subject?, restart_wait?, via?}`. Answer: `{ticket, expires_in_seconds: 30, instance_id, profile_id, runtime_protocol: 1}` (`:447-476`).
- The peer must have the same uid and the home must be mode-safe (`:478-492`).

**WebSocket**
- Path `/api/ws`, subprotocols `hermes-gateway-v1` plus `hermes-gateway-ticket.<ticket>`.
- Native grants are loopback-only. Any `Origin` header, or a bad host/client, is closed with 4403. Draining or not-ready closes with 1013 (`run_api.py:599-660`).
- The ticket is redeemed as `interactive`, or as `worker-adoption` (non-operator).

**Frames**
- Newline-delimited JSON-RPC 2.0.
- First frame is `{"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{skin, skin_etag, change_events: true, heartbeat: true, replay_epoch, resumed_handshake, session_authority?: true, skin_profile?, profile_skins?}}}` (`ws.py:884-901`).
- `gateway.ping` answers `{ok: true}` (`:944-948`). A parse error answers `-32700 "parse error"`.

**Errors** (`session_controls.py:372-454`)
- Non-dict params: `4001 invalid_params`.
- Unknown or missing keys on a canonical method: `4001` with `data.reason` and `data.fields`.
- Unknown method: `-32601 "unknown method: <m> — not available on this Hermes backend"` with `data.reason: unknown_method` (`registry.py:66-69`).
- `AuthorityRefusal`: code 4001 with the reason.
- Storage failure: `5001 storage_unavailable`.
- Also `runtime_draining`, `runtime_retired`, `profile_mismatch`.

**Methods served** (`session_controls.py:276-341`, plus handler modules)
- Core: `session.create/resume/list/info/mutate/detach/interrupt/steer/redirect/events.since/stats/account_usage/prune/active_list/automation/export/transcript/worktrees`.
- Prompt queue: `prompt.submit/receipt/cancel/resolve_unknown/steer_queued/resume_queue/replace_queued`.
- Prompts: `approval.respond`, `clarify.respond`, `clarify.lock`.
- Handshake: `client.hello`, `runtime.describe`, `ping`.
- Slash: `commands.catalog`, `complete.slash`, `complete.path`, `slash.exec`, `command.dispatch`, `command.observe`.
- Other: `plugins.list`, `config.get/set`, `profiles.list`, `image.attach_bytes`, `rollback.session_diff`, `shell.exec`, `message.react`, `cron.submit/status/cancel/recover`, `worker.register/adopt/persist`, `setup.status/runtime_check`, `inbox.list/read`, `bot_relay.*`, `a2a.forward`, `kanban.run`, `groups.*`, `plugin.{id}.{name}` (capability `plugin-rpc-v1`).
- Further sets come from the `busy`, `queued`, `config`, `tui_config`, `ancillary`, `shell`, `tui_ops`, `tui_side` (`prompt.background`, `prompt.btw`), `hello`, `llm_oneshot`, `connections`, `handoff` (`handoff.request/state/fail`), `control`, `onboarding`, `stored_reads`, `inbox` and `worktrees` handler modules. Their exact names are UNVERIFIED per module; the Go doc counted 48 `x-canonical-methods` at `bda3a363e9`.

**Key shapes**
- `session.create` params: `canonical_sessions.py:21-68`.
- `session.resume`: `:71-90`.
- `CanonicalSnapshot`: `:173-203`.
- `session.list` (`live`/`stored`, `limit` 200, `picker`, `query`, `cursor`, `workspace`): `:206-254`.
- `prompt.submit`: `:279-313`. It returns `AdmissionStatus{admission_id, ref, sequence, status: queued|started|unknown|terminal, outcome, authority_epoch, execution_generation}` (`canonical.py:36-46`).
- `runtime.describe` → `{instance_id, profile_id, authority_epoch, capabilities, session_create{sources, parameters}, skin}` (`canonical.py:409-424`).
- `client.hello`: `canonical_hello.py:30-89`, with at most 256 sessions.

**Server→client requests** (`server_requests.py`)
- `clarify{questions[{qid, question, choices, multi_select}], answers?, owner?}` → `{answers, outcome?}`.
- `approval{request_id, command, description, choices ⊂ once|session|always|deny, allow_permanent, allow_session, smart_denied, kind: command|access|network, ...}` → `{choice, all?, reason?}`.
- `sudo{command}` → `{value}`.
- `secret{env_var, prompt, metadata}` → `{value}`.
- Out of scope: `vault.*`, `device.*`, `terminal.read`, `preview.*`, `window.read`, `tour`, `theme.*`, `setup_beat`.
- An open request is withdrawn with the `request.cancel` event.

**Events** (`events.py`): `gateway.ready`, `skin.changed`, `error`, `notice`, `message.start/delta/interim/complete`, `reasoning.delta/available`, `thinking.delta`, `status.update`, `session.usage/title/info/resume_progress/reclaimed/control.update`, `tool.start/generating/complete/progress/output_risk`, `todo.updated`, `approval.cancelled`, `background.complete`, `btw.complete`, `notification.show/clear`, `review.summary`, `agent.print`, `agent.terminal.output`, `terminal.close`, `clarify.request` (`gateway/session_pending_controls.py:52`), `subagent.*`.

**Canonical slash execution** (`tui_gateway/AGENTS.md`)
- Commands the owner runs itself: `help`, `commands`, `status`, `context`, `version`, `whoami` (needs `session:read`) and `title` (needs `session:control`). The result is `{type: "exec", output}`.
- Skills resolve to `{type: "skill", name, message, display}`.
- Exec quick commands and plugin commands need `session:control` and run with a 30 s limit.
- Anything else returns `unsupported_command`. Catalog meta carries `slash_exec`.

### 2d. API server

**Listener**
- Defaults `127.0.0.1:8642`. `platforms.api_server.extra.{host, port}` wins over env `API_SERVER_HOST`/`API_SERVER_PORT` (`api_server.py:177-186`).
- Enabled from env only when `API_SERVER_KEY` is usable (≥16 characters, not a placeholder) (`config_env.py:121-129`, `config.py:654-665`).
- Startup refuses a missing or weak key with fatal `api_server_key_invalid` (non-retryable) (`api_server.py:3840-3896`). `EADDRINUSE` is retried 5 times.
- Logs a warning when bound to a network address while `terminal.backend` is `local`.

**Auth**
- `Authorization: Bearer <key>`, constant-time compare.
- Failure: 401 `{"error":{"message":"Invalid gateway API key (API_SERVER_KEY)","type":"gateway_auth_error","code":"gateway_auth_failed"}}` (`:1404-1432`).
- `/p/<profile>/` mirrors of every route (multiplexing, `:3906-3912`) require that profile's own key.

**Other knobs**
- CORS: `API_SERVER_CORS_ORIGINS` or `extra.cors_origins`. Allowed methods `GET, POST, DELETE, OPTIONS`; allowed headers `Authorization, Content-Type, Idempotency-Key, X-Hermes-Session-Id`. A disallowed origin gets 403 (`:628-655`). Security headers at `:631-638`. Body limit 10 MB.
- `extra.model_name` / `API_SERVER_MODEL_NAME`; `extra.model_routes` (alias → `{model, provider, api_key, base_url}`).
- `extra.direct_model_requests` (default false); `extra.tool_progress_events` (default true) (`:1055-1074`).
- `gateway.api_server.max_concurrent_runs` (default 10, 0 = off) → 429 "Too many concurrent runs (max N)" `rate_limit_error` (`:1212-1214,3488-3502`).
- `gateway.api_server.history_tool_output_max_chars` (default 0).
- SSE keepalive comment every 10 s (`CHAT_COMPLETIONS_SSE_KEEPALIVE_SECONDS`, `:189`).

**Routes** (`:1551-1584`, runs `api_server_runs.py:323-331`)
- `GET /health` → `{status: "ok", platform: "hermes-agent", version}`.
- `GET /health/detailed`, `/v1/health`.
- `GET /v1/models` → `{object: "list", data: [{id, object: "model", created, owned_by: "hermes", permission: [], root, parent}]}`. Includes the route aliases.
- `GET /api/model/options?refresh&include_unconfigured`.
- `GET /v1/capabilities` (`:2355-2380`, `_STATIC_FEATURE_FLAGS` `:47-56`).
- `GET /v1/skills`, `GET /v1/toolsets`.
- `/api/sessions` (details below).
- `POST /v1/chat/completions` (details below).
- `/v1/responses`, `/v1/runs`, `/api/jobs` (details below).

**`/api/sessions`**
- `GET` list: `limit` 50 (max 200), `offset`, `source`, `include_children`, `title`, `include_hidden` (only together with `title`) → `{object: "list", data, limit, offset, has_more}`.
- `POST` create: `id`/`session_id` (default `api_<epoch>_<hex8>`), `system_prompt`, `source` (default `api_server`), `title`, plus a model lock → 201 `{object: "hermes.session", session}`. Duplicate → 409 `session_exists` / `session_deleted`.
- `GET` / `PATCH` / `DELETE /api/sessions/{id}`. PATCH accepts `title`, `end_reason`, `pinned`, `archived`, `hidden`, `unread`; anything else is 400 `unsupported_session_field`. DELETE returns `{object: "hermes.session.deleted", id, deleted}`, or 409 `session_active_turn`.
- `GET .../messages` and `GET .../messages/{message_id}`.
- `POST .../fork`: CLI `/branch` semantics; the source is ended with reason `branched`.
- `POST .../chat`, `POST .../chat/stream`. Stream events: `run.started`, `message.started`, `assistant.delta`, `tool.progress`, `tool.started/completed/failed`, `assistant.commentary`, `approval.request`, `assistant.completed`, `run.{status}`, `error`, `done` (`:3080-3189`).
- `POST .../model` (model lock).
- Safe session fields: `:2442-2468`.

**`POST /v1/chat/completions`**
- `X-Hermes-Session-Id` continues a session (403 when no key is configured).
- Without that header, the session id is `api-<sha256(system \n first_user)[:16]>`, namespaced by profile (`:876-889`).
- `X-Hermes-Session-Key` sets the memory scope.
- `Idempotency-Key` → in-memory replay cache.
- Hard failure → 502 `agent_incomplete`. Responses carry `X-Hermes-Completed`, `X-Hermes-Partial` and `X-Hermes-Error` headers.
- The SSE stream adds named events `hermes.tool.progress` `{tool, emoji, label, toolCallId, status}`, `hermes.status` and `approval.request`, plus `delta.reasoning_content` chunks. The final chunk carries `usage` and `hermes`; the stream ends with `[DONE]` (`api_server_openai_routes.py:1153-1245`).

**`/v1/responses`**
- `POST /v1/responses`: requires `input`; accepts `instructions`, `previous_response_id`, `conversation` (combining it with `previous_response_id` is a 400), `store` (default true), `stream`.
- Durable `Idempotency-Key` replay.
- Streaming events: `response.created`, `response.output_item.added/done`, `response.output_text.delta/done`, `response.reasoning_summary_part.added/done`, `response.reasoning_summary_text.delta/done`, `response.completed`/`response.failed`.
- `GET` and `DELETE /v1/responses/{id}`; DELETE returns `{id, object: "response", deleted: true}`.

**`/v1/runs`**
- `POST /v1/runs` → 202 `{run_id: "run_<hex32>", status, replayed}`, header `Idempotency-Replayed: true` on a replay.
- `Idempotency-Key` must be 1–255 visible ASCII characters (otherwise 400 `invalid_idempotency_key`). Reusing a key with a different body → 409 `idempotency_key_conflict`.
- History precedence: `conversation_history` > `previous_response_id` chain > the earlier items of `input`. Session: `session_id` > chain > declared `X-Hermes-Session-Key` > `run_id` (`api_server_runs.py:805-903`).
- `GET /v1/runs/{id}`.
- `GET .../events`: SSE `id: seq`; resume with `Last-Event-ID` or `?last_seq`. Backlog 1000 events, per-subscriber queue 256. Emits `replay.truncated{oldest_retained_seq, requested_seq}` and comments `: open`, `: keepalive`, `: stream closed` (`:199-260,1294-1380`).
- `POST .../approval` (legacy): `{choice: once|session|always|deny, request_id?, all|resolve_all}` → `{object: "hermes.run.approval_response", run_id, choice, resolved}`. Errors: 409 `approval_not_active` / `approval_not_pending`.
- Under the session authority, approval and clarify bodies must be exactly `{request_id, execution_generation, choice|answer}` (`api_server_authority_runs.py:114-136`).
- `POST .../clarify`.
- `POST .../steer`: text from `input` / `message` / `text` → `{object: "hermes.run.steer", run_id, accepted}`. Errors: 409 `run_not_accepting_steer` / `steer_not_accepted`.
- `POST .../resolve-unknown`: body exactly `{admission_id, execution_generation}`.
- `POST .../stop` → `{run_id, status: "stopping"}`.
- Store refusal codes map to HTTP 400 / 409 / 503 + `Retry-After: 1` (`api_server_authority_runs.py:17-32`).
- Event envelope: `{event, run_id, timestamp, ...}` (`:271-273`). Names: `run.queued`, `message.delta`, `message.interim`, `tool.started{tool, preview, tool_call_id}`, `tool.completed{tool, duration, error}`, `reasoning.available`, `approval.request{choices}`, `approval.responded`, `run.steered`, `run.stopping`, `run.interrupted`, `run.{completed|failed|cancelled}` plus `{completed, partial, interrupted, turn_exit_reason?, pending_steer?}`, `subagent.start/complete`.

**`/api/jobs`** (`:3244-3400`)
- `GET ?include_disabled` → `{jobs}`.
- `POST {name, schedule, prompt, deliver, skills, repeat, paused, paused_reason, timezone}`: name ≤ 200 characters, prompt ≤ 5000 with an injection scan → `{job}`.
- `GET` / `PATCH` (allowed fields: `name`, `schedule`, `prompt`, `deliver`, `skills`, `skill`, `repeat`, `enabled`, `timezone`) / `DELETE`.
- `POST .../pause`, `.../resume`, `.../run {prompt?}`.
- Error bodies are `{"error": "..."}`.

### 2e. Cron

**Store and locks**
- Store: `<home>/cron/jobs.json`, envelope `{"jobs": [...], "updated_at"}`, written as a temp file + fsync + atomic replace, with a merge of jobs that appeared on disk meanwhile, mode 0600 (`jobs.py:1566-1626`).
- Locks:
  - `cron/.jobs.lock`: flock with `LOCK_NB` polled up to 30 s, then degrades to in-process locking (`:256-300`).
  - `cron/.tick.lock`: flock (`scheduler.py:1283-1287`).
  - `cron/.fire-<uuid5>.lock` per job (`jobs.py:373`).

**Job record** (`create_job` `jobs.py:1781-1940`)
- Always written: `id` (uuid4 hex[:12]), `name` (≤ 50 characters from the payload), `prompt`, `skills`, `skill`, `model`, `provider`, `base_url`, `script`, `no_agent`, `monitor_script`, `monitor_url`, `monitor_state`, `context_from`, `schedule`, `schedule_display`, `repeat{times, completed}`, `enabled`, `state` (`scheduled`/`paused`), `paused_at`, `paused_reason`, `created_at`, `next_run_at`, `last_run_at`, `last_status`, `last_error`, `last_delivery_error`, `last_delivery_unverified`, `last_failure`, `failure_streak`, `deliver` (default `"origin"` when there is an origin, else `"local"`), `origin`, `enabled_toolsets`, `workdir`.
- Written only when set: `attach_to_session`, `reasoning_effort`, `failure_deliver`, `interpreter`, `timezone`, `grace_minutes`, `catch_up`, `wrap_response`.
- Added at runtime: `pending_slot`, `last_fire_error`, `quota_hold_until`, `quota_hold_cron_expr`, `manual_run_at`, `manual_run_prompt`, `skip_missed_on_resume`, `skip_missed_resumed_at`, among others.

**Schedules** (`parse_schedule` `:788-862`)

| Form | Example | Result |
|---|---|---|
| Natural day/time | `every monday 9am`, `weekdays at 9am` | `cron` |
| `every <duration>` | `every 2h` | `interval` |
| 5–6 field expression (names allowed) | `0 9 * * *` | `cron` |
| ISO timestamp (naive → job zone, else profile zone) | `2026-02-03T14:00:00` | `once` |
| `in <duration>` | `in 30m` | `once` |
| Bare duration | `30m`, `2h`, `1d` | `interval` |

- Stored shapes: `{kind: "interval", minutes, display: "every Nm"}`, `{kind: "cron", expr, display}`, `{kind: "once", run_at, display}`.
- `repeat`: `forever`, `once`, an integer, or ≤ 0 (meaning forever). A `once` schedule implies `repeat` 1.

**Timing**
- Ticker every 60 s (`:100`).
- One-shot grace 120 s.
- Catch-up window: half the period, clamped to 120 s – 7200 s; `grace_minutes` overrides it, floored at 120 s (`:946-968`). Lateness classes: `on_time` ≤ 300 s, `late`, `catch_up`.
- One-shot run claim TTL 1800 s.
- Inactivity watchdog 600 s (`HERMES_CRON_TIMEOUT`, 0 = unlimited).
- Script timeout 3600 s.

**Output**
- `cron/output/<job_id>/<YYYY-mm-dd_HH-MM-SS>.md`, mode 0600.
- Keep `cron.output_retention` files (default 50; ≤ 0 disables pruning) (`:3322-3368`).

**Config** (`config_defaults.py:1743-1825`)
- `cron.catch_up_missed: true`, `allow_agent_scheduling: false`, `preflight: true`.
- `model: ""`, `model_provider: ""`, `provider: ""`; `chronos.*` is out.
- `wrap_response: true`, `delivery.notify: true`, `mirror_delivery: false`.
- `max_parallel_jobs: null` (env `HERMES_CRON_MAX_PARALLEL`).
- `output_retention: 50`.
- `script_timeout_seconds: 3600` (`HERMES_CRON_SCRIPT_TIMEOUT`), `session_db_timeout_seconds: 10`, `media_send_timeout_seconds: 300`.
- `require_restart_safe_scope: false`, `failure_repeat_alert_hours: 6`.

**Delivery**
- `deliver` is comma-separated, or a list that gets flattened (`scheduler_delivery.py:875-885`).
- Tokens:
  - `local` delivers nothing.
  - `origin` uses the job's origin, else falls back to the first home channel.
  - A bare platform name uses that platform's home channel (or the origin chat when it is on the same platform).
  - `platform:chat_id[:thread]` is resolved through `resolve_send_target`. A Telegram/Slack target naming the origin chat inherits the origin's thread.
  - `all` expands to every platform with a home chat id.
  - `bot-chat[:profile]`.
  - `room:<id>[@profile]`.
  - The inbox token.
- Targets are de-duplicated by `(platform, chat_id, thread_id)` (`:650-756,969-1010`).
- `failure_deliver` takes over for failure notices.
- The `[SILENT]` marker suppresses delivery.
- Continuable threads come from `mirror_delivery` / `attach_to_session` (`:262-395`).

**Quota hold** (`quota_hold.py`)
- When the provider raises a rate-limit `AuthError` with "retry after Ns", the job is parked at `now + N + 60 s` (`HOLD_SLACK_SECONDS`).
- Parks cron and interval jobs only. Cron occurrences inside the window coalesce to the first legal slot after it.
- One recovery fire for sparse schedules.
- Exactly one alert, carrying the "held through" notice line.

**CLI** (`subcommands/cron.py`)
- `hermes cron list [--all]`.
- `create|add <schedule> [prompt]` with `--name`, `--deliver`, `--failure-deliver`, `--repeat`, `--skill`, `--script`, `--monitor-script`, `--monitor-url`, `--workdir`, `--model`, `--pin`, `--provider`, `--reasoning-effort`, `--interpreter`, `--timezone`, `--grace-minutes`, `--paused`, `--paused-reason`.
- `edit`, `pause`, `resume [--at|--run-now]`, `run`, `cancel [--reason]`, `remove|rm|delete`, `status`, `runs|history`, `incidents [list|ack]`, `notepad`, `doctor`, `tick`.
- Headless `cron tick` refuses agent jobs when no gateway owns the home (`cron/AGENTS.md`).

## 3. Wire / on-disk formats and hazards when sharing `~/.hermes`

**Files touched**

| File | Notes |
|---|---|
| `gateway.sock`, `gateway.sock.path` | Owner control socket |
| `gateway.pid`, `gateway.lock`, `gateway_state.json` | UNVERIFIED names (from the Go docs) |
| `.hermes_history` | REPL history |
| `state.db` | The owner is the only writer |
| `response_store.db` | Tables `responses(response_id, data, accessed_at)`, `conversations(name, response_id)`, `response_keys`, `response_admissions`, `response_output_order`; LRU 100; 10× identity retention; mode 0600 (`api_server_response_store.py:16-90`) |
| `runs_idempotency.db` | Table `run_idempotency` |
| `cron/jobs.json`, `.jobs.lock`, `.tick.lock`, `.fire-*.lock` | Cron store and locks |
| `cron/executions.db` | `executions(..., status, scheduled_instant, delivery_outcome, progress_at)` with a partial index on `(job_id, scheduled_instant) WHERE status='completed'` (`executions.py:73-114`); also holds `cron_incidents` |
| `cron/deliveries.db` | `deliveries`, `delivery_tombstones` |
| `cron/notepad.db` | |
| `cron/dispatch_held.json` | |
| `cron/output/` | Run output |
| `cron/*.jsonl` telemetry, `cron/ticker_heartbeat` marker | |

**Hazards**
1. **Single writer.** A concurrently running Python CLI or TUI will dial `gateway.sock` and expect a Python owner. If Rust serves its own owner, or writes `state.db` directly, it breaks the single-writer assumption. Either Rust is the owner (it must speak the full control socket + ticket + canonical surface the Python clients use) or Rust is a viewer of the Python owner. See §7.
2. **Cron double-fire.** The cron locks are POSIX `flock`, so they interoperate if Rust uses `flock` on the same paths. But a Rust ticker must also write the `executions.db` `scheduled_instant` ledger and `pending_slot`, or a Python ticker re-fires the same occurrence. Never tick a home a live gateway owns (`scheduler_ownership`).
3. **`jobs.json` writes.** A Rust writer must preserve unknown keys, merge jobs that appear on disk, and keep the 2-space-indented envelope.
4. **Port collision.** Port 8642 collides with a Python gateway's API server.
5. **Shared stores.** `response_store.db` and `runs_idempotency.db` are opened by Python in WAL mode; a Rust writer must use the same schema and `ALTER`-add columns idempotently.

## 4. Delta vs the Go port

| Change | Go understanding | Upstream now | Verdict |
|---|---|---|---|
| CLI architecture | In-process agent | Gateway viewer via `GatewayAgent` / canonical WebSocket | port (core design decision, §7) |
| Default UI | — | Classic CLI; `display.interface`, `cli_layout`, `tui_native` | port |
| API key / port | `HERMES_API_KEY`, `api_server.api_key`, 8787 | `API_SERVER_KEY` (≥16), `platforms.api_server.extra.*`, 8642, refuses to start without a key | port (fix Go) |
| Chat session identity | One per request | Fingerprint id `api-<16hex>` + `X-Hermes-Session-Id`/`-Key`, Idempotency-Key, 502 hard fail, `hermes.tool.progress`/`hermes.status`/`approval.request`, `reasoning_content` | port |
| Session stream events | Fewer | Adds `tool.progress`, `assistant.commentary`, `approval.request` | port |
| `/v1/runs` controls | approval/clarify/steer/resolve-unknown/Idempotency "later" | Implemented, with authority-fenced bodies | port |
| New routes | — | `/health*`, `/v1/capabilities`, `/v1/skills`, `/v1/toolsets`, `/api/model/options`, `/api/sessions/{id}/messages/{mid}` | port |
| `/api/jobs*` | — | Exists | port |
| `/api/platforms/{p}/events`, `/api/cron/fire` (Chronos), room grants | — | Exist | skip: platform callbacks / NAS / hosted rooms are out-of-scope platforms |
| `/p/<profile>/` multiplex mirrors | — | Exist | port only if multiplex profiles are in scope (§7) |
| TUI handshake | Ticket-less `HERMES_TUI_GATEWAY_URL` | Ticket subprotocol, `client.hello` / `resumed_handshake`, receipts/admissions FIFO, `session.events.since` replay, `prompt.*_queued`, `clarify.lock`, `session.mutate` revisioned edits | port (Ink needs it; Go stubbed the ledger and replay) |
| Out-of-scope TUI methods | — | `groups.*`, `bot_relay.*`, `a2a.forward`, `kanban.run`, `vault.*`, `device.*`, `preview/tour/theme/setup_beat`, voice methods | skip (out features: desktop, kanban, voice, rooms) |
| Slash commands | 14 | Full registry, retired-name notices, quick_commands, skill/bundle commands, prefix expansion, busy policies | port, excluding the out-dependent list |
| Cron fields / schedules | Basic | `timezone`, `grace_minutes`, `catch_up`, `wrap_response`, `interpreter`, monitor jobs, `context_from`, `in 30m`, natural phrases | port |
| Cron ledgers | — | executions / incidents / deliveries / notepad databases | port (needed for parity and safe co-running) |
| Cron delivery / quota hold / failure lane | — | `failure_deliver`, repeat-alert suppression | port |
| Cron providers | — | Chronos | skip (NAS-specific) |
| Restart-safe external worker, PM generations, `HERMES_DESKTOP` | — | Exist | skip (Python packaging and desktop specific) |

## 5. Tests

Classification is by file name [INFERENCE: I did not open each file].

**Upstream**
- `tests/cron/`: more than 200 files (the glob capped at 200).
  - Contract (behaviour or format): `test_jobs.py`, `test_timezone.py`, `test_per_job_timezone.py`, `test_jobs_time.py`, `test_duration_dst.py`, `test_misfire_catchup.py`, `test_missed_window_catchup.py`, `test_oneshot_grace_due_scan.py`, `test_quota_hold.py`, `test_cron_failure_deliver.py`, `test_cron_explicit_target_inherits_origin_thread.py`, `test_cron_bot_chat_delivery.py`, `test_scheduled_occurrence.py`, `test_execution_ledger.py`, `test_jobs_crossprocess_lock.py`, `test_jobs_shrink_merge.py`, `test_file_permissions.py`, `test_cron_no_agent.py`, `test_cron_context_from.py`, `test_cron_empty_payload.py`, `test_wrap_response_override.py`, `test_scheduler_wrap_response.py`, `test_cron_incidents.py`, `test_notepad.py`, `test_monitor_kind.py`, `test_tick_without_gateway.py`.
  - Internal: everything about multiplex, relay, restart-safe workers, module skew or Codex.
- `tests/gateway/*api_server*`: 39 files.
  - Contract: `test_api_server.py`, `_runs`, `_run_approval_choice`, `_sse_keepalive`, `_responses_history_cap`, `_responses_history_dedupe`, `_reasoning_stream`, `_reasoning_nonstream`, `_declared_conversation`, `_primary_auth`, `_bind_guard`, `_normalize`, `_multimodal`, `_jobs`, `_toolset`, `_redact_error_text`, `_status_stream`.
  - Internal: rooms, drain, memory sessions, turn executor, multiplex.
- Canonical gateway: `test_canonical_wire_contract.py` and `test_canonical_wire_contracts.py` (contract), the `test_control_socket*.py` set (7 files; `_vectors` and `_permissions` are contract), `test_runtime_api.py`, `test_session_commands.py`.
- `tests/tui_gateway/`: more than 200 files. Contract: `test_protocol.py`, `test_server_requests.py`, `test_tui_gateway_event_replay.py`, `test_retired_commands_tui.py`, `test_slash_fuzzy.py`, `test_tui_gateway_ws.py`, `test_ws_keepalive*.py`. The rest are mostly internal.
- `tests/hermes_cli/`: `test_commands.py`, `test_commands_execute.py`, `test_slash_dispatch_table.py`, `test_slash_folds.py`, `test_cli_prefix_matching.py`, `test_cli_shift_enter_newline.py`, `test_cli_terminal_shortcuts.py`, `test_cron.py`, `test_cron_parser_builder.py`, `test_gateway_client_ws_target.py` and `test_gateway_client_rpc.py` are contract. The `test_cli_*` UI files are internal.
- `tests/contracts/`: persistence contracts that belong to the State vertical, not this one.

**Go port to translate**
- `internal/apiserver/*_test.go` (7 files): fix the port and key expectations.
- `internal/tuigateway/{server,canonical_wire,inventory,slash,session_lifecycle,lifetime_probe,verify_lifetime}_test.go`.
- `internal/cron/{schedule,store,ticker}_test.go`.
- `cmd/hermes-go/{repl,tui,serve,cron,chat_session,approval}_test.go`.
- No fixture-dump scripts exist for this vertical; the only one in the repo is `internal/hooks/testdata/dump_upstream.py`, which belongs to another vertical.

## 6. External dependencies and protocols

- **JSON-RPC 2.0** over WebSocket (subprotocols `hermes-gateway-v1` and `hermes-gateway-ticket.*`; close codes 1013 and 4403). The Rust side reuses the upstream Ink client (Node, `ui-tui`), launched as Go did.
- **Unix-socket control protocol v1** (`identify`, `status`, `session-ticket`) or the Windows named pipe.
- **OpenAI** Chat Completions and Responses SSE semantics (`data: [DONE]`).
- **SSE** with `id:` and `Last-Event-ID`.
- **Headers:** `Authorization: Bearer`, `Idempotency-Key`, `Idempotency-Replayed`, `X-Hermes-Session-Id`, `X-Hermes-Session-Key`, `X-Hermes-Completed`, `X-Hermes-Partial`, `X-Hermes-Error`, `Retry-After`, `x-should-retry`.
- **Libraries:** a croniter-compatible 5/6-field cron engine with named months and days (Sunday = 0) and IANA zone support. Platform adapter send APIs (Telegram, Discord) for cron delivery.

## 7. Open questions for the product owner

1. **Ownership model.** Should Rust hermes be a gateway owner (serving `gateway.sock` and the full canonical surface, so that a co-running Python CLI attaches to it) or a client that defers to a live Python owner? Concurrent independent writers to `state.db` and `cron/` are unsafe either way.
2. **Default `hermes`.** Should it reproduce the classic REPL natively in Rust, or launch Ink, given that `display.interface` defaults to `cli`?
3. **Commands with no parity row.** Are these in scope: `/moa`, `/goal`, `/loop`, `/refine`, `/review`, `/learn`, `/init`, `/plan`, `/journey`, `/suggestions`, `/blueprint`, `/backup`, `/worktree`, `/rollback`, `/insights`, `/update`, `/debug upload`, `/pet`?
4. **Image attachment.** Are `/image` and `/paste` in scope (multimodal user input), even though vision tools are out?
5. **Multiplex profiles.** Are `/p/<profile>/` mirrors and multi-profile hosting (`gateway.multiplex_profiles`) in scope?

### Critical files for implementation

- `/tmp/hermes-upstream/hermes_cli/commands.py` — the whole slash registry, retired names and resolution rules.
- `/tmp/hermes-upstream/gateway/session_controls.py` plus `tui_gateway/contracts/canonical*.py` — the canonical method table, error codes and wire models.
- `/tmp/hermes-upstream/gateway/platforms/api_server.py` (with `api_server_openai_routes.py` and `api_server_runs.py`) — routes, auth, SSE and run semantics.
- `/tmp/hermes-upstream/cron/jobs.py` and `cron/scheduler_delivery.py` — the `jobs.json` schema, schedule parsing, locks, retention and delivery tokens.
- `/tmp/hermes-upstream/gateway/control_socket.py` and `gateway/run_api.py` — owner discovery, tickets and WebSocket admission (the co-running hazard).