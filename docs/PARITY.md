# Parity matrix

This matrix tracks which upstream Hermes Agent features hermes-rs covers, where
the upstream code lives, and which crate owns the port.

Upstream paths are relative to `NousResearch/hermes-agent` at
`b071c23b08aaf0a03b78b010df03ebee072cc793` and were checked against that
checkout. The rows from the Go port (`umi008/hermes-agent-go` @ `2b8d070e`,
`docs/PARITY.md`) are all kept; Go rows with status done/partial/later are
in scope here with full upstream behaviour and the Go restrictions lifted.
Statuses are final for v0.1.0 (from `docs/port/TESTMAP.md` and the Wave 2–4 reviews).

Status values:

- `partial`: in scope, partly implemented.
- `done`: in scope and implemented.
- `skipped: <reason>`: an upstream feature inside an in-scope row that is deliberately not ported.
- `out`: out of scope (see [Out of scope](#out-of-scope)).

Behaviour and formats follow upstream @ pin, never the Go port. Where upstream
is a clear bug, the row becomes `skipped: upstream bug <path:line>`.

## Core

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Hermes home resolution (`HERMES_HOME`, `LOCALAPPDATA` on Windows, `HERMES_DATA_DIR_SUFFIX`) | done | `hermes_constants.py` | `crates/hermes-core` | Go: done. Add root rules, managed install, permissions, scratch dir. |
| Profiles (`profiles/<name>`, `active_profile`, name regex) | done | `hermes_cli/profiles.py`, `hermes_constants.py` | `crates/hermes-core` | Go: done. Add tombstones, identity markers, supervisor gate, sudo resolution, recovery commands, `-p` argv scan. |
| `ensure_hermes_home` side effects (dirs, SOUL.md seed, `backups/config/*.good`, `.env` sanitize) | done | `hermes_cli/config.py`, `hermes_cli/config_home.py`, `hermes_cli/default_soul.py` | `crates/hermes-core` | New vs Go. |
| `config.yaml` load and deep-merge, unknown keys preserved | done | `hermes_cli/config.py`, `hermes_cli/config_defaults.py` | `crates/hermes-core` | Go: done. Add env-ref expansion, `utf-8-sig`, corrupt backup, `HERMES_IGNORE_USER_CONFIG`. |
| YAML 1.1 scalar resolution and duplicate-key error | done | `hermes_yaml.py` | `crates/hermes-core` | New vs Go (path moved from `hermes_cli/`). |
| Comment-preserving atomic config save with write guards, 0600, stripped defaults, `${VAR}` templates kept | done | `hermes_cli/config.py` | `crates/hermes-core` | Go never wrote `config.yaml`. |
| `config get/set/unset/show` incl. `UPPER_SNAKE` → `.env` routing and scalar coercion | done | `hermes_cli/config.py`, `hermes_cli/subcommands/config.py` | `crates/hermes-core`, `crates/hermes-cli` | New vs Go. |
| Config migrations | out | `hermes_cli/config_migrations.py` | — | Older `_config_version` → warning; `doctor --fix` points to upstream `hermes`. |
| `.env` secrets | done | `agent/secret_scope.py`, `hermes_cli/dotenv_parser.py` | `crates/hermes-core` | Go: done. Full python-dotenv grammar (multiline quotes, `${VAR:-default}`, UTF-16 BOM, NUL strip, latin-1 fallback). |
| i18n (all `locales/*.yaml` and `*.tui.yaml` embedded) | done | `agent/i18n.py`, `locales/` | `crates/hermes-core` | New vs Go. |
| Atomic writes and `flock` compatible with Python `fcntl.flock` | done | `hermes_cli/config.py`, `gateway/pairing.py` | `crates/hermes-core` | New vs Go. |
| Logging (`logs/`) | done | `hermes_logging.py` | `crates/hermes-core` | |
| Rust-own settings under `hermes_rs:` | done | — | `crates/hermes-core` | Rust-only root; Python warns "not a recognized config key". |
| Python-owner refusal (exit 3) | done | `gateway/status.py` | `crates/hermes-core`, `crates/hermes-gateway` | Rust-only behaviour around upstream `gateway.pid`. |
| Pause / ESTOP (`hermes pause\|resume`, `/pause`) | done | `agent/estop.py`, `hermes_cli/subcommands/pause.py`, `gateway/run_inbound.py`, `cron/scheduler_tick.py` | `crates/hermes-core` (`estop`), `crates/hermes-gateway`, `crates/hermes-cron`, `crates/hermes-cli` | `<home>/ESTOP` sentinel (+ profile root), fail safe on corrupt file. Held: every new owner turn (API, TUI, messaging) answers with the pause notice without a model call; messaging pre-gate lets in-flight turns and open prompts through; cron tick dispatches nothing. CLI command is `hermes-rs pause\|resume`. skipped: kanban dispatch (kanban not ported). |

## LLM

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Provider resolution (`model`, `providers`, `custom_providers`, `fallback_providers`) | done | `plugins/model-providers/`, `agent/agent_init.py`, `agent/agent_init_fallback.py` | `crates/hermes-llm` | Go: done without credential pools, `min_switch_reset_seconds`, provider `reset_at`. Add all of these except pools. Pool/OAuth/Bedrock/Vertex/Azure rungs return the upstream error. |
| All registry profiles and aliases compiled in, api_mode detection | done | `plugins/model-providers/` | `crates/hermes-llm` | Local profile plugins out; custom providers via `providers:`. |
| OpenAI chat completions client, streaming | done | `agent/transports/chat_completions.py` | `crates/hermes-llm` | Go: done. |
| Anthropic Messages client, streaming, thinking, betas | done | `agent/transports/anthropic.py`, `agent/anthropic_adapter.py`, `agent/anthropic_thinking_policy.py` | `crates/hermes-llm` | Go: done. |
| Anthropic prompt caching (4 breakpoints, `auto` TTL) | done | `agent/prompt_caching.py` | `crates/hermes-llm` | Go: done. |
| Prompt-cache keep-alive warmer | done | `agent/prompt_cache_lifecycle/`, `agent/prompt_cache_clock.py` | `crates/hermes-llm` | New vs Go; upstream defaults. |
| OpenAI Responses wire (`codex_responses`), API key only | done | `agent/transports/codex.py`, `agent/codex_responses_adapter.py` | `crates/hermes-llm` | Go: out. Codex OAuth and app-server out. |
| Bedrock, Vertex, Gemini native transports | out | `agent/transports/bedrock.py`, `agent/bedrock_adapter.py` | — | Not in Go scope; plan keeps them out. |
| Credential pool, OAuth providers | out | `agent/credential_pool.py`, `hermes_cli/auth.py` | — | See Out of scope. |
| Error classifier (all `FailoverReason`) | done | `agent/error_classifier.py` | `crates/hermes-llm` | |
| Fallback with cooldown, `reset_at`, `min_switch_reset_seconds` | done | `agent/fallback_cooldown.py`, `agent/fallback_notice.py`, `agent/chat_completion_helpers.py` | `crates/hermes-llm` | Go lacked `reset_at` and `min_switch_reset_seconds`. |
| Auxiliary side-LLM routing | done | `agent/auxiliary_client.py`, `agent/auxiliary_task_config.py` | `crates/hermes-llm` | Go: partial (compression only). Add auto discovery, per-task fallback, `extra_body`, `reasoning_effort`, every in-scope task. |
| Usage and pricing | done | `agent/usage_pricing.py`, `agent/turn_usage.py` | `crates/hermes-llm` | Normalization and cost as upstream; live models.dev/OpenRouter pricing fetch not exercised by tests. |
| `smart_model_routing` | out | `hermes_cli/config_defaults.py` | — | No effect upstream. |

## Agent

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| System prompt builder (3 tiers, SOUL.md, context files) | done | `agent/system_prompt.py`, `agent/prompt_builder.py` | `crates/hermes-agent` | Go: done. Add context-file caps, platform hints, memory block per backend. |
| Concise mode block after SOUL section (`hermes_rs.agent.concise`) | done | — | `crates/hermes-agent` | Rust-only. |
| Context window in messages (`hermes_rs.agent.context_messages`) | done | — | `crates/hermes-agent/src/compaction.rs` | Rust-only; absent or 0 = everything. A request carries the last N messages of people and answers of the agent with the tool steps between them; the first answer keeps its question. The store keeps the whole chat, compression only looks at the window, and the memory review sees every turn since the last one. |
| Agent loop: iterations, retries, interrupt, steer | done | `agent/conversation_loop.py`, `agent/interrupt_control.py` | `crates/hermes-agent` | Go: done. Add grace call, budget warnings, run budget, auto-recovery cycles, `redirect`. |
| Tool batch planner (`_MAX_TOOL_WORKERS = 8`, path-scoped admission) | done | `agent/tool_dispatch_helpers.py`, `agent/tool_executor.py` | `crates/hermes-agent` | |
| Observable tool-call event stream | done | `agent/stream_delivery.py`, `agent/tool_executor.py` | `crates/hermes-agent` | Go: done. Events map 1:1 to `tui_gateway/contracts/events.py`. |
| `<think>` scrubbing across deltas | done | `agent/think_scrubber.py` | `crates/hermes-agent` | Go: done (path moved from `conversation_loop.py`). |
| Context compression (prune tool results, LLM summary, fallback) | done | `agent/context_compressor.py`, `agent/conversation_compression*.py` | `crates/hermes-agent` | Go: partial (legacy prompt, no session log or anchors). Full prompt, anchors, auto-trigger at `compression.threshold`. |
| `compression.in_place` (both paths) | done | `agent/conversation_compression_store.py` | `crates/hermes-agent` | |
| Native Codex compaction | out | `agent/native_compaction.py` | — | Codex OAuth/app-server out. |
| Nudges (skills creation, memory) | done | `agent/prompt_builder.py`, `hermes_cli/config_defaults.py` | `crates/hermes-agent` | `skills.creation_nudge_interval` 10. |
| Background review | done | `agent/background_review.py` | `crates/hermes-agent` | Upstream defaults. |
| Subagents (`delegate_task`) | done | `tools/delegate_task_tool.py`, `tools/delegate_tool_tasks.py`, `agent/subagents/` | `crates/hermes-agent`, `crates/hermes-tools` | Go: done but synchronous only. Add background spawn/list/steer/stop/continue, nested children, cost estimate, spill file. |
| Shell hooks (`hooks:` config) | done | `agent/shell_hooks.py` | `crates/hermes-agent` | All events, payloads, exit codes as upstream. skipped: profile-scoped `secret_env` for outbound webhooks under multiplex (process env only). |
| All other shell hook events (`pre_api_request`, `pre_compress`, `pre_verify`, gateway and approval events, …) | done | `agent/shell_hooks.py`, `agent/api_request_hooks.py`, `agent/verify_hooks.py` | `crates/hermes-agent` | Go: later. Payloads and exit codes as upstream. |
| Hook consent allowlist writes with `flock` | done | `agent/shell_hooks.py` | `crates/hermes-agent` | |

## Tools

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Tool registry, toolsets, `check_fn`, platform resolver | done | `tools/registry.py`, `tools/toolsets.py`, `toolsets.py`, `model_tools.py` | `crates/hermes-tools` | Go: done. Legacy aliases (`todo`, `process`, `cronjob`). |
| Session tool surface: `agent.disabled_toolsets`, `platform_toolsets.<platform>` | done | `gateway/run_turn.py`, `cron/scheduler.py`, `agent/agent_init.py`, `agent/subagents/toolsets.py` | `crates/hermes-agent/src/agent.rs` | Applied when an agent is built: messaging, API server, cron, TUI and subagents; the denylist wins over every allowlist. Rust-only: a denylist entry may also name a single tool (`web_search`). skipped: narrowing to the platform's default bundle without an explicit `platform_toolsets` entry (every toolset stays on, also for `webhook`); per-job cron `enabled_toolsets` is stored but not applied. |
| `read_file`, `write_file`, `patch`, `search_files` | done | `tools/file_tools.py`, `tools/file_operations*.py`, `tools/file_tools_write_guards.py` | `crates/hermes-tools` | Go: partial (no `boundary_note`, no `rg` semantics). Paths verified (Go marked UNVERIFIED). |
| `read_file` document extraction (PDF, DOCX, XLSX, PPTX, EPUB) | done | `tools/read_extract.py` | `crates/hermes-tools` | Compiled-in crates for PDF, DOCX, XLSX, PPTX, EPUB. |
| Tool output limits and spill | done | `tools/results.py`, `tools/tool_output_limits.py`, `tools/tool_result_storage.py` | `crates/hermes-tools` | |
| `terminal` (local backend), `process_manage` | done | `tools/terminal_tool.py`, `terminal_backends/local.py`, `tools/process_manage_tool.py`, `tools/process_registry.py` | `crates/hermes-tools` | Go: done. Add `pty`, `notify`, `heartbeat`, `persist_on_release`, `processes.json`. |
| Docker terminal backend | done | `terminal_backends/docker.py` | `crates/hermes-tools` | Via `docker` CLI; no daemon-backed tests. |
| SSH, Modal, Daytona, Vercel, Singularity backends | out | `terminal_backends/ssh.py`, `terminal_backends/modal.py`, `terminal_backends/daytona.py`, `terminal_backends/vercel_sandbox.py` | — | |
| Dangerous-command detection and approval | done | `approval/detection/`, `approval/gate.py`, `tools/approval.py` | `crates/hermes-tools` | Go: done (path moved to `approval/`). Parity fixture regenerated at pin. |
| Smart (LLM) approval gate, floors, yolo, write approval | done | `approval/smart.py`, `approval/floors.py`, `approval/yolo.py`, `approval/write_approval.py` | `crates/hermes-tools` | Go: done, no approval plugin hooks. Default mode `smart`. |
| `web_search`, `web_extract` | done | `tools/web_tools.py`, `plugins/web/` | `crates/hermes-tools` | Go: Tavily only. All upstream backends minus ddgs and Nous managed gateway. Rust-only: without a configured backend `web_search` asks a fixed free cascade, and a Brave key comes before SearXNG (ADR 0008). |
| `todo_list`, `clarify` | done | `tools/todo_tool.py`, `tools/clarify_tool.py`, `agent/inline_tool_executors.py` | `crates/hermes-tools` | Go: done. |
| `session_search` tool | done | `tools/session_search_tool.py` | `crates/hermes-tools` | Go: no lineage, no cross-profile. |
| Skills discovery and frontmatter, `skills_list` / `skill_view` | done | `agent/skill_utils.py`, `tools/skills_tool.py` | `crates/hermes-tools` | Go: done. |
| `skill_manage` (create and patch agent skills) | done | `tools/skill_manager_tool.py`, `tools/skill_ledger.py`, `tools/skill_linter.py` | `crates/hermes-tools` | Go: no staged write gate, ledger or linter. |
| Skills guard scanner | done | `tools/skills_guard.py`, `tools/skill_manager_scan.py` | `crates/hermes-tools` | |
| Skills index in the system prompt | done | `agent/prompt_builder.py` | `crates/hermes-agent` | Go: done. |
| Skills hub, curator, bundled sync | out | `tools/skills_hub.py`, `agent/curator.py`, `tools/skills_sync.py` | — | |
| `vision_analyze`, `image_generate`, `text_to_speech` | out | `tools/vision_tools.py`, `tools/image_generation_tool.py`, `tools/tts_tool.py` | — | |
| Browser tools | out | `tools/browser_tool.py` | — | |
| `execute_code` | out | `tools/code_execution_tool.py` | — | |
| Kanban tools | out | `tools/kanban_tools.py`, `hermes_cli/kanban.py`, `plugins/kanban/` | — | |
| `computer_use`, `manage_connections` | out | `tools/computer_use_tool.py`, `tools/connectors/` | — | |

## State and Memory

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| `state.db` sessions and messages at schema v35, shared home | done | `persistence/sqlite/_schema_ddl.py`, `persistence/sqlite/_schema.py`, `persistence/sqlite/_holder.py`, `persistence/conversation/` | `crates/hermes-state` | Exact v35 DDL; `schema_version` ≠ 35 → read-only. skipped: filesystem-type probe for network/VM filesystems (WAL unless `database.journal_mode: delete`). |
| FTS5 `messages_fts` and `messages_fts_trigram` search | done | `persistence/conversation/search.py` | `crates/hermes-state` | Go: no CJK, no title match. Sanitizer, trigram routing, LIKE fallback. |
| CJK FTS (loadable extension) | out | `persistence/sqlite/_schema.py` | — | Retired upstream. Old path `hermes_state_fts.py` no longer exists. |
| Gateway and runtime ledger tables | done | `persistence/sqlite/_schema_ddl.py`, `persistence/authority/` | `crates/hermes-state` | Go: out. Needed by owner, admissions and delivery ledger. |
| Titles and lineage CTE | done | `persistence/conversation/lineage.py`, `persistence/conversation/sessions.py` | `crates/hermes-state` | |
| Compression lineage (tip projection, ancestor messages, lineage-wide flags) | done | `persistence/conversation/lineage.py`, `lineage_adoption.py` | `crates/hermes-state`, `crates/hermes-agent` | Go: later. Old path `hermes_state_compression.py` moved. |
| Legacy-FTS `optimize-storage` | out | `hermes_cli/subcommands/sessions.py` | — | |
| Built-in memory: `MEMORY.md` and `USER.md` | done | `tools/memory_tool.py`, `tools/memory_tool_store.py`, `approval/threat_patterns.py` | `crates/hermes-memory` | Go: own dir, no threat scan, no file lock. Shared home, `§` delimiter, `.lock`, threat scan, drift guard, write approval. |
| Memory backend `okf` (OKF v0.3 bundle) | done | — | `crates/hermes-memory` | Rust-only. |
| Memory backend `sqlite` (`memory.db`) | done | — | `crates/hermes-memory` | Rust-only. |
| Memory index in prompt, mirroring to `MEMORY.md`/`USER.md`, drift import | done | — | `crates/hermes-memory` | Rust-only. |
| Backend switch `memory backend <builtin\|okf\|sqlite>` with import | done | — | `crates/hermes-memory`, `crates/hermes-cli` | Rust-only. |
| Memory provider plugins | out | `plugins/memory/` | — | Python plugin system out. |

## MCP

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| MCP client over stdio | done | `tools/mcp/transport.py`, `tools/mcp/connection.py` | `crates/hermes-mcp` | Go: done. Old `tools/mcp_tool.py` split into `tools/mcp/`. |
| MCP client over streamable HTTP | done | `tools/mcp/transport.py` | `crates/hermes-mcp` | Go: done. Incl. `server/discover`, `input_required`. |
| Conversation of an MCP tool call (`mcp_servers.<name>.session_meta: true`), `notifications/cancelled` after an interrupt | done | — | `crates/hermes-mcp`, `crates/hermes-agent/src/mcp.rs` | Rust-only. `_meta["hermes-agent/session"]` = `{id, source, key, message}` (`message`: id of the platform message being answered, else null), only for servers whose config asks for it. |
| MCP SSE transport | done | `tools/mcp/transport.py` | `crates/hermes-mcp` | Go: done. |
| `mcp_servers` config, tool naming, policy | done | `tools/mcp/manager.py`, `tools/mcp/policy.py`, `tools/mcp/schema.py` | `crates/hermes-mcp` | |
| MCP resources and prompts utility tools | done | `tools/mcp/schema.py`, `tools/mcp/handlers.py` | `crates/hermes-mcp` | Go: done. |
| MCP reconnect with backoff, park | done | `tools/mcp/runtime.py`, `tools/mcp/connection.py` | `crates/hermes-mcp` | Go: done. |
| Lazy servers and schema cache | done | `tools/mcp/manager.py`, `tools/mcp_tool_discovery.py` | `crates/hermes-mcp` | |
| MCP sampling | done | `tools/mcp/handlers.py`, `tools/mcp_tool_agent.py` | `crates/hermes-mcp` | Go: later. |
| MCP elicitation | done | `tools/mcp/elicitation.py`, `tools/mcp_elicitation_form.py` | `crates/hermes-mcp` | |
| MCP OAuth (browser, device, CIMD), storage format | done | `tools/mcp/auth/`, `tools/mcp_oauth.py` | `crates/hermes-mcp` | Go: later. |
| MCP event tools (via webhook platform) | done | `tools/mcp/events.py`, `gateway/platforms/webhook_mcp_events.py` | `crates/hermes-mcp`, `crates/hermes-platforms` | Go: later. |

## Gateway and Platforms

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Owner model (`gateway.lock`, `gateway.pid`, `gateway_state.json`, control socket, named pipe) | done | `gateway/status.py`, `gateway/control_socket.py` | `crates/hermes-gateway` | New vs Go. |
| TUI backend speaking `hermes-gateway-v1` over WebSocket | done | `tui_gateway/`, `tui_gateway/contracts/`, `gateway/session_controls.py`, `gateway/run_api.py` | `crates/hermes-gateway` | Go: legacy wire. Canonical methods and events, tickets, receipts, admissions, `session.events.since`, `session.mutate`. |
| Gateway subcommands (`run start stop restart status install uninstall list setup ensure attach service-status`) | done | `hermes_cli/subcommands/gateway.py` | `crates/hermes-gateway`, `crates/hermes-cli` | systemd/launchd unit names as upstream. |
| Token locks | done | `gateway/status_scoped_locks.py`, `gateway/status_lock_dir.py` | `crates/hermes-gateway` | |
| Gateway pairing and approvals | done | `gateway/pairing.py`, `gateway/authz_mixin.py`, `approval/gate.py` | `crates/hermes-gateway` | Go: subset, no pairing, delivery ledger or rooms. |
| Delivery ledger | done | `gateway/delivery_ledger.py`, `gateway/platforms/base_delivery_ledger.py` | `crates/hermes-gateway` | Go lacked it. |
| Stream consumer | done | `gateway/stream_consumer*.py` | `crates/hermes-gateway` | |
| Base adapter (message guards, chunking, media directives, approval cards) | done | `gateway/platforms/base.py`, `gateway/platforms/base_chunking.py`, `gateway/platforms/base_exec_approval.py` | `crates/hermes-gateway` | |
| Multi-profile hosting (`gateway.multiplex_profiles`, `/p/<profile>/`) | done | `gateway/platforms/api_server_profile_prefix.py`, `hermes_cli/config_defaults.py` | `crates/hermes-gateway` | |
| Rooms | skipped: Desktop-only feature | `gateway/hosted_rooms.py`, `gateway/hosted_room_*.py` | `crates/hermes-gateway` | Bot Mode rooms (`gateway/hosted_rooms.py:1-9`) are driven by the Desktop app: it pushes the room roster (`tui_gateway/contracts/groups_bot_relay.py:603`) and the relay exists to run group chats with Desktop closed (`:161`). Desktop is out, so rooms have no client; see `docs/port/TESTMAP.md`. |
| Voice notes → STT | done | `speech/transcription/transcriber.py` | `crates/hermes-gateway`, `crates/hermes-stt` | |
| Telegram adapter | partial | `plugins/platforms/telegram/` | `crates/hermes-platforms` | Long polling and webhook mode, media, inline keyboards, topics, command menu, escaping, split. skipped: Bot API rich messages (opt-in upstream), observe-unmentioned group context, inline model/skill pickers, vault codes (`docs/port/TESTMAP.md`). |
| Discord adapter | partial | `plugins/platforms/discord/` | `crates/hermes-platforms` | Slash commands + sync, components, threads, attachments. Voice channels out. skipped: missed-message backfill, semantic thread renames, username→ID resolution, model picker, vault code modal. |
| Mattermost adapter | done | `plugins/platforms/mattermost/` | `crates/hermes-platforms` | REST v4 + WebSocket, channel gating, threads, inbound files (image → vision, audio → STT, else document), outbound uploads, bot-loop guard. skipped: multi-image batching (no batch hook in the gateway), standalone cron sender (cron runs in the Owner). |
| Slack adapter | partial | `plugins/platforms/slack/` | `crates/hermes-platforms` | Socket Mode (hand-rolled), gating, threads + hydration, slash commands, approval/confirm/clarify/feedback buttons, Block Kit, files, lifecycle reactions, manifest generator. skipped: assistant/agent view lifecycle, native streaming and task cards, multi-workspace, reaction triggers, model picker, vault code, @handle send targets, standalone cron sender, display overrides, multi-image batching (no batch hook in the gateway), group-DM scope warning; thread watermark kept in adapter file instead of session metadata; slash-command ephemeral replies are matched by channel + thread (gateway sends carry no user). |
| Webhook platform | done | `gateway/platforms/webhook.py`, `gateway/platforms/webhook_*.py` | `crates/hermes-platforms` | |
| Email adapter | done | `plugins/platforms/email/` @ b071c23b | `crates/hermes-platforms/src/email/` | IMAP UNSEEN polling (`EMAIL_POLL_INTERVAL`, seen-UID cap 2000), threaded SMTP replies (`Re:`, `In-Reply-To`, `References`), attachments into the media cache, automated-sender filter, `Authentication-Results` sender check pinned to `EMAIL_AUTHSERV_ID` (opt out `EMAIL_TRUST_FROM_HEADER`). skipped: header preflight before RFC822, IMAP `ID`, IPv4 retry, standalone cron sender, multi-image batching. Inbox Mode is a hermes-rs extension (see below). |
| Other 20+ platforms | out | `plugins/platforms/` | — | Platforms other than Telegram, Discord, Mattermost, Slack, Email and Webhook. |

## Cron

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Cron scheduler with `jobs.json` | done | `cron/jobs.py`, `cron/scheduler.py`, `cron/scheduler_tick.py` | `crates/hermes-cron` | Go: no delivery targets, quotas or threads. Unknown keys preserved, all schedule kinds, `flock` locks. |
| Cron delivery, delivery tokens, thread targets | done | `cron/scheduler_delivery*.py`, `cron/delivery_queue.py`, `cron/scheduler_thread.py` | `crates/hermes-cron` | |
| `executions.db`, `deliveries.db`, `notepad.db` | partial | `cron/executions.py`, `cron/notepad.py` | `crates/hermes-cron` | `cron notepad` CLI messages do not match upstream wording; `cron_incidents` table and warning-notification policy not ported (failure notices always deliver); Python admission journals/receipt recovery not ported. |
| Quotas (`quota_hold`, `max_parallel_jobs`), retention | done | `cron/quota_hold.py` | `crates/hermes-cron` | |
| `cronjob` tool | done | `tools/cronjob_tools.py` | `crates/hermes-tools` | |

## API

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| OpenAI-compatible API: `/v1/chat/completions`, `/v1/models` | done | `gateway/platforms/api_server.py`, `gateway/platforms/api_server_openai_routes.py` | `crates/hermes-api` | Go: done. Fingerprint session; key ≥ 16 chars. |
| `/v1/responses` (store, chains, conversations, streaming, run cap) | done | `gateway/platforms/api_server_response_store.py`, `gateway/platforms/api_server_openai_routes.py` | `crates/hermes-api` | Go: done. |
| `/v1/runs` (start, status, events with replay, stop) | done | `gateway/platforms/api_server_runs.py` | `crates/hermes-api` | Go: done. |
| `/v1/runs` approval, clarify, steer, resolve-unknown, Idempotency-Key | done | `gateway/platforms/api_server_runs.py`, `gateway/platforms/api_server_run_idempotency.py` | `crates/hermes-api` | Go: later. |
| `/v1/capabilities`, `/v1/skills`, `/v1/toolsets`, `/health*`, `/api/model/options` | done | `gateway/platforms/api_server.py` | `crates/hermes-api` | |
| `/api/sessions` list, create, get, patch, delete, messages, fork | done | `gateway/platforms/api_server_memory_sessions.py` | `crates/hermes-api` | Go: done. |
| `/api/sessions/{id}/chat`, `/chat/stream`, model lock | done | `gateway/platforms/api_server.py` | `crates/hermes-api` | Go: no provider switching. |
| `/api/jobs*` | done | `gateway/platforms/api_server_cron_jobs.py` | `crates/hermes-api` | |

## Interfaces, CLI, TUI

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| CLI REPL and one-shot mode | done | `cli.py`, `hermes_cli/cli_*_mixin.py` | `crates/hermes-cli` | Go: done. reedline, multiline, keybindings, `.hermes_history` in FileHistory format. |
| Slash commands | partial | `hermes_cli/commands.py` | `crates/hermes-cli` | Full registry with aliases and retired names (`crates/hermes-cli/src/slash/registry.rs`, generated). 18 commands out of scope (see below). Gaps: `/prompt` editor falls back to `vi` instead of `nano` and ignores `#!` headers; `/skin <name>` does not live-recolour or print `colors_updated`; `/review` and `/btw` aux-route fallback simplified; `/goal` judge sees 0 active delegations; legacy `heartbeat:<sid>` loop rows unused; bundle members skip template preprocessing. |
| `/image` and `/paste` multimodal input | done | `hermes_cli/commands.py`, `hermes_cli/subcommands/clipboard.py` | `crates/hermes-cli` | |
| Full-screen TUI (`--tui`, `display.interface: tui`) | partial | `tui_gateway/` | `crates/hermes-cli` | ratatui; no Ink binding. Client of the owner. Light/dark skin choice from env vars only (no terminal background probe); no mouse capture; width-budgeted status segments not ported. |
| clap surface with upstream command names (`chat model tools skills config profile memory gateway cron pairing sessions doctor setup dashboard stt slack logs status insights hooks mcp webhook`) | done | `hermes_cli/subcommands/` | `crates/hermes-cli` | |
| `--version` / `-V` upstream format | done | `hermes_cli/main.py` | `crates/hermes-cli` | Python/SDK fields replaced by `hermes-rs <ver> (upstream b071c23b, rustc <ver>, <target>)`. |
| `doctor` | done | `hermes_cli/doctor*.py` | `crates/hermes-cli` | Go: partial (offline only). All in-scope checks in upstream order; `--fix` without migrations. |
| `setup` wizard | done | `hermes_cli/setup.py` | `crates/hermes-cli` | Go: out. Own onboarding (provider, memory backend, sizes, concise, web UI, STT, Telegram/Discord/Mattermost/Slack incl. Slack app manifest); not a full upstream port. |
| Desktop app | out | `apps/desktop/` | — | |
| ACP | out | `acp_adapter/` | — | |

## Web UI

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Dashboard web UI | partial | `web/`, `hermes_cli/web_server*.py`, `hermes_cli/subcommands/dashboard.py` | `webui/`, `crates/hermes-api`, `crates/hermes-cli` | Svelte 5 SPA downloaded on demand; upstream routes and JSON shapes. Gaps: no provider catalog fetch, no 50 ms delta batching, no `before_cursor` paging, profile description = first line of SOUL.md, system stats without memory/disk, dashboard `--status`/`--stop` via pid file, no route-conflict check under a `/model` override. |
| Dashboard auth (launch ticket, session token, loopback rules, `dashboard.basic_auth` scrypt) | done | `hermes_cli/web_server_session_token.py`, `hermes_cli/dashboard_password.py` | `crates/hermes-api` | Dashboard OAuth out. |
| `dashboard password [--username] [--password-stdin]` | done | `hermes_cli/subcommands/dashboard.py` | `crates/hermes-cli` | |
| `dashboard register` (Nous Portal OAuth) | out | `hermes_cli/dashboard_register.py` | — | |
| Webapp | out | `hermes_cli/webapp.py` | — | |

## STT

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Cloud STT (openai, groq, mistral, xai, elevenlabs, deepinfra) | done | `speech/transcription/cloud.py`, `speech/transcription/settings.py` | `crates/hermes-stt` | |
| Command provider | done | `speech/command_provider.py`, `speech/transcription/command.py` | `crates/hermes-stt` | |
| Silence trim and chunking | done | `speech/transcription/audio.py`, `speech/transcription/chunking.py` | `crates/hermes-stt` | |
| Local STT via transcribe.cpp (`stt install`, `stt transcribe`) | done | — | `crates/hermes-stt`, `crates/hermes-cli` | Rust-only; configured as upstream command provider. Linux: glibc build only (static musl cannot dlopen). |
| Local faster-whisper, managed whisper.cpp | out | `speech/transcription/local.py`, `speech/transcription/whisper_cpp.py` | — | |
| TTS | out | `speech/synthesis/`, `tools/tts_tool.py` | — | |

## Packaging

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Single static binary | done | — | root package `hermes-rust` | Go: done. musl targets with mimalloc. |
| Dockerfile | done | `Dockerfile` | `docker/Dockerfile` | Go: distroless without shell. Here debian:trixie-slim, UID 10000, `HERMES_HOME=/opt/data`, tini; linux/amd64, arm64. |
| One-line install scripts | done | `scripts/install.sh`, `scripts/install.ps1` | `scripts/` | Go: done. PATH rc edit as upstream; `HERMES_RS_*` env. |
| Release workflow and CI | done | `.github/workflows/` | `.github/workflows/` | Go: goreleaser. Here cargo-zigbuild + gh release; 10 targets (linux amd64/arm64/armv7/386/riscv64, darwin amd64/arm64, windows amd64/arm64/386) + webui tarball + checksums. |
| `update` / `uninstall` commands | out | `hermes_cli/subcommands/update.py`, `hermes_cli/subcommands/uninstall.py` | — | Rerun installer instead. |
| Homebrew, Scoop, signing, SBOM, crates.io publish | out | — | — | |

## hermes-rs extensions

Features with no upstream counterpart, added for headless orchestration (Optigon Orchestra).
All API routes need the API server key (`Authorization: Bearer`).

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Activity API: `GET /api/activity`, `GET /api/activity/stream` (SSE), `POST /api/activity/interrupt` | done | — | `crates/hermes-gateway/src/authority.rs`, `crates/hermes-api/src/api/activity.rs` | Snapshot: pause state (`ESTOP`) plus every live session with `execution_state`, `current_tool`, `last_event_at`. Stream: `snapshot` frame, then `tool.start`, `tool.complete`, `message.complete`, `session.info`, `session.title`, `approval.*`, `clarify.*`; a lagging client gets a new `snapshot`; keepalive 10 s. Interrupt holds the session queue. |
| Approvals API: `GET /api/approvals`, `POST /api/approvals/{prompt_id}` | done | — | `crates/hermes-gateway/src/authority.rs`, `crates/hermes-api/src/api/activity.rs` | Open approval and clarify prompts of all sessions (any platform) with `session_id`, `platform`, `source`, `title`, `created_at`. Body `{session_id, choice\|answer}`; 404 `prompt_not_found`, 400 `invalid_params`. |
| Email Inbox Mode: `hermes_rs.email.mode: dialog\|inbox`, `hermes_rs.email.inbox_deliver: ""\|telegram\|mattermost\|slack\|discord` | done | — | `crates/hermes-platforms/src/email/mod.rs` | `inbox`: every sender is authorized (only mailer-daemon/postmaster dropped); the sender check becomes the header line `gateway.email.inbox_header` (verified yes/no/unknown); nothing is mailed back — replies and media go to the home channel of the `inbox_deliver` adapter prefixed `📧 <subject>: `, or are dropped. Approval/clarify prompts are not sent (they stay parked for the Approvals API). |
| `approvals.mode: deny` | done | — | `crates/hermes-tools/src/approval/gate.rs` | Rust-only. Every command or action that would need approval is blocked without asking; allowlists, earlier approvals and yolo do not count. |
| Approvals for cloud and forge CLIs: `hermes_rs.approvals.cli_rules: true` | done | — | `crates/hermes-tools/src/approval/detection/cli_rules.rs` | Rust-only; default off. `aws`, `gcloud`, `gsutil`, `bq` and `hcloud` need an approval for everything that does not clearly only read, and for reading secrets; `gh` for merges, releases, workflow runs, deletions, settings, secrets and writing `api` calls; `git` for deleting on the remote. The key is one action (`hcloud server create`), so "always" never covers a whole CLI. The same API over curl or a script is not seen. |
| Mattermost threads and taps: `mattermost.thread_require_mention: false` | done | — | `crates/hermes-platforms/src/mattermost/mod.rs`, `crates/hermes-gateway/src/clarify_text.rs` | Rust-only. A DM is one session across its threads and names the sender (`[name] text`). A reply in a thread the bot wrote in needs no mention, unless it starts with `@` somebody else; posts another program wrote in its name (`props.hermes_guest`) do not count. Clarify questions and approvals get emojis (1️⃣ …, ✅ ❌) that answer them; the outcome is written into the post. While a turn runs, the message has 👀 and the thread shows the bot typing, except while a prompt waits. Everywhere without buttons all questions of a clarify batch come in one message and one reply answers them: one line each or only numbers, any other text answers all. |
| Gateway operators: `hermes_rs.gateway.operators: {<platform>: [user_id]}` | done | — | `crates/hermes-gateway/src/runner.rs` | Rust-only. Platform without an entry: everyone, as upstream; with a list (even empty) only these users may `/approve`, `/deny`, `/pause`, `/sethome` and tap approval buttons. A turn of anyone else shows a waiting notice instead of the approval prompt; the prompt stays open for an operator or the Approvals API. |
| Hidden directories: `hermes_rs.gateway.hide_dirs: [<dir>]` | done | — | `crates/hermes-gateway/src/hide_dirs.rs`, `crates/hermes-gateway/src/runner.rs` | Rust-only; default empty. Messaging platforms never show these directories: a path below one is written from there on, in replies (also while streaming), approvals, clarify questions, command answers and cron deliveries. `MEDIA:` files are still sent. |
| Pairing API: `GET /api/pairing`, `POST /api/pairing/{approve,revoke,clear-pending}` | done | `hermes_cli/web_routers/ops.py` (dashboard counterpart) | `crates/hermes-gateway/src/pairing.rs`, `crates/hermes-api/src/api/activity.rs` | Same logic and bodies as the dashboard routes; errors use the API server envelope (`not_found`, `locked_out`, `invalid_params`). |

## Out-of-scope slash commands

These print `/<name> is not available in hermes-rs (<reason> is out of scope).` (`crates/hermes-cli/src/slash/mod.rs::OUT_OF_SCOPE`).

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| `/kanban` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Kanban is out of scope. |
| `/browser` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Browser automation is out of scope. |
| `/voice` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Voice/TTS is out of scope. |
| `/wake` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Voice/TTS is out of scope. |
| `/login` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Nous Portal OAuth is out of scope. |
| `/billing` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Nous Portal billing is out of scope. |
| `/curator` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | The skills curator is out of scope. |
| `/plugins` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | The Python plugin system is out of scope. |
| `/pet` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Pets is out of scope. |
| `/journey` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | The learning journey is out of scope. |
| `/suggestions` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Suggestions is out of scope. |
| `/blueprint` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Blueprints is out of scope. |
| `/moa` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Mixture-of-agents is out of scope. |
| `/update` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Self-update is out of scope. |
| `/worktree` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Git worktrees is out of scope. |
| `/backup` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Backups is out of scope. |
| `/palette` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | The command palette is out of scope. |
| `/handoff` | out | `hermes_cli/commands.py` | `crates/hermes-cli` | Platform handoff is out of scope. |

## Out of scope

- **Desktop app and Webapp**: separate Electron/web products, not part of a CLI/server port.
- **Platforms other than Telegram, Discord, Mattermost, Slack, Email and Webhook**: 20+ adapters with low demand; each is a large surface.
- **RL, trajectories, `batch`, `toolset_distributions`**: research tooling, not agent runtime.
- **`execute_code`**: needs a Python sandbox runtime.
- **ACP**: editor protocol not needed for CLI/gateway use.
- **Browser automation**: depends on Playwright/CDP stacks.
- **Kanban**: separate product feature with its own plugin.
- **`computer_use`, `manage_connections`**: desktop control and hosted connectors, outside a headless binary.
- **Media generation (`vision_analyze`, `image_generate`, TTS)**: heavy provider-specific surface, not core.
- **Credential pools and all provider OAuth flows (Codex OAuth, Nous Portal login, Anthropic OAT `CLAUDE_CODE_OAUTH_TOKEN`/`sk-ant-oat`)**: API keys only; OAuth client IDs must not be reused.
- **Config migrations**: `doctor --fix` tells users to migrate with upstream `hermes`.
- **Terminal backends SSH, Modal, Daytona, Vercel, Singularity**: remote sandboxes; local and docker cover the core.
- **Skills hub, curator, bundled sync**: network catalog features; local skills suffice.
- **Python plugin system**: cannot host Python plugins in a Rust binary.
- **CJK loadable extension**: retired upstream.
- **Discord voice channels, local faster-whisper, managed whisper.cpp**: replaced by local transcribe.cpp STT; voice channels need an audio stack.
- **ddgs and Nous managed tool gateway**: scraping-based / Nous-hosted dependencies.
- **Legacy-FTS `optimize-storage`**: one-time upstream migration; run upstream `hermes` for it.
- **`update` / `uninstall`**: rerun the installer or delete the binary.
- **`smart_model_routing`**: has no effect upstream.
- **Aux tasks without consumers (kanban, tts, vision, curator, moa, monitor, voice_chat)**: their keys survive config round-trips only.
- **Homebrew, Scoop, signing, SBOM, crates.io publish**: release channels not planned for v0.1.0.
- **Local provider profile plugins**: all upstream profiles are compiled in; custom providers use `providers:`.
