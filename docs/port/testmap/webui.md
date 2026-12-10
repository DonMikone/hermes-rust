# Testmap: webui

Upstream @ b071c23b, `web/src/**/*.test.ts(x)` (vitest over React; `inv-InvWebDashboard.md` §5). The
React component tests cannot be reused by the Svelte rewrite; only the contracts the inventory names
are re-expressed. Backend (`tests/hermes_cli/test_dashboard_*`, `test_web_server_*`) is mapped in the
hermes-api testmap. No browser tests.

| Upstream test file | Web UI test | Notes |
|---|---|---|
| `lib/api-conditional.test.ts` | `webui/tests/api.test.ts` › conditional GET | ETag → `If-None-Match` → 304 serves cache. |
| `lib/session-mutations.test.ts` | `webui/tests/api.test.ts` › session mutations | snapshot → PATCH body / DELETE query identity, import anchor; upstream retry-key dedupe not ported (one request per user action). |
| `lib/api-error.test.ts` | `webui/tests/api.test.ts` › error mapping | detail/message/error/validation-list extraction, HTML body, status-0 network failure; status copy localized (en/de). |
| `lib/api.test.ts`, `lib/api-reload-loop.test.ts`, `lib/dashboard-auth-reload.test.ts` | `webui/tests/api.test.ts` › request building, 401 handling | token header, same-origin guard, profile scoping, gated envelope vs loopback stale token. Upstream reloads the page once on a stale token; the UI instead shows the relaunch screen (no reload loop possible). |
| `lib/launch-session.test.ts`, `lib/profile-bootstrap.test.ts` | `webui/tests/auth.test.ts` | base path, sessionStorage slot, launch-ticket exchange, boot states (ready/login/relaunch). |
| `lib/gatewayClient.test.ts`, `lib/shared-gateway.test.ts` | `webui/tests/gateway-client.test.ts` | JSON-RPC framing, newline-coalesced frames, ticket subprotocol, close/timeout, unknown server requests. Shared-socket pooling not ported (one socket per Chat page). |
| `lib/log-classify.test.ts` | `webui/tests/format.test.ts` › classifyLogLine | |
| `components/StructuredReasoning.test.tsx`, `lib/reasoning-markup.test.ts` | not translated | Reasoning is shown as plain text in a disclosure; no `<thinking>/<action>` markup parsing. |
| `lib/schedule.test.ts`, `lib/cron-job.test.ts`, `lib/cron-trigger-controller.test.ts` | not translated | No schedule builder: the schedule is a free-text field validated by the backend (`every 30m`, cron, ISO). |
| `lib/session-import.test.ts` | `webui/tests/api.test.ts` › import | File-shape normalisation lives in the Sessions page (single export, list or `{sessions}`). |
| `lib/aux-tasks.test.ts`, `lib/model-picker-*.test.ts`, `lib/reasoning-effort.test.ts` | not translated | Models page renders the backend's aux task list as-is; no client-side picker filtering. |
| `lib/env-state.test.ts`, `lib/mcp-server-create.test.ts`, `lib/mcp-dashboard-oauth.test.ts` | not translated | Thin form code; request shapes covered by `api.test.ts` conventions and the ROUTES.md contract. |
| `lib/chat-*.test.ts`, `lib/chatImagePaste.test.ts`, `lib/pty-*.test.ts`, `lib/terminal-*.test.ts`, `lib/xterm-*.test.ts`, `lib/keyboard-inset.test.ts`, `lib/events-reconnect.test.ts`, `pages/ChatPage*.test.tsx`, `components/Chat*.test.tsx` | `webui/tests/chat.test.ts` (native chat reducer) | Upstream chat is an xterm PTY; the native chat replaces it, so its tests are replaced by reducer tests over canonical events. |
| `lib/plugin-update.test.ts`, `lib/skill-hub-installed.test.ts`, `pages/PluginsPage.test.ts`, `plugins/*.test.ts(x)`, `pages/SkillsPage.learn.test.tsx`, `lib/learn-handoff.test.ts` | not translated | Plugins, skills hub and learn handoff are out of scope. |
| `pages/ChannelsPage.{catalog,relay,whatsapp}.test.tsx` | not translated | Catalog, relay and WhatsApp are out of scope. |
| `pages/ChannelsPage.live.test.tsx`, `pages/WebhooksPage.signature.test.tsx`, `pages/SessionsPage.test.tsx`, `pages/ProfilesPage.*.test.tsx`, `pages/profile-id-owner.test.tsx`, `pages/SystemPage.backend-migration.test.tsx` | not translated | Component rendering tests; no component tests without a browser (assignment). Wire shapes are pinned in ROUTES.md. |
| `components/{AuthWidget,BackendMigrationCard,DashboardDeprecatedBanner,DashboardMovingModal,MemoryPressureBanner,OAuthLoginModal}.test.tsx`, `contexts/*.test.tsx` | not translated | React components/contexts; deprecation/moving banners, OAuth and backend migration are out. |
| `lib/{chunk-load-recovery,clipboard,load-error-copy,resolve-page-title,session-refresh,vite-dev-launch,vite-dev-proxy}.test.ts`, `postcss-build.test.ts`, `themes/presets.test.ts` | not translated | React/Vite/Tailwind/theme internals. |

## Web-UI-own tests
- `webui/tests/format.test.ts`: number/token/byte/cost/duration/relative-time formatters (en/de), config dot-path get/set/parse, i18n language detection/interpolation/reactive switch/key guard, hash routing, toast expiry.
- `webui/tests/chat.test.ts`: snapshot folding (tool rows into assistant turns), delta segments, reasoning, tool lifecycle copy-on-write, `message.complete` final text, interim commentary, approval/clarify open/settle/cancel, foreign-session filter, replay gap.
