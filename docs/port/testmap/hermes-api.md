# Testmap: hermes-api (`crates/hermes-api`)

Upstream @ `b071c23b` (`gateway/platforms/api_server*.py`, `hermes_cli/web_server*.py`,
`hermes_cli/web_routers/*`, `hermes_cli/dashboard_auth/*`, `hermes_cli/dashboard_password.py`) is the
spec. Go `internal/apiserver` is translated where its scenario still applies; the API server runs on
the owner's session authority (turns are canonical admissions), so Go's backend-session seams map onto
`api::turn` + the scripted agent in `api::testing`.

## Go tests

| Go test | Rust test | Notes |
|---|---|---|
| `apiserver_test.go::TestAPILoopbackAddresses` | `api::tests::api_loopback_addresses` | hosts, not `host:port` (axum binds host + port separately) |
| `responses_test.go::TestResponsesCreateGetDelete` | `api::router_tests::responses_create_get_delete` | |
| `TestResponsesToolOutputItems` | `responses_tool_output_items` | items come from the turn's stored rows |
| `TestResponsesValidation` | `responses_validation` | |
| `TestResponsesInputArrayAndHistory` | `responses_input_array_and_history` | history seeded once into the new session |
| `TestResponsesChaining`, `TestResponsesConversationName` | `responses_chaining_and_conversations` | a chain continues its stored session |
| `TestResponsesStoreFalseAndTruncation` | `responses_store_false` | `truncation: auto` keeps the last 100 rows |
| `TestResponsesFailedAndIncomplete` | `responses_failed` | |
| `TestResponsesConcurrencyCap` | `responses_and_runs_concurrency_cap`, `concurrency_cap_is_429` | |
| `TestResponsesStream` | `responses_stream_events` | sequence numbers, terminal envelope, stored snapshot |
| `TestResponsesStreamFailure` | `responses_stream_failure` | |
| `TestResponsesStreamDisconnectStoresIncomplete` | — | disconnect needs a real socket; the `incomplete` snapshot path is exercised by code review only (router `oneshot` cannot drop mid-stream) |
| `TestResponseStoreLRU` | `api::responses::tests::response_store_lru` | sqlite `response_store.db`, persists across reopen |
| `TestItemIDMatchesUpstream` | `api::responses::tests::item_id_matches_upstream` | `next_item_id` sha256 over compact JSON |
| `runs_test.go::TestRunsLifecycle` | `runs_lifecycle` | |
| `TestRunsReplayAndTruncation` | `runs_replay_from_last_seq`, `api::runs::tests::stream_replay_and_truncation` | `Last-Event-ID` / `last_seq`, backlog 1000 |
| `TestRunsValidation` | `runs_validation` | |
| `TestRunsHistorySources` | `runs_history_sources` | |
| `TestRunsStop` | `runs_stop` | |
| `TestRunsFailures` | `runs_failures` | |
| `TestRunsConcurrencyCapAndShutdown` | `responses_and_runs_concurrency_cap` | drain → 503 `gateway_draining` |
| `TestRunsSweep` | `runs_sweep_drops_old_terminal_runs` | |
| `TestToolPreview` | `api::runs::tests::tool_preview` | `_tool_completed_preview` (500 chars, redacted) |
| `sessionchat_test.go::TestSessionChatCompletion` | `sessions_messages` | |
| `TestSessionChatUnfinished` | `session_chat_unfinished` | |
| `TestSessionChatValidation` | `session_chat_validation` | |
| `TestSessionChatModelLock` | `session_model_lock` | |
| `TestSessionChatConcurrency` | `session_chat_concurrency_is_fifo` | authority FIFO instead of Go's busy refusal |
| `sessionchat_stream_test.go::TestSessionChatStream` | `session_chat_stream` | |
| `TestSessionChatTurnLease` | `sessions_delete_refuses_active_turn` | the owner's live turn is the lease |
| `sessions_test.go::TestSessionsUnavailableWithoutStore` | `sessions_unavailable_without_store` | |
| `TestSessionsCreateAndGet` | `sessions_create_and_get` | |
| `TestSessionsPatch` | `sessions_patch` | |
| `TestSessionsListAndDelete` | `sessions_list_and_delete` | |
| `TestSessionsDeleteRefusesActiveTurn` | `sessions_delete_refuses_active_turn` | |
| `TestSessionsMessages` | `sessions_messages` | |
| `TestSessionsFork` | `sessions_fork` | title via `get_next_title_in_lineage` |

## Upstream contract tests (logical translation)

| Upstream | Rust test |
|---|---|
| `tests/gateway/test_api_server.py` (auth envelope, health, models, chat shape, fingerprint session, header continuation, 502 on failure, SSE chunks + `[DONE]`) | `bad_key_is_401_with_upstream_envelope`, `health_is_public_and_shaped`, `models_and_capabilities_shapes`, `chat_completion_*` |
| `test_api_server_bind_guard.py`, `test_api_server_primary_auth.py` | `api::tests::startup_guard_refuses_missing_and_short_keys`, `serve_api_refuses_short_key_without_binding` |
| `test_api_server_multimodal.py`, `test_api_server_normalize.py` | `util::tests::multimodal_*`, `visible_payload`, `chat_completion_validation` |
| `test_api_server_reasoning_stream.py`, `test_api_server_reasoning_nonstream.py` | `chat_completion_stream_reasoning_content` |
| `test_api_server_model_routes*.py`, `test_api_server_request_selection*.py` (alias listing, per-request route, provider conflict 400s, per-turn `system`/`instructions`) | `model_routes_alias_listing_and_routing`, `model_routes_provider_conflicts_are_400`, `api::routing::tests::*` |
| `test_session_api.py` model-lock + `system_message` cases | `session_model_lock`, `session_chat_system_message_and_alias_lock` |
| `test_api_server_toolset.py` | `toolsets_and_skills_lists` |
| `test_api_server_model_options_include_unconfigured.py` | `model_options_shape` |
| `test_api_server_runs.py`, `test_api_runs_poll_shape.py`, `test_api_server_run_approval_choice.py` | `runs_*`, `runs_approval_round_trip`, `api::runs::tests::terminal_status_mapping`, `run_event_key_order` |
| `test_api_runs_legacy_declared_key.py`, `test_api_idempotency_namespace.py` | `runs_idempotency_replay_and_conflict`, `api::runs::tests::idempotency_store_reserve_lookup_conflict` |
| `test_api_unknown_resolution.py` | `runs_resolve_unknown_validates_body` |
| `test_api_run_steer_before_adopt.py` | `runs_steer_refused_when_not_running`, `runs_steer_accepted_while_running` |
| `test_api_server_memory_sessions.py`, `test_session_api.py` | `sessions_*` |
| `test_api_server_jobs.py` | `jobs_crud`, `api::jobs::tests::prompt_length_cap` |
| `test_multiplex_api_server_routing.py`, `test_api_server_profile_prefix_misdelivery.py` | `profile_prefix_mirrors_and_rejects` |
| `test_api_server_sse_keepalive.py` | covered by construction (10 s `: keepalive` comments); no timed test |
| `test_responses_chain_api_content.py`, `test_api_server_responses_history_dedupe.py` | `responses_chaining_and_conversations`, `responses_input_array_and_history` |
| `tests/hermes_cli/test_web_server*.py` (token gate, public paths, host guard) | `dashboard::tests::loopback_token_gate_and_public_paths`, `status_shape` |
| `tests/hermes_cli/test_webapp_launch*.py` (launch page, window-session one-use/same-origin/expiry) | `launch_page_is_credential_free_with_nonce_csp`, `window_session_redeems_once_same_origin_only`, `expired_launch_ticket_is_refused`, `dashboard::auth::tests::launch_ticket_*` |
| `tests/hermes_cli/test_dashboard_auth*.py`, `plugins/dashboard_auth/basic` tests | `gated_mode_login_cookie_and_ws_ticket`, `dashboard::auth::tests::scrypt_hash_round_trip_and_upstream_format`, `verifies_python_hash` (hash from the pinned venv), `session_cookie_sign_verify_expire` |
| `tests/hermes_cli/test_dashboard_password.py` | `password_line_reader`, `store_basic_auth_writes_hash_never_password` |
| `tests/hermes_cli/test_web_sessions*.py` (ETag/304, mutation identity) | `sessions_list_etag_and_empty_store` |
| `tests/hermes_cli/test_web_config*.py` | `config_env_and_schema_routes`, `dashboard::routes_config::tests::*` |
| `tests/hermes_cli/test_web_cron*.py` | `cron_routes` (mutations via the owner's `cron.*` methods) |
| `tests/hermes_cli/test_web_sessions*.py` maintenance (import, delete-empty, bulk-delete, prune) | `maintenance_goes_through_the_owner` (owner `sessions.*` methods; the dashboard never writes `state.db`) |
| `tests/hermes_cli/test_web_ops*.py` (pairing, webhooks, hooks, memory, logs) | `logs_memory_pairing_hooks_webhooks`, `dashboard::routes::tests::log_tail_filters` |
| `tests/hermes_cli/test_chat_ws*.py` (upgrade auth) | `gated_mode_login_cookie_and_ws_ticket`, `loopback_ws_token_admission` |

## Own tests (Rust-only paths)

| Path | Rust test |
|---|---|
| Web UI disabled (exact text, no download, no listener) | `dashboard::tests::webui_disabled_refuses_without_download_or_listener` |
| Web UI download: SHA-256 mismatch aborts, nothing extracted (local server) | `dashboard::webui::tests::sha_mismatch_aborts_without_extracting` |
| Web UI download + extract (top-level folder unwrapped), no re-download | `dashboard::webui::tests::download_verifies_and_extracts`, `checksum_lookup` |
| SPA serving + injected globals, no token injection | `spa_static_serving_with_injected_globals` |

Deliberate deviation (no test, by decision): the launch link is printed when stdout is a TTY
(upstream rule) **and** whenever `--no-open` is passed, so headless runs (`dashboard --no-open`)
still show the one-use link.

## Internal (not translated)

Upstream api_server tests that pin Python-internal machinery (aiohttp executors, drain counters,
media leases, room grants/hosted rooms, NAS cron-fire JWT, Bot Chat hand-off, Kanban/Slack wakes,
plugin handlers) have no counterpart surface here; see `docs/PARITY.md` for the related `out`/`skipped` rows.
