# Web UI ↔ backend contract

Every HTTP route, WebSocket method and event the hermes-rs web UI (`webui/`) uses. `hermes-api`
implements exactly this list with the upstream paths and JSON shapes. Upstream references are to
NousResearch/hermes-agent @ `b071c23b` (`/tmp/hermes-upstream`). TypeScript wire types live in
`webui/src/lib/api/types.ts` (copied from upstream `web/src/lib/api*.ts`) and
`webui/src/lib/gateway/contract.ts` (subset of the generated `hermes-gateway-v1` contract).

Conventions for all `/api/*` JSON routes:

- Errors: non-2xx with a JSON body `{"detail": "<human-readable reason>"}` (FastAPI form). The UI
  shows `detail` (or `message`/`error`, or a FastAPI validation list `[{msg}]`); without one it
  shows a localized sentence for the status code. Status `0` = network failure.
- Profile scope: the UI appends `?profile=<name>` when the user picked a profile in the switcher, to
  these families only (upstream `web/src/lib/api-request-scope.ts:7`): `/api/status`, `/api/gateway`,
  `/api/analytics`, `/api/skills`, `/api/tools/toolsets`, `/api/config`, `/api/env`, `/api/mcp`,
  `/api/messaging/platforms`, `/api/model/{info,set,auxiliary,options}`, `/api/pairing`,
  `/api/memory`, `/api/webhooks`, `/api/ops`, `/api/logs`; the session routes carry it explicitly.
  No `profile` = the server's own profile.
- Body `profile` fields listed below are optional and win over the query parameter (upstream models).

## 1. Serving, bootstrap and auth

| What | Contract | Upstream |
|---|---|---|
| SPA | Static files from the extracted `webui/dist` (`index.html`, `assets/*`), served at the listener root and under any prefix (`/p/<profile>/`); asset URLs are relative. Hash routing (`#/sessions/<id>`), so no history fallback is needed. | `hermes_cli/web_server_dashboard.py:134-320` |
| Injected globals (optional) | The backend MAY add a `<script>` to `index.html` setting `window.__HERMES_BASE_PATH__` (URL prefix from `X-Forwarded-Prefix`), `window.__HERMES_AUTH_REQUIRED__` (bool). Without them the UI derives the prefix from `location.pathname` and reads `auth_required` from `GET /api/status`. `__HERMES_SESSION_TOKEN__` is never injected (withheld like upstream's dashboard surface). | `web_server_dashboard.py:236-252` |
| `GET /webapp/launch` | Upstream handoff page, byte-for-byte behaviour: credential-free HTML whose script reads `#ticket=<43 chars>&query=…`, POSTs it to `/webapp/window-session`, stores `{token}` in `sessionStorage["hermes.webapp.session.v1:" + JSON.stringify([location.origin, basePath])]` and `location.replace(basePath + "/" + query)`. Headers `Cache-Control: no-store`, `Referrer-Policy: no-referrer`, CSP with script nonce. The launch link `hermes-rs dashboard` prints is `http://<host>:<port>/webapp/launch#ticket=<t>`; ticket TTL 60 s, one use. (The SPA also redeems a `#ticket=` fragment on its own URL with the same exchange.) | `hermes_cli/web_routers/webapp.py:414-442`, `:446-476`, `:31`, `:89-94` |
| `POST /webapp/window-session` | Header `X-Hermes-Window-Ticket: <ticket>`, no body, same-origin `Origin` required (else 403). → `200 {"token": "<session token>"}` (`Cache-Control: no-store`); expired/used → `403 {"detail": …}`. | `webapp.py:380-411` |
| Loopback auth (bind on `127.0.0.1`/`localhost`/`::1`) | Every non-public `/api/*` request carries `X-Hermes-Session-Token: <token>` (also accept legacy `Authorization: Bearer`); constant-time compare. Missing/wrong → `401`. Public: `/api/health`, `/api/status`, `/api/config/defaults`, `/api/config/schema`, `/api/model/info`. | `hermes_cli/web_server.py:235`, `:306-318`, `:472`; `dashboard_auth/public_paths.py` |
| Gated auth (any other bind or non-loopback `dashboard.public_url`) | Cookie session from `POST /auth/password-login`; requests send cookies (`credentials: include`). Expired/missing session on a protected route → `401 {"error": "unauthenticated" \| "session_expired", "login_url": "<prefix>/login"}`; the UI then shows its own login form (no `/login` page needed). | `dashboard_auth/routes.py`, `web/src/lib/api.ts:180-225`, `web_server_boundary.py:137-150` |
| `GET /api/auth/providers` | → `{"providers": [{"name": "basic", "display_name": "Username & Password", "supports_password": true}]}`; 503 when none registered. | `dashboard_auth/routes.py:283-298`, `plugins/dashboard_auth/basic/__init__.py:151-156` |
| `POST /auth/password-login` | `{provider, username, password, next}` → `{ok: true, next}` + session cookies. 401 bad credentials, 404 unknown provider, 429 rate limited, 503 provider down. `dashboard.basic_auth.password_hash` is `scrypt$…`. | `dashboard_auth/routes.py:561-615` |
| `POST /auth/logout` | Clears cookies, `302 → <prefix>/login` (the UI ignores the redirect). | `dashboard_auth/routes.py:618-648` |
| `GET /api/auth/me` | → `{user_id, email, display_name, org_id, provider, expires_at}`; loopback with a valid token → `{user_id:"local", email:"", display_name:"Local", org_id:"", provider:"loopback", expires_at:0}`; otherwise 401 (`{"detail":"Unauthorized"}`). | `dashboard_auth/routes.py:654-683` |
| `POST /api/auth/ws-ticket` | Gated only; → `{ticket, ttl_seconds: 30}`, one use, for one WebSocket upgrade. | `dashboard_auth/routes.py:686-705` |

## 2. REST routes

`T.*` names refer to `webui/src/lib/api/types.ts`.

### Shell / status

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `GET /api/status` (public) | – | `T.StatusResponse`: `version`, `release_date`, `hermes_home`, `config_path`, `config_version`, `latest_config_version`, `env_path`, `active_sessions`, `auth_required`, `gateway_running`, `gateway_pid`, `gateway_state`, `gateway_exit_reason`, `gateway_updated_at`, `gateway_health_url`, `gateway_platforms{name:{state,error_code?,error_message?,updated_at}}`, `profiles?` | `hermes_cli/web_routers/status.py:624`, `web/src/lib/api-status.ts` |
| `GET /api/profiles` | – | `{profiles: T.ProfileInfo[]}` | `web_routers/profiles.py:1005` |
| `GET /api/profiles/active` | – | `{active, current}` (sticky default, this server's profile) | `profiles.py:1057` |

### Sessions (all take optional `?profile=`)

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `GET /api/sessions?limit&offset&order=created\|recent[&source]` | `If-None-Match` revalidation | `T.PaginatedSessions` `{sessions: T.SessionInfo[], total, limit, offset}` with `ETag`; unchanged → `304` empty | `web_routers/sessions.py:290`, `:167` |
| `GET /api/sessions/search?q` | – | `{results: T.SessionSearchResult[]}` (`session_id`, `snippet`, `role`, `session_started` + SessionInfo fields) | `sessions.py:402` |
| `GET /api/sessions/stats` | – | `{total, active_store, archived, messages, by_source{}}` | `sessions.py:679` |
| `GET /api/sessions/empty/count` | – | `{count}` | `sessions.py:645` |
| `DELETE /api/sessions/empty` | – | `{ok, deleted}` | `sessions.py:653` |
| `POST /api/sessions/bulk-delete` | `{ids: string[] (≤500), profile?}` | `{ok, deleted, skipped_active: string[]}` | `sessions.py:587`, `web_models.py:301` |
| `POST /api/sessions/prune` | `{older_than_days, profile?}` | `{ok, removed, skipped_open}` | `sessions.py:1284`, `web_models.py:336` |
| `GET /api/sessions/{id}` | – | `T.SessionInfo` | `sessions.py:703` |
| `GET /api/sessions/{id}/messages?limit=500&order=latest` | – | `{session_id, messages: T.SessionMessage[]}` (`role`, `content`, `tool_calls?`, `tool_name?`, `tool_call_id?`, `timestamp?`, `reasoning?`) | `sessions.py:975` |
| `GET /api/sessions/{id}/mutation-snapshot` | – | `{session_id, exists, runtime_revision, runtime_generation \| null, project_id \| null}` | `sessions.py:747-764` |
| `PATCH /api/sessions/{id}` | `{title, request_id, expected_revision, expected_generation?, profile?}` (identity from the snapshot; fresh UUID `request_id`) | `{ok: true, title, …}`; missing identity → `409 mutation_identity_required`; stale → `409` | `sessions.py:1230`, `web_models.py:317`, `web_server_sessions.py:263-313` |
| `DELETE /api/sessions/{id}?request_id&expected_revision&expected_generation[&profile]` | – | `{ok: true, …}`; already gone → `{ok: true, already_absent: true}` | `sessions.py:1149` |
| `POST /api/sessions/import` | `{sessions: object[], request_id, expected_revision, profile?}` (snapshot of `sessions[0].id`) | `{ok, imported, skipped, detached, imported_ids, skipped_ids, errors}` | `sessions.py:626`, `web_models.py:305` |
| `GET /api/sessions/{id}/export` | – | JSON download (session row + messages) | `sessions.py:1249` |

### Config, keys

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `GET /api/config` | – | nested config dict (merged with defaults, normalised for the form) | `web_routers/config_env.py:82` |
| `GET /api/config/defaults` (public) | – | `DEFAULT_CONFIG` dict | `config_env.py:112` |
| `GET /api/config/schema` (public) | – | `{fields: {"<dot.path>": {type: "string"\|"number"\|"boolean"\|"list"\|"select", description, category, options?}}, category_order: string[]}` | `config_env.py:117`, `web_server_config.py:225-275` |
| `PUT /api/config` | `{config: <full nested dict>}` | `{ok: true}` | `config_env.py:177`, `web_models.py:17` |
| `GET /api/config/raw` | – | `{yaml, path}` | `web_routers/analytics.py:33` |
| `PUT /api/config/raw` | `{yaml_text}` | `{ok: true}`; invalid YAML → 400 | `analytics.py:56`, `web_models.py:611` |
| `GET /api/env` | – | `{KEY: T.EnvVarInfo}` (`is_set`, `redacted_value`, `description`, `url`, `category`, `is_password`, `tools`, `advanced`, `channel_managed?`, `custom?`) | `config_env.py:325` |
| `PUT /api/env` | `{key, value}` | `{ok: true}` | `config_env.py:394`, `web_models.py:35` |
| `DELETE /api/env` | `{key}` | `{ok: true}` | `config_env.py:1289`, `web_models.py:46` |
| `POST /api/env/reveal` | `{key}` | `{key, value}` | `config_env.py:1307` |

### Cron

`profile` is always an explicit query parameter here (`all` for the cross-profile list).

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `GET /api/cron/jobs?profile=all` | – | `T.CronJob[]` (each with `profile`, `profile_name`) | `web_routers/cron.py:788` |
| `GET /api/cron/delivery-targets?profile` | – | `{targets: [{id, name, home_target_set, home_env_var}]}`, first is `{id:"local", name:"Local (save only)", home_target_set:true, home_env_var:null}` | `cron.py:808-831` |
| `POST /api/cron/jobs?profile` | `{name, prompt, schedule, deliver, skills, model, workdir, script, no_agent}` (`CronJobCreate`) | `T.CronJob` | `cron.py:803`, `web_models.py:363` |
| `PUT /api/cron/jobs/{id}?profile` | `{updates: {…same fields}}` | `T.CronJob` | `cron.py:834`, `web_models.py:392` |
| `POST /api/cron/jobs/{id}/pause?profile` · `/resume` · `/trigger` | – | `T.CronJob` | `cron.py:839`, `:844`, `:849` |
| `DELETE /api/cron/jobs/{id}?profile` | – | `{ok: true}` | `cron.py:861` |

### Skills, toolsets (local only; hub out)

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `GET /api/skills` | – | `T.SkillInfo[]` `{name, description, category, enabled}` | `web_routers/skills.py:366` |
| `PUT /api/skills/toggle` | `{name, enabled, profile?}` | `{ok: true}` | `skills.py:441`, `web_models.py:549` |
| `GET /api/skills/content?name` | – | `{name, content, path}` | `skills.py:459` |
| `PUT /api/skills/content` | `{name, content, profile?}` | `{success, message?, path?, error?}` | `skills.py:495`, `web_models.py:565` |
| `POST /api/skills` | `{name, content, category?, profile?}` | `{success, message?, path?, error?}` | `skills.py:480`, `web_models.py:559` |
| `GET /api/tools/toolsets` | – | `T.ToolsetInfo[]` `{name, label, description, platform, platform_label, enabled, configured, tools}` | `web_routers/tools.py:234` |
| `PUT /api/tools/toolsets/{name}` | `{enabled, profile?}` | `{ok, name, platform, enabled}` | `tools.py:284`, `web_models.py:570` |

### Profiles

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `POST /api/profiles` | `{name, clone_from?, description?}` | `{ok, name, path, warnings?}` | `profiles.py:1010`, `web_models.py:499` |
| `POST /api/profiles/active` | `{name}` | `{ok, active}` | `profiles.py:1078` |
| `PATCH /api/profiles/{name}` | `{new_name}` | `{ok, name, path}` | `profiles.py:1132`, `web_models.py:522` |
| `DELETE /api/profiles/{name}` | – | `{ok: true}` | `profiles.py:1151` |
| `GET /api/profiles/{name}/soul` | – | `{content, exists}` | `profiles.py:1172` |
| `PUT /api/profiles/{name}/soul` | `{content}` | `{ok: true}` | `profiles.py:1187` |
| `PUT /api/profiles/{name}/description` | `{description}` | `{ok, description, description_auto}` | `profiles.py:1209` |
| `POST /api/profiles/{name}/describe-auto` | `{overwrite: true}` | `{ok, reason, description \| null, description_auto}` (aux LLM) | `profiles.py:1239` |
| `PUT /api/profiles/{name}/model` | `{provider, model}` | `{ok, provider, model}` | `profiles.py:1223` |
| `GET /api/profiles/{name}/setup-command` | – | `{command}` (the `hermes-rs -p <name> …` line) | `profiles.py:1089` |

### Models, analytics, logs

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `GET /api/model/info` (public) | – | `{model, provider, auto_context_length, config_context_length, effective_context_length, capabilities{}}` | `web_routers/models.py:124` |
| `GET /api/model/options?include_unconfigured=1` | – | `ModelOptionsResult` `{providers: [{slug, name, models?, authenticated?, …}], model?, provider?}` | `models.py:175`, `tui_gateway/contracts` `ModelOptionsResult` |
| `GET /api/model/auxiliary` | – | `{tasks: [{task, provider, model, base_url, label?, hint?, inherit_from?, effective?}], main: {provider, model}}` | `models.py:256`, `web/src/lib/api-aux.ts` |
| `POST /api/model/set` | `{scope: "main"\|"auxiliary", provider, model, task?, confirm_expensive_model?}` | `{ok, scope?, provider?, model?, tasks?, confirm_required?, confirm_message?}` (`confirm_required` → UI asks, resends with `confirm_expensive_model: true`) | `models.py:414`, `web_models.py:136` |
| `GET /api/analytics/usage?days` | – | `T.AnalyticsResponse` `{daily[], by_model[], totals{}, skills{summary, top_skills[]}}` | `analytics.py:115` |
| `GET /api/analytics/models?days` | – | `{models: [{model, provider, input_tokens, output_tokens, estimated_cost, sessions, api_calls, tool_calls, last_used_at, …}], totals{}, period_days}` | `analytics.py:332` |
| `GET /api/logs?file=agent\|errors\|gateway&lines&level?&component?&search?` | – | `{file, lines: string[]}` (≤500 lines; 2000 scanned with `search`); unknown file → 400 | `web_routers/status.py:1055-1094`, `hermes_cli/logs.py:35` |

### Pairing, webhooks, channels

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `GET /api/pairing` | – | `{pending: [{platform, user_id, user_name?, request_id, age_minutes?}], approved: [{platform, user_id, user_name?}]}` | `web_routers/ops.py:86` |
| `POST /api/pairing/approve` | `{platform, request_id, profile?}` | `{ok, user}` | `ops.py:93`, `web_models.py:424` |
| `POST /api/pairing/revoke` | `{platform, user_id, profile?}` | `{ok: true}` | `ops.py:122`, `web_models.py:430` |
| `POST /api/pairing/clear-pending` | – | `{ok, cleared}` | `ops.py:133` |
| `GET /api/webhooks` | – | `{enabled, base_url, subscriptions: [{name, description, events, deliver, deliver_only, prompt, skills, created_at, url, secret_set, enabled, signature}]}` | `ops.py:161`, `:142` |
| `POST /api/webhooks/enable` | – | `{ok, platform:"webhook", enabled:true, needs_restart, restart_started?, restart_error?}` | `ops.py:179` |
| `POST /api/webhooks` | `{name, description?, events, prompt, skills, deliver (default "log"), deliver_chat_id?, signature}` | route summary + `secret` (shown once) | `ops.py:209`, `web_models.py:435` |
| `DELETE /api/webhooks/{name}` | – | `{ok: true}` | `ops.py:274` |
| `PUT /api/webhooks/{name}/enabled` | `{enabled}` | `{ok, name, enabled}` | `ops.py:290` |
| `GET /api/messaging/platforms` | – | `{env_path, gateway_start_command, platforms: T.MessagingPlatform[], signature?}`; the UI shows only ids `telegram`, `discord`, `webhook` | `web_routers/messaging.py:999`, `web/src/lib/api-messaging.ts` |
| `PUT /api/messaging/platforms/{id}` | `{enabled?, env?: {KEY: value}, clear_env?: [KEY]}` | `{ok, platform}` | `messaging.py:1091`, `web_models.py:81` |
| `POST /api/messaging/platforms/{id}/test` | – | `{ok, state, message}` | `messaging.py:1348` |

### MCP

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `GET /api/mcp/servers` | – | `{servers: [{name, transport: "http"\|"stdio"\|"unknown", url, command, args, env, auth: "header"\|"oauth"\|null, enabled, tools}]}` | `web_routers/mcp.py:77` |
| `POST /api/mcp/servers` | `{name, url?, auth?: "none"\|"header"\|"oauth", bearer_token?}` or `{name, command, args, env}` | the created server | `mcp.py:95`, `web_models.py:399` |
| `DELETE /api/mcp/servers/{name}` | – | `{ok: true}` | `mcp.py:167` |
| `POST /api/mcp/servers/{name}/test` | – | `{ok, error?, tools: [{name, description}]}` | `mcp.py:188` |
| `PUT /api/mcp/servers/{name}/enabled` | `{enabled}` | `{ok, name, enabled}` | `mcp.py:390`, `web_models.py:415` |
| `POST /api/mcp/servers/{name}/auth` | – | `{flow_id, server_name, status, authorization_url, error}` (MCP OAuth for the server, not dashboard OAuth) | `mcp.py:222` |
| `GET /api/mcp/oauth/flows/{flow_id}` | – | same shape; UI polls every 1.5 s until `approved` or `error`, opens `authorization_url` once | `mcp.py:298` |

### System

| Method path | Request | Response | Upstream |
|---|---|---|---|
| `POST /api/gateway/start` · `/stop` · `/restart` | – | `{name, ok, pid, error?, message?}` | `ops.py:312`, `:325`; `actions.py:174` |
| `GET /api/system/stats` | – | `{os, os_release, platform, arch, hostname, hermes_version, cpu_count, cpu_percent?, load_avg?, uptime_seconds?, memory?{total,available,used,percent}, disk?{total,used,free,percent}, process?{pid,rss,create_time,num_threads}}` | `web_routers/status.py:794` |
| `GET /api/memory` | – | `{active: "builtin"\|"okf"\|"sqlite"…, providers: [], builtin_files: {memory: <bytes>, user: <bytes>}}` | `ops.py:518` |
| `POST /api/memory/reset` | `{target: "all"\|"memory"\|"user"}` | `{ok, deleted: string[]}` | `ops.py:555`, `web_models.py:460` |
| `POST /api/ops/doctor` | – | `{name: "doctor", ok, pid, error?}` | `ops.py:583` |
| `GET /api/actions/{name}/status?lines=200` | – | `{name, running, exit_code, pid, lines: string[]}` (UI polls every 1 s while `running`) | `actions.py:715` |
| `GET /api/ops/hooks` | – | `{hooks: [{event, matcher, command, timeout, allowed, approved_at?, executable?}], valid_events: string[]}` | `ops.py:731` |
| `POST /api/ops/hooks` | `{event, command, matcher?, timeout?, approve}` (`approve` also writes the consent allowlist under flock) | `{ok, event, command, approved}` | `ops.py:780`, `web_models.py:476` |
| `DELETE /api/ops/hooks` | `{event, command}` | `{ok: true}` | `ops.py:831`, `web_models.py:484` |

## 3. WebSocket `/api/ws` (`hermes-gateway-v1`)

The dashboard relays the browser socket to the profile owner's canonical socket (upstream
`hermes_cli/web_routers/chat_ws.py:669-690`, `web_server_session_relay`).

**Upgrade auth** (`hermes_cli/web_server_chat.py:204-376`, `:378-420`; `web_server_boundary.py:182-203`):

- Loopback: `GET /api/ws?token=<session token>`, no subprotocol. Token mismatch → close.
- Gated: `POST /api/auth/ws-ticket`, then upgrade with `Sec-WebSocket-Protocol: hermes-gateway-v1, hermes-gateway-ticket.<ticket>`.
  The server must accept exactly one ticket protocol beside `hermes-gateway-v1` and echo **only**
  `hermes-gateway-v1` (the ticket is a credential and is never reflected). The UI closes the socket
  if the accepted protocol differs (`hermes_cli/gateway_client.py:399-405`). `?ticket=` is also
  accepted (upstream).
- Close codes: 4401 auth, 4403 forbidden, 4400 bad request, 1011 unavailable.

**Framing** (`tui_gateway/ws.py:215-240`, `gateway/session_events.py:159-199`):

- Client → server: one JSON-RPC 2.0 request per text frame: `{"jsonrpc":"2.0","id":"w<n>","method":…,"params":{…}}`.
- Server → client: JSON objects; one text frame may carry several newline-separated frames
  (coalesced stream tokens). Responses `{"jsonrpc":"2.0","id":…,"result":…}` or
  `{"jsonrpc":"2.0","id":…,"error":{"code":4001|5001|-32601,"message":"<reason>","data":{"reason":…}}}`
  (`gateway/session_controls.py:358-470`).
- Events: `{"jsonrpc":"2.0","method":"event","params":{"type","session_id","payload","seq","replay_epoch","authority_epoch"?,"execution_generation"?,"admission_id"?}}`.
- First frame after the upgrade: event `gateway.ready` (`payload`: `GatewayReadyPayload`,
  `tui_gateway/contracts/events.py:55-89`). The UI waits for it before sending requests.
- Server → client requests (frames with `method` ≠ `event` and an `id`, e.g. `sudo`, `secret`):
  the UI answers `{"jsonrpc":"2.0","id":…,"error":{"code":-32601,"message":"unsupported: <method>"}}`.

**Methods the UI calls** (`tui_gateway/contracts/canonical_sessions.py:381-392`, `canonical.py:445-458`).
Every request may carry `profile` (routed to that profile's authority on a multiplexed owner,
stripped for the owner's own home, `gateway/session_controls.py:124-129`, `:380-395`).

| Method | Params | Result |
|---|---|---|
| `session.create` | `{source: "gui", profile?}` (`CanonicalCreateParams`, `canonical_sessions.py:22`) | `CanonicalSnapshot` (`canonical_sessions.py:157`): `session_id` (live), `stored_session_id`, `messages`/`display_messages` (`TranscriptMessage[]`), `running`, `execution_generation`, `last_sequence`, `replay_epoch`, `prompts: CanonicalPendingPrompt[]`, `info{title, model, …}` |
| `session.resume` | `{session_id: <stored id>, profile?}` (`CanonicalResumeParams`, `:63`) | `CanonicalSnapshot` |
| `prompt.submit` | `{session_id, text, submission_id: <uuid>, profile?}` (`CanonicalSubmitParams`, `:257`) | `AdmissionStatus` `{admission_id, ref, sequence, status, outcome, authority_epoch, execution_generation}` (`canonical.py:33`) |
| `session.interrupt` | `{session_id, execution_generation, profile?}` (`CanonicalInterruptParams`, `:320`) | `CanonicalSessionHandle` (`:82`) |
| `approval.respond` | `{session_id, execution_generation, prompt_id, choice: "once"\|"session"\|"always"\|"deny", profile?}` (`:347`) | `{status: "resolved"\|"already_resolved", prompt_id}` |
| `clarify.respond` | `{session_id, execution_generation, prompt_id, answer}` (`""` = skipped) | same |

**Events the UI renders** (`tui_gateway/contracts/events.py`; approval/clarify prompts
`gateway/session_pending_controls.py:19-77`). Any other event type only advances the replay cursor.

| Event | Payload fields read | Upstream |
|---|---|---|
| `gateway.ready` | – | `events.py:83` |
| `message.start` | – | `events.py:172` |
| `message.delta` | `text` (`null` = segment boundary) | `events.py:200` |
| `message.interim` | `text`, `already_streamed` | `events.py:216` |
| `reasoning.delta`, `thinking.delta` | `text` | `events.py:201`, `:203` |
| `reasoning.available` | `text` | `events.py:202` |
| `tool.generating` | `name` | `events.py:489` |
| `tool.start` | `tool_id`, `name`, `context?`, `preview?`, `args_text?` | `events.py:460` |
| `tool.progress` | `tool_id`, `message?`, `percent?` | `events.py:517` |
| `tool.complete` | `tool_id`, `name`, `summary?`, `result_text?`, `result?`, `duration_s?` | `events.py:480` |
| `message.complete` | `text`, `status` (`complete\|error\|interrupted`), `reasoning?`, `error?` | `events.py:334` |
| `approval.request` | `CanonicalPendingPrompt` `{kind:"approval", prompt_id, execution_generation, command, description, choices, edit?, timeout_s?}` | `session_pending_controls.py:19-39` |
| `clarify.request` | `{kind:"clarify", prompt_id, execution_generation, question, choices, multi_select, timeout_s?}` | `session_pending_controls.py:41-52` |
| `approval.settled`, `clarify.settled` | `prompt_id`, `execution_generation` | `session_pending_controls.py:66-70` |
| `approval.cancelled` | – (drops all open approvals) | `events.py:628` |
| `session.title` | `title` | `events.py:394` |
| `session.info` | `title?`, `model?`, `running?` | `events.py:579` |
| `status.update` | `text` | `events.py:344` |
| `notice` | `message` | `events.py:151` |
| `error` | `message` | `events.py:142` |
| `session.replay_gap` | – (UI re-reads the snapshot with `session.resume`) | `session_events.py:180-187` |

## 4. Not used by this UI

Upstream dashboard routes with no page here (out of scope per `docs/PARITY.md`): `/api/pty`,
`/api/events`, `/api/pub`, `/api/console`, `/api/files*`, `/api/skills/hub/*`, `/api/dashboard/*`
(themes, fonts, plugins), `/api/providers/oauth*`, `/api/credentials/pool*`, `/api/curator*`,
`/api/portal`, `/api/hermes/update*`, `/api/ops/{backup,import,security-audit,prompt-size,dump,config-migrate,debug-share,checkpoints}`,
`/api/model/moa`, `/api/memory/provider*`, `/api/messaging/{telegram,whatsapp}/onboarding/*`,
`/api/messaging/relay*`, `/api/messaging/catalog/*`, `/api/cron/blueprints*`, `/api/cron/fire`,
`/api/gateway/migrate*`, `/api/shared-metrics/*`, `/api/webapp/socket-ticket`, dashboard OAuth
(`/auth/login`, `/auth/callback`, `/auth/native/*`).
