# Upstream web dashboard (`web/` and its FastAPI backend): inventory for the hermes-rs rewrite

## Summary

- **The upstream dashboard is deprecated.** Both the CLI help and a banner in the UI say the gateway's Webapp (`hermes webapp`, port 9120) and Hermes Desktop replace it (`hermes_cli/subcommands/dashboard.py:20-25`, `web/src/i18n/en.ts` `dashboardDeprecatedBanner`).
- **Frontend:** Vite 8, React 19, TypeScript, Tailwind 4, React Router 8, xterm.js 6, plus `@nous-research/ui` and the workspace package `@hermes/shared` (not in the sparse checkout). It is built to `hermes_cli/web_dist/` (`web/README.md`, `web/package.json`).
- **Backend:** one FastAPI app, `hermes_cli/web_server.py`, that includes about 40 routers from `hermes_cli/web_routers/*.py` plus `hermes_cli/dashboard_auth/routes.py`. One code comment says the app has "about 690 routes" (`web_server_boundary.py:4`).
- **The Chat page is not a native chat UI.** It is an xterm.js terminal over `/api/pty`, which runs the Node Ink TUI (`node ui-tui/dist/entry.js`) inside a POSIX PTY. A JSON-RPC sidecar (`/api/ws`) and a broadcast feed (`/api/events`) power a small side panel (`web/src/pages/ChatPage.tsx:1-17`, `components/ChatSidebar.tsx:1-28`). A Svelte/HTMX rewrite cannot reuse this design as-is; it would need a native chat over the JSON-RPC protocol.
- **Gaps against the expected page list:**
  - There is no dedicated Memory page, no Approvals page and no Gateway page.
  - Memory status and reset live on the System page; memory providers live on the Plugins page.
  - SOUL.md is edited from the Profiles page. **No dashboard endpoint reads or writes the contents of MEMORY.md or USER.md**; `/api/memory` only reports their sizes and can delete them.
  - Tool approvals happen inside the TUI terminal. The only "approve" screens are DM pairing (Pairing page) and shell hooks (System page).
- **Go port:** it explicitly left the dashboard out (`/tmp/hermes-go-port/docs/PARITY.md:109`).

## 1. Upstream entry points

| What | Location |
|---|---|
| CLI parser for `dashboard` / `serve` / `dashboard register` / `dashboard password` | `hermes_cli/subcommands/dashboard.py:37-165` |
| `cmd_dashboard` | `hermes_cli/main.py:2369` (helpers imported from `hermes_cli/main_dashboard.py`, `main.py:654-669`) |
| Lifecycle flags `--status` / `--stop` | `main.py:2210-2234` |
| Interactive auth setup prompt | `main_dashboard.py:823-900` |
| `start_server` / `_start_server_runtime` | `web_server.py:1490-1630` |
| FastAPI app and middleware chain | `web_server.py:219-480` |
| Router registration | `web_server.py:844-884` |
| Lifespan (PTY reaper, self-test, session relay, cron ticker) | `web_server_app.py:32-226`, chosen at `:270-274` |
| SPA mount and `index.html` bootstrap injection | `web_server_dashboard.py:134-320` |
| Launch link printing and browser open | `web_server_lifecycle.py:226-307` |
| Launch and window tickets, `/webapp/launch` | `web_routers/webapp.py:66-536` |
| Session token source | `web_server_session_token.py:16-41` |
| Loopback rules / Host check | `web_server_boundary.py:17-150` |
| Public (unauthenticated) API allowlist | `dashboard_auth/public_paths.py` |
| Gated-mode routes (login, OAuth, password, ws-ticket) | `dashboard_auth/routes.py:273-729` |
| SPA entry, route table, nav | `web/src/main.tsx`, `web/src/App.tsx:79-221` |
| Typed REST client | `web/src/lib/api.ts` (2481 lines) |
| JSON-RPC WebSocket client | `web/src/lib/gatewayClient.ts` |

## 2. Feature checklist

### 2a. Launch and CLI (`subcommands/dashboard.py`)

**`hermes dashboard` flags:**

| Flag | Default / behaviour |
|---|---|
| `--port` | 9119; 0 = OS picks |
| `--host` | 127.0.0.1 |
| `--no-open` | do not open a browser |
| `--insecure` | deprecated, does nothing |
| `--skip-build` | serve the existing dist |
| `--isolated` | profile-scoped server |
| `--stop` / `--status` | scan the process table, SIGTERM or list servers |
| `--open-profile` | hidden |
| `--external-supervisor` | hidden |
| `--tui` | hidden, ignored |

**Other commands:**
- `hermes serve` takes the same runtime flags and is always headless (sets `HERMES_SERVE_HEADLESS`; the SPA route returns 404 JSON, `web_server_dashboard.py:154-161`). Hidden extras: `--ssh-session-token-file`, `--ssh-owner-nonce`.
- `hermes dashboard password [--username] [--password-stdin]` stores `dashboard.basic_auth`.
- `hermes dashboard register [--name] [--redirect-uri] [--portal-url]` sets up Nous Portal OAuth. Out of scope.

**Launch sequence:**
- **Port conflict:** probed before bind; exits with a `BACKEND_PORT_IN_USE` sentinel (`web_server.py:1580-1583`).
- **Launch link:** printed on every start when stdout is a TTY: `http://<host>:<port>/webapp/launch#ticket=<43-char>&query=?profile=…`, valid 60 s (`LAUNCH_TICKET_TTL_SECONDS`, `webapp.py:31`).
  - The launch page posts `X-Hermes-Window-Ticket` to `POST /webapp/window-session`, receives `{token}`, and stores it in `sessionStorage["hermes.webapp.session.v1:" + JSON([origin, basePath])]` (`webapp.py:387-460`, `web/src/lib/launch-session.ts`).
- **Browser open:** skipped on headless Linux (no `DISPLAY` or `WAYLAND_DISPLAY`). A `0.0.0.0` or `::` bind is opened as 127.0.0.1 (`web_server_lifecycle.py:226-260`).
- **Session token:** `HERMES_DASHBOARD_SESSION_TOKEN` (a literal, or `file:<path>`), otherwise `secrets.token_urlsafe(32)` minted per start (`web_server_session_token.py`).

### 2b. Authentication and loopback rules

- **Loopback mode:** every `/api/*` route needs the header `X-Hermes-Session-Token: <token>` (legacy alternative `Authorization: Bearer <token>`), except the public list. Comparison is constant-time (`web_server.py:306-318`).
  - `GET /api/files/download` also accepts `?token=` (`:327`).
- **Public `/api/*` paths:** `/api/health`, `/api/status`, `/api/config/defaults`, `/api/config/schema`, `/api/model/info`, `/api/dashboard/themes`, `/api/dashboard/plugins`, `/api/cron/fire` (JWT-protected) (`public_paths.py`).
- **When the auth gate engages:** any bind not in `{localhost, 127.0.0.1, ::1}`, or a non-loopback `dashboard.public_url`. RFC1918 addresses count as public. `--insecure` is ignored (`web_server_boundary.py:137-150`).
  - If no auth provider is registered, startup refuses and exits with EX_CONFIG.
  - Gated mode uses cookies `hermes_session_at`, `hermes_session_rt`, `hermes_session_provider`, `hermes_session_pkce` and `hermes_sso_attempt` (`dashboard_auth/cookies.py:36-42`).
  - A 401 returns the body `{error:"unauthenticated"|"session_expired", login_url}`; the SPA then navigates to it (`api.ts:180-225`).
- **Host header check:** against DNS rebinding. Accepted: the bound host, the loopback aliases when bound to loopback, the declared public host, or anything when bound to `0.0.0.0`. Otherwise `400 {"detail":"Invalid Host header…"}` (`web_server.py:410-430`, `boundary.py:108-134`).
- **WebSocket auth:**
  - Loopback: `?token=<session token>`.
  - Gated: `?ticket=` from `POST /api/auth/ws-ticket` → `{ticket, ttl_seconds:30}`, single use (`routes.py:686-705`, `ws_tickets.py:21`).
  - A ticket can also be sent as the subprotocol `hermes-gateway-ticket.<t>`. The batch form is `POST /api/webapp/socket-ticket` with `{"sockets":[…]}` (`webapp.py:330-360`).
- **Gated-mode auth routes:**
  - `GET /login`
  - `GET /api/auth/providers`
  - `GET /auth/login`, `GET /auth/callback`
  - `POST /auth/password-login` with body `{provider, username, password, next}` → `{ok, next}`; errors 401, 404, 429 (rate limited), 503 (`routes.py:561-615`)
  - `POST /auth/logout` (302 to `/login`)
  - `GET /api/auth/me` → `{user_id,email,display_name,org_id,provider,expires_at}`; in loopback mode returns `provider:"loopback"`
  - `/auth/native/{authorize,token,refresh}` (Desktop app; out of scope)
- **`index.html` bootstrap globals** (`web_server_dashboard.py:236-252`): `__HERMES_SESSION_TOKEN__` (withheld for dashboard and Webapp surfaces), `__HERMES_DASHBOARD_EMBEDDED_CHAT__`, `__HERMES_BASE_PATH__` (from `X-Forwarded-Prefix`; asset URLs rewritten), `__HERMES_AUTH_REQUIRED__`, `__HERMES_INITIAL_PROFILE__`, `__HERMES_UI_SURFACE__`, `__HERMES_DASHBOARD_PROFILE__`. Active-theme CSS is also injected.
- **Profile scoping:** the SPA appends `?profile=<name>` to the families listed in `web/src/lib/api-request-scope.ts:7-62`. Destructive routes return 400 when the profile is not named on a host with more than one profile.

### 2c. Config keys (`hermes_cli/config_defaults.py:982-1052`)

**`dashboard.*`:**

| Key | Default |
|---|---|
| `theme` | `"default"` |
| `turn_isolation` | `false` |
| `compute_host_heartbeat_secs` | 15 |
| `compute_host_respawn_max` | 3 |
| `show_token_analytics` | `false` (hides the Analytics nav item, `App.tsx:414-427`) |
| `trusted_proxies` | `[]` |
| `ws_ping_interval` / `ws_ping_timeout` | 20.0 / 20.0 (non-loopback binds only) |
| `ws_orphan_reap_grace_s` | 20.0 |
| `ws_orphan_activity_stale_s` | 600.0 |
| `startup_orphan_sweep` | `true` |
| `oauth.{client_id,portal_url}` | `""` |
| `basic_auth.{username,password_hash ("scrypt$…"),password,secret}` | `""` |
| `basic_auth.session_ttl_seconds` | 0 (means 12 h) |
| `session_token_auth.enabled` | `true` |
| `drain_auth` | `{scope:"drain", min_secret_chars:43}` |
| `public_url` | `""` |

**Other keys:**
- `webapp`: `{enabled:false, host:"127.0.0.1", port:9120, public_url:""}` (line 982).
- `dashboard.sessions` (value `gateway` is the default per a comment) is referenced at `web_server_app.py:95,182` but is not in the defaults dict. **UNVERIFIED** where its default comes from.

### 2d. Environment variables

- `HERMES_DASHBOARD_SESSION_TOKEN`, `HERMES_DASHBOARD_PUBLIC_URL`
- `HERMES_DASHBOARD_BASIC_AUTH_{USERNAME,PASSWORD,PASSWORD_HASH,SECRET,TTL_SECONDS}`
- `HERMES_DASHBOARD_OAUTH_CLIENT_ID`, `HERMES_DASHBOARD_PORTAL_URL`
- `HERMES_DASHBOARD_OIDC_{ISSUER,CLIENT_ID,SCOPES,CLIENT_SECRET}`
- `HERMES_DASHBOARD_DRAIN_SECRET`
- `HERMES_SERVE_HEADLESS`, `HERMES_DESKTOP`
- `HERMES_TUI_WS_ORPHAN_REAP_GRACE_S`; `HERMES_TUI_RESUME` and the sidecar URL are passed to the PTY child

Sources: `gateway_migrate_backends_plan.py:32-36`, `config_defaults.py:1019-1042`.

## 3. Page-by-page table

Nav order is `App.tsx:139-221`; `/` redirects to `/sessions`.

**How to read the table:**
- **Scope** assumes the port includes the core agent, sessions, config, cron, skills, profiles, and the Telegram, Discord and webhook gateway. It excludes the desktop app, kanban, browser automation, media generation, RL, ACP, OAuth and credential pools, and the other messaging platforms.
- "MCP in scope?" and similar calls are product questions; see section 6.
- **API calls:** every page also gets `GET /api/status` (sidebar status strip), `GET /api/dashboard/themes` and `GET /api/dashboard/plugins` from the app shell.

| Page (route) | Features | API calls (method path) | Scope |
|---|---|---|---|
| **Chat** `/chat` (kept mounted across tab switches; mounts on first visit) | xterm with WebGL, Unicode 11, links, auto-fit. Embeds the full TUI: resume via `?resume=`, fresh chat, workspace (cwd) picker, image paste/drop upload, copy-last, reconnect/keep-alive reattach, mobile input. The side panel shows live badge, session title, model badge, model picker, reasoning-effort picker and a recent-sessions list. | WS `/api/pty?token|ticket,channel,resume,profile,fresh,cwd,attach`; WS `/api/ws` (JSON-RPC: `session.create`, `model.options`, `config.set`; events `gateway.ready`, `session.info`, `error`); WS `/api/events?channel=` (`session.info`, `dashboard.new_session_requested`); WS `/api/pub` (PTY child publishes); `GET /api/sessions/{id}`; `GET /api/sessions?order=recent`; `GET /api/chat/workspaces?scan=1`; `GET /api/model/info`; `GET /api/model/options?include_unconfigured=1`; `POST /api/model/set`; `GET/PUT /api/config` (sparse patch `{agent:{reasoning_effort}}`); `POST /api/chat/image-upload` | **In**, but needs a redesign. The PTY + Node TUI approach is not portable to a Svelte/HTMX native chat. |
| **Sessions** `/sessions` | Paged list (Chats / Automation / All filters; source filter; `PAGE_SIZE`), full-text search, detail view with messages rendered as Markdown with tool calls and structured reasoning, rename, delete, bulk delete, delete-empty, prune older than N days, export JSON, import JSON, store stats, "Resume in Chat", platforms card | `GET /api/sessions?limit&offset&order&source&sources&exclude_sources&profile` (ETag / If-None-Match → 304); `GET /api/sessions/search?q`; `GET /api/sessions/{id}/messages?limit=500&order=latest`; `GET /api/sessions/stats`; `GET /api/sessions/empty/count`; `DELETE /api/sessions/empty`; `POST /api/sessions/bulk-delete {ids,profile}`; `GET /api/sessions/{id}/mutation-snapshot` followed by `PATCH /api/sessions/{id} {title,expected_generation,…}`, `DELETE /api/sessions/{id}?<identity>` or `POST /api/sessions/import {sessions}`; `GET /api/sessions/{id}/export`; `POST /api/sessions/prune {older_than_days,source,profile}` | **In** |
| **Files** `/files` | Browse a managed root, read, upload (multipart stream), mkdir, delete (recursive) | `GET /api/files?path`; `GET /api/files/read?path`; `POST /api/files/upload-stream` (form fields `path`, `overwrite`, `file`); `POST /api/files/mkdir {path}`; `DELETE /api/files {path,recursive}` | Optional |
| **Analytics** `/analytics` (nav hidden unless `show_token_analytics`) | Period picker, total tokens / sessions / API calls, daily chart (Observable Plot), daily table, per-model table, top skills | `GET /api/analytics/usage?days`; `GET /api/config` | In (low priority) |
| **Models** `/models` | Main model assignment, auxiliary per-task models (including approval and compression), MoA presets, per-model usage analytics, model reload confirm | `GET /api/model/options`; `POST /api/model/set {scope:"main"|"auxiliary",provider,model,base_url?,task?,confirm_expensive_model?}`; `GET /api/model/auxiliary`; `GET/PUT /api/model/moa`; `GET /api/analytics/models?days`; `GET /api/config` | In (MoA and local models: questionable) |
| **Logs** `/logs` | Choose file, level, component and line count; auto-refresh; line classification | `GET /api/logs?file=agent&lines=100&level&component&search` → `{file,lines[]}`; max 500 lines, or 2000 scanned when `search` is given (`status.py:1055-1094`) | **In** |
| **Cron** `/cron` | Job list across all profiles, create/edit (schedule builder: interval, daily, weekly, monthly, once, custom cron expression), prompt or script-only, skills, toolsets, model, workdir, deliver-to, pause/resume/trigger/delete, overdue and stale-ticker banners, automation blueprints | `GET /api/cron/jobs?profile=all`; `POST /api/cron/jobs?profile`; `PUT /api/cron/jobs/{id}?profile {updates}`; `POST …/{id}/pause`, `…/resume`, `…/trigger`; `DELETE /api/cron/jobs/{id}`; `GET /api/cron/delivery-targets`; `GET /api/cron/blueprints`; `POST /api/cron/blueprints/instantiate`; plus `GET /api/skills`, `GET /api/tools/toolsets`, `GET /api/model/options` | **In** (`/api/cron/fire` is a Nous NAS JWT webhook: out) |
| **Skills** `/skills` | List, search, categories, enable/disable, create, edit SKILL.md (editor dialog), toolsets enable/disable with a provider config drawer (env vars, post-setup action), per-profile selector; hub search, preview, security scan, install, update all | `GET /api/skills`; `PUT /api/skills/toggle`; `GET/PUT /api/skills/content`; `POST /api/skills`; `GET /api/tools/toolsets`; `PUT /api/tools/toolsets/{n}`; `GET …/{n}/config`; `PUT …/{n}/provider`, `…/env`; `POST …/{n}/post-setup`; `GET /api/skills/hub/{search,sources,preview,scan,updates,official}`; `POST /api/skills/hub/{install,uninstall,update}`; `GET /api/actions/{name}/status` | Local skills: **In**. Hub: product question. |
| **Plugins** `/plugins` | Dashboard extension registry (rescan), agent plugins (install from git or curated catalog, enable/disable, update, update-all, auto-update, remove, sidebar visibility), memory provider setup and config, context engine | `/api/dashboard/plugins{,/rescan,/hub,/catalog,/auto-update}`; `/api/dashboard/agent-plugins/*`; `PUT /api/dashboard/plugin-providers`; `/api/memory/providers/{n}/{config,setup}`; `PUT /api/memory/provider` | Mostly **Out** (plugin system; kanban and achievements ship as dashboard plugins) |
| **MCP** `/mcp` | List, add (http/stdio; auth none/header/oauth), test, OAuth flow, enable/disable, remove | `GET/POST/PUT /api/mcp/servers`; `DELETE /api/mcp/servers/{n}`; `POST …/{n}/test`; `POST …/{n}/auth`; `GET /api/mcp/oauth/flows/{id}`; `PUT …/{n}/enabled` | Product question (MCP OAuth: out) |
| **Channels** `/channels` | Every messaging platform: enable, set env, test, restart gateway; Telegram onboarding (deep link / QR); WhatsApp onboarding; catalog install; relay links; signature polling | `GET /api/messaging/platforms`; `…/signature`; `PUT /api/messaging/platforms/{id} {enabled,env,clear_env}`; `POST …/{id}/test`; `/api/messaging/telegram/onboarding/*`; `/api/messaging/whatsapp/onboarding/*` (out); `/api/messaging/catalog/{n}/install` (out); `/api/messaging/relay*` (out); `POST /api/gateway/restart` | **Partial:** only Telegram, Discord and webhook rows are in |
| **Webhooks** `/webhooks` | Enable the webhook platform, CRUD subscriptions (events, prompt, skills, deliver, signature generic/github/gitlab/linear), enable toggle | `GET /api/webhooks` → `{enabled,base_url,subscriptions[]}`; `POST /api/webhooks/enable`; `POST /api/webhooks`; `DELETE /api/webhooks/{n}`; `PUT /api/webhooks/{n}/enabled` | **In** |
| **Pairing** `/pairing` | Pending and approved DM users; approve, revoke, clear pending | `GET /api/pairing` → `{pending[],approved[]}`; `POST /api/pairing/{approve {platform,request_id}, revoke {platform,user_id}, clear-pending}` | **In** |
| **Profiles** `/profiles`, `/profiles/new` (builder) | List, create (clone options, model, MCP, skills), rename, delete, set active, edit SOUL.md, description (including LLM auto-describe), per-profile model, copy CLI setup command | `GET/POST /api/profiles`; `GET/POST /api/profiles/active`; `PATCH/DELETE /api/profiles/{n}`; `GET/PUT …/{n}/soul`; `PUT …/{n}/description`; `POST …/{n}/describe-auto`; `PUT …/{n}/model`; `GET …/{n}/setup-command` | **In** |
| **Config** `/config` | Form generated from the schema (categories, search, reset section to defaults, JSON export/import), raw YAML editor | `GET /api/config`, `/api/config/schema` → `{fields,category_order}`, `/api/config/defaults`, `/api/config/raw` → `{yaml,path}`; `PUT /api/config {config}`; `PUT /api/config/raw {yaml_text}` | **In** |
| **Keys** `/env` | `.env` keys by category with redacted values, set, clear, reveal, custom keys; OAuth provider logins card | `GET /api/env` → `{KEY:{is_set,redacted_value,description,url,category,is_password,tools,advanced,channel_managed?,custom?}}`; `PUT /api/env {key,value}`; `DELETE /api/env {key}`; `POST /api/env/reveal {key}`; `/api/providers/oauth*` (out) | Keys: **In**. OAuth card: **Out** |
| **System** `/system` | Gateway start/stop/restart, update check and run, system stats, memory provider status, reset memory (MEMORY.md / USER.md), credential pool, checkpoints prune, shell hooks CRUD, curator pause/run, Nous portal status, doctor, security audit, backup/download/import, debug share, prompt size, dump, config migrate, multiplex/backend migration, Hermes console modal | `POST /api/gateway/{start,stop,restart}`; `GET /api/hermes/update/check`; `POST /api/hermes/update`; `GET /api/system/stats`; `GET /api/memory`; `POST /api/memory/reset {target:all|memory|user}`; `/api/credentials/pool*` (out); `/api/ops/checkpoints{,/prune}`; `/api/ops/hooks`; `/api/curator{,/paused,/run}`; `/api/portal` (out); `POST /api/ops/{doctor,security-audit,backup,import,import-upload,debug-share,prompt-size,dump,config-migrate}`; `GET /api/ops/backup/download`; `GET /api/actions/{name}/status?lines`; `/api/gateway/migrate*` (out); WS `/api/console` | **Partial** |
| **Docs** `/docs` | iframe of `https://hermes-agent.nousresearch.com/docs/` | none | Trivial |

**App-shell features** (`App.tsx`):
- Profile switcher (`GET /api/profiles`, `/api/profiles/active`).
- Theme and font switcher (`GET /api/dashboard/themes`, `PUT /api/dashboard/theme`, `GET/PUT /api/dashboard/font`). There are about 6 built-in themes (`web_server_dashboard.py:323+`) plus user themes.
- 20 locales (`web/src/i18n/*.ts`).
- Banners: memory/disk pressure from `/api/status`, deprecation, "dashboard moving", multiplex.
- Shared-metrics consent (`GET/PUT /api/shared-metrics/consent`; out).
- Plugin tabs and slots.

**`GET /api/status` response shape** (`web/src/lib/api-status.ts`): `active_sessions`, `auth_required`, `auth_providers`, `auth_flows`, `can_update_hermes`, `config_path`, `config_version`, `latest_config_version`, `env_path`, `gateway_{running,pid,state,exit_reason,updated_at,health_url,platforms{name:{state,error_code,error_message,updated_at}},heartbeat_stale_s,shared_with}`, `hermes_home`, `profiles`, `memory{pressure,…}`, `disk{pressure,…}`, `version`, `release_date`.

**Backend routers with no dashboard page, all out of scope for the dashboard:**
- `audio.py` (voice/TTS/STT, including WebSockets)
- `cloud.py`
- `git.py`, `linear.py`
- `display.py` (WS `/api/display/ws`, browser sandbox)
- `desktop_plugins.py`
- `local_models.py` (local llama runtime)
- `webapp*.py` (host terminal, relay proxy)
- `peer.py`, `pool_claim.py`, `transfer.py`
- `delegation.py`, `backend_migration.py`, `gateway_connections*.py`
- `/api/fs/*` (Desktop file API, `files.py:1251-1856`)
- `ui_preferences.py`

## 4. Wire and on-disk formats

**`/api/pty`** (`chat_ws.py:493-662`, `web_server_chat.py:44`):
- Client sends raw keystroke bytes as text or binary frames.
- Resize is the in-band escape `\x1b[RESIZE:<cols>;<rows>]`; it is consumed and never reaches the PTY.
- Server sends raw PTY output. On an implicit resume it may first send the text frame `{"type":"resume","id":…}`.
- Close codes: 4401 (auth), 4403 (forbidden), 4400 (bad channel or profile), 4410 (child exited), 1011 (unavailable).
- Channel id must match `^[A-Za-z0-9._-]{1,128}$`.
- Keep-alive PTYs have a 30-minute TTL and replay a ring buffer on reattach.

**`/api/ws`:** newline-delimited JSON-RPC, the same protocol the Ink TUI speaks over stdio (`gatewayClient.ts:1-14`). Handled by `tui_gateway/ws.py:handle_ws`; methods are registered with `@method("…")` across `tui_gateway/methods_*.py`. The dashboard itself uses only `session.create`, `model.options` and `config.set`.

**`/api/events`** (subscribe) and **`/api/pub`** (publish): a per-channel fan-out of TUI dispatcher emits (`chat_ws.py:762-794`).

**`/api/console`** (`chat_ws.py:242-385`):

| Direction | Frames |
|---|---|
| Client → server | `{type:"ping"|"cancel"|"confirm",command?}`, `{type:"input"|"command",line}` |
| Server → client | `ready`, `output`, `error`, `confirm_required`, `complete{status}`, `clear`, `pong` |

Commands time out after 60 s; the prompt is `hermes> `.

**Background actions:** `POST /api/ops/*` returns `{name,ok,pid,error?,archive?}`. Clients poll `GET /api/actions/{name}/status?lines=N` → `{name,running,exit_code,pid,lines[]}`.

**Conditional GET:** session lists return an ETag; the client sends `If-None-Match` and gets 304 (`web/src/lib/api-conditional.ts`, `sessions.py:_conditional_list_response`).

**Files the endpoints touch:**
- `<HERMES_HOME>/config.yaml` and `.env`
- `<HERMES_HOME>/memories/{MEMORY.md,USER.md}` (`ops.py:516-576`)
- `<HERMES_HOME>/logs/<LOG_FILES[file]>`
- `state.db` (sessions)
- `SOUL.md` per profile
- Built SPA at `hermes_cli/web_dist/`

The full TypeScript wire types for every page are in `web/src/lib/api.ts:1437-2481` and its sibling files (`api-messaging.ts`, `api-webhooks.ts`, `api-status.ts`, `api-files.ts`, `api-plugins.ts`, `api-profiles.ts`).

## 5. Tests

Backend tests are in `tests/hermes_cli/`, with a few in `tests/gateway/`. **The contract/internal split below is by file name only; I did not read the test bodies (UNVERIFIED).**

**Contract** (observable HTTP, WebSocket or CLI behaviour; worth re-expressing in Rust):
- Auth:
  - `test_dashboard_auth_gate.py`, `_middleware`, `_session_token_header`, `_session_token_gate`
  - `_ws_auth`, `test_dashboard_auth_ws_tickets.py`
  - `_password_login`, `_cookies`, `_401_reauth`, `_next_path_safety`
  - `_status_endpoint`, `_public_host`, `_prefix`, `_body_limit`, `_prompt`
- Launch and token:
  - `test_web_server_host_header.py`, `test_dashboard_launch_link.py`, `test_webapp_launch.py`
  - `test_dashboard_session_token_file.py`, `test_dashboard_token_auth.py`, `test_dashboard_initial_profile_bootstrap.py`
- CLI: `test_dashboard_lifecycle_flags.py`, `test_dashboard_password_command.py`, `test_dashboard_password_env_names.py`, `test_dashboard_serve_deprecation_notice.py`
- Feature endpoints:
  - `test_dashboard_param_clamps.py`, `test_dashboard_admin_endpoints.py`, `test_web_routers_destructive_profile_scope.py`, `test_web_routers_status_health.py`
  - `test_web_server_session_search.py`, `…_session_search_titles.py`, `…_sessions_compression.py`
  - `test_web_server_cron_{repeat,pause_finished,profiles}.py`
  - `test_web_server_skill_editor.py`, `…_skills_profiles.py`, `test_web_server_files.py`
  - `test_web_server_console_ws.py`, `test_web_server_cors_preflight.py`, `test_web_server_user_themes.py`, `test_web_server_chat_workspaces.py`
  - `test_dashboard_webhook_signature.py`, `test_web_server_messaging_profiles.py`, `test_web_server_pty_reconnect.py`
- Mixed: `test_web_server.py` (both kinds; endpoint classes at `:273-1465`, e.g. reveal-env, unauthenticated-blocked, import-sessions).

**Internal** (process management, Desktop, Python runtime details):
- Process lifecycle: `test_dashboard_procs_kill_grace.py`, `test_update_stale_dashboard*.py`, `test_update_system_dashboard_unit.py`
- Self-retirement: `test_web_server_{idle_exit,idle_proof,generation_exit,skew_exit,owner_exit}.py`
- Event loop and threading: `…_sessiondb_eventloop.py`, `…_executor_isolation.py`, `…_config_offloop.py`, `…_config_schema_offloop.py`, `test_cron_dashboard_off_loop.py`
- Session relay to the gateway: `…_session_relay.py`, `…_session_owner_forward.py`
- PTY internals: `…_pty_idle_backoff.py`, `…_pty_import.py`, `web_routers/test_chat_ws_*`
- Desktop and boot: `…_boot_handshake.py`, `…_launch_env_freeze.py`, `test_ssh_session_token_parser.py`, `test_dashboard_tui_backcompat.py`
- Auto-archive: `…_auto_archive_*`
- Gateway coexistence: `test_dashboard_{unified_launch,port_held_by_gateway,port_free_parity,beside_gateway_after_migration,system_gateway_elevation,status_beside_gateway,status_probe_scope,stop_spare_caller}.py`
- Plugins: `test_dashboard_plugin_*`, `test_dashboard_plugins_update_all.py`
- Voice, media, SSH: `test_web_server_{tts_lease,stt_lease,speak_stream,ssh_media_stream,media_*}.py`
- Gateway mount: `tests/gateway/test_dashboard_*`, `test_gateway_dashboard_auth_exit.py`

**Frontend:** `web/src/**/*.test.ts(x)` are vitest tests of React internals. A Svelte or HTMX rewrite cannot reuse them. A few encode contracts worth porting as fixtures: `lib/api-conditional.test.ts` (ETag/304), `lib/session-mutations.test.ts`, `lib/schedule.test.ts` (cron expression builder), `lib/log-classify.test.ts`, `lib/reasoning-markup.test.ts`.

## 6. External dependencies and protocols

- **Python backend:** FastAPI, uvicorn, Starlette StaticFiles, a POSIX PTY bridge (`hermes_cli/web_server_chat.py`, `pty_session.py`), Node.js for the Ink TUI child process, `psutil` (system stats).
- **Frontend:** listed in the summary; it also uses `@observablehq/plot`, `qrcode`, `gsap`, `motion` and `three` / `@react-three/fiber`.
- **External services:**
  - Nous Portal OAuth (out)
  - paste service for debug share (e.g. paste.rs, `api.ts` `DebugShareResponse`)
  - skills hub sources (GitHub API, hermes-index)
  - docs-site iframe
- **Protocols:** JSON-RPC over WebSocket (the TUI gateway dialect), raw PTY stream, RFC 8252 native PKCE (out), scrypt password hashes (`basic_auth.password_hash` = `scrypt$…`).

## 7. Questions for the product owner

1. **Which UI to clone:** upstream deprecated `hermes dashboard` in favour of the gateway Webapp (`hermes webapp`, port 9120, not in the checkout). Should hermes-rs reproduce the dashboard's page set, the Webapp's, or a reduced admin UI?
2. **Chat design:** replace the PTY-embedded TUI with a native chat view over JSON-RPC or SSE? (The Rust binary cannot host a Node Ink TUI without shipping Node.) If native, which features count as must-have: streaming, tool-call cards, approvals inline, attachments, resume, workspace (cwd) picker?
3. **Port and auth:** keep default port 9119, the one-use launch-link token flow (ticket in the URL fragment, token in `sessionStorage`) and the `X-Hermes-Session-Token` header? For non-loopback binds, keep the username/password gate only (no OAuth or OIDC)?
4. **Memory editing:** add a MEMORY.md / USER.md editor? Upstream only shows sizes and offers a reset.
5. **Scope of MCP, skills hub, plugin catalog, MoA, auxiliary models, Files page, Analytics:** in or out?
6. **Multi-profile:** keep the profile switcher and `?profile=` scoping on every management route, or serve one profile per process?
7. **System page:** which operations survive (doctor, backup/import, update, hooks, checkpoints, curator, console)?
8. **Compatibility:** stay wire-compatible with upstream's `/api/*` (so the upstream SPA could be pointed at hermes-rs), or design a new API for the rewrite?

### Critical files for implementation
- `/tmp/hermes-upstream/web/src/lib/api.ts`: every REST call, method, path and wire type the UI uses.
- `/tmp/hermes-upstream/hermes_cli/web_server.py`: app assembly, token and Host middleware, router list, `start_server`.
- `/tmp/hermes-upstream/hermes_cli/web_routers/chat_ws.py` and `web_server_chat.py`: the `/api/pty`, `/api/ws`, `/api/events` and `/api/console` protocols.
- `/tmp/hermes-upstream/hermes_cli/web_routers/webapp.py`, `dashboard_auth/routes.py`, `web_server_boundary.py`: launch link, tickets, login, loopback rules.
- `/tmp/hermes-upstream/web/src/App.tsx`: page and route inventory, app-shell features.