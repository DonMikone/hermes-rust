# Parity matrix

This matrix tracks which upstream Hermes Agent features hermes-rs covers, where
the upstream code lives, and which crate owns the port.

Upstream paths are relative to `NousResearch/hermes-agent` at
`b071c23b08aaf0a03b78b010df03ebee072cc793` and were checked against that
checkout. The rows from the Go port (`umi008/hermes-agent-go` @ `2b8d070e`,
`docs/PARITY.md`) are all kept; Go rows with status done/partial/later are
`planned` here with full upstream behaviour and the Go restrictions lifted.

Status values:

- `planned`: in scope, not started yet.
- `partial`: in scope, partly implemented.
- `done`: in scope and implemented.
- `skipped: <reason>`: an upstream feature inside an in-scope row that is deliberately not ported.
- `out`: out of scope (see [Out of scope](#out-of-scope)).

Behaviour and formats follow upstream @ pin, never the Go port. Where upstream
is a clear bug, the row becomes `skipped: upstream bug <path:line>`.

## Core

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Hermes home resolution (`HERMES_HOME`, `LOCALAPPDATA` on Windows, `HERMES_DATA_DIR_SUFFIX`) | planned | `hermes_constants.py` | `crates/hermes-core` | Go: done. Add root rules, managed install, permissions, scratch dir. |
| Profiles (`profiles/<name>`, `active_profile`, name regex) | planned | `hermes_cli/profiles.py`, `hermes_constants.py` | `crates/hermes-core` | Go: done. Add tombstones, identity markers, supervisor gate, sudo resolution, recovery commands, `-p` argv scan. |
| `ensure_hermes_home` side effects (dirs, SOUL.md seed, `backups/config/*.good`, `.env` sanitize) | planned | `hermes_cli/config.py`, `hermes_cli/config_home.py`, `hermes_cli/default_soul.py` | `crates/hermes-core` | New vs Go. |
| `config.yaml` load and deep-merge, unknown keys preserved | planned | `hermes_cli/config.py`, `hermes_cli/config_defaults.py` | `crates/hermes-core` | Go: done. Add env-ref expansion, `utf-8-sig`, corrupt backup, `HERMES_IGNORE_USER_CONFIG`. |
| YAML 1.1 scalar resolution and duplicate-key error | planned | `hermes_yaml.py` | `crates/hermes-core` | New vs Go (path moved from `hermes_cli/`). |
| Comment-preserving atomic config save with write guards, 0600, stripped defaults, `${VAR}` templates kept | planned | `hermes_cli/config.py` | `crates/hermes-core` | Go never wrote `config.yaml`. |
| `config get/set/unset/show` incl. `UPPER_SNAKE` → `.env` routing and scalar coercion | planned | `hermes_cli/config.py`, `hermes_cli/subcommands/config.py` | `crates/hermes-core`, `crates/hermes-cli` | New vs Go. |
| Config migrations | out | `hermes_cli/config_migrations.py` | — | Older `_config_version` → warning; `doctor --fix` points to upstream `hermes`. |
| `.env` secrets | planned | `agent/secret_scope.py`, `hermes_cli/dotenv_parser.py` | `crates/hermes-core` | Go: done. Full python-dotenv grammar (multiline quotes, `${VAR:-default}`, UTF-16 BOM, NUL strip, latin-1 fallback). |
| i18n (all `locales/*.yaml` and `*.tui.yaml` embedded) | planned | `agent/i18n.py`, `locales/` | `crates/hermes-core` | New vs Go. |
| Atomic writes and `flock` compatible with Python `fcntl.flock` | planned | `hermes_cli/config.py`, `gateway/pairing.py` | `crates/hermes-core` | New vs Go. |
| Logging (`logs/`) | planned | `hermes_logging.py` | `crates/hermes-core` | |
| Rust-own settings under `hermes_rs:` | planned | — | `crates/hermes-core` | Rust-only root; Python warns "not a recognized config key". |
| Python-owner refusal (exit 3) | planned | `gateway/status.py` | `crates/hermes-core`, `crates/hermes-gateway` | Rust-only behaviour around upstream `gateway.pid`. |

## LLM

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Provider resolution (`model`, `providers`, `custom_providers`, `fallback_providers`) | planned | `plugins/model-providers/`, `agent/agent_init.py`, `agent/agent_init_fallback.py` | `crates/hermes-llm` | Go: done without credential pools, `min_switch_reset_seconds`, provider `reset_at`. Add all of these except pools. Pool/OAuth/Bedrock/Vertex/Azure rungs return the upstream error. |
| All registry profiles and aliases compiled in, api_mode detection | planned | `plugins/model-providers/` | `crates/hermes-llm` | Local profile plugins out; custom providers via `providers:`. |
| OpenAI chat completions client, streaming | planned | `agent/transports/chat_completions.py` | `crates/hermes-llm` | Go: done. |
| Anthropic Messages client, streaming, thinking, betas | planned | `agent/transports/anthropic.py`, `agent/anthropic_adapter.py`, `agent/anthropic_thinking_policy.py` | `crates/hermes-llm` | Go: done. |
| Anthropic prompt caching (4 breakpoints, `auto` TTL) | planned | `agent/prompt_caching.py` | `crates/hermes-llm` | Go: done. |
| Prompt-cache keep-alive warmer | planned | `agent/prompt_cache_lifecycle/`, `agent/prompt_cache_clock.py` | `crates/hermes-llm` | New vs Go; upstream defaults. |
| OpenAI Responses wire (`codex_responses`), API key only | planned | `agent/transports/codex.py`, `agent/codex_responses_adapter.py` | `crates/hermes-llm` | Go: out. Codex OAuth and app-server out. |
| Bedrock, Vertex, Gemini native transports | out | `agent/transports/bedrock.py`, `agent/bedrock_adapter.py` | — | Not in Go scope; plan keeps them out. |
| Credential pool, OAuth providers | out | `agent/credential_pool.py`, `hermes_cli/auth.py` | — | See Out of scope. |
| Error classifier (all `FailoverReason`) | planned | `agent/error_classifier.py` | `crates/hermes-llm` | |
| Fallback with cooldown, `reset_at`, `min_switch_reset_seconds` | planned | `agent/fallback_cooldown.py`, `agent/fallback_notice.py`, `agent/chat_completion_helpers.py` | `crates/hermes-llm` | Go lacked `reset_at` and `min_switch_reset_seconds`. |
| Auxiliary side-LLM routing | planned | `agent/auxiliary_client.py`, `agent/auxiliary_task_config.py` | `crates/hermes-llm` | Go: partial (compression only). Add auto discovery, per-task fallback, `extra_body`, `reasoning_effort`, every in-scope task. |
| Usage and pricing | planned | `agent/usage_pricing.py`, `agent/turn_usage.py` | `crates/hermes-llm` | |
| `smart_model_routing` | out | `hermes_cli/config_defaults.py` | — | No effect upstream. |

## Agent

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| System prompt builder (3 tiers, SOUL.md, context files) | planned | `agent/system_prompt.py`, `agent/prompt_builder.py` | `crates/hermes-agent` | Go: done. Add context-file caps, platform hints, memory block per backend. |
| Concise mode block after SOUL section (`hermes_rs.agent.concise`) | planned | — | `crates/hermes-agent` | Rust-only. |
| Agent loop: iterations, retries, interrupt, steer | planned | `agent/conversation_loop.py`, `agent/interrupt_control.py` | `crates/hermes-agent` | Go: done. Add grace call, budget warnings, run budget, auto-recovery cycles, `redirect`. |
| Tool batch planner (`_MAX_TOOL_WORKERS = 8`, path-scoped admission) | planned | `agent/tool_dispatch_helpers.py`, `agent/tool_executor.py` | `crates/hermes-agent` | |
| Observable tool-call event stream | planned | `agent/stream_delivery.py`, `agent/tool_executor.py` | `crates/hermes-agent` | Go: done. Events map 1:1 to `tui_gateway/contracts/events.py`. |
| `<think>` scrubbing across deltas | planned | `agent/think_scrubber.py` | `crates/hermes-agent` | Go: done (path moved from `conversation_loop.py`). |
| Context compression (prune tool results, LLM summary, fallback) | planned | `agent/context_compressor.py`, `agent/conversation_compression*.py` | `crates/hermes-agent` | Go: partial (legacy prompt, no session log or anchors). Full prompt, anchors, auto-trigger at `compression.threshold`. |
| `compression.in_place` (both paths) | planned | `agent/conversation_compression_store.py` | `crates/hermes-agent` | |
| Native Codex compaction | out | `agent/native_compaction.py` | — | Codex OAuth/app-server out. |
| Nudges (skills creation, memory) | planned | `agent/prompt_builder.py`, `hermes_cli/config_defaults.py` | `crates/hermes-agent` | `skills.creation_nudge_interval` 10. |
| Background review | planned | `agent/background_review.py` | `crates/hermes-agent` | Upstream defaults. |
| Subagents (`delegate_task`) | planned | `tools/delegate_task_tool.py`, `tools/delegate_tool_tasks.py`, `agent/subagents/` | `crates/hermes-agent`, `crates/hermes-tools` | Go: done but synchronous only. Add background spawn/list/steer/stop/continue, nested children, cost estimate, spill file. |
| Shell hooks (`hooks:` config) | planned | `agent/shell_hooks.py` | `crates/hermes-agent` | Go: done for 8 events. |
| All other shell hook events (`pre_api_request`, `pre_compress`, `pre_verify`, gateway and approval events, …) | planned | `agent/shell_hooks.py`, `agent/api_request_hooks.py`, `agent/verify_hooks.py` | `crates/hermes-agent` | Go: later. Payloads and exit codes as upstream. |
| Hook consent allowlist writes with `flock` | planned | `agent/shell_hooks.py` | `crates/hermes-agent` | |

## Tools

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Tool registry, toolsets, `check_fn`, platform resolver | planned | `tools/registry.py`, `tools/toolsets.py`, `toolsets.py`, `model_tools.py` | `crates/hermes-tools` | Go: done. Legacy aliases (`todo`, `process`, `cronjob`). |
| `read_file`, `write_file`, `patch`, `search_files` | planned | `tools/file_tools.py`, `tools/file_operations*.py`, `tools/file_tools_write_guards.py` | `crates/hermes-tools` | Go: partial (no `boundary_note`, no `rg` semantics). Paths verified (Go marked UNVERIFIED). |
| `read_file` document extraction (PDF, DOCX, XLSX, PPTX, EPUB) | planned | `tools/read_extract.py` | `crates/hermes-tools` | Compiled-in crates. ODF/RTF/SQLite/ipynb extraction: decided in Wave 2. |
| Tool output limits and spill | planned | `tools/results.py`, `tools/tool_output_limits.py`, `tools/tool_result_storage.py` | `crates/hermes-tools` | |
| `terminal` (local backend), `process_manage` | planned | `tools/terminal_tool.py`, `terminal_backends/local.py`, `tools/process_manage_tool.py`, `tools/process_registry.py` | `crates/hermes-tools` | Go: done. Add `pty`, `notify`, `heartbeat`, `persist_on_release`, `processes.json`. |
| Docker terminal backend | planned | `terminal_backends/docker.py` | `crates/hermes-tools` | Go: done. Via `docker` CLI. |
| SSH, Modal, Daytona, Vercel, Singularity backends | out | `terminal_backends/ssh.py`, `terminal_backends/modal.py`, `terminal_backends/daytona.py`, `terminal_backends/vercel_sandbox.py` | — | |
| Dangerous-command detection and approval | planned | `approval/detection/`, `approval/gate.py`, `tools/approval.py` | `crates/hermes-tools` | Go: done (path moved to `approval/`). Parity fixture regenerated at pin. |
| Smart (LLM) approval gate, floors, yolo, write approval | planned | `approval/smart.py`, `approval/floors.py`, `approval/yolo.py`, `approval/write_approval.py` | `crates/hermes-tools` | Go: done, no approval plugin hooks. Default mode `smart`. |
| `web_search`, `web_extract` | planned | `tools/web_tools.py`, `plugins/web/` | `crates/hermes-tools` | Go: Tavily only. All upstream backends minus ddgs and Nous managed gateway. |
| `todo_list`, `clarify` | planned | `tools/todo_tool.py`, `tools/clarify_tool.py`, `agent/inline_tool_executors.py` | `crates/hermes-tools` | Go: done. |
| `session_search` tool | planned | `tools/session_search_tool.py` | `crates/hermes-tools` | Go: no lineage, no cross-profile. |
| Skills discovery and frontmatter, `skills_list` / `skill_view` | planned | `agent/skill_utils.py`, `tools/skills_tool.py` | `crates/hermes-tools` | Go: done. |
| `skill_manage` (create and patch agent skills) | planned | `tools/skill_manager_tool.py`, `tools/skill_ledger.py`, `tools/skill_linter.py` | `crates/hermes-tools` | Go: no staged write gate, ledger or linter. |
| Skills guard scanner | planned | `tools/skills_guard.py`, `tools/skill_manager_scan.py` | `crates/hermes-tools` | |
| Skills index in the system prompt | planned | `agent/prompt_builder.py` | `crates/hermes-agent` | Go: done. |
| Skills hub, curator, bundled sync | out | `tools/skills_hub.py`, `agent/curator.py`, `tools/skills_sync.py` | — | |
| `vision_analyze`, `image_generate`, `text_to_speech` | out | `tools/vision_tools.py`, `tools/image_generation_tool.py`, `tools/tts_tool.py` | — | |
| Browser tools | out | `tools/browser_tool.py` | — | |
| `execute_code` | out | `tools/code_execution_tool.py` | — | |
| Kanban tools | out | `tools/kanban_tools.py`, `hermes_cli/kanban.py`, `plugins/kanban/` | — | |
| `computer_use`, `manage_connections` | out | `tools/computer_use_tool.py`, `tools/connectors/` | — | |

## State and Memory

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| `state.db` sessions and messages at schema v35, shared home | planned | `persistence/sqlite/_schema_ddl.py`, `persistence/sqlite/_schema.py`, `persistence/sqlite/_holder.py`, `persistence/conversation/` | `crates/hermes-state` | Go: v32 in its own `hermes-go/state.db`. Exact DDL; `user_version` ≠ 35 → read-only. |
| FTS5 `messages_fts` and `messages_fts_trigram` search | planned | `persistence/conversation/search.py` | `crates/hermes-state` | Go: no CJK, no title match. Sanitizer, trigram routing, LIKE fallback. |
| CJK FTS (loadable extension) | out | `persistence/sqlite/_schema.py` | — | Retired upstream. Old path `hermes_state_fts.py` no longer exists. |
| Gateway and runtime ledger tables | planned | `persistence/sqlite/_schema_ddl.py`, `persistence/authority/` | `crates/hermes-state` | Go: out. Needed by owner, admissions and delivery ledger. |
| Titles and lineage CTE | planned | `persistence/conversation/lineage.py`, `persistence/conversation/sessions.py` | `crates/hermes-state` | |
| Compression lineage (tip projection, ancestor messages, lineage-wide flags) | planned | `persistence/conversation/lineage.py`, `lineage_adoption.py` | `crates/hermes-state`, `crates/hermes-agent` | Go: later. Old path `hermes_state_compression.py` moved. |
| Legacy-FTS `optimize-storage` | out | `hermes_cli/subcommands/sessions.py` | — | |
| Built-in memory: `MEMORY.md` and `USER.md` | planned | `tools/memory_tool.py`, `tools/memory_tool_store.py`, `approval/threat_patterns.py` | `crates/hermes-memory` | Go: own dir, no threat scan, no file lock. Shared home, `§` delimiter, `.lock`, threat scan, drift guard, write approval. |
| Memory backend `okf` (OKF v0.3 bundle) | planned | — | `crates/hermes-memory` | Rust-only. |
| Memory backend `sqlite` (`memory.db`) | planned | — | `crates/hermes-memory` | Rust-only. |
| Memory index in prompt, mirroring to `MEMORY.md`/`USER.md`, drift import | planned | — | `crates/hermes-memory` | Rust-only. |
| Backend switch `memory backend <builtin\|okf\|sqlite>` with import | planned | — | `crates/hermes-memory`, `crates/hermes-cli` | Rust-only. |
| Memory provider plugins | out | `plugins/memory/` | — | Python plugin system out. |

## MCP

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| MCP client over stdio | planned | `tools/mcp/transport.py`, `tools/mcp/connection.py` | `crates/hermes-mcp` | Go: done. Old `tools/mcp_tool.py` split into `tools/mcp/`. |
| MCP client over streamable HTTP | planned | `tools/mcp/transport.py` | `crates/hermes-mcp` | Go: done. Incl. `server/discover`, `input_required`. |
| MCP SSE transport | planned | `tools/mcp/transport.py` | `crates/hermes-mcp` | Go: done. |
| `mcp_servers` config, tool naming, policy | planned | `tools/mcp/manager.py`, `tools/mcp/policy.py`, `tools/mcp/schema.py` | `crates/hermes-mcp` | |
| MCP resources and prompts utility tools | planned | `tools/mcp/schema.py`, `tools/mcp/handlers.py` | `crates/hermes-mcp` | Go: done. |
| MCP reconnect with backoff, park | planned | `tools/mcp/runtime.py`, `tools/mcp/connection.py` | `crates/hermes-mcp` | Go: done. |
| Lazy servers and schema cache | planned | `tools/mcp/manager.py`, `tools/mcp_tool_discovery.py` | `crates/hermes-mcp` | |
| MCP sampling | planned | `tools/mcp/handlers.py`, `tools/mcp_tool_agent.py` | `crates/hermes-mcp` | Go: later. |
| MCP elicitation | planned | `tools/mcp/elicitation.py`, `tools/mcp_elicitation_form.py` | `crates/hermes-mcp` | |
| MCP OAuth (browser, device, CIMD), storage format | planned | `tools/mcp/auth/`, `tools/mcp_oauth.py` | `crates/hermes-mcp` | Go: later. |
| MCP event tools (via webhook platform) | planned | `tools/mcp/events.py`, `gateway/platforms/webhook_mcp_events.py` | `crates/hermes-mcp`, `crates/hermes-platforms` | Go: later. |

## Gateway and Platforms

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Owner model (`gateway.lock`, `gateway.pid`, `gateway_state.json`, control socket, named pipe) | planned | `gateway/status.py`, `gateway/control_socket.py` | `crates/hermes-gateway` | New vs Go. |
| TUI backend speaking `hermes-gateway-v1` over WebSocket | planned | `tui_gateway/`, `tui_gateway/contracts/`, `gateway/session_controls.py`, `gateway/run_api.py` | `crates/hermes-gateway` | Go: legacy wire. Canonical methods and events, tickets, receipts, admissions, `session.events.since`, `session.mutate`. |
| Gateway subcommands (`run start stop restart status install uninstall list setup ensure attach service-status`) | planned | `hermes_cli/subcommands/gateway.py` | `crates/hermes-gateway`, `crates/hermes-cli` | systemd/launchd unit names as upstream. |
| Token locks | planned | `gateway/status_scoped_locks.py`, `gateway/status_lock_dir.py` | `crates/hermes-gateway` | |
| Gateway pairing and approvals | planned | `gateway/pairing.py`, `gateway/authz_mixin.py`, `approval/gate.py` | `crates/hermes-gateway` | Go: subset, no pairing, delivery ledger or rooms. |
| Delivery ledger | planned | `gateway/delivery_ledger.py`, `gateway/platforms/base_delivery_ledger.py` | `crates/hermes-gateway` | Go lacked it. |
| Stream consumer | planned | `gateway/stream_consumer*.py` | `crates/hermes-gateway` | |
| Base adapter (message guards, chunking, media directives, approval cards) | planned | `gateway/platforms/base.py`, `gateway/platforms/base_chunking.py`, `gateway/platforms/base_exec_approval.py` | `crates/hermes-gateway` | |
| Multi-profile hosting (`gateway.multiplex_profiles`, `/p/<profile>/`) | planned | `gateway/platforms/api_server_profile_prefix.py`, `hermes_cli/config_defaults.py` | `crates/hermes-gateway` | |
| Rooms | planned | `gateway/hosted_rooms.py`, `gateway/hosted_room_*.py` | `crates/hermes-gateway` | |
| Voice notes → STT | planned | `speech/transcription/transcriber.py` | `crates/hermes-gateway`, `crates/hermes-stt` | |
| Telegram adapter | planned | `plugins/platforms/telegram/` | `crates/hermes-platforms` | Go: long polling, text only. Full: webhook mode, media, inline keyboards, topics, command menu, escaping, split. |
| Discord adapter | planned | `plugins/platforms/discord/` | `crates/hermes-platforms` | Go: text only. Full: slash commands + sync, components, threads, attachments. Voice channels out. |
| Webhook platform | planned | `gateway/platforms/webhook.py`, `gateway/platforms/webhook_*.py` | `crates/hermes-platforms` | |
| Other 20+ platforms | out | `plugins/platforms/` | — | |

## Cron

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Cron scheduler with `jobs.json` | planned | `cron/jobs.py`, `cron/scheduler.py`, `cron/scheduler_tick.py` | `crates/hermes-cron` | Go: no delivery targets, quotas or threads. Unknown keys preserved, all schedule kinds, `flock` locks. |
| Cron delivery, delivery tokens, thread targets | planned | `cron/scheduler_delivery*.py`, `cron/delivery_queue.py`, `cron/scheduler_thread.py` | `crates/hermes-cron` | |
| `executions.db`, `deliveries.db`, `notepad.db` | planned | `cron/executions.py`, `cron/notepad.py` | `crates/hermes-cron` | |
| Quotas (`quota_hold`, `max_parallel_jobs`), retention | planned | `cron/quota_hold.py` | `crates/hermes-cron` | |
| `cronjob` tool | planned | `tools/cronjob_tools.py` | `crates/hermes-tools` | |

## API

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| OpenAI-compatible API: `/v1/chat/completions`, `/v1/models` | planned | `gateway/platforms/api_server.py`, `gateway/platforms/api_server_openai_routes.py` | `crates/hermes-api` | Go: done. Fingerprint session; key ≥ 16 chars. |
| `/v1/responses` (store, chains, conversations, streaming, run cap) | planned | `gateway/platforms/api_server_response_store.py`, `gateway/platforms/api_server_openai_routes.py` | `crates/hermes-api` | Go: done. |
| `/v1/runs` (start, status, events with replay, stop) | planned | `gateway/platforms/api_server_runs.py` | `crates/hermes-api` | Go: done. |
| `/v1/runs` approval, clarify, steer, resolve-unknown, Idempotency-Key | planned | `gateway/platforms/api_server_runs.py`, `gateway/platforms/api_server_run_idempotency.py` | `crates/hermes-api` | Go: later. |
| `/v1/capabilities`, `/v1/skills`, `/v1/toolsets`, `/health*`, `/api/model/options` | planned | `gateway/platforms/api_server.py` | `crates/hermes-api` | |
| `/api/sessions` list, create, get, patch, delete, messages, fork | planned | `gateway/platforms/api_server_memory_sessions.py` | `crates/hermes-api` | Go: done. |
| `/api/sessions/{id}/chat`, `/chat/stream`, model lock | planned | `gateway/platforms/api_server.py` | `crates/hermes-api` | Go: no provider switching. |
| `/api/jobs*` | planned | `gateway/platforms/api_server_cron_jobs.py` | `crates/hermes-api` | |

## Interfaces, CLI, TUI

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| CLI REPL and one-shot mode | planned | `cli.py`, `hermes_cli/cli_*_mixin.py` | `crates/hermes-cli` | Go: done. reedline, multiline, keybindings, `.hermes_history` in FileHistory format. |
| Slash commands | planned | `hermes_cli/commands.py` | `crates/hermes-cli` | Go: 14-command subset. Full registry with aliases and retired names; commands whose dependencies are out print the upstream "not available" message (`skipped`). |
| `/image` and `/paste` multimodal input | planned | `hermes_cli/commands.py`, `hermes_cli/subcommands/clipboard.py` | `crates/hermes-cli` | |
| Full-screen TUI (`--tui`, `display.interface: tui`) | planned | `tui_gateway/` | `crates/hermes-cli` | ratatui; no Ink binding. Client of the owner. |
| clap surface with upstream command names (`chat model tools skills config profile memory gateway cron pairing sessions doctor setup dashboard stt logs status insights hooks mcp webhook`) | planned | `hermes_cli/subcommands/` | `crates/hermes-cli` | |
| `--version` / `-V` upstream format | planned | `hermes_cli/main.py` | `crates/hermes-cli` | Python/SDK fields replaced by `hermes-rs <ver> (upstream b071c23b, rustc <ver>, <target>)`. |
| `doctor` | planned | `hermes_cli/doctor*.py` | `crates/hermes-cli` | Go: partial (offline only). All in-scope checks in upstream order; `--fix` without migrations. |
| `setup` wizard | planned | `hermes_cli/setup.py` | `crates/hermes-cli` | Go: out. Own onboarding (provider, memory backend, sizes, concise, web UI, STT, Telegram/Discord); not a full upstream port. |
| Desktop app | out | `apps/desktop/` | — | |
| ACP | out | `acp_adapter/` | — | |

## Web UI

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Dashboard web UI | planned | `web/`, `hermes_cli/web_server*.py`, `hermes_cli/subcommands/dashboard.py` | `webui/`, `crates/hermes-api`, `crates/hermes-cli` | Go: out. Svelte 5 SPA downloaded on demand; upstream routes and JSON shapes. |
| Dashboard auth (launch ticket, session token, loopback rules, `dashboard.basic_auth` scrypt) | planned | `hermes_cli/web_server_session_token.py`, `hermes_cli/dashboard_password.py` | `crates/hermes-api` | Dashboard OAuth out. |
| `dashboard password [--username] [--password-stdin]` | planned | `hermes_cli/subcommands/dashboard.py` | `crates/hermes-cli` | |
| `dashboard register` (Nous Portal OAuth) | out | `hermes_cli/dashboard_register.py` | — | |
| Webapp | out | `hermes_cli/webapp.py` | — | |

## STT

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Cloud STT (openai, groq, mistral, xai, elevenlabs, deepinfra) | planned | `speech/transcription/cloud.py`, `speech/transcription/settings.py` | `crates/hermes-stt` | |
| Command provider | planned | `speech/command_provider.py`, `speech/transcription/command.py` | `crates/hermes-stt` | |
| Silence trim and chunking | planned | `speech/transcription/audio.py`, `speech/transcription/chunking.py` | `crates/hermes-stt` | |
| Local STT via transcribe.cpp (`stt install`, `stt transcribe`) | planned | — | `crates/hermes-stt`, `crates/hermes-cli` | Rust-only; configured as upstream command provider. |
| Local faster-whisper, managed whisper.cpp | out | `speech/transcription/local.py`, `speech/transcription/whisper_cpp.py` | — | |
| TTS | out | `speech/synthesis/`, `tools/tts_tool.py` | — | |

## Packaging

| Feature | Status | Upstream @ Pin | Rust-Ort | Notiz |
|---|---|---|---|---|
| Single static binary | planned | — | root package `hermes-rust` | Go: done. musl targets with mimalloc. |
| Dockerfile | planned | `Dockerfile` | `docker/Dockerfile` | Go: distroless without shell. Here debian:trixie-slim, UID 10000, `HERMES_HOME=/opt/data`, tini. |
| One-line install scripts | planned | `scripts/install.sh`, `scripts/install.ps1` | `scripts/` | Go: done. PATH rc edit as upstream; `HERMES_RS_*` env. |
| Release workflow and CI | planned | `.github/workflows/` | `.github/workflows/` | Go: goreleaser. Here cargo-zigbuild + gh release; 6 targets + webui tarball + checksums. |
| `update` / `uninstall` commands | out | `hermes_cli/subcommands/update.py`, `hermes_cli/subcommands/uninstall.py` | — | Rerun installer instead. |
| Homebrew, Scoop, signing, SBOM, crates.io publish | out | — | — | |

## Out of scope

- **Desktop app and Webapp**: separate Electron/web products, not part of a CLI/server port.
- **Platforms other than Telegram, Discord and Webhook**: 20+ adapters with low demand; each is a large surface.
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
