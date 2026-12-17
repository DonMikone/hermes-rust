# Test map

How every Go test file of the port blueprint (`umi008/hermes-agent-go` @ 2b8d070e) and every upstream test file named in the inventories (`NousResearch/hermes-agent` @ b071c23b) maps to Rust tests, or why it is not translated. Checked by `scripts/testmap-check.sh`.

## hermes-agent compression (`crates/hermes-agent/src/compress`)

Fixture: `crates/hermes-agent/tests/fixtures/compress_upstream.json`, dumped by `tests/fixtures/dump_compress.py`
against upstream @ pin (real `ContextCompressor.compress` with a stubbed `call_llm`).

| Source | Rust test | Notes |
|---|---|---|
| Go `internal/compress/compress_test.go::TestThresholdTokens` | `compress::threshold_tokens` | |
| Go `TestEstimateTokens` | `compress::text::tests::estimate_tokens_matches_upstream_table` (unit) | |
| Go `TestCompressSummarizesMiddle` | `compress::compress_summarizes_middle` | upstream drift: lean mode sends role-typed turns (`context_compressor_typed_input.py`), not `[TOOL RESULT c1]: …` text |
| Go `TestCompressFallsBackDeterministically` | `compress::compress_falls_back_deterministically` | + cooldown gate |
| Go `TestCompressTooShort` | `compress::compress_too_short` | no-op = `insufficient_messages` |
| Go `TestSanitizeToolPairs` | `compress::sanitize_tool_pairs_drops_orphans` | |
| Go `TestPlaceMergesWhenNoRoleFits` | `compress::upstream_parity_*` | placement is internal; covered by the parity outputs (role choice + merge) |
| Go `TestSummaryTimeoutFallsBack` | `compress::summary_timeout_aborts_preserving_history` | upstream drift: a timeout is a terminal network failure → abort; + 60 s ladder rung |
| Go `prompts.json` (stale) | `compress::upstream_parity_*` requests | upstream drift: system/user split, section template, typed turns; compared byte-for-byte |
| `tests/agent/test_context_compressor*.py`, `_summary_roles`, `_task_heading`, `_temporal_anchoring`, `_zero_user_provenance`, `test_compress_focus`, `test_compaction_recovery_pointers` | `compress::upstream_parity_{lean_and_iterative,legacy_tail,focus_and_recovery_footer,fallback,zero_user_session}` | whole request + whole output vs upstream run |
| `_small_ctx_threshold_floor`, `_tail_threshold_share`, `test_compression_config_defaults` | `compress::upstream_parity_thresholds_and_budgets` | |
| `test_per_model_compression_threshold` | `compress::model_thresholds_longest_and_scoped_key_wins` | |
| tool-result stub tests (`test_context_compressor_tool_summaries`-class) | `compress::upstream_parity_tool_result_stubs` | |
| `model_metadata` estimate tests | `compress::upstream_parity_message_token_estimate` | |
| `test_compaction_anti_thrash.py` | `compress::ineffective_compactions_trip_the_breaker_durably`, `structural_no_op_backs_off_until_the_transcript_grows` | |
| `test_auxiliary_compression_timeout_floor.py` / cooldown tests | `compress::failure_cooldown_is_persisted_and_merge_maxed` | floor itself lives in hermes-llm |
| `test_in_place_compaction` | `compress::commit_in_place_archives_old_rows_and_keeps_session_id`, `commit_in_place_holds_the_compression_lease` | |
| `tests/contracts/conversation/test_lineage*.py` (rotation side) | `compress::commit_rotation_publishes_lineage_child` | lineage reads themselves: hermes-state testmap |
| would-grow guard | `compress::commit_refuses_a_growing_transcript` | |
| `test_compress_*` manual / `partial_compress` | `compress::parse_compress_args_forms`, `compress_now_partial_keeps_verbatim_tail` | |
| `test_413_compression`, `test_compress_context_progress_timeout`, `test_compaction_events`, `test_post_compaction_hook`, `test_compaction_prompt_rebuild` | AgentLoop testmap | orchestration/fire sites live in the loop |
| codex/native/relay/micro/prepared/offload/archive/fence/worker tests | — | skipped: out of scope or ponytail (see `src/compress/mod.rs` header) |

## hermes-agent hooks (`crates/hermes-agent/src/hooks`)

| Source | Rust test | Notes |
|---|---|---|
| Go `internal/hooks/hooks_test.go::TestSplitCommandMatchesUpstream` | `hooks_upstream::split_command_matches_upstream` | POSIX + Windows columns |
| Go `internal/hooks/hooks_test.go::TestEvaluateMatchesUpstream` | `hooks_upstream::evaluate_matches_upstream` | all 224 cases (pre_tool_call, post_tool_call, pre_llm_call, pre_verify × fail_closed) |
| Go `internal/hooks/hooks_test.go::TestParse` | `hooks_runtime::parse` | upstream drift: `pre_compress` is no longer a valid event (`hermes_cli/plugins.py:114`) |
| Go `internal/hooks/hooks_test.go::TestConsent` | `hooks_runtime::consent_allowlist_reading` | |
| Go `internal/hooks/hooks_test.go::TestWrapPayloadsAndModify` | `hooks_runtime::payloads_delivered_and_modify_merged` | payload separators/order follow upstream `json.dumps` |
| Go `internal/hooks/hooks_test.go::TestWrapBlocks` | `hooks_runtime::blocks_and_timeouts` | approve gate itself lives in the loop (AgentLoop) |
| Go `internal/hooks/hooks_test.go::TestWrapWithoutHooks` | — | wiring only |
| Go `internal/hooks/hooks_test.go::TestObserverFields` | — | post_tool_call status fields are built at the loop's fire site (AgentLoop) |
| Go `lifecycle_test.go::TestLifecycleTurnPayloads` | `hooks_runtime::pre_llm_call_context_and_blocks`, `observer_payload_shape_for_lifecycle_events` | kwargs built by the loop |
| Go `lifecycle_test.go::TestLifecycleSubagentPayloads` | `hooks_runtime::observer_payload_shape_for_lifecycle_events` | |
| Go `lifecycle_test.go::TestLifecycleNilWithoutLifecycleSpecs` | — | Go-only wrapper type |
| fixture `hooks_upstream.json` entries/blocks/payloads/valid_hooks/constants | `hooks_upstream::{entries,blocks,payloads}_match_upstream`, `event_lists_and_constants_match_upstream`, `stdin_bytes_use_python_separators` | |
| `tests/agent/test_shell_hooks.py` (parse, matcher, aggregation, payload, modify, fail_closed, exit codes, run_once, routed home) | `hooks_runtime::{parse,matcher_whitespace_and_alternation,python_only_event_refused_without_marking_incomplete,parse_response_dialects,aggregation_precedence,double_registration_once_but_matchers_separate,exit_2_on_observer_event_does_not_block,run_once_reflects_production_path,hook_child_sees_routed_home,blocks_and_timeouts}` + fixture | Windows-shebang tests: Windows-only code path, not run on unix CI; multiplex secret scrub: skipped (no multiplex yet) |
| `tests/agent/test_shell_hooks_consent.py` | `hooks_runtime::{unconsented_hooks_are_skipped_without_tty_or_opt_in,opt_ins_record_approval,record_approval_keeps_unknown_keys_sorted_private_and_replaces_duplicates,tilde_script_mtime_and_executable_checks}` | TTY prompt itself not automated (needs a pty) |
| `tests/agent/test_shell_hooks_tree_kill.py` | `hooks_runtime::{timeout_kills_descendants_and_hook_leads_own_group,successful_hook_preserves_detached_helpers,spawn_errors}` | |
| `tests/gateway/test_shell_hook_resync.py`, `test_hook_consent_resync.py` | `hooks_runtime::sync_registers_new_and_unregisters_revoked` | |
| `hermes_cli/plugins_dispatch.py` timeout contract | `hooks_runtime::{dispatcher_timeout_blocks_pre_tool_call_and_suppresses,subagent_stop_runs_on_the_caller_without_dispatcher_timeout}` | |
| `tests/agent/test_hook_output_spill.py` | `hooks_runtime::{spill_config_defaults_and_coercion,spill_under_cap_unchanged_and_oversized_preview}` | |
| `tests/agent/test_outbound_webhooks.py` | `hooks_outbound::*` | profile-scoped `secret_env` under multiplex: skipped (process env only) |
| own: allowlist flock | `hooks_runtime::{concurrent_allowlist_writes_lose_nothing,concurrent_allowlist_writes_interoperate_with_python}` | Python half runs when `/tmp/hermes-py` + `/tmp/hermes-upstream` exist |
| `test_pre_llm_block_hook*.py`, `test_post_compaction_hook.py`, `test_subagent_stop_hook.py`, `test_verify_hooks.py`, `test_auxiliary_hooks.py`, session/gateway hook fire-site tests | AgentLoop / AgentCompress / gateway testmaps | fire sites are owned by the callers |

## hermes-agent (loop, prompt, subagents, review, titles)

Compression: `hermes-agent-compress.md`. Hooks: `hermes-agent-hooks.md`.
Loop tests run against the scripted OpenAI-compatible mock in `crates/hermes-agent/tests/common/mod.rs`.

| Source | Rust test | Notes |
|---|---|---|
| Plan verification: memory index truncation (okf + sqlite, 200 articles, limit 4400) | `memory_prompt::{okf,sqlite}_index_is_truncated_with_overflow_line` | built through `prompt::build` |
| Plan verification: concise mode | `concise_prompt::{concise_block_follows_soul_exactly,concise_block_absent_when_off}` | |
| Plan verification: mock-provider loop | `loop_mock::{text_turn_streams_and_persists,parallel_tool_batch_keeps_call_order,interrupt_mid_stream_stops_the_turn,steer_lands_after_the_tool_results,rate_limit_switches_to_fallback,max_iterations_asks_for_a_summary}` | state.db rows + `schema_version` 35 checked |
| Go `internal/agent/agent_test.go::TestRun` | `loop_mock::text_turn_streams_and_persists`, `loop_mock::parallel_tool_batch_keeps_call_order` | |
| Go `agent_test.go::TestParallelToolsKeepOrderAndErrors` | `agent_go::parallel_tools_keep_order_and_errors`, `planner::tests::*` | |
| Go `agent_test.go::TestSteerInjectsBetweenIterations` | `loop_mock::steer_lands_after_the_tool_results`, `control::tests::*` | |
| Go `agent_test.go::TestCancelDuringBackoff` | `agent_go::cancel_during_backoff` | |
| Go `agent_test.go::TestHistoryIsAppendOnly`, `TestHistorySeedsPriorConversation` | `agent_go::history_is_append_only_and_resumes` | resumed session reuses the stored system prompt |
| Go `agent_test.go::TestJitteredBackoff` | hermes-llm `retry` tests | backoff lives in hermes-llm |
| Go `agent_test.go::TestOnMessageAndUsageEvents` | `loop_mock::text_turn_streams_and_persists` (deltas) | |
| Go `agent_test.go::TestCompressorShrinksHistoryBeforeCall`, `TestCompressorFailuresAreCappedAndNonFatal` | `compress::*` (AgentCompress) | loop side: `compaction.rs` |
| Go `agent_test.go::TestRewindAndReset`, `continuation_test.go::TestRewindReturnsTypedTextAfterInjection` | — | rewind/reset are session commands in the gateway/CLI, not the loop |
| Go `agent_test.go::TestOutcomeMapsRunEndings`, `turnhooks_test.go::TestTurnEndReasons` | `turn::tests::*`, `TurnResult::status` covered in `loop_mock` / `agent_go` | |
| Go `agent_test.go::TestRetryAfterHonored` | `agent_go::retry_after_without_fallback_retries_primary` | |
| Go `continuation_test.go::TestLengthContinuation`, `TestLengthContinuationCaps` | `agent_go::length_continuation_joins_parts`, `turn::tests::*` | cap = 4 continuations (upstream) |
| Go `fallback_test.go::TestFallbackOnRateLimitIsImmediateAndArmsCooldown` | `loop_mock::rate_limit_switches_to_fallback` | cooldown bookkeeping in hermes-llm `fallback` tests |
| Go `fallback_test.go::TestServerErrorsFallBackAfterRetriesWithoutCooldown` | `agent_go::server_errors_fall_back_after_retries` | |
| Go `fallback_test.go::TestBadRequestDoesNotFallBack` | `agent_go::{bad_request_falls_back_without_retrying_primary,bad_request_without_fallback_fails_once}` | upstream drift: `agent/turn_api_error.py:383` |
| Go `fallback_test.go::TestPrimaryRestoredNextTurnAfterCooldown`, `TestChainAdvancesAndSkipsTheCurrentBackend`, `TestExhaustedChainReturnsTheLastError`, `TestNoFallbacksKeepsRetryBehavior`, `TestServedNamesTheActiveRoute` | hermes-llm `fallback` tests; `loop_mock::rate_limit_switches_to_fallback` (served route) | chain state machine lives in hermes-llm |
| Go `toolargs_test.go::TestInvalidToolArgumentsAreNotExecuted`, `TestTruncatedToolCallIsNotExecuted` | `agent_go::invalid_tool_arguments_are_not_executed` | upstream drift: unparseable streamed args are a truncated call (`turn_tool_validation.py:216`) |
| Go `toolargs_guard_test.go::TestGuard_*` | `agent_go::invalid_tool_arguments_are_not_executed`, `tools_exec::tests::*` | Go-only refusal counter; upstream has the truncation (4) / invalid-JSON (3) ladders instead |
| Go `turnhooks_test.go::TestTurnHooksOrderAndContextInjection`, `TestTurnHooksEmptyContextLeavesMessage` | `hooks_runtime::pre_llm_call_context_and_blocks` (AgentHooks) | loop applies context as `api_content` |
| Go `internal/prompt/prompt_test.go` | `prompt::tests::*`, `prompt::context_files::tests::*` | drift notes inline |
| `tests/agent/test_prompt_builder*.py` (contract) | `prompt::tests::*`, `concise_prompt::*`, `memory_prompt::*` | |
| `tests/agent/test_subagent*.py` (prompt, task message) | `subagent::tests::*` | spawn/list/steer/stop via mock: not covered (needs multi-agent script) |
| `tests/agent/test_background_review*.py` (digest, action summary) | `review::tests::*` | |
| `tests/agent/test_title_generator*.py` (derive, extract, clean, guards) | `title::tests::*` | |
| `tests/agent/test_budget*.py`, `test_iteration_budget*.py` | `budget::tests::*` | |
| `tests/agent/test_think_scrubber*.py` | hermes-llm `think` tests; `reasoning::tests::*` | |
| `tests/agent/test_stall_guards*.py`, `test_intent_ack*.py` | `guards::tests::*` | |
| `tests/run_agent/*` (internal) | — | Python object wiring; behaviour covered by the loop tests above |
| `tests/hermes_cli/test_goals.py`, `test_goal_dispatch.py`, `test_goal_gates.py` (contract parts) | `goals::tests::{contract_parsing_and_rendering, judge_reply_parsing_is_fail_open, state_round_trips_through_state_meta, evaluate_after_turn_verdicts, failing_gate_short_circuits_the_judge, goal_command_surface, kick_prompt_points_at_a_repasted_goal}` | judge injected as `JudgeFn` |
| `tests/hermes_cli/test_goal_judge_delegations.py`, `test_goal_judge_timeout_config.py`, `test_goals_db_bootstrap_off_loop.py` | not translated | delegation count is 0 at the owner (ponytail); store bootstrap is Python-specific |
| `tests/hermes_cli/test_loops.py` (contract parts) | `loops::tests::{interval_tokens_and_args, dispatch_sets_and_controls_a_loop, ticks_fire_complete_and_stop, a_stale_claim_never_overwrites_a_newer_row}` | |
| `tests/hermes_cli/test_loops_heartbeat_form.py` | not translated | legacy `heartbeat:<sid>` rows are not driven by hermes-rs (ponytail) |
| `tests/agent/test_review_engine.py` | `review_engine::tests::{snapshot_keeps_recent_text_turns_only, review_task_layout, dispatch_note_and_review_text}`, `tests/aux_routes.rs::review_runs_on_auxiliary_review_and_btw_on_auxiliary_side_question` | `auxiliary.review` routing (direct endpoint / provider / model-only) |
| `tests/agent/test_side_question.py` (snapshot trim, transcript render) | `side_question::tests::fork_snapshot_ends_on_a_finished_assistant_turn` | `test_side_question_lease.py`, `_request.py`: Python fork lease internals, not translated |
| `/btw` fork routing (`background_review.py::_resolve_review_runtime` for `auxiliary.side_question`), `session.create {checkpoints}` launch override | `tests/aux_routes.rs::{review_runs_on_auxiliary_review_and_btw_on_auxiliary_side_question, unrouted_review_inherits_the_parent_and_checkpoints_follow_the_launch_flag}` | own edge tests over the mock provider |

## hermes-api (`crates/hermes-api`)

Upstream @ `b071c23b` (`gateway/platforms/api_server*.py`, `hermes_cli/web_server*.py`,
`hermes_cli/web_routers/*`, `hermes_cli/dashboard_auth/*`, `hermes_cli/dashboard_password.py`) is the
spec. Go `internal/apiserver` is translated where its scenario still applies; the API server runs on
the owner's session authority (turns are canonical admissions), so Go's backend-session seams map onto
`api::turn` + the scripted agent in `api::testing`.

### Go tests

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

### Upstream contract tests (logical translation)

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

### Own tests (Rust-only paths)

| Path | Rust test |
|---|---|
| Web UI disabled (exact text, no download, no listener) | `dashboard::tests::webui_disabled_refuses_without_download_or_listener` |
| Web UI download: SHA-256 mismatch aborts, nothing extracted (local server) | `dashboard::webui::tests::sha_mismatch_aborts_without_extracting` |
| Web UI download + extract (top-level folder unwrapped), no re-download | `dashboard::webui::tests::download_verifies_and_extracts`, `checksum_lookup` |
| SPA serving + injected globals, no token injection | `spa_static_serving_with_injected_globals` |

Deliberate deviation (no test, by decision): the launch link is printed when stdout is a TTY
(upstream rule) **and** whenever `--no-open` is passed, so headless runs (`dashboard --no-open`)
still show the one-use link.

### Internal (not translated)

Upstream api_server tests that pin Python-internal machinery (aiohttp executors, drain counters,
media leases, room grants/hosted rooms, NAS cron-fire JWT, Bot Chat hand-off, Kanban/Slack wakes,
plugin handlers) have no counterpart surface here; see `docs/PARITY.md` for the related `out`/`skipped` rows.

## hermes-cli TUI (`crates/hermes-cli/src/tui`, `src/skin.rs`)

The upstream TUI is the Ink app (`ui-tui/`, TypeScript/vitest); hermes-rs ships its own ratatui
TUI as a client of the owner (`hermes-gateway-v1`). Vitest suites are not translated 1:1; the
behaviours below are ported where the Rust TUI implements them. Wire-level TUI contract tests
(`tests/tui_gateway/*`) belong to the hermes-gateway testmap.

| Source | Rust test | Notes |
|---|---|---|
| Go `cmd/hermes-go/tui_test.go::TestTUIServesTheUpstreamWire` | — | superseded: Go launched the Ink client against its own WS server; hermes-rs is a native client of the owner (wire covered by hermes-gateway `ws`/`client` tests) |
| Go `tui_test.go::TestTUIRejectsAMissingClientBuild` | — | superseded: no Ink build to locate |
| `ui-tui/src/__tests__/approvalAction.test.ts` | `tui_keys::approval_number_keys_esc_and_enter`, `approval_reduced_choice_sets` | Esc/Ctrl+C deny, 1..n quick pick, out-of-range no-op, Enter, clamped arrows, reduced/Smart-DENY sets, gateway `choices` as contract |
| `approvalTell.test.ts`, `approvalTellRender.test.tsx` | `tui_render::approval_dialog_renders_choices_and_answers_by_number`, `tui_keys::approval_tell_escape_returns_to_choices` | steer then plain deny; Esc returns to the choices |
| `approvalPromptPaging.test.tsx` | `tui_keys::approval_long_command_pages_with_v` | 10-line pages, `v` wraps |
| `prompt.test.ts` / `clarifyTranscript.test.ts` (clarify parts) | `tui_render::clarify_dialog_offers_choices_plus_other`, `tui_keys::clarify_multi_select_answers_json_list_and_esc_cancels` | "Other" row, JSON list for multi-select, Esc leaves typing then cancels with `""` |
| `useCompletion.test.ts` | `tui_render::slash_autocomplete_popup_and_tab_completion` | candidates come from the shared `slash::complete` (REPL testmap covers the matcher) |
| `statusRule.test.ts` (context collapse) | `tui_keys::status_line_collapses_context_on_narrow_terminals` | width-budgeted cwd/battery/latency segments not ported (ponytail: not shown) |
| `activeSessionSwitcher.test.ts` | `tui_keys::session_switcher_filters_and_resumes` | filter + resume |
| `streamingMarkdown.test.ts` | `tui_render::streaming_message_renders_markdown_with_cursor_then_settles` | markdown itself: REPL testmap (`markdown.rs`) |
| `theme.test.ts`, `themeBoot.test.ts` | `tui_render::user_skin_colors_status_bar_and_prompt_symbol`, `skin::tests::*` | skin engine = `hermes_cli/skin_engine.py` (user YAML over default, invalid sections ignored, palette `@` fallbacks) |
| `useInputHandlers.test.ts`, `textInput*.test.ts` | `tui_keys::ctrl_c_clears_then_interrupts_or_quits`, `multiline_input_and_history_navigation`, `composer::tests::editing_respects_char_boundaries_and_lines` | Ctrl+C clear → interrupt → exit, Ctrl+D on empty, trailing `\`, Alt+Enter, history with draft restore |
| event handling (`useSessionLifecycle*`, `inkIdleSessionInfoStamp`, `canonicalSessionControls`) | `tui_state::*` (7 tests) | deltas + segment boundary, complete without stream, seq/epoch dedupe, foreign session, tool lifecycle + failure, approval settle/cancel, replay gap, usage/title/subagents, snapshot projection |
| tool panel rendering | `tui_render::tool_panel_shows_running_then_result` | |
| remaining `ui-tui/src/__tests__/*` | — | skipped: Ink/React internals, desktop/billing/voice/pets/connectors/kanban/rooms surfaces (out of scope), IME, mouse selection/clipboard (ponytail: no mouse capture) |

## hermes-cli (non-TUI)

| Source | Rust test | Status |
|---|---|---|
| Go `cmd/hermes-go/version_test.go` (`TestModuleVersion`) | `version::tests::version_line_format`, `tests/cli_e2e.rs::version_does_not_touch_home` | translated (format is upstream's `--version` with the hermes-rs build line) |
| Go `run_test.go` (`TestVersion`, flag parsing) | `cli::tests::parses_upstream_spellings`, `cli::tests::tree_is_consistent`, `lib::tests::version_flag_only_at_top_level`, `lib::tests::chat_flags_inherit_top_level` | translated |
| Go `tui_test.go` (launch selection) | `lib::tests::tui_precedence` | translated to upstream `_resolve_use_tui` precedence |
| Go `repl_test.go` (slash dispatch, history) | `slash::tests::*`, `history::tests::*`, `repl::tests::*` | translated (registry is upstream's full table) |
| Go `chat_session_test.go` (one-shot exit, session flow) | `chat::tests::*`, `tests/cli_e2e.rs::chat_one_shot_through_the_owner` | translated; turns run through the owner |
| Go `cmd/hermes-go/approval_test.go` (prompt answers) | `repl::tests::approval_input_maps_to_offered_choices`, `clarify_number_picks_choice` | translated |
| Go `cron_test.go` | `hermes-cron` crate tests; CLI mutations go through owner verbs (`cron.*`) | covered by hermes-cron / hermes-gateway |
| Go `doctor_test.go` | — | not translated: Go checks differ; doctor output is exercised manually |
| Go `cmd/hermes-go/hooks_test.go` | `cmd::hooks::tests::default_payloads_cover_tool_events`; hook engine in hermes-agent tests | partial |
| Go `mcp_test.go` | hermes-mcp crate tests | covered there |
| Go `serve_test.go` | hermes-api crate tests | covered there |
| Go `cmd/hermes-go/{skills,delegate,compress,fallback,gateway}_test.go` | hermes-tools / hermes-agent / hermes-llm / hermes-gateway tests | covered in owning crates |
| upstream `tests/hermes_cli/test_commands.py`, `test_slash_dispatch_table.py`, `test_cli_prefix_matching.py` | `slash::tests::resolution_table`, `retired_names_answer_a_notice`, `registry_invariants`, `prefix_expansion_prefers_unique_shortest`, `unknown_command_suggests_close_match`, `completion_names_aliases_and_subcommands`, `help_lists_usage_and_aliases` | translated |
| own: setup answers → config diff | `setup::tests::*` | new |
| own: markdown renderer | `markdown::tests::*` | new |
| own: webhook CLI, logs filters, sessions formatting | `cmd::webhook::tests::*`, `cmd::logs::tests::*`, `cmd::sessions::tests::*` | new |
| plan Verification §3 | `tests/cli_e2e.rs` (YAML 1.1 `off`, one-line `config set`, `memory backend okf --import`, dashboard disabled, `chat -q`/`-z` against an inline mock provider, `state.db` v35) | new |

## hermes-core

Upstream @ b071c23b (`tests/hermes_cli/**`, classified per `inv-InvCoreConfig.md` §5) and Go `internal/home`, `internal/config` @ 2b8d070e. Rust tests live in `crates/hermes-core/tests/` unless a `src/` path is given. Fixtures: `tests/fixtures/yaml11_cases.json` (tools/fixtures/dump_yaml11.py), `config_defaults.json` (dump_config.py), `i18n.json` (dump_i18n.py); `tests/fixtures/config_corpus/` holds `cli-config.yaml.example` and the `COMMENTED` config of `test_config_yaml_comment_preservation.py`, copied verbatim (upstream ships no other config fixtures under `tests/`).

### Go port

| Go test file | Rust location | Notes |
|---|---|---|
| `internal/home/home_test.go` | `home.rs` (`test_default`, `test_root_of`, `test_normalize_profile_name`, `test_resolve`, `test_resolve_hermes_home_env`) | upstream drift: named profiles must be live (identity marker, no tombstone — `hermes_constants.py:497`); sticky-stale text is upstream's (`main.py:487`); `normalize_profile_name` only lowercases, the grammar is `validate_profile_name` (`profiles.py:372-418`); `-p` with an invalid value exits 2 (`_parser.py:426`). |
| `internal/config/config_test.go` | `config.rs` (`test_deep_merge`, `test_expand_env`, `test_parse`, `test_load`, `test_load_missing_file_gives_defaults`) | upstream drift: version warning wording is the plan's (`config.yaml is version N; current is 57 …`). `TestDeepMergeDoesNotMutateBase`: not translated — `deep_merge` takes `&mut base` by signature (tautology in Rust). `TestAsInt`: no Rust counterpart (Go-only coercion helper; `Config::get_i64` is typed). |
| `internal/config/env_test.go` | `dotenv.rs` (`test_parse_dotenv`, `test_parse_dotenv_skips`, `test_parse_dotenv_latin1`, `test_load_dotenv_and_overlay`) | upstream drift: python-dotenv decodes `\n` inside double quotes and drops an unterminated quote as a parse error (`dotenv/parser.py`). |
| `cmd/hermes-go/doctor_test.go`, `version_test.go`, `run_test.go::TestVersion` | hermes-cli (Wave 4) | doctor / `--version` are CLI surfaces. |

### Upstream contract tests

| Upstream test file | Rust location | Notes |
|---|---|---|
| `test_apply_profile_override.py` | `home.rs` (`missing_sticky_profile_allows_recovery_commands`, `missing_profile_still_blocks_other_or_explicit_commands`, `profile_home_spelled_with_dotdot_is_trusted_as_is`, `supervisor_markers_skip_the_sticky_profile`, `scan_profile_flag_rules`) | Desktop-SSH and s6 `gateway run` skips are out (desktop/s6 not ported); systemd/launchd marker export belongs to the gateway unit generator; the sudo invoker branch is implemented (`Resolver::sudo_profile_home`) but needs root to test. |
| `test_data_dir_suffix.py` | `home.rs::{test_default, data_dir_suffix_is_literal_and_feeds_the_root}` | |
| `test_deleted_profile_tombstone.py` | `home.rs::{liveness_requires_identity_and_no_tombstone, resolve_reports_an_unfinished_delete, list_profile_names_skips_ghosts_dotdirs_and_bad_names}` | Delete/rename flows themselves are `hermes profile` (hermes-cli). |
| `test_retired_profile_home_guard.py` | `home.rs::mkdir_never_materializes_a_deleted_or_missing_named_home` | Python's `sys.addaudithook` guard has no Rust analogue; every Rust home mkdir goes through `mkdir_under_hermes_home`. |
| `test_profile_id_grammar_owner.py` | `src/constants.rs::profile_id_grammar`, `home.rs::test_normalize_profile_name` | |
| `test_parser_help_home.py`, `test_argparse_flag_propagation.py`, `test_top_level_value_flags_parity.py` | hermes-cli | Parser surface; core exports `TOP_LEVEL_VALUE_FLAGS` for `scan_profile_flag`. |
| `test_home_init_soul_symlink.py` | `home.rs::{soul_seed_replaces_a_dangling_or_cyclic_link_instead_of_writing_through_it, ensure_hermes_home_creates_skeleton_and_seeds_soul}` | |
| `test_ensure_hermes_home_memo.py` (contract part) | `home.rs::ensure_hermes_home_refuses_a_missing_named_profile` | Tombstone check runs before the memo. |
| `test_ensure_hermes_home_uid.py` | not translated | `HERMES_UID`/`HERMES_GID` chown needs root; implemented in `fsutil::secure_dir`. |
| `test_home_directory_diagnostics.py` | `home.rs::ensure_hermes_home_reports_an_unavailable_directory_link` | |
| `test_dotenv_parser.py` (first 6 cases) | `dotenv.rs::{bare_key_after_assignment_preserves_prior_value, bare_key_does_not_mask_lookup_env, empty_assignment_does_override_lookup_env, bom_latin1_multiline_and_same_size_rewrite, outside_env_reads_tracks_external_refs, utf16_dotenv_decodes_with_universal_newlines}` | Routed-profile secret-scope parity cases belong to hermes-agent's secret scope. |
| `test_env_loader.py` | `dotenv.rs::{test_load_dotenv_and_overlay, managed_env_layers_last_and_launch_only_keys_are_skipped, op_env_never_overrides_and_waits_for_a_missing_token}` | Project `.env` layer is out (inventory §4); external secret sources and per-turn reload bookkeeping are Python-process internals. |
| `test_env_loader_self_reference.py` | not translated | Python reloads `.env` many times per process and peels earlier passes; hermes-rs resolves the layers once against the launch environment (`hermes_dotenv_assignments`). |
| `test_env_sanitize_on_load.py` | `dotenv.rs::{sanitize_keeps_concatenated_text_as_value_data, sanitize_rewrites_utf16_trims_lines_strips_nul_and_leaves_utf32}` | |
| `test_env_write_normalization.py` | `dotenv.rs::save_env_value_drops_only_what_each_value_cannot_hold` | Bitwarden token case is out (secret plugins). |
| `test_remove_env_value_multiline.py` | `dotenv.rs::{a_multiline_assignment_goes_whole_and_a_look_alike_line_stays, only_a_look_alike_line_inside_a_multiline_value_is_not_an_assignment, a_multiline_env_that_is_not_utf8_is_refused_only_with_an_assignment_to_remove, a_plain_env_takes_the_line_by_line_path, a_quoted_name_the_loader_reads_is_removed_whole}` | Dashboard password case → hermes-api. |
| `test_env_writer_launch_only.py` | `dotenv.rs::writer_denylist_and_name_rules`, `process_env.rs` | |
| `test_env_write_race.py` | `dotenv.rs::concurrent_writers_do_not_lose_keys`, `src/fsutil.rs::lock_times_out_while_held` | |
| `test_config.py` | `config.rs` (load/save/round-trip/parse-failure/null-section/agent-section/save-integrity tests), `home.rs` (SOUL seeding) | Migration, provider-compat and denylist-per-OS cases: migrations are out; provider helpers live in hermes-llm. |
| `test_config_env_expansion.py`, `test_config_env_refs.py`, `test_config_env_ref_parity.py` | `config.rs::{test_expand_env, save_restores_env_templates_for_unchanged_values, test_load}` | |
| `test_config_backups.py` | `config.rs::{good_backups_are_deduplicated_and_rotated, legacy_backup_siblings_are_swept_into_the_backups_dir, pre_shrink_backup_only_for_large_files_losing_anchor_or_half_the_keys}` | |
| `test_config_lkg_backup.py` | `config.rs::last_known_good_is_retained_within_process_then_from_backup` | |
| `test_config_save_integrity.py` | `config.rs::{empty_read_refuses_to_clobber_a_file_that_filled_meanwhile, additive_write_refuses_omissions_and_replace_allows_them, merge_existing_preserves_sections_on_partial_write}` | |
| `test_config_yaml_comment_preservation.py` | `config_corpus.rs` (5 writer tests + corpus round trip) | Migration writer case is out; the static PyYAML guard is Python-only. |
| `test_config_write_permissions.py`, `test_config_copy_permissions.py` | `config.rs::{writes_preserve_group_bits_but_drop_world_bits, save_roundtrip_strips_defaults_and_keeps_explicit_paths, good_backups_are_deduplicated_and_rotated}` | |
| `test_config_read_guard.py`, `test_config_strict_read.py` | `config.rs::{set_and_unset_refuse_an_unparseable_or_non_mapping_config, save_refuses_to_overwrite_an_unreadable_config, corrupt_config_is_backed_up_and_left_untouched}` | No strict-read cache in Rust (one parse per write). |
| `test_config_agent_section.py` | `config.rs::{non_mapping_agent_section_reads_as_defaults, legacy_root_max_turns_moves_under_agent, effective_is_user_plus_env_with_no_defaults}` | |
| `test_config_dotted_key_names.py` | `config.rs::{set_respects_dotted_literal_keys, nested_helpers_follow_upstream_navigation}` | |
| `test_config_set_coercion.py`, `test_config_set_list_values.py`, `test_set_config_value.py` | `config.rs::{set_coerces_scalars_like_upstream, set_rejects_bad_keys_and_bad_literals, set_guards_sections_and_container_types, set_scalar_model_becomes_a_mapping_before_a_subkey, set_mirrors_terminal_keys_into_dotenv, set_preserves_comments_and_reports_the_destination}` | Secret-ref and stale-route notices need the provider registry (hermes-cli wires them). |
| `test_config_set_platforms_redirect.py` | `config.rs::set_redirects_platform_display_and_gateway_platform_keys` | |
| `test_config_put_unset.py` | `config.rs::unset_removes_and_prunes_empty_parents` | |
| `test_config_platform_env_routing.py` | `config.rs::set_routes_env_shaped_keys_to_dotenv` | Credential-pool rotation is out. |
| `test_config_redacted_credentials.py` | `config.rs::redacted_credential_masks_are_never_saved`, `dotenv.rs::redacted_masks_are_refused_for_credentials`, `src/config.rs::redacted_masks_are_detected` | |
| `test_config_runtime_keys.py`, `test_config_validation.py` | `config.rs::set_unknown_keys_warn_and_wrong_prefix_is_refused`, `src/config.rs::close_match_follows_difflib` | Plugin-declared keys are out (no Python plugins). |
| `test_config_effective.py` | `config.rs::{effective_is_user_plus_env_with_no_defaults, effective_broken_yaml_serves_last_good_and_fail_closed_raises}` | Cache/lock timing cases are Python internals. |
| `test_config_loader_e2e.py` | `config.rs::{test_load, yaml11_booleans_and_duplicates_follow_upstream}`, `yaml11.rs` | |
| `test_ignore_user_config_flags.py`, `test_managed_scope_config.py`, `test_managed_scope_env.py`, `test_managed_scope_cli_config.py` | `process_env.rs::process_environment_switches` | Flag parsing (`--ignore-user-config`, `--safe-mode`) is hermes-cli. |
| `test_noninteractive_config_guard.py` | `config.rs::noninteractive_runs_refuse_a_broken_config_with_a_backup` | |
| `test_config_unversioned_migration.py` (stamp reading) | `config.rs::version_messages_match_upstream` | |
| `test_config_edit_seed.py`, `test_show_config_credential.py`, `test_config_check_diagnostics.py` | hermes-cli | `config edit/show/check` surfaces; core supplies `redact_config_value`, `mask_secret`, `get_env_value`. |
| doctor contract files (`test_doctor*.py`), `test_version_command.py`, `test_version_info.py` | hermes-cli | |
| `tests/agent/test_prompt_builder.py` (context files), `test_context_file_sources.py`, `test_soul_md_profile_isolation.py` | hermes-agent | Prompt builder. |
| YAML 1.1 (`hermes_yaml.safe_load`) | `yaml11.rs::yaml11_cases_match_upstream` (all 97 fixture cases pass), `src/yaml_edit.rs` tests | Dates stay their text (Python `str(date)`); `.inf`/`.nan` become the strings `inf`/`-inf`/`nan` (JSON has no non-finite numbers). |
| i18n (`agent/i18n.py`) | `i18n.rs` (fixture: counts, normalization, sampled strings, missing-kwarg format, TUI sample), overlay + precedence tests | Plugin language packs are out. |

### Upstream internal tests (not translated)

| File(s) | Reason |
|---|---|
| `test_config_cache_signature.py`, `test_config_lock_free_cache_hit.py`, `test_read_raw_config_readonly.py`, `test_config_rmw_lock.py` | Python in-process caches/locks; Rust re-reads per call. |
| `test_config_backend*.py`, `test_config_worker_save_deletion.py` | Remote config backend and frozen safe-worker snapshots are Python plugins/out. |
| `test_config_migration_*.py`, `test_config_retired_key_migrations.py`, `test_config_stamp_independent_migrations.py` | Config migrations are out (`doctor --fix` points to upstream). |
| `test_web_*`, `test_profile_*` create/delete/rename/distribution/service | Dashboard / `hermes profile` commands (hermes-api, hermes-cli). |
| `test_doctor_web_dashboard_import.py`, `test_doctor_pm_store_probe.py`, `test_doctor_update_provenance.py`, `test_doctor_legacy_checkout.py`, `test_doctor_s6_supervision.py`, `test_doctor_relay_plugins.py`, `test_doctor_plugins_in_both_lists.py`, `test_doctor_bedrock_imds.py`, `test_doctor_azure_foundry_probe.py`, `test_doctor_npm*`, `audit_remedy`, `test_plugin_doctor_*` | Python/desktop/plugin-specific doctor checks (inventory §2f skips). |

### Regenerating `src/env_registry.rs`

```sh
cd /tmp/hermes-upstream && /tmp/hermes-py/bin/python - > <repo>/crates/hermes-core/src/env_registry.rs <<'EOF'
import sys; sys.path.insert(0,'.')
import warnings; warnings.simplefilter("ignore")
from hermes_cli.config import OPTIONAL_ENV_VARS, _EXTRA_ENV_KEYS
names = sorted(set(OPTIONAL_ENV_VARS) | set(_EXTRA_ENV_KEYS))
pw = sorted(k for k, v in OPTIONAL_ENV_VARS.items() if isinstance(v, dict) and v.get("password") is True)
# print the two sorted `&[&str]` constants REGISTERED_ENV / PASSWORD_ENV with the file header
EOF
```

## hermes-cron

Upstream @ b071c23b (`tests/cron/**`) and Go `internal/cron/*_test.go` @ 2b8d070e. Rust tests live in `crates/hermes-cron/tests/` unless a `src/` path is given. The inventories carry no cron test classification, so every upstream file below was classified here: **contract** (behaviour/format the Rust store must match) or **internal / out** (Python plumbing, out-of-scope subsystems, or the caller's hook side).

### Go port

| Go test file | Rust location | Notes |
|---|---|---|
| `internal/cron/schedule_test.go` | `go_schedule_store.rs::{test_parse_schedule, test_parse_schedule_naive_timestamp_uses_now_zone, test_next_run, test_grace, test_cron_expression_bounds}` | upstream drift: weekday phrases (`every monday 9am`), 6-field croniter expressions and named weekdays are accepted (`cron/jobs.py:735-816`); error texts are upstream's (`Invalid schedule '…'`). |
| `internal/cron/store_test.go` | `go_schedule_store.rs::{test_store_round_trip_preserves_unknown_keys, test_store_load_missing_file, test_store_add_update_remove, test_store_save_is_atomic, test_new_job}` | upstream drift: the envelope is rewritten as `{"jobs", "updated_at": now}` (`_stage_jobs_payload`), so `schema_version` is not kept; `ensure_dirs()` also creates `output/`. |
| `internal/cron/ticker_test.go` | `go_ticker.rs` (all nine tests) | upstream drift: tick lock is a flock (`scheduler.py:3945`), not a stale PID file; an expired one-shot is removed with a `missed ×1` ledger row (`missed_runs.retire_expired_oneshot`); run-now is an extra fire that keeps the pending slot (`cron/extra_fire.py`). |
| `cmd/hermes-go/cron_test.go` | not here | CLI surface: owned by `hermes-cli`. |

### Upstream contract tests (translated)

| Upstream test file | Rust location |
|---|---|
| `test_compute_next_run_dst.py` | `upstream_contract.rs::{compute_next_run_dst_transition_days_fire_at_9am_local, compute_next_run_full_year_walk_never_drifts, compute_next_run_fall_back_strictly_after}` |
| `test_estop.py` | `estop.rs::engaged_pause_dispatches_nothing_until_resume` |
| `test_duration_dst.py` | `upstream_contract.rs::duration_one_shot_and_interval_preserve_elapsed_time` |
| `test_due_scan_dst_fold.py` | `upstream_contract.rs::{due_scan_fold_one_interval_is_not_due_during_fold_zero, due_scan_fold_hour_timers_measure_real_elapsed_time}` |
| `test_catchup_policy.py` | `upstream_contract.rs::catchup_policy_preserves_grace_and_manual` |
| `test_last_failure_stamp.py` | `upstream_contract.rs::last_failure_stamp_contract` |
| `test_manual_run_extra_fire.py` | `upstream_contract.rs::{manual_run_keeps_the_scheduled_oneshot_and_it_still_fires, gateway_forwarded_trigger_restores_the_slot_at_claim_time, second_trigger_before_the_claim_keeps_the_original_slot, forwarded_recurring_run_survives_the_tick_advance}` |
| `test_atomic_paused_creation.py` | `upstream_contract.rs::{paused_creation_is_inert_until_operator_action, invalid_creation_is_rejected_without_writes}` (store half; tool dispatch is `hermes-tools`) |
| `test_claim_job_for_fire.py` | `upstream_contract.rs::claim_job_for_fire_contract`, `edge.rs::fire_fence_serializes_mark_job_run` |
| `test_terminal_job_rearm.py` | `upstream_contract.rs::{terminal_job_rearm_contract, recurring_error_state_self_heals}` |
| `test_recurring_wedge_selfheal.py`, `test_persisted_error_rearm_legality.py` | `upstream_contract.rs::recurring_error_state_self_heals` (logic: `src/due.rs::rearm_stale_error`) |
| `test_per_job_timezone.py`, `test_jobs_time.py`, `test_timezone.py`, `test_cron_next_run_profile_timezone.py` | `upstream_contract.rs::{per_job_timezone_east_of_profile_fires_on_time, per_job_timezone_next_run_lands_on_job_wall_clock_and_pin_validation}`, `src/schedule.rs` unit tests |
| `test_scheduled_occurrence.py`, `test_execution_ledger.py` | `upstream_contract.rs::completed_occurrence_blocks_a_second_fire`, `src/ledger.rs::tests` |
| `test_notepad.py` | `upstream_contract.rs::{notepad_contract, remove_job_clears_notepad_and_output}` (CLI cases: `hermes-cli`) |
| `test_cron_empty_payload.py`, `test_cron_explicit_empty_toolsets.py`, `test_cron_reasoning_effort.py`, `test_cron_no_agent.py`, `test_job_args.py` | `upstream_contract.rs::payload_and_toolset_validation` |
| `test_jobs.py` (repeat/name/ambiguity/schedule-edit cases) | `upstream_contract.rs::{ambiguous_name_reference_is_refused, schedule_kind_change_rederives_repeat}`, `go_schedule_store.rs`, `src/schedule.rs::tests` |
| `test_jobs_shrink_merge.py`, `test_jobs_crossprocess_lock.py` | `edge.rs::{concurrent_creates_never_drop_a_job, jobs_lock_is_a_cross_process_flock, corrupt_store_is_refused_not_overwritten}` |
| `test_file_permissions.py` | `go_schedule_store.rs::test_store_save_is_atomic` (0600 jobs.json) |
| `test_quota_hold.py` | `edge.rs::quota_hold_parks_past_the_window` |
| `test_unreachable_retry.py` | `edge.rs::unreachable_model_gets_the_bounded_rerun_ladder`, `upstream_contract.rs::due_scan_fold_hour_timers_measure_real_elapsed_time` |
| `test_cron_cancel.py`, `test_cron_cancel_bookkeeping.py` | `edge.rs::operator_cancel_books_cancelled_without_failure_streak` |
| `test_delivery_queue.py`, `test_delivery_outcome_writeback.py`, `test_queued_delivery_fencing.py` | `edge.rs::{agent_output_is_queued_delivered_and_settled, refused_delivery_records_delivery_failed}` |
| `test_cron_failure_deliver.py`, `test_cron_failure_notice_copy.py`, `test_cron_failure_summarizer_inactivity.py`, `test_cron_empty_turn_stays_silent.py`, `test_scheduler_turn_verdict.py` | `edge.rs::silent_runs_and_failure_lanes`, `src/notices.rs::tests` |
| `test_cron_explicit_target_inherits_origin_thread.py`, `test_mirror_origin_fallback.py`, `test_cron_non_push_origin.py` | `src/delivery.rs::tests` |
| `test_parallel_pool.py` | `edge.rs::max_parallel_jobs_bounds_concurrency` |
| `test_oneshot_grace_due_scan.py`, `test_misfire_backstop_oneshot_grace.py`, `test_missed_window_catchup.py`, `test_misfire_catchup.py` | `go_ticker.rs::{test_tick_retires_expired_one_shot, test_tick_catch_up_fires_missed_recurring_once}` |
| `test_stale_running_recovery.py`, `test_registration_ownership.py` (pending-slot half) | `edge.rs::unclaimed_pending_slot_is_restored_once` |
| `test_lifecycle_guard_*` (direct-pattern cases) | `src/lifecycle.rs::tests` |
| `test_wrap_response_override.py`, `test_scheduler_wrap_response.py` | `edge.rs::{agent_output_is_queued_delivered_and_settled, refused_delivery_records_delivery_failed}` |
| `test_owner_start_time_drift.py`, `test_dead_owner_claim_reclaim.py` | `src/procs.rs::tests` |

### Upstream tests not translated

| Upstream test files | Reason |
|---|---|
| `test_bot_chat_*`, `test_cron_bot_chat_*`, `test_cron_inbox_delivery.py`, `test_cron_room_delivery.py` | Desktop Bot Chat / Inbox / Rooms delivery lanes: targets resolve here (`src/delivery.rs`), sending is the gateway hook. |
| `test_canonical_*`, `test_live_firer_receipt_recovery.py`, `test_cron_recover_*`, `test_cron_journal_terminal_exits.py`, `test_cron_recovery*.py` | Admission journals / receipt recovery of the Python gateway authority (`scheduler_authority` journal files, `CronExecutionUnknown` pause, cross-process `submit` receipts): not ported. hermes-rs fires run in-process on the owner, so there is no lost-receipt window to recover from (`ponytail` in `jobs.rs::mark_job_run`). |
| `test_restart_safe_worker*.py`, `test_external_worker_*`, `test_worker_adoption_contention.py`, `test_external_scheduler_multi_profile.py`, `test_upgrade_module_skew.py`, `test_stale_module_leaf_imports.py`, `test_completion_tail_imports.py`, `test_cron_tick_stale_yield.py`, `test_cron_windows_venv_abi.py` | Python process model (detached worker, module skew, PM generations): no equivalent in a single binary. |
| `test_cron_multiplex_*`, `test_cron_profile_isolation.py`, `test_cron_home_target_profile_scope.py`, `test_cron_manage_profile_scope.py`, `test_primary_routes_*`, `test_preflight_*`, `test_relay_fronted_delivery.py`, `test_cron_relay_*`, `test_cron_left_core_platform_route.py`, `test_cron_unloaded_plugin_home.py` | Multiplex/route/preflight/relay plumbing of the gateway (`hermes-gateway`); one `CronStore` per home keeps profile isolation by construction. |
| `test_delivery_failure_visibility.py` | c: `hermes-gateway` `cron::tests::{silent_run_keeps_the_last_delivery_error, continuity_says_the_previous_output_was_never_delivered, continuity_adds_no_caveat_after_a_delivered_run, continuity_caveat_survives_a_long_quiet_stretch}`; `test_cron_runs_prints_each_runs_delivery_outcome` belongs to the hermes-cli `cron runs` section. |
| `test_cron_incidents*.py`, `test_fire_claim_loss_incident.py`, `test_warning_*` | `cron_incidents` table and warning-notification policy not ported (failure notices always deliver). `test_fire_claim_loss_incident.py` exercises restart-safe detached workers whose claim outlives the dispatching gateway; hermes-rs runs fires inside the owner, so a dead claim owner means a dead run and re-firing is correct. |
| `test_cron_script.py`, `test_script_claim_heartbeat.py`, `test_monitor_*`, `test_cron_context_from.py`, `test_context_from_response_extraction.py`, `test_continuity_silent_audits.py`, `test_cron_prompt_injection*.py`, `test_cron_workdir.py`, `test_cron_session_workdir.py`, `test_cron_run_time.py`, `test_cron_memory_contract.py`, `test_cron_mcp_toolset_*`, `test_cron_kanban_env_isolation.py`, `test_codex_execution_paths.py`, `test_cron_provider_pin.py`, `test_cron_pinned_job_fallback.py`, `test_cron_pre_agent_fallback_notice.py`, `test_cron_direct_api_call*.py`, `test_cron_inactivity_timeout.py`, `test_sessiondb_init_hang.py`, `test_cleanup_timeout.py`, `test_scheduler_session_*`, `test_scheduler_cron_session_isolation.py`, `test_suppressed_session_lifecycle.py`, `test_cron_run_session_delivery.py`, `test_cron_thread_seed_dm_keying.py`, `test_cron_named_dm_topic*.py`, `test_cron_fresh_thread_topic_origin.py`, `test_cron_origin_synthetic_thread.py`, `test_cron_reply_to_later_chunk.py`, `test_media_*`, `test_cron_as_document_delivery.py`, `test_scheduler_media_voice_flag.py`, `test_cron_live_*`, `test_cron_standalone_*`, `test_cron_delivery_redaction.py`, `test_cron_created_delivery.py` | The run itself (prompt assembly, scripts, monitors, agent session) and platform sending are the caller's `CronHooks::{run_job, deliver}` (gateway/agent crates). |
| `test_blueprint_catalog.py`, `test_skill_blueprints.py`, `test_suggestions.py`, `test_cron_plugin_api*.py`, `test_agent_scheduling_gate.py`, `test_cronjob_gateway_liveness.py`, `test_jobs_changed_notify.py`, `test_scheduler_provider.py`, `test_cron_persistence_handle.py`, `test_tick_without_gateway.py` | Blueprints/suggestions, plugin scheduler providers and the tool's `cron.allow_agent_scheduling` gate: tool/plugin layer, not the store. |
| `test_worktree_maintenance_*`, `test_retirement_dispatch.py`, `test_cron_emfile_stall.py`, `test_ticker_*`, `test_cron_ticker_drift.py`, `test_scheduler_shutdown_guard.py`, `test_shutdown_interrupt.py`, `test_scheduler_storage_retry.py`, `test_due_scan_save_failure.py`, `test_ledger_write_contention.py`, `test_usage_audit_logger.py`, `test_cron_run_metrics.py`, `test_cron_execution_identity.py`, `test_execution_progress_stamp.py`, `test_inflight_stale_guard.py`, `test_cron_stop_and_missed_policy.py`, `test_cron_reconnect_only_rejection.py`, `test_cron_refusal_text.py`, `test_run_error_diagnostics.py`, `test_cron_import_error_skew_hint.py`, `test_scheduler_completion_verification.py`, `test_run_one_job.py`, `test_scheduler.py`, `test_dispatch_lateness_stamp.py`, `test_oneshot_dispatch_failure_run_claim.py`, `test_oneshot_due_during_drain_hold.py`, `test_oneshot_guard_warning.py`, `test_cron_jobs_error_redaction.py`, `test_jobs_file_ownership.py`, `test_rewrite_skill_refs.py`, `test_transfer_paused_resume.py`, `test_due_stale_cron_edit.py`, `test_cron_timezone_migration_catchup.py`, `test_fire_claim_lost_after_delivery.py`, `test_fire_forward_failure_stamp.py`, `test_delivery_queue_retention_race.py`, `test_cron_manual_run_excerpt_reach.py`, `test_cron_tick_stale_yield.py` | Internal: Python threading/monkeypatch harnesses (EMFILE, ESTOP, worktree GC, usage audit, ticker thread supervision) or behaviour already exercised through the translated tests above (lateness stamp, drain hold, stale-cron edit, skill rewrite, transfer resume logic live in `src/due.rs` / `src/jobs.rs`). |

## hermes-gateway (`crates/hermes-gateway`)

Upstream @ `b071c23b` is the spec; Go `internal/gateway` is translated where its scenario still applies
(Go's own `/approve` parser and prompt shapes are replaced by upstream's `/approve [session|always|all]`
and `/deny [all]` semantics: `// upstream drift`).

### Go tests

| Go test | Rust test | Notes |
|---|---|---|
| `internal/tuigateway/{canonical_wire,inventory,session_lifecycle,slash}_test.go` | `tests/ws_runtime.rs::ticket_auth_session_flow_replay_and_approval`, `tests/slash.rs::owner_slash_commands` | partial: ticket auth, `runtime.describe`/`session.*` round trip, replay, approval and slash exec are covered end to end; per-error-reason and catalog cases are not translated one by one |
| `internal/tuigateway/{lifetime_probe,verify_lifetime}_test.go` | — | not translated: Go goroutine/WaitGroup lifetime races (reap vs. close, rebind on a dead socket); the Rust owner drops sessions through tokio task ownership |
| `core_test.go::TestTwoChatsKeepTwoSessions` | `tests/messaging.rs::messaging_flow_matches_go_core_scenarios` | asserts two routing entries in `sessions/sessions.json` |
| `TestMidTurnMessageQueues` | same | `display.busy_input_mode: queue`, busy ack + FIFO order |
| `TestLongReplyIsSplit`, `TestDefaultMaxChunkIsTelegramLimit` | `chunking::tests::long_text_splits_with_indicators_within_limit`, `utf16_budget_counts_astral_chars_twice` | splitting is the adapter's `send` (upstream `truncate_message`); the 4096 limit lives in hermes-platforms |
| `TestApprovalOnce` | messaging test (`/approve` → `gateway.approve.once_singular`, tool sees `once`) | |
| `TestApprovalDenyReachesToolLayer` | messaging test (`/deny` → tool sees `deny`) | |
| `TestApprovalRepromptsOnce` | `tests/ws_runtime.rs` (`already_resolved` on a second respond) | upstream: a resolved prompt is never re-asked |
| `TestApprovalCancellationDenies` | messaging test (`/stop` while parked → tool sees `deny`) | interrupt settles parked prompts (`approval.settled`) |
| `TestApproveOutsideChatDenies` | messaging test (`gateway.approve.no_pending`) | |
| `TestAllowlistDropsUnknownChat` | messaging test + `authz::tests::*` | allowlist configured → `ignore`, no reply, no session |
| `TestShutdownEndsSessions` | messaging test (exit 0, adapters disconnected, pid file gone) | |
| `TestShutdownCancelsRunningTurn` | messaging test (turn parked on approval, shutdown still exits 0 promptly) | drain → `interrupt_all` |
| upstream `tests/gateway/test_profile_routing*.py`, `profiles_to_serve` tests | `multiplex::tests::*` | specificity order, bot_profile gate, parent channel, parked/standalone skip, unserved-profile rejection |
| `TestTurnErrorIsReportedInChat` | messaging test (`⚠️ boom`) | |
| `approval_test.go::TestApprovalPromptShapes`, `TestParseApprovalShapes` | messaging test (text fallback from `gateway.exec_approval.*`) | upstream drift: prompt text is the i18n `text_body` + `text_choice_*` |
| `cmd/hermes-go/gateway_test.go::TestGatewayPlatformSelection` | `config::tests::env_token_enables_unless_explicitly_disabled`, `platform_blocks_merge_and_promote_extra` | |

### Upstream contract tests (logical translation)

| Upstream | Rust test |
|---|---|
| `tests/gateway/test_control_socket*.py` | `control::tests::*` |
| `tests/gateway/test_estop_interactive_turns.py` | `estop.rs::{engaged_turn_returns_notice_without_model_call, messaging_pause_slash_and_pre_gate}`; sentinel semantics `hermes-core` `estop::tests::*` |
| `tests/gateway/test_status*.py`, `test_runtime_lock*`, `test_scoped_lock*` | `status::tests::*` |
| `tests/gateway/test_runtime_tickets*`, `test_run_api*` (ticket at upgrade) | `tickets::tests::*`, `tests/ws_runtime.rs` |
| `tests/tui_gateway/contracts/*` (canonical methods, error shapes, events.since replay, receipts) | `tests/ws_runtime.rs` |
| `tests/gateway/test_session_key*.py`, `test_session_source*`, `test_shared_sender*` | `session::tests::*` |
| `tests/gateway/test_pairing*.py` | `pairing::tests::*` |
| `tests/gateway/test_authz*.py`, `test_unauthorized*` | `authz::tests::*`, messaging test |
| `tests/contracts/authority/test_delivery_ledger_contract.py`, `tests/gateway/test_delivery_ledger*` | `ledger::tests::*` |
| `tests/gateway/test_stream_final_contract.py`, `test_stream_consumer*` | `stream::tests::*` |
| `tests/gateway/test_base_chunking*`, `test_truncate_message*` | `chunking::tests::*` |
| `tests/gateway/test_media_*`, `test_extract_media*` | `media::tests::*` |
| `tests/gateway/test_send_error*` | `platform::tests::*` |
| `tests/gateway/test_session_persistence*` (routing index + `sessions.json` mirror) | `routing::tests::*` |
| `tests/hermes_cli/test_gateway_service*` (unit/plist generation, names, TimeoutStopSec) | `service::tests::*` |
| `tests/hermes_cli/test_gateway_runtime_cli*` (ensure exit codes) | `service::tests::ensure_exit_codes_match_upstream` |
| `tests/cron/test_scheduler_prompt*` (gateway-run part) | `cron::tests::*` |

### Own tests

| Area | Test |
|---|---|
| Python-owner refusal (exit 3, exact text) | `owner::tests::python_owner_refusal_text_and_exit_code` |
| Owner election race (4 processes) | `owner::tests::owner_election_race_between_processes` (+ child `election_child`) |
| Pid publish/cleanup | `owner::tests::election_publishes_pid_and_cleans_up` |
| Python JSON layout of state files | `pyjson::tests::matches_python_layout` |

### Not translated (internal / out of scope)

- `tests/gateway/platforms/*` other than Telegram/Discord/Mattermost/Slack/Webhook: platforms out of scope.
- Telegram/Discord/Mattermost/Slack/Webhook adapter tests: hermes-platforms testmap.
- Rooms, relay, Desktop hosting, s6/multiplexer supervision, Windows service/legacy migration,
  `migrate-legacy`, Kanban, voice channels, TTS, update/rollback tests: features out of scope
  (see final report / PARITY).
- Remaining `tests/gateway/*` and `tests/tui_gateway/*` files exercise Python internals
  (monkeypatched module seams, asyncio task bookkeeping, logging wording); classified `internal`.

### Multi-profile hosting (own tests)

| Area | Test |
|---|---|
| Multiplexed `start_owner` (named profile locked + own control identity, parked skipped, `served_profiles`, release on drop), `/p/<profile>/api/ws` ticket/prefix agreement, per-call `profile` routing / `profile_mismatch`, agent built in the profile's home | `tests/multiplex.rs::multiplexed_owner_serves_named_profiles_under_p_prefix` |
| Route parsing / matching, unserved-profile rejection, served set | `multiplex::tests::*` |

### Slash features at the owner (SlashFeatures)

| Upstream test / area | Rust test | Notes |
|---|---|---|
| `tests/gateway/test_session_tui_ops_rollback_voice.py`, `tests/hermes_cli/test_gateway_rollback.py` (owner side): `rollback.list/diff/restore/session_diff`, whole-tree restore rewinds the newest turn | `tests/slash_features.rs::rollback_lists_diffs_and_restores_checkpoints` | no ANSI `rendered`, no `undo_hint` (ponytail) |
| `session.branch` / `session.branch_whole` incl. idempotency key, `prompt.btw`, `/review` completion re-entry, `/bundles` + `/<bundle>`, `/autoprune` + `notification.clear` | `tests/slash_features.rs::branch_btw_review_bundles_autoprune` | |
| `tests/gateway/test_goal_continuation_drain.py`, `test_goal_max_turns_config.py`, `test_goal_status_notice.py`, `test_loop_command.py`, `test_loop_queued_turn.py` (TUI-owner parts) | `tests/slash_features.rs::goal_judges_after_each_turn_and_loop_wakes_up` | judge fails open against a refused endpoint until the budget pauses |
| `tests/gateway/test_goal_gate_access.py`, `test_local_goal_gate_owner_admin.py`, `test_goal_kickoff_media.py`, `test_goal_resume_restart.py`, `test_goal_verdict_send.py`, `test_review_command.py`, `test_local_review_*.py` | not translated | messaging-platform admin gating / media kickoff / restart resume of the Python runner |
| `tests/hermes_cli/test_prune_advisor.py` (run_command parts) | `prune_advisor::tests::{decisions_persist_and_answer_the_question, low_disk_thresholds}` | reclaim estimate / interactive offer not ported (no consumer) |
| `_fit_frame` (`gateway/session_tui_ops.py`) | `authority::features::tests::frames_cut_at_whole_lines` | own edge test |
| Real agent through the owner: a turn returns at completion; post-turn events (the model `session.title`) still reach the session stream and `session.info` | `tests/real_agent_events.rs::late_session_title_arrives_after_the_turn` | own regression test (scripted OpenAI-compatible mock) |

## hermes-llm

| Source | Kind | Rust location | Status |
|---|---|---|---|
| Go `internal/llm/retry_test.go` | Go | `src/retry.rs` `parse_retry_after_forms` | done |
| Go `internal/llm/think_test.go` | Go | `src/think.rs` `think_scrubber` | done |
| Go `internal/llm/llm_test.go` | Go | `tests/go_llm_transports.rs` `is_retryable` (classifier `retryable` verdict) | done (`SystemText` n/a: system prompts are ordinary `system` messages) |
| Go `internal/llm/anthropic/{anthropic,truncation_stop}_test.go` | Go | `tests/go_llm_transports.rs` `anthropic_*` (end to end over HTTP) | done (`TestCacheBreakpoints` → `src/wire/cache.rs`, upstream layout differs from Go) |
| Go `internal/llm/openai/{openai,truncation_stop}_test.go` | Go | `tests/go_llm_transports.rs` `openai_*`, `stop_reason_table` | done (Go "canceled context" n/a: dropping the future cancels) |
| Go `internal/provider/provider_test.go` | Go | `tests/resolution_contract.rs` (all `TestResolve`/`TestResolveErrors` cases recorded against upstream) | done (Go "missing model" error: upstream does not fail resolution on a missing model) |
| Go `internal/provider/fallback_test.go` | Go | `src/fallback.rs` `fallback_chain_normalizes_and_dedups`, `fallback_model_list_and_empty` | done (upstream drift: entries are resolved at switch time, not when the chain is built) |
| Go `internal/provider/auxiliary_test.go` | Go | `src/auxiliary.rs` `auxiliary_routes` | done |
| Go `internal/agent/fallback_test.go` | Go | `src/fallback.rs` `FallbackState` tests (rate-limit cooldown, restore, server-error after retries, chain skip, exhausted chain, 400 no-fallback via `should_eager_fallback`) | done (notice wording follows upstream `could not respond (…)`) |
| `tests/agent/transports/test_provider_wire_snapshot.py` | contract | `tests/wire_snapshot.rs` (all cells except bedrock, openai-codex; compat cells except plugin-hook cases) | done |
| `tests/agent/test_error_classifier*.py` (13 files) | contract | `tests/classifier_contract.rs` replays 317 recorded calls (`tests/fixtures/classifier_upstream.json`, generator `tests/fixtures/gen/record_classifier.py`) | done (stream_auth needs the anthropic SDK; anonymous/cause-chain/native-Gemini records out) |
| `tests/hermes_cli/test_runtime_provider_resolution.py`, `test_provider_precedence.py`, `test_api_key_providers.py`, `test_resolve_provider_*.py`, `test_custom_provider_*.py` | contract | `tests/resolution_contract.rs`: 51 resolution scenarios recorded from upstream `resolve_runtime_provider` in a fresh HOME (`tests/fixtures/resolution_upstream.json`, generator `tests/fixtures/gen/record_resolution.py`) | done (behaviour recorded, not test-file-by-test-file; pool/OAuth/Bedrock/Vertex/Azure cases out) |
| `tests/hermes_cli/test_fallback_config.py`, `test_fallback_dropped_entries.py`, `test_fallback_chain_alias_dedup.py`, `resolve_runtime_with_fallback` | contract | `tests/resolution_contract.rs` (`chain*`, `with fallback*` records) + `src/fallback.rs` unit tests | done |
| `tests/agent/test_fallback_*.py`, `test_provider_fallback.py` | contract | `src/fallback.rs` (`FallbackState`: cooldown, `reset_at`, `min_switch_reset_seconds`, 5 s exhausted cooldown, same-backend skip, notice/trigger text, eager/transport/auth triggers) | done (agent-loop wiring tested in hermes-agent) |
| `tests/agent/test_aux_config.py`, `test_auxiliary_{main_first,auto_never_guesses_provider,transient_retry,reasoning_extra_body,compression_timeout_floor,concurrency,named_custom_providers,fallback_multihop,error_policy}.py` | contract | `tests/resolution_contract.rs` (`aux*` records: task routing, timeouts incl. 300 s compression floor, `extra_body`/`reasoning_effort` fold, `transient_retries` clamp) + `src/auxiliary.rs` tests (main-first, never-guess, error policy, transient retry then fallback chain over HTTP, terminal 400 not rerouted) | done |
| prompt-cache lifecycle (`agent/prompt_cache_lifecycle/{replay,economics,warmer}.py`) | contract | `src/keepalive.rs` tests (delay, replay shape, replayability/refusals, economics, idle budget, tool-wait booking, miss stop, refresh deadline) | done (clock/edge/route-store wiring lives in hermes-agent) |
| `tests/agent/test_retry_utils.py` | contract | `src/retry.rs` unit tests | partial (wait-choice and reset parsing translated; status-line buffering is agent-side) |
| `tests/agent/test_usage_pricing*.py` | contract | `src/usage.rs` unit tests | partial (normalization/cost translated; models.dev/OpenRouter-API pricing fetch cases need network) |
| `tests/agent/test_prompt_caching.py`, `test_prompt_cache_ttl_*.py`, `test_anthropic_prompt_cache_policy.py` | contract | `src/wire/cache.rs` unit tests + snapshot | partial (layout/TTL/policy translated; learned-route store cases skipped) |
| `tests/agent/test_anthropic_adapter.py`, `test_anthropic_thinking_*`, `test_kimi_coding_anthropic_thinking.py`, `test_deepseek_anthropic_thinking.py` | contract | `src/wire/anthropic.rs` unit tests + snapshot | partial (OAuth/Claude-Code transforms out of scope) |
| `tests/agent/transports/test_finish_reason_normalization.py` | contract | `src/stream.rs`, `tests/go_llm_transports.rs` `stop_reason_table` | done |
| pool, OAuth, codex-backend, bedrock, vertex, plugin/registry tests, `test_auxiliary_client_cache_*`, `*_bootstrap_skew*` | internal | — | not translated: out of scope (plan "Out") or Python plugin wiring |

## hermes-mcp

Fakes: `crates/hermes-mcp/tests/support/mod.rs` (stdio server = re-executed test binary; axum Streamable HTTP + legacy SSE server). Fixture: `tests/fixtures/oauth_storage.json` from `tests/fixtures/dump_oauth_storage.py` (upstream venv).

### Go port (`internal/tools/mcpclient`)

| Go test | Rust test |
|---|---|
| mcpclient_test.go TestToolsRegisterAndCall | tests/mcp_client.rs `tools_register_and_call` |
| TestFilterIncludeExclude | `filter_include_exclude` (drift: include wins over exclude) |
| TestStreamableHTTPWithHeaders | `streamable_http_with_headers` |
| TestUnreachableServerIsSkipped | `unreachable_server_is_skipped` |
| TestToolNameClamp | src/schema.rs `name_sanitization_and_clamp` |
| TestNormalizeSchema | src/schema.rs `schema_normalization_golden` |
| TestPublicMeta | src/render.rs `reserved_meta_keys` |
| TestSSETransport | `sse_transport` |
| reconnect_test.go TestReconnectAfterDrop | `reconnect::reconnect_after_drop` (drift: closed transport reconnects without backoff) |
| TestReconnectBackoffParksThenProbes | `reconnect::reconnect_backoff_parks_then_probes` (drift: 1,2,4,8 s then park 300 s; on-demand revival) |
| TestProvenSessionResetsBackoff | `reconnect::proven_session_resets_backoff` |
| TestUnprovenSessionKeepsBackoff | `reconnect::unproven_session_keeps_backoff` (drift: 6th unproven drop parks) |
| TestMidCallDropIsNotReplayed | `reconnect::mid_call_drop_is_not_replayed` (stdio) + `mid_call_drop_retries_read_only_tool` write half (HTTP) |
| TestMidCallDropRetriesReadOnlyTool | `mid_call_drop_retries_read_only_tool` (drift: HTTP session expiry; stdio never replays) |
| TestInitialConnectRetriesTransientFailures | `reconnect::initial_connect_retries_transient_failures` |
| TestInitialConnectPermanentFailureDoesNotRetry | `initial_connect_permanent_failure_does_not_retry` + src/errors.rs `failure_classification` |
| TestCloseStopsReconnect | `reconnect::close_stops_reconnect` |
| utility_test.go TestUtilitySchemas | `utility_schemas` |
| TestUtilitiesFollowCapabilitiesAndConfig | `utilities_follow_capabilities_and_config` |
| TestNativeToolWinsUtilityName | `native_tool_wins_utility_name` |
| TestUtilityHandlers | `utility_handlers` (drift: tag stripping, omitted fields, binary resource cached) |
| TestUtilityErrors | `utility_errors` |

### Upstream contract files (`tests/tools/mcp/`)

| Upstream test | Rust test |
|---|---|
| test_mcp_pure_contracts.py schema normalization / utility schemas | src/schema.rs `schema_normalization_golden`, `const_unions_collapse_to_enum`; tests/mcp_client.rs `utility_schemas` |
| content blocks rendering & truncation | src/render.rs `content_blocks_render_golden`, `structured_content_arbitration`; src/util.rs `truncation_keeps_exact_budget_and_counts` |
| tool name sanitization & 64-char limit | src/schema.rs `name_sanitization_and_clamp` |
| description injection scan & name filter | src/schema.rs `injection_scan_and_reconcile_notice`; src/config.rs `tool_filter_include_wins_and_empty_include_denies`; src/util.rs `fnmatch_matches_python_semantics` |
| url validation, redaction, liveness | src/errors.rs `url_validation`; src/util.rs `py_json_matches_python_dumps` (liveness: out, plugin system) |
| identity header & failure classification | src/config.rs `identity_header_resolution`; src/errors.rs `failure_classification` |
| retry safety fail-closed | src/policy.rs `retry_safety_is_fail_closed` |
| boolish / timeout / deprecated timing | src/config.rs `boolish_and_enabled`, `keepalive_and_lifecycle`, `deprecated_knobs_are_reported` |
| env interpolation / suspicious filter / reconcile notice | src/config.rs `env_interpolation_and_unset_refs`, `suspicious_and_bad_cost_entries_are_dropped`; src/security.rs `flags_shell_egress_and_persistence_through_wrappers` |
| cost policy structure | src/policy.rs `cost_parsing_and_wording`, `ledger_reserves_within_limit_and_refunds` |
| http error classification / node ABI | src/errors.rs `failure_classification`, `node_abi_detection`, `connect_error_for_missing_npx_names_the_fix` |
| test_mcp_trust_and_capabilities.py trust gating / read-only refusal / secret masking | tests/contract.rs `trust_gating_blocks_untrusted_write_and_masks_secrets`; src/policy.rs `secret_arguments_are_masked` |
| include/exclude on real server | tests/mcp_client.rs `filter_include_exclude` |
| lazy schema cache | tests/contract.rs `lazy_schema_cache_cold_registers_and_connects_on_first_call` |
| cost policy on real calls | tests/contract.rs `cost_policy_enforces_spend_limit_on_real_tool_calls` |
| disabled server never spawns | tests/contract.rs `disabled_server_in_config_never_spawns` |
| test_mcp_elicitation_and_events.py form validation | src/elicitation.rs `elicitation_form_validation_and_all_field_types`, `form_accept_cancel_consent_and_reask` |
| elicitation disabled / URL mode | src/elicitation.rs `url_mode_and_unattended_decline`; tests/contract.rs `elicitation_disabled_stops_without_prompting_or_retrying` |
| sampling handler config | src/elicitation.rs `sampling_rate_limit_model_gate_and_stop_reasons`; tests/contract.rs `sampling_and_elicitation_over_stdio` |
| events state/grant/cursor/route | src/events.rs `state_grant_cursor_and_route_persistence`, `callback_base_requires_https` |
| events real wire | tests/contract.rs `events_real_wire_list_subscribe_terminal_evict_and_unsubscribe` |
| test_mcp_input_required.py (all 5) | tests/contract.rs same names |
| test_mcp_keepalive_probe.py | not translated as tests: probe logic in src/server.rs `keepalive_probe` (needs ≥5 s live intervals); see note |
| test_mcp_http_lifecycle.py negotiation + legacy fallback | tests/contract.rs `http_connect_negotiation_and_legacy_fallback` |
| 404 replays read-only, refuses write | tests/mcp_client.rs `mid_call_drop_retries_read_only_tool` |
| circuit breaker | tests/contract.rs `http_errors_trip_circuit_breaker`; src/policy.rs `breaker_opens_after_three_and_cools_down` |
| 401 parks header-auth server | tests/contract.rs `http_401_parks_header_auth_server_and_reports_status` |
| SSE fallback + HTML preflight | tests/contract.rs `http_legacy_sse_fallback_and_html_preflight_rejection` |
| client cert validation | src/transport.rs `client_cert_resolution` |
| mTLS end-to-end, redirect auth stripping, oversized body, parallel headers, hot reconcile, readonly-hint refresh | not translated (need TLS/redirect fakes); behaviour implemented in transport.rs/manager.rs |
| test_mcp_oauth_and_device_flow.py storage roundtrip / issuer binding / fence | tests/contract.rs `oauth_token_storage_matches_upstream_bytes`; src/oauth.rs `storage_round_trip_issuer_binding_and_fence`, `client_info_placeholders_and_secret_coercion` |
| callback server & query parsing | src/oauth.rs `redirect_query_parsing` |
| vendor helpers / CIMD / provider defaults | src/oauth.rs `figma_defaults_and_registration_hints`, `filenames_issuers_and_resources` |
| PKCE handshake, device flow, forged iss, refresh storm | not translated (needs a fake authorization server) |
| test_mcp_oauth_configured_client.py | storage parts: src/oauth.rs `client_info_placeholders_and_secret_coercion`, fixture `configured.client.json`; flow scenarios not translated (fake AS) |

### Internal upstream files (not translated)

stdio lifecycle, races, multiplex scopes, adopter revival, parked revival internals, cached-token probe, stdin console, stdio cwd lookup: implementation details of the Python event loop / multiplex / plugin layers that the Rust port does not have.

## hermes-memory

Upstream @ b071c23b (`tests/tools/test_memory*.py`, `tests/approval/test_threat_patterns*.py`) and Go `internal/tools/memory/memory_test.go`.

### Go port

| Go test | Rust test | Notes |
|---|---|---|
| `memory_test.go::TestMatchesUpstream` (+ `testdata/{cases,upstream}.json`) | `tests/upstream_fixtures.rs::matches_upstream`, `::threat_verdicts_match_upstream` | Fixtures regenerated by `tools/fixtures/dump_memory.py`; results, files and prompt blocks compared byte-exact. |
| `memory_test.go::TestSnapshotIsFrozen` | `src/builtin/tests.rs::snapshot_is_frozen` | The Go literal `"Feffone…"` is a mangled `"\uFEFFone…"` (BOM-prefixed entry); translated with the BOM. |
| `memory_test.go::TestHandEditsSurviveAndDriftIsRefused` | `src/builtin/tests.rs::hand_edits_survive_and_drift_is_refused` | upstream drift: a delete-only write on a drifted file proceeds (`memory_tool_store.py:342-351`); the refusal is asserted on a replace. |

### Upstream contract tests

| Upstream test file | Rust location | Notes |
|---|---|---|
| `tests/tools/test_memory_tool.py` | `src/builtin/tests.rs` (scan, add/replace/remove, typography matching, failure hints, exact-entry priority, consolidation degrade, persistence, snapshot, dispatcher, batch, drift guard, unreadable files, load-time sanitization, BOM, would-empty refusal, background-review gate); `src/fsutil.rs` tests (lock file 0600, loose lock tightened, symlinked lock refused) | `test_over_limit_file_loads_but_warns`: the caplog text is not asserted (tracing), the load behaviour is. `_fail_read_once` is reproduced with a 0000 file mode (skipped when running as root). `test_attended_review_keeps_full_operation_set` is the foreground path (`WriteGate::unattended_review() == false`). |
| `tests/tools/test_memory_patch_action.py` | `src/builtin/tests.rs` (`patch_*`, `store_patch_method`, `batch_reports_the_entry_each_patch_produced`, `patch_op_counts_as_destructive_for_staging`) | `test_single_patch_previous_entry_is_reported` tests `hermes_cli/write_approval_commands.py` (`/memory pending` view) → hermes-cli. |
| `tests/tools/test_memory_target_contract.py` | `src/builtin/tests.rs::invalid_targets_leave_files_and_pending_queue_unchanged`, `::nested_target_matching_the_call_is_accepted`, `::missing_target_can_be_corrected_without_writing_to_the_other_store` | Routes `registry` (`tool::handle`) and `replay` (`apply_memory_pending`); the `inline` route is the agent's inline executor → hermes-agent; the `store` route with `target=None` cannot be expressed (typed `Target`). |
| `tests/tools/test_memory_tool_schema.py` | `src/builtin/tests.rs` (`memory_schema_has_no_forbidden_top_level_combinators`, `each_memory_field_is_advertised_once_and_legacy_shapes_still_write`, `advertised_one_item_remove_…`, `one_item_add_that_overflows_…`, `one_item_remove_or_duplicate_add_…`, `background_review_one_item_remove_…`) | |
| `tests/tools/test_memory_tool_import_fallback.py` | not translated | Python import fallback when `fcntl` is missing; Rust locks through `std::fs::File::lock` on every platform. |
| `tests/approval/test_threat_patterns.py` | `src/threat/tests.rs` | `test_unknown_scope_raises`: scopes are a Rust enum. ReDoS bound relaxed in debug builds only. |
| `tests/approval/test_threat_patterns_chunk_edges.py` | `src/threat/tests.rs` (chunk-edge section) | `test_pattern_wider_than_overlap_is_rejected` introspects Python regex widths; the Rust pattern table is fixed. |

### Rust-own tests (article backends)

- `src/articles/tests.rs`: index truncation with the exact overflow line and greedy maximality (200 articles, 4,400 chars), USER truncation (whole newest bodies, exact overflow line), index order (last used, then updated), prompt-only `[BLOCKED: …]`, tool round trip on okf and sqlite (add/dedupe/read/search/patch/replace/list/remove), validation errors incl. exact `article_char_limit` text, disabled target, mirroring into `MEMORY.md`/`USER.md` readable by the builtin store, mirror drift import (Python add + index-line edit), background-review staging + replay, backend switch builtin→okf (backup, 3 files, index, mirror), okf→sqlite→builtin with leftover warning, switch without import.
- `src/okf.rs` tests: ASCII kebab slugs ≤ 64, collisions `-2`/`-3` across folders, unknown frontmatter keys preserved byte-for-byte, root frontmatter kept on index regeneration, `log.md` newest-first entries, files without `type` skipped.
- `src/sqlite.rs` tests: FTS triggers on insert/update/delete, usage columns, `user_version = 1`, WAL, foreign version refused.
- `src/pyjson.rs`, `src/lib.rs` tests: Python `json.dumps` escaping, thousands grouping, config resolution and unknown-backend error.

## hermes-platforms

Upstream @ b071c23b (`tests/gateway/test_{telegram,discord,mattermost,slack,webhook}_*.py`, `tests/hermes_cli/test_slack_cli.py`, `tests/conformance/vectors/{telegram,discord}.json`) and Go `internal/{telegram,discord}/*_test.go` @ 2b8d070e. Rust tests live in `crates/hermes-platforms/tests/` unless a `src/` path is given. Bot APIs are faked in-process: an axum Bot API for Telegram, an axum REST v10 plus a tokio-tungstenite Gateway v10 server for Discord, an axum REST v4 plus a tokio-tungstenite WebSocket server for Mattermost, an axum Web API plus a tokio-tungstenite Socket Mode server for Slack, and real HTTP requests against the webhook listener.

Classification: **contract** means platform-visible behaviour or wire/format that the Rust adapter must match. **internal / out** means python-telegram-bot or discord.py plumbing, gateway-runner behaviour owned by `hermes-gateway`, or a feature listed as skipped/out below.

### Go port

| Go test | Rust location | Notes |
|---|---|---|
| `telegram_test.go::TestNewValidationAndDefaults` | `telegram.rs::test_new_validation_and_defaults` | upstream drift: limits count UTF-16 units (`utf16_len`). |
| `telegram_test.go::TestRunDeliversTextAndReplies` | `telegram.rs::test_run_delivers_text_and_replies` | upstream drift: `allowed_updates` = `Update.ALL_TYPES` (adapter.py:2890); link previews stay on unless `disable_link_previews`; text goes out as MarkdownV2. |
| `telegram_test.go::TestRunIgnoresNonTextAndBots` | `telegram.rs::test_run_ignores_non_text_and_bots` | |
| `telegram_test.go::TestSendRetriesOn429WithRetryAfter` | `telegram.rs::test_send_retries_on_429_with_retry_after`, `long_flood_penalty_fails_closed_and_arms_the_chat_window` | upstream drift: penalties above the inline cap return `flood_control:<secs>` instead of sleeping. |
| `telegram_test.go::TestSendSplitsLongText` | `telegram.rs::test_send_splits_long_text` | upstream drift: chunks carry escaped ` \(i/N\)` markers (`truncate_message`). |
| `discord/adapter_test.go::TestNewDefaults`, `TestNewValidation` | `discord.rs::test_new_defaults_and_validation` | |
| `discord/adapter_test.go::TestAllowedChats` | `discord.rs::test_allowed_chats` | Exercised through MESSAGE_CREATE (`allowed_channels` list/scalar/`*`). |
| `discord/adapter_test.go::TestFromConfig` | `src/bridge.rs::tests::discord_gates_read_platform_extra_and_lowercase_bools` | The token/env fallback is `hermes-gateway` config loading; the YAML→env bridge is here. |
| `discord/adapter_test.go::TestDisplayNameFallbacks` | `discord.rs::test_display_name_fallbacks`, `test_message_create_becomes_inbound` | nick > global_name > username. |
| `discord/gateway_test.go::TestHandshakeAndIdentify` | `discord.rs::test_handshake_and_identify` | `Authorization: Bot …` on the upgrade, v10/json query, intents, ping→pong. |
| `discord/gateway_test.go::TestHeartbeatSequence` | `discord.rs::{test_heartbeat_sequence, first_heartbeat_before_any_event_is_null}` | |
| `discord/gateway_test.go::TestMessageCreateBecomesInbound` | `discord.rs::test_message_create_becomes_inbound` | upstream drift: `auto_thread` defaults on (adapter.py:5966), so the test turns it off for an inline reply; users need an allowlist or `DISCORD_ALLOW_ALL_USERS` (fail closed). |
| `discord/gateway_test.go::TestIngressRules` | `discord.rs::test_ingress_rules` | Channel lanes are independent, so the result is compared as a set. |
| `discord/gateway_test.go::TestReconnectAfterCloseFrame` | `discord.rs::test_reconnect_after_close_frame` | |
| `discord/gateway_test.go::TestReconnectOnOp7` | `discord.rs::test_reconnect_on_op7_resumes_the_session` | upstream drift: with a live session OP 7 sends RESUME (discord.py), not IDENTIFY. |
| `discord/gateway_test.go::TestFragmentedMessageCreate` | `discord.rs::test_fragmented_message_create` | |
| `discord/testhelpers_test.go` | `tests/discord.rs` (fake REST/gateway), `tests/common/mod.rs` | Helpers only. |
| `gateway/{core,approval}_test.go`, `cmd/hermes-go/gateway_test.go` | not here | Owned by `hermes-gateway` / `hermes-cli`. |

### Conformance vectors and format corpus

| Upstream source | Rust location |
|---|---|
| `tests/conformance/vectors/telegram.json` | `format_parity.rs::telegram_conformance_vectors` (copied to `tests/fixtures/conformance_telegram.json`) |
| `tests/conformance/vectors/discord.json` | `format_parity.rs::discord_conformance_vectors` |
| `test_telegram_format.py`, `test_telegram_split_entities.py`, `test_telegram_rich_newlines.py`, `test_discord_format.py`, `test_discord_split_cap.py` (contract) | `format_parity.rs::{upstream_format_corpus, upstream_split_corpus}`: the corpus is generated by `tests/fixtures/dump_upstream.py` against the pinned Python (`format_message`, `split_formatted_mdv2`, `convert_table_to_bullets`, LaTeX normalisation); plus `src/format.rs::tests::code_span_with_spaced_pipe_stays_one_cell` |

### Upstream contract tests: Telegram

| Upstream test file(s) | Rust location |
|---|---|
| `test_telegram_connect.py`, `test_telegram_conflict.py` | `telegram.rs::{test_run_delivers_text_and_replies, token_lock_is_written_under_the_lock_dir}` (getMe, deleteWebhook, token lock) |
| `test_telegram_webhook_secret.py` | `telegram.rs::webhook_mode_requires_a_secret_and_checks_it` |
| `test_telegram_approval_buttons.py`, `test_telegram_callback_ack.py`, `test_telegram_callback_auth_fail_closed.py`, `test_telegram_stale_callback.py` | `telegram.rs::approval_card_buttons_resolve_through_the_gateway` |
| `test_telegram_slash_confirm.py`, `test_telegram_clarify_buttons.py` | covered by the same callback path (`sc:`/`cl:` prefixes); no separate test |
| `test_telegram_group_gating.py`, `test_telegram_mention_boundaries.py`, `test_telegram_leading_bot_mentions.py`, `test_telegram_command_botname.py` | `telegram.rs::group_messages_need_a_mention_when_required` |
| `test_telegram_topic_mode.py`, `test_telegram_forum_commands.py` | `telegram.rs::forum_general_topic_routes_as_thread_one` |
| `test_telegram_thread_fallback.py` | `telegram.rs::thread_not_found_retries_once_then_without_thread` |
| `test_telegram_reply_mode.py` | `telegram.rs::reply_to_mode_first_anchors_only_the_first_chunk`, `src/bridge.rs::tests::telegram_reply_to_mode_false_means_off_and_lists_join` |
| `test_telegram_preview_parse_mode.py`, `test_telegram_final_delivery.py` | `telegram.rs::markdown_parse_refusal_resends_plain_text` |
| `test_telegram_overflow_partial.py`, `test_telegram_send_draft_format.py`, `test_telegram_native_draft_budget.py` | `telegram.rs::edit_streams_previews_and_skips_saturated_repeats` |
| `test_telegram_split_send_flood.py`, `test_telegram_flood_window_delete_waits.py`, `test_telegram_shared_outbound_budget.py` | `telegram.rs::{test_send_retries_on_429_with_retry_after, long_flood_penalty_fails_closed_and_arms_the_chat_window}` |
| `test_telegram_documents.py`, `test_telegram_max_doc_bytes.py` | `telegram.rs::reply_past_eight_messages_goes_out_as_one_document` (outbound); inbound documents share the media path below |
| `test_telegram_voice_duration.py`, `test_telegram_audio_vs_voice.py`, `test_telegram_voice_v0_regressions.py` | `telegram.rs::voice_note_is_cached_as_ogg_audio_for_stt` |
| `test_telegram_photo_interrupts.py`, `test_telegram_media_read_timeout.py` | `telegram.rs::photo_is_downloaded_into_the_media_cache` |
| `test_telegram_ingress_delivery_gap.py`, `test_telegram_held_inbound_order.py`, `test_telegram_fifo_grace.py` | `telegram.rs::redelivered_update_is_dropped_via_receipts` (receipts file, per-chat FIFO lanes) |
| `test_telegram_auth_check.py`, `test_telegram_bot_auth_bypass.py`, `test_telegram_intake_allowlist_union.py`, `test_telegram_allow_from_groups_multiplex.py` | authorization lives in `hermes_gateway::authz` (tested there); the adapter passes `is_bot` and chat type, as `test_run_ignores_non_text_and_bots` covers |
| `test_telegram_chat_type_sites.py`, `test_telegram_channel_posts.py`, `test_telegram_caption_merge.py`, `test_telegram_text_link_expansion.py`, `test_telegram_reply_quote.py`, `test_telegram_reactions.py`, `test_telegram_send_audio.py`, `test_telegram_video_metadata.py`, `test_telegram_voice_caption_markdown.py`, `test_telegram_typing_opt_out.py`, `test_telegram_error_redaction.py`, `test_telegram_dice.py`, `test_telegram_live_location.py`, `test_telegram_contact_observe.py`, `test_telegram_media_flood.py`, `test_telegram_media_upload_retry.py`, `test_telegram_noise_filter.py` | contract, implemented in `src/telegram/mod.rs`; no dedicated Rust test (one path per behaviour is covered above) |

### Upstream contract tests: Discord

| Upstream test file(s) | Rust location |
|---|---|
| `test_discord_connect.py`, `test_discord_liveness.py` | `discord.rs::{test_handshake_and_identify, fatal_close_code_fails_connect}` |
| `test_discord_send.py`, `test_discord_allowed_mentions.py`, `test_discord_reply_mode.py` | `discord.rs::long_reply_is_split_at_2000_and_anchors_first_chunk` |
| `test_discord_edit_message_overflow.py` | `discord.rs::oversized_final_edit_splits_into_continuations` |
| `test_discord_slash_commands.py`, `test_discord_thread_slash_expired_defer.py` | `discord.rs::slash_command_dispatches_text_and_follows_up` |
| `test_discord_sync_limit.py`, `test_discord_command_scopes.py` | `discord.rs::safe_sync_only_mutates_what_changed_and_records_the_fingerprint`, `src/discord/mod.rs::tests::canonical_command_ignores_unmanaged_noise` |
| `test_discord_exec_approval_content.py`, `test_discord_approval_lifecycle.py`, `test_discord_view_base_parity.py`, `test_discord_prompt_timeout_config.py` | `discord.rs::approval_card_renders_markdown_and_choice_buttons` |
| `test_discord_component_auth.py`, `test_discord_clarify_buttons.py` | `discord.rs::component_click_reaches_the_gateway` |
| `test_discord_auto_thread_prompt_parity.py`, `test_discord_thread_persistence.py`, `test_discord_admission_thread_exemption.py` | `discord.rs::mention_in_a_channel_auto_creates_a_thread`, `src/discord/mod.rs::tests::thread_name_strips_mentions_and_caps_at_80` |
| `test_discord_bot_inline_mentions.py`, `test_discord_bot_auth_bypass.py`, `test_discord_free_response.py`, `test_discord_channel_controls.py` | `discord.rs::{test_ingress_rules, test_allowed_chats}` |
| `test_discord_allow_bots_yaml_config.py`, `test_discord_config_allowlist_multiplex.py` | `src/bridge.rs::tests::discord_gates_read_platform_extra_and_lowercase_bools` |
| `test_discord_standalone_rate_limit.py` | `src/discord/rest.rs::tests::error_text_matches_discord_py_and_flattens_form_errors` (error text); 429 retry in `rest.rs` |
| `test_discord_attachment_download.py`, `test_discord_document_handling.py`, `test_discord_audio_delivery.py`, `test_discord_reactions.py`, `test_discord_channel_prompts.py`, `test_discord_channel_skills.py`, `test_discord_channel_context_name_tag.py`, `test_discord_roles_dm_scope.py`, `test_discord_approval_mentions.py`, `test_discord_prompt_content_siblings.py`, `test_discord_turn_prompt_parity.py`, `test_discord_double_dispatch.py`, `test_discord_event_silence.py`, `test_discord_home_link.py`, `test_discord_slash_auth.py` | contract, implemented in `src/discord/mod.rs`; no dedicated Rust test |

### Upstream contract tests: Mattermost

| Upstream test file(s) | Rust location |
|---|---|
| `test_mattermost.py`, `test_mattermost_inbound_attachments.py`, `test_mattermost_native_admission.py` | `tests/mattermost.rs` (fake REST v4 + WebSocket server) |
| `test_mattermost_plugin_setup.py` | `crates/hermes-cli/src/setup.rs::tests::full_answers_to_diff` (own onboarding wizard) and `src/bridge.rs::tests::mattermost_lowers_mention_joins_lists_and_skips_null` |

### Upstream contract tests: Slack

| Upstream test file(s) | Rust location |
|---|---|
| `test_slack.py`, `test_slack_mention.py`, `test_slack_dedup_ttl.py`, `test_slack_channel_session_scope.py`, `test_slack_reply_expected.py`, `test_slack_require_mention_channels.py`, `test_slack_thread_require_mention.py`, `test_slack_ignore_other_user_mentions.py`, `test_slack_api_human_senders.py`, `test_slack_bot_auth_bypass.py`, `test_slack_peer_agent_smoke.py`, `test_slack_wake_external_bot_messages.py`, `test_slack_connect_external_users.py`, `test_slack_runner_ignored_channels.py` | `tests/slack.rs` (fake Web API + Socket Mode server): gating, dedup, session threads, admission |
| `test_slack_socket_reconnect_heal.py`, `test_slack_log_noise.py` | `tests/slack.rs` (connect, `disconnect` envelope, fatal auth, catch-all ack) |
| `test_slack_approval_buttons.py`, `test_slack_clarify_buttons.py`, `test_slack_relay_parent_command.py`, `test_slack_retired_subcommand.py` | `tests/slack.rs` (Block Kit actions, `/hermes <sub>` mapping, `!cmd` rewrite) |
| `test_slack_thread_context_allowlist.py`, `test_slack_reaction_context.py`, `test_slack_replay_display_name.py`, `test_slack_mention_humanization.py`, `test_slack_forwarded_messages.py`, `test_slack_unfurl_duplicate_turn.py`, `test_slack_unfurl_nested_blocks_budget.py`, `test_slack_pasted_tables.py` | `tests/slack.rs` (thread hydration, watermark, inbound text extraction) |
| `test_slack_download_redirects.py`, `test_slack_download_ssrf.py`, `test_slack_oversize_attachment_notice.py`, `test_slack_send_retry.py`, `test_slack_channel_skills.py` | `tests/slack.rs` (downloads, notices, uploads, send retries); channel skills implemented in `src/slack/mod.rs` |
| `test_slack_block_kit.py` | `tests/format_parity.rs::slack_blocks_match_upstream` |
| `test_slack_block_kit_adapter.py` | `tests/format_parity.rs::slack_format_matches_upstream`, `tests/slack.rs` (`rich_blocks` / `markdown_blocks` / `feedback_buttons`) |
| `tests/hermes_cli/test_slack_cli.py` | `src/slack/manifest.rs` tests, `tests/cli_e2e.rs` (`slack manifest` flags) |
| `test_slack_plugin_setup.py` | `crates/hermes-cli/src/setup.rs::tests::full_answers_to_diff` (own onboarding wizard) and `src/bridge.rs::tests::slack_bridges_every_kind_and_skips_null_or_blank` |

### Upstream contract tests: Webhook

| Upstream test file | Rust location |
|---|---|
| `test_webhook_signature_pin.py`, `test_webhook_signature_rate_limit.py` | `webhook.rs::{github_signature_accepts_valid_and_rejects_tampered, gitlab_token_compares_the_secret, v2_signature_needs_a_fresh_timestamp, legacy_v1_body_only_signature_is_rejected, svix_whsec_secret_is_base64_decoded, signature_pin_rejects_other_families, bad_signature_and_unknown_route_look_alike, rate_limit_rejects_past_the_window_budget}` |
| `test_webhook_filter_interpreter.py` | `webhook.rs::{filter_operators, in_file_reads_lists_relative_to_the_home}` |
| `test_webhook_coalescing.py` | `webhook.rs::coalescing_keeps_the_latest_event_and_notes_the_count` |
| `test_webhook_deliver_only.py`, `test_webhook_delivery_platforms.py` | `webhook.rs::{deliver_only_pushes_the_rendered_template_to_a_sibling, agent_reply_goes_to_the_recorded_destination_and_silence_is_dropped}` |
| `test_webhook_adapter.py`, `test_webhook_route_toolsets.py`, `test_webhook_replay_scope.py` | `webhook.rs::{signed_event_is_admitted_once_with_route_metadata, route_validation_errors_match_upstream, insecure_no_auth_refuses_non_loopback_bind, session_chat_id_matches_upstream_bytes, render_prompt_walks_dotted_keys_and_keeps_unknowns, route_script_can_drop_or_transform_the_payload}` |
| `test_webhook_dynamic_routes.py` | `webhook.rs::dynamic_routes_hot_reload_from_subscriptions_file` |
| `tests/mcp/*event*` (webhook half) | `webhook.rs::mcp_event_route_answers_control_envelopes` |
| `test_webhook_cron_trigger.py`, `test_cron_fire_webhook.py` | contract on the route side (202 + `cron_job` body). The fire itself is `hermes-cron`'s, via `webhook::install_cron_trigger`. |

### Internal / out (not translated)

| Upstream test file(s) | Reason |
|---|---|
| `test_slack_agent_sessions_api.py` | Slack assistant/agent view lifecycle (`agents.sessions.*`) skipped |
| `test_slack_native_streaming.py` | Slack native streaming (`chat.startStream`) and task cards skipped; streaming runs over edits |
| `test_slack_model_picker.py` | Slack model picker skipped |
| `test_slack_vault_code_modal.py` | Slack vault code skipped |
| `test_slack_plugin_action_handlers.py` | plugin-registered Block Kit action handlers: no Python plugin system |
| `test_slack_status_update.py`, `test_slack_cron_continuable_surface.py` | `send_or_update_status` and `cron_continuable_surface` have no gateway counterpart in this port |
| `test_slack_turn_recipient_identity.py` | multi-workspace / relay connector identity skipped |
| `test_slack_thread_watermark_off_loop.py` | asyncio event-loop plumbing; the watermark lives in the adapter file |
| `test_slack_sdk_response.py` | slack_sdk response-object plumbing; the hand-rolled client returns JSON |
| `test_slack_standalone_media_proxy_secret.py`, `tests/tools/test_slack_send_message_media.py`, `tests/gateway/outbound/test_send_message_slack.py` | standalone cron sender skipped (cron runs in the Owner) |
| `tests/gateway/relay/test_relay_slack_*.py`, `tests/e2e/core/platforms/test_slack_contract.py` | relay connector and Python e2e harness |
| `test_telegram_rich_messages.py`, `test_telegram_rich_oversized_parts.py` | out: Bot API 10.1 rich messages are opt-in upstream and skipped (see report) |
| `test_telegram_dm_threads_shared*.py`, `test_telegram_dm_topic_*.py`, `test_telegram_root_dm_lobby_split.py`, `test_telegram_new_topic_opener.py`, `test_telegram_topic_handoff_*.py`, `test_telegram_topic_profile_*.py`, `test_telegram_topic_session_switch.py`, `test_telegram_prune_stale_topic_binding.py` | out: Hermes DM-topic lanes and topic handoff are skipped |
| `test_telegram_observe_*.py`, `test_telegram_mention_context.py` | out: observe-unmentioned group context is skipped |
| `test_telegram_text_batching.py`, `test_telegram_text_batch_perf.py`, `test_telegram_long_command_batching.py`, `test_discord_pending_text_batch_shutdown.py` | internal: text batching belongs to `hermes-gateway` |
| `test_telegram_inline_picker.py`, `test_telegram_model_picker.py`, `test_telegram_picker_message_binding.py`, `test_discord_model_picker*.py` | out: inline model/skill pickers are skipped |
| `test_telegram_vault_code_reply.py`, `test_discord_vault_code_modal.py` | out: vault codes are skipped |
| `test_telegram_polling_*.py`, `test_telegram_getupdates_keepalive.py`, `test_telegram_pending_update_probe.py`, `test_telegram_start_polling_timeout.py`, `test_telegram_init_deadline.py`, `test_telegram_network*.py`, `test_telegram_fallback_*.py`, `test_telegram_doh_*.py`, `test_telegram_proxy_error_text_kept.py`, `test_telegram_closewait_*.py`, `test_telegram_send_path_*.py`, `test_telegram_send_reconnect_wait.py`, `test_telegram_conflict_reconnect.py`, `test_telegram_cold_boot_queue.py`, `test_telegram_flood_cooldown_restart.py`, `test_telegram_draft_delete_flood_window.py` | internal: python-telegram-bot/httpx transport (watchdogs, DoH fallback IPs, pool release, close-wait) is replaced by one reqwest client with a plain retry/backoff loop |
| `test_telegram_lazy_install_typehandler.py`, `test_discord_imports.py`, `test_discord_plugin_setup.py`, `test_discord_platform_events.py` | internal: Python plugin loading/imports |
| `test_telegram_status_*.py`, `test_telegram_typing_*.py` (except opt-out), `test_telegram_stop_read_receipt.py`, `test_telegram_idless_send_ledger.py`, `test_telegram_sent_text_index_finals.py`, `test_telegram_inbound_warning_owner.py`, `test_telegram_image_precompress.py`, `test_telegram_local_bot_api_files.py`, `test_telegram_username_*.py`, `test_telegram_approval_refusal_expired_query.py`, `test_telegram_callback_*` (Python-side timing only) | internal: runner/status-bar plumbing in Python, local Bot API server, or username resolution (skipped) |
| `test_discord_voice_*.py`, `test_discord_background_completion_voice.py` | out: Discord voice channels |
| `test_discord_missed_message_backfill.py`, `test_discord_race_polish.py`, `test_discord_triggering_note_persistence.py` | out: history backfill and missed-message recovery are skipped |
| `test_discord_auto_thread_rename_pin.py`, `test_discord_channel_obfuscation.py`, `test_discord_connect_username_access.py`, `test_discord_username_allowlist_env_reload.py` | out: semantic thread renames and username→ID resolution are skipped |
| `test_webhook_authority.py`, `test_webhook_durable_destination.py`, `test_webhook_finalization_recovery.py`, `test_webhook_offloop_delivery.py`, `test_webhook_session_close.py`, `test_webhook_startup_restore_admission.py`, `test_webhook_profile_egress.py`, `test_webhook_integration.py` | internal or out: gateway runner admission/durable ledger, multiplex profile egress, and `mirror_to_session` (skipped) |
| `test_msgraph_webhook.py` | out: Microsoft Graph platform |

## hermes-state

Upstream @ b071c23b (`tests/persistence_sqlite/**`, `tests/contracts/**`, `tests/conformance/persistence/**`, classified per `inv-InvStateMcp.md` §5) and Go `internal/state/*_test.go` @ 2b8d070e. Rust tests live in `crates/hermes-state/tests/` unless a `src/` path is given. Fixtures: `tests/fixtures/upstream_v35.db` (tools/fixtures/dump_state_db.py), `tests/fixtures/sanitize.json` (crates/hermes-state/gen_upstream.py).

### Go port

| Go test file | Rust location | Notes |
|---|---|---|
| `internal/state/store_test.go` | `store_test.rs` (`fresh_store_matches_upstream_schema`, `reads_upstream_fixture`, `write_and_search`, `other_schema_version_opens_read_only`, `open_errors`, `sanitize_matches_upstream`, `concurrent_append_message`) | Fixture regenerated at v35; schema compared as normalized `sqlite_master` SQL; read-only error text is the plan's. Extra: `concurrent_writers_across_connections_wait_out_the_lock`. |
| `internal/state/catalog_test.go` | `catalog_test.rs` (`create_api_session_conflicts_and_titles`, `rename_session`, `set_flag`, `list_sessions_filters`, `delete_session_keeps_children`, `message_page`, `fork_session_and_lineage_title`, `store_active_messages`, `store_set_model_lock`) | upstream drift noted inline: missing-row title/lock writes are no-ops (`titles.py`, `sessions.py:_write_model_config_patch`); widened list keeps subagent runs; pinned back-fill ignores search. |
| `internal/state/rewind_test.go` | `rewind_test.rs` (`rewind`, `delete_session_if_empty`), `src/messages.rs::tool_calls_len_matches_upstream` | `toolCallsLen("nope")` is 0 upstream (`messages_sql.py:_parse_tool_calls` falls back to `[]`). Extra: `rewind_refuses_a_live_turn_lease`. |

### Upstream contract tests

| Upstream test file | Rust location | Notes |
|---|---|---|
| `tests/persistence_sqlite/core/test_schema_parity.py` | `store_test.rs::fresh_store_matches_upstream_schema` | DDL is generated from upstream (`gen_upstream.py`), so the runtime-ledger marker text is carried verbatim. Import-isolation check is Python-only. |
| `tests/persistence_sqlite/core/test_schema_init.py` | `store_test.rs::fresh_store_matches_upstream_schema`, `upstream_core.rs::{wal_mode_with_companions_on_a_fresh_store, set_then_get_meta}` | Legacy-store/ALTER races are Python migrations (not ported). |
| `tests/persistence_sqlite/core/test_schema_read_probe.py` | `store_test.rs::fresh_store_matches_upstream_schema` | Every declared table/column exists identically; no separate drift probe (read-only opens refuse nothing). |
| `tests/persistence_sqlite/core/test_fts_layout.py`, `test_fts_layout_drift.py` | `store_test.rs::fresh_store_matches_upstream_schema` (v3 vtables + `fts_storage_version=3`) | Layout drift/realign/optimize is `optimize-storage` (out). |
| `tests/persistence_sqlite/core/test_fts_trigram_cron_exclusion.py`, `test_fts_trigram_subagent_exclusion.py` | `upstream_core.rs::trigram_indexes_conversations_but_not_cron_or_subagent_rows` | Upgrade/rebuild cases are Python migrations. |
| `tests/persistence_sqlite/core/test_fts_tool_write_bounds.py` | `upstream_core.rs::tool_rows_bound_fts_content_but_explicit_tool_search_is_complete` | |
| `tests/persistence_sqlite/core/test_fts_update_of_narrowing.py` | `upstream_core.rs::fts_update_of_triggers_are_narrowed_and_status_updates_skip_them` | |
| `tests/persistence_sqlite/core/test_fts_cjk_index_retirement.py` | `upstream_core.rs::open_drops_the_retired_cjk_index_triggers` | Rust drops the triggers/view only; chunked shadow teardown stays with upstream's writable open. |
| `tests/persistence_sqlite/core/test_delegate_marker_backfill_v33.py`, `test_delegate_marker_rebind_v35.py` | not translated | Data migrations run only in Python (inventory §4: Rust reads `_delegate_from`, never runs v33–v35); marker reads covered by `store_test.rs::reads_upstream_fixture`. |
| `tests/persistence_sqlite/core/test_journal_mode_config.py` | `upstream_core.rs::configured_delete_applies_to_a_fresh_store_but_never_downgrades_wal` | Config-file resolution lives in the caller (`JournalMode::from_config`). |
| `tests/persistence_sqlite/core/test_database_pragmas.py` | `upstream_core.rs::configured_pragmas_reach_all_connection_types` | |
| `tests/persistence_sqlite/core/test_state_synchronous_pragma.py` | `upstream_core.rs::synchronous_pragma_spellings_and_darwin_floor` | |
| `tests/persistence_sqlite/core/test_sqlite_wal_reset_gate.py` | `upstream_core.rs::linked_sqlite_is_past_the_wal_reset_bug` | Bundled SQLite >= 3.51.3, so the vulnerable-runtime branches never apply. |
| `tests/persistence_sqlite/core/test_wal_fallback.py` | not translated (logic in `src/store.rs::apply_journal_mode`) | Fault injection needs Python monkeypatching of `PRAGMA journal_mode`; fallback markers and silent-refusal handling are ported. |
| `tests/persistence_sqlite/core/test_network_fs_journal_default.py`, `test_cross_vm_fs_wal_refusal.py` | not translated | skipped: filesystem-type probe (statfs) not ported; WAL unless `database.journal_mode: delete`. |
| `tests/persistence_sqlite/housekeeping/test_downgrade_delete_guard.py` | `upstream_core.rs::an_older_release_delete_of_a_ledgered_session_is_refused_with_the_way_back` | |
| `tests/persistence_sqlite/core/test_state_db_file_identity.py` | `upstream_core.rs::file_generation_stamp_and_application_id` | Inode-replacement detection is Python process bookkeeping. |
| `tests/persistence_sqlite/core/test_write_lock_patience.py` | `upstream_core.rs::{transcript_patience_outlasts_a_multi_second_lock_hold, exhausted_patience_names_the_real_cause}`, `store_test.rs::concurrent_writers_across_connections_wait_out_the_lock` | FTS-constructor lock cases are Python open internals. |
| `tests/persistence_sqlite/core/test_transcript_revision_trigger_skew.py` | `upstream_core.rs::transcript_revision_moves_on_display_rewrites` | |
| `tests/persistence_sqlite/conversation/test_search.py` | not translated | Rebuild/status/retry verbs: FTS rebuild is Python-owned; `fts_rebuild_*` markers are honoured (gap supplement in `src/search.rs`). |
| `tests/persistence_sqlite/conversation/test_search_admission.py`, `test_search_admission_waits.py` | not translated | Python read-pool search permits. |
| `tests/persistence_sqlite/conversation/test_search_context_batch.py` | `upstream_conversation.rs::search_finds_content_with_context_and_no_full_body`, `contract_specs.rs::hit_context_is_the_neighbouring_rows_whatever_their_visibility` | |
| `tests/persistence_sqlite/conversation/test_search_or_relaxed_fallback.py` | `upstream_conversation.rs::paraphrased_query_recovers_via_or_retry`, `store_test.rs::sanitize_matches_upstream` | |
| `tests/persistence_sqlite/conversation_store/test_message_search.py` | `upstream_conversation.rs::{search_finds_content_with_context_and_no_full_body, sanitize_fts5_query_strips_dangerous_chars, sanitized_queries_stay_parsable, long_search_query_is_capped_and_does_not_crash, cjk_search_routes, exclude_sources_on_list_and_search, tool_name_and_tool_call_args_are_searchable, search_sessions_by_id_matches_exact_prefix_and_substring}` | `fields=` projection not ported (`with_context` toggles the one costly field). |
| `tests/persistence_sqlite/conversation_store/test_session_titles.py` | `upstream_conversation.rs::{set_and_get_title, title_empty_string_normalized_to_none, title_conflict_yields_only_to_ended_empty_visible_holder, rename_continuation_back_to_base_transfers_title, unrelated_session_still_conflicts, projected_tip_inherits_root_title_when_untitled, sanitize_title_cases, title_lineage_resolution, resolve_title_with_underscore}` | Duplicate-title index repair on open is a Python migration. |
| `tests/persistence_sqlite/conversation/test_session_title_validation.py` | `upstream_conversation.rs::{automatic_title_reports_invalid_source, automatic_titles_respect_provenance}` | |
| `tests/persistence_sqlite/conversation_store/test_message_uid.py` | `upstream_conversation.rs::{insert_mints_a_uid_and_stamps_the_callers_dict, uid_is_per_occurrence_not_derived_from_content_or_time, restore_carries_the_uid_without_include_row_ids, a_row_inserted_without_a_uid_by_an_older_writer_gets_one, tool_call_uids_are_minted_on_the_assistant_and_paired_onto_the_results, a_reused_provider_id_pairs_with_the_nearest_call_only, a_result_pairs_with_the_assistant_that_named_it_not_the_nearest_one, one_response_repeating_a_provider_id_shares_one_uid_its_results_all_carry, publish_compression_child_rotates_with_the_concurrent_tail_and_keeps_uids}` | Backfill, export/import, composite-rewind and fold cases depend on Python-only paths. |
| `tests/persistence_sqlite/conversation_store/test_get_messages_around.py` | `upstream_conversation.rs::{returns_window_around_anchor, window_zero_returns_only_anchor, at_session_start_messages_before_is_short, scroll_forward_re_anchored_on_last_id, around_content_is_decoded_and_tool_calls_deserialized}` | |
| `tests/persistence_sqlite/conversation_store/test_get_anchored_view.py` | `upstream_conversation.rs::{returns_window_with_bookend_start_and_end, tool_role_filtered_from_window_but_anchor_kept, bookends_only_from_anchor_session}` | |
| `tests/persistence_sqlite/conversation_store/test_compression_chain_projection.py` | `upstream_conversation.rs::{get_compression_tip_walks_full_chain, list_surfaces_tip_for_compressed_root_with_lineage_ids, list_handles_broken_chain_gracefully, a_chat_never_continues_into_its_markerless_worker_row, reset_fork_of_compressed_parent_is_not_a_lineage_member}`, `store_test.rs::reads_upstream_fixture` | Peer-stamp relabel and pre-`created_source` reader cases need gateway routing / dropped columns. |
| `tests/persistence_sqlite/conversation_store/test_compression_lineage_guard.py` | `upstream_conversation.rs::{compression_lineage_includes_continuation_with_foreign_markers, compression_lease_blocks_non_owner_but_allows_owner_flush, publish_compression_child_rotates_with_the_concurrent_tail_and_keeps_uids}`, `contract_specs.rs::cell3_rotation_atomicity` | Orphan reopen/adoption verbs (`find_live_compression_child`, `reopen_orphaned_compression_session`) belong to the agent's compression recovery. |
| `tests/persistence_sqlite/conversation_store/test_append_message_after_close.py` | `store_test.rs::other_schema_version_opens_read_only` (read-only refusal) | Reopen-after-close is Python handle lifecycle; Rust `Store` cannot be used after drop. |
| `tests/persistence_sqlite/conversation_store/test_reasoning_roundtrip.py` | `upstream_conversation.rs::reasoning_fields_round_trip_and_survive_fork` | |
| `tests/persistence_sqlite/housekeeping/test_ledger_delete_consistency.py` | `upstream_core.rs::{delete_refuses_live_work_and_bulk_delete_skips_it, delete_cascades_delegate_children_and_whole_compression_chains}` | Settled receipts are dropped, not archived for exact retries (gateway crate); local-reset cases are gateway-local lineage. |
| `tests/contracts/conversation/test_lineage.py` | `contract_specs.rs::{unknown_and_solo_ids_project_to_themselves, tip_follows_the_chain_and_is_visibility_blind, tip_never_steps_into_a_fork_or_tool_child, tip_requires_the_parent_to_have_compressed, tip_prefers_a_compressed_then_a_live_child_over_a_stale_ended_sibling, tip_among_equal_candidates_picks_the_most_recently_active}` | Behavioural spec (inventory §5). |
| `tests/contracts/conversation/test_search_contract.py` | `contract_specs.rs::{visibility_hides_rewound_and_hidden_rows, session_scope_source_role_and_start_filters, sort_limit_and_offset, an_offset_past_a_smaller_result_reaches_the_next_retry, hit_carries_row_and_session_fields_and_marked_snippets, hit_context_is_the_neighbouring_rows_whatever_their_visibility}` | Behavioural spec; rebuild cases Python-owned. |
| `tests/contracts/conversation/test_messages_contract.py` | `upstream_conversation.rs` uid/batch/window tests, `interop.rs` | Behavioural spec. |
| `tests/contracts/conversation/test_sessions_contract.py` | `catalog_test.rs`, `upstream_conversation.rs` title tests | Behavioural spec. |
| `tests/contracts/core/test_stored_instant_convention.py` | `contract_specs.rs::hit_carries_row_and_session_fields_and_marked_snippets` (epoch floats round-trip) | Behavioural spec. |
| `tests/conformance/persistence/test_cell1_prefix_durability.py` | `contract_specs.rs::cell1_prefix_durability` | |
| `tests/conformance/persistence/test_cell3_rotation_atomicity.py` | `contract_specs.rs::cell3_rotation_atomicity` | |
| `tests/conformance/persistence/test_cell2_consume_once.py`, `test_cell5_delivery_outbox_exactly_once.py` | not translated | Admission consume / delivery outbox: hermes-gateway (Wave 3). |

### Rust-own tests

`interop.rs::python_reads_what_rust_wrote` (Rust writes, upstream `StoreHolder` reads back equal content and recomputes the same `display_identity` hashes; skipped without `/tmp/hermes-py`), `src/pyfmt.rs` tests (`json.dumps`, `float.__repr__`, tuple `repr` byte parity), `src/messages.rs` tests (content codec incl. the reserved-prefix escape, `coalesce_tool_call_id`, `sanitize_context`), `upstream_conversation.rs::archive_and_compact_keeps_history_searchable_and_clones_the_tail`.

### Upstream internal tests (not translated)

| Upstream test file | Rust location | Reason |
|---|---|---|
| `tests/persistence_sqlite/test_io_guard.py`, `tests/persistence_sqlite/test_logger_names.py`, `tests/persistence_sqlite/test_open_long_read.py`, `tests/persistence_sqlite/conversation_store/test_empty_sweep_archived_transcript.py`, `tests/persistence_sqlite/core/test_clean_close_residual_poison.py`, `tests/persistence_sqlite/core/test_fts_fresh_bootstrap_admission.py`, `tests/persistence_sqlite/core/test_fts_holder_instance_scope.py`, `tests/persistence_sqlite/core/test_fts_rebuild_admission.py`, `tests/persistence_sqlite/core/test_holder_compression_replay.py`, `tests/persistence_sqlite/core/test_holder_context_manager.py`, `tests/persistence_sqlite/core/test_holder_leak_sweep.py`, `tests/persistence_sqlite/core/test_holder_lifecycle.py`, `tests/persistence_sqlite/core/test_holder_meta_prefix.py`, `tests/persistence_sqlite/core/test_holder_open_close.py`, `tests/persistence_sqlite/core/test_holder_read_conn_pool.py`, `tests/persistence_sqlite/core/test_holder_read_path_split.py`, `tests/persistence_sqlite/core/test_holder_symlink_fail_closed.py`, `tests/persistence_sqlite/core/test_lockguard_fcntl_tolerance.py`, `tests/persistence_sqlite/core/test_read_pool_exhaustion_warning.py`, `tests/persistence_sqlite/core/test_read_pool_stats.py`, `tests/persistence_sqlite/core/test_read_pool_wait_and_tracking.py`, `tests/persistence_sqlite/core/test_registry_lifecycle.py`, `tests/persistence_sqlite/core/test_shared_holder_registry.py`, `tests/persistence_sqlite/core/test_state_db_darwin_fd_scan_hang.py`, `tests/persistence_sqlite/core/test_state_db_holders.py`, `tests/persistence_sqlite/core/test_state_db_holders_windows_live.py`, `tests/persistence_sqlite/core/test_state_db_lock_fail_closed.py`, `tests/persistence_sqlite/core/test_state_db_notadb_fail_closed.py`, `tests/persistence_sqlite/core/test_state_db_opens_tracked.py`, `tests/persistence_sqlite/core/test_state_db_second_process_maintenance.py`, `tests/persistence_sqlite/core/test_swept_holder_reopen_warning.py`, `tests/persistence_sqlite/core/test_writer_conn_thread_safety.py`, `tests/persistence_sqlite/housekeeping/test_auto_vacuum_holder_gate.py`, `tests/persistence_sqlite/housekeeping/test_auto_vacuum_in_process_holder_gate.py`, `tests/persistence_sqlite/housekeeping/test_orphan_sweep_cross_backend.py`, `tests/persistence_sqlite/housekeeping/test_sweep_orphaned_sessions.py` | not translated | Python connection-holder / read-pool / process internals. |
| `tests/persistence_sqlite/admin/test_admin_opens_tracked.py`, `tests/persistence_sqlite/admin/test_backup_opens_tracked.py`, `tests/persistence_sqlite/admin/test_backup_parity.py`, `tests/persistence_sqlite/admin/test_doctor_parity.py`, `tests/persistence_sqlite/admin/test_doctor_write_health_errors.py`, `tests/persistence_sqlite/admin/test_maintenance_parity.py`, `tests/persistence_sqlite/admin/test_profile_repair_parity.py`, `tests/persistence_sqlite/admin/test_reconcile_parity.py`, `tests/persistence_sqlite/admin/test_recovery_parity.py`, `tests/persistence_sqlite/admin/test_restore_holder_scan.py`, `tests/persistence_sqlite/admin/test_safe_copy_logger.py`, `tests/persistence_sqlite/admin/test_session_id_recognition_recovery.py` | not translated | admin/maintenance verbs (backup, doctor, recovery, schema history): Python-owned maintenance; `doctor --fix` defers to upstream. |
| `tests/persistence_sqlite/authority/test_admission_conversation.py`, `tests/persistence_sqlite/authority/test_admission_crash.py`, `tests/persistence_sqlite/authority/test_admission_gate_in_write.py`, `tests/persistence_sqlite/authority/test_admission_hosted.py`, `tests/persistence_sqlite/authority/test_admission_inputs.py`, `tests/persistence_sqlite/authority/test_admission_latest.py`, `tests/persistence_sqlite/authority/test_admission_return_claim.py`, `tests/persistence_sqlite/authority/test_admission_verbs.py`, `tests/persistence_sqlite/authority/test_begin_epoch_ownership.py`, `tests/persistence_sqlite/authority/test_binding_api.py`, `tests/persistence_sqlite/authority/test_binding_legacy.py`, `tests/persistence_sqlite/authority/test_binding_lineage.py`, `tests/persistence_sqlite/authority/test_binding_local.py`, `tests/persistence_sqlite/authority/test_binding_unbindable_chat_id.py`, `tests/persistence_sqlite/authority/test_boot_receipt_scan.py`, `tests/persistence_sqlite/authority/test_coordination_delegations.py`, `tests/persistence_sqlite/authority/test_coordination_obligations.py`, `tests/persistence_sqlite/authority/test_coordination_subagents.py`, `tests/persistence_sqlite/authority/test_history_binding_moved_store.py`, `tests/persistence_sqlite/authority/test_history_owner.py`, `tests/persistence_sqlite/authority/test_lease_holder_resolved_once.py`, `tests/persistence_sqlite/authority/test_ledger_schema_reconciled_once_per_file.py`, `tests/persistence_sqlite/authority/test_ledger_setup_deadline.py`, `tests/persistence_sqlite/authority/test_mutate.py`, `tests/persistence_sqlite/authority/test_retired_fence_outlives_horizon.py`, `tests/persistence_sqlite/authority/test_retirement_fences.py`, `tests/persistence_sqlite/authority/test_runtime_admission.py`, `tests/persistence_sqlite/authority/test_runtime_destructive_mutations.py`, `tests/persistence_sqlite/authority/test_runtime_import_mutations.py`, `tests/persistence_sqlite/authority/test_runtime_mutation_actions.py`, `tests/persistence_sqlite/authority/test_runtime_mutation_retired_import.py`, `tests/persistence_sqlite/authority/test_runtime_mutations.py`, `tests/persistence_sqlite/authority/test_runtime_picks.py`, `tests/persistence_sqlite/authority/test_runtime_retirement.py`, `tests/persistence_sqlite/authority/test_runtime_rewind_carrier_handoff.py`, `tests/persistence_sqlite/authority/test_runtime_rewind_mutations.py`, `tests/persistence_sqlite/authority/test_session_turn_lease.py`, `tests/persistence_sqlite/authority/test_target_advance_fence.py`, `tests/persistence_sqlite/authority/test_terminal_retirement.py`, `tests/persistence_sqlite/coordination/test_compression_busy_retry.py`, `tests/persistence_sqlite/coordination/test_compression_lock_refresh.py`, `tests/persistence_sqlite/coordination/test_compression_locks.py`, `tests/persistence_sqlite/coordination/test_lease_pid_namespace.py` | not translated | gateway authority, admission and coordination verbs: owned by hermes-gateway (Wave 3); this crate keeps the tables, the delete fence and lock/lease basics. |
| `tests/persistence_sqlite/conversation/test_accounting_queue.py`, `tests/persistence_sqlite/conversation/test_latest_local_tie.py`, `tests/persistence_sqlite/conversation/test_latest_todo_undone_copy.py`, `tests/persistence_sqlite/conversation/test_local_identity_pin.py`, `tests/persistence_sqlite/conversation/test_local_lineage_cache.py`, `tests/persistence_sqlite/conversation/test_local_prefix.py`, `tests/persistence_sqlite/conversation/test_local_recency.py`, `tests/persistence_sqlite/conversation/test_session_git_metadata_generation.py`, `tests/persistence_sqlite/conversation/test_session_identifier_binding.py`, `tests/persistence_sqlite/conversation/test_session_profile_stamp.py`, `tests/persistence_sqlite/conversation/test_session_workspace_binding.py`, `tests/persistence_sqlite/conversation_store/test_aux_usage_accounting.py`, `tests/persistence_sqlite/conversation_store/test_cron_run_sessions.py`, `tests/persistence_sqlite/conversation_store/test_delegate_child_routing_inheritance.py`, `tests/persistence_sqlite/conversation_store/test_local_lineage_cache.py`, `tests/persistence_sqlite/conversation_store/test_local_policy_target_index.py`, `tests/persistence_sqlite/conversation_store/test_recent_model_route.py`, `tests/persistence_sqlite/housekeeping/test_purge_profile_state.py`, `tests/persistence_sqlite/housekeeping/test_rekey_profile_state.py` | not translated | gateway-local lineage, profile/workspace binding or feature-specific columns owned by later crates. |
| `tests/persistence_sqlite/conversation/test_session_delete_profile_isolation.py` | c | `hermes-gateway/src/maintenance.rs::tests::delete_against_another_profile_leaves_the_session` |
| `tests/persistence_sqlite/conversation/test_compact_columns_folder.py`, `tests/persistence_sqlite/conversation/test_compacted_tool_paints_once.py`, `tests/persistence_sqlite/conversation/test_corrupt_stored_instant.py`, `tests/persistence_sqlite/conversation/test_discard_unadmitted.py`, `tests/persistence_sqlite/conversation/test_exclusive_title_precedence_parity.py`, `tests/persistence_sqlite/conversation/test_float_content_text.py`, `tests/persistence_sqlite/conversation/test_hidden_session_counts.py`, `tests/persistence_sqlite/conversation/test_lineage_latest_page_cost.py`, `tests/persistence_sqlite/conversation/test_lineage_marker_shapes.py`, `tests/persistence_sqlite/conversation/test_listing_cells.py`, `tests/persistence_sqlite/conversation/test_listing_page_first.py`, `tests/persistence_sqlite/conversation/test_listing_search_order.py`, `tests/persistence_sqlite/conversation/test_message_reference_reads.py`, `tests/persistence_sqlite/conversation/test_model_config_corrupt_rows.py`, `tests/persistence_sqlite/conversation/test_preview_head_cut.py`, `tests/persistence_sqlite/conversation/test_publication_refusal_order.py`, `tests/persistence_sqlite/conversation/test_recency_precision.py`, `tests/persistence_sqlite/conversation/test_refusals.py`, `tests/persistence_sqlite/conversation/test_resolve_resume_session_id.py`, `tests/persistence_sqlite/conversation/test_rewind_surfaces_invariant.py`, `tests/persistence_sqlite/conversation/test_session_archiving.py`, `tests/persistence_sqlite/conversation/test_session_hidden.py`, `tests/persistence_sqlite/conversation/test_session_lifecycle_status.py`, `tests/persistence_sqlite/conversation/test_session_list_index_choice.py`, `tests/persistence_sqlite/conversation/test_session_list_page_cost.py`, `tests/persistence_sqlite/conversation/test_session_marker_roundtrip.py`, `tests/persistence_sqlite/conversation/test_session_read_state.py`, `tests/persistence_sqlite/conversation/test_show_subagents_listing.py`, `tests/persistence_sqlite/conversation/test_stored_epoch_roundtrip.py`, `tests/persistence_sqlite/conversation/test_summary_values.py`, `tests/persistence_sqlite/conversation/test_system_prompt_storage.py`, `tests/persistence_sqlite/conversation/test_transferred_title_provenance.py`, `tests/persistence_sqlite/conversation_store/test_append_messages_batch.py`, `tests/persistence_sqlite/conversation_store/test_auto_archived_lineage_reactivation.py`, `tests/persistence_sqlite/conversation_store/test_automatic_ended_stamp.py`, `tests/persistence_sqlite/conversation_store/test_background_review_session_isolation.py`, `tests/persistence_sqlite/conversation_store/test_bounded_recent_sessions.py`, `tests/persistence_sqlite/conversation_store/test_compression_created_source.py`, `tests/persistence_sqlite/conversation_store/test_compression_lease_refresh_before_publish.py`, `tests/persistence_sqlite/conversation_store/test_conversation_root.py`, `tests/persistence_sqlite/conversation_store/test_corrupt_row_robustness.py`, `tests/persistence_sqlite/conversation_store/test_delegate_cascade.py`, `tests/persistence_sqlite/conversation_store/test_get_messages_include_compacted.py`, `tests/persistence_sqlite/conversation_store/test_lineage_reads_no_temp_sort.py`, `tests/persistence_sqlite/conversation_store/test_replace_messages_archive_siblings.py`, `tests/persistence_sqlite/conversation_store/test_replace_messages_archives_suffix_only.py`, `tests/persistence_sqlite/conversation_store/test_row_dict.py`, `tests/persistence_sqlite/conversation_store/test_session_archive_pin.py`, `tests/persistence_sqlite/conversation_store/test_session_delete.py`, `tests/persistence_sqlite/conversation_store/test_session_listing.py`, `tests/persistence_sqlite/conversation_store/test_session_messages.py`, `tests/persistence_sqlite/core/test_admin_doors.py`, `tests/persistence_sqlite/core/test_assembly.py`, `tests/persistence_sqlite/core/test_awaitable_handoff_claim.py`, `tests/persistence_sqlite/core/test_backend.py`, `tests/persistence_sqlite/core/test_canonical_title_guard.py`, `tests/persistence_sqlite/core/test_conftest_wal_gate.py`, `tests/persistence_sqlite/core/test_delete_mode_read_busy_wait.py`, `tests/persistence_sqlite/core/test_deleted_wal_generation_guard.py`, `tests/persistence_sqlite/core/test_disk_full_error.py`, `tests/persistence_sqlite/core/test_guest_durability_barriers.py`, `tests/persistence_sqlite/core/test_header_probe_release.py`, `tests/persistence_sqlite/core/test_isolation_marker_env.py`, `tests/persistence_sqlite/core/test_live_db_guard_ancestry.py`, `tests/persistence_sqlite/core/test_live_db_isolation_guard.py`, `tests/persistence_sqlite/core/test_mixed_callers.py`, `tests/persistence_sqlite/core/test_network_fs_store_coverage.py`, `tests/persistence_sqlite/core/test_network_fs_wal_warn.py`, `tests/persistence_sqlite/core/test_no_locked_readers_gate.py`, `tests/persistence_sqlite/core/test_no_more_rows_retry.py`, `tests/persistence_sqlite/core/test_raw_schema_catch_up.py`, `tests/persistence_sqlite/core/test_read_path_transient_ioerr.py`, `tests/persistence_sqlite/core/test_reader_check_drift.py`, `tests/persistence_sqlite/core/test_reader_patience.py`, `tests/persistence_sqlite/core/test_readonly_preflight.py`, `tests/persistence_sqlite/core/test_rename_compressed_lineage.py`, `tests/persistence_sqlite/core/test_reset_row_delegate_marker.py`, `tests/persistence_sqlite/core/test_retain_refused_turn.py`, `tests/persistence_sqlite/core/test_runtime_schema.py`, `tests/persistence_sqlite/core/test_same_store_generation.py`, `tests/persistence_sqlite/core/test_schema_folder.py`, `tests/persistence_sqlite/core/test_sqlite_lock_safe_inspection.py`, `tests/persistence_sqlite/core/test_sqlite_support_network_fs.py`, `tests/persistence_sqlite/core/test_sqlite_support_network_fs_store_coverage.py`, `tests/persistence_sqlite/core/test_startup_maintenance_lease.py`, `tests/persistence_sqlite/core/test_state_db_maintenance_conformance.py`, `tests/persistence_sqlite/core/test_state_db_stats.py`, `tests/persistence_sqlite/core/test_state_db_wal_unlink_race.py`, `tests/persistence_sqlite/core/test_state_db_write_durability.py`, `tests/persistence_sqlite/core/test_storage_failure_copy.py`, `tests/persistence_sqlite/core/test_store_home_binding.py`, `tests/persistence_sqlite/core/test_store_owner.py`, `tests/persistence_sqlite/core/test_token_read_barrier_on_loop.py`, `tests/persistence_sqlite/core/test_wal_active_confirmed.py`, `tests/persistence_sqlite/core/test_wal_lock_guard.py`, `tests/persistence_sqlite/core/test_wal_lock_guard_lifecycle.py`, `tests/persistence_sqlite/core/test_write_lock_owner_attribution.py`, `tests/persistence_sqlite/core/test_writer_mutex_patience.py`, `tests/persistence_sqlite/core/test_writer_mutex_patience_contract.py`, `tests/persistence_sqlite/core/test_zeroed_state_db.py`, `tests/persistence_sqlite/housekeeping/test_archive_open.py`, `tests/persistence_sqlite/housekeeping/test_delete_branched_root_leftovers.py`, `tests/persistence_sqlite/housekeeping/test_delete_compression_chain.py`, `tests/persistence_sqlite/housekeeping/test_delete_session_write_guards.py`, `tests/persistence_sqlite/housekeeping/test_maintenance_parity.py`, `tests/persistence_sqlite/housekeeping/test_pinned_archived_sidebar.py`, `tests/persistence_sqlite/housekeeping/test_pinned_lineage.py`, `tests/persistence_sqlite/housekeeping/test_reset_lineage_delete_queued_work.py`, `tests/persistence_sqlite/housekeeping/test_reset_owner_housekeeping.py`, `tests/persistence_sqlite/housekeeping/test_session_archived_round_trip.py`, `tests/persistence_sqlite/housekeeping/test_session_delete_hook.py`, `tests/persistence_sqlite/housekeeping/test_settled_result_compaction.py` | not translated | Python store internal not on the inventory's contract list. |
| `tests/persistence_sqlite/conversation/test_compaction_carried_tail.py`, `tests/persistence_sqlite/conversation/test_restored_row_reinsert_guard.py`, `tests/persistence_sqlite/conversation/test_resume_summary_carrier_once.py`, `tests/persistence_sqlite/conversation/test_tail_rewind_semantics.py`, `tests/persistence_sqlite/conversation/test_unaddressed_rewrite_identity.py`, `tests/persistence_sqlite/conversation/test_watermark_interplay.py`, `tests/persistence_sqlite/conversation_store/test_compacted_message_reactions.py`, `tests/persistence_sqlite/conversation_store/test_compaction_carried_tail_not_cloned.py`, `tests/persistence_sqlite/conversation_store/test_composite_carrier_rewind.py`, `tests/persistence_sqlite/conversation_store/test_compression_watermark_commit.py`, `tests/persistence_sqlite/conversation_store/test_display_dedupe_pruned_tool_payload.py`, `tests/persistence_sqlite/conversation_store/test_display_projection_parity.py`, `tests/persistence_sqlite/conversation_store/test_display_read_identity_work.py`, `tests/persistence_sqlite/conversation_store/test_display_read_removed_rows.py`, `tests/persistence_sqlite/conversation_store/test_steer_sidecar_display_identity.py`, `tests/persistence_sqlite/conversation_store/test_transcript_reads.py`, `tests/persistence_sqlite/core/test_transcript_handoff_rows_cost.py`, `tests/persistence_sqlite/core/test_transcript_read_snapshot.py`, `tests/persistence_sqlite/housekeeping/test_chunked_prune.py`, `tests/persistence_sqlite/housekeeping/test_prune_activity_recency.py`, `tests/persistence_sqlite/housekeeping/test_prune_conversation_fixed_point.py`, `tests/persistence_sqlite/housekeeping/test_prune_filters.py` | not translated | display-generation dedupe, paging cursors and transcript repair: upstream display projections not ported (Rust serves indexed display slots and plain reads). |
| `tests/persistence_sqlite/conversation/test_restore_alternation_repair.py`, `tests/persistence_sqlite/conversation/test_stale_tool_call_marker_session_repair.py`, `tests/persistence_sqlite/conversation_store/test_display_split_heal.py`, `tests/persistence_sqlite/conversation_store/test_repaired_history_commit_coverage.py`, `tests/persistence_sqlite/core/test_bot_chat_archive_retire.py`, `tests/persistence_sqlite/core/test_data_migration_contention.py`, `tests/persistence_sqlite/core/test_dedupe_migration_contention.py`, `tests/persistence_sqlite/core/test_fts_cjk_retirement_concurrency.py`, `tests/persistence_sqlite/core/test_fts_orphan_shadow_repair.py`, `tests/persistence_sqlite/core/test_journal_mode_upgrade_warning.py`, `tests/persistence_sqlite/core/test_legacy_refusal_repair.py`, `tests/persistence_sqlite/core/test_repair_unavailable_health.py`, `tests/persistence_sqlite/core/test_reset_row_delegate_marker_heal.py`, `tests/persistence_sqlite/core/test_retired_wal_generation_capture.py`, `tests/persistence_sqlite/core/test_session_model_usage_pk_heal.py`, `tests/persistence_sqlite/core/test_state_db_corrupt_quarantine.py`, `tests/persistence_sqlite/core/test_state_db_malformed_repair.py`, `tests/persistence_sqlite/core/test_state_db_repair_live_writer_guard.py`, `tests/persistence_sqlite/core/test_state_db_repair_loop_cap.py`, `tests/persistence_sqlite/core/test_state_db_repair_loop_mtime.py`, `tests/persistence_sqlite/core/test_state_db_repair_non_destructive.py`, `tests/persistence_sqlite/core/test_storage_health_latch.py`, `tests/persistence_sqlite/core/test_zeroed_db_quarantine_race.py` | not translated | data migration / legacy repair: runs only in upstream's writable open (Python owns migrations; Rust only reads markers). |
| `tests/persistence_sqlite/core/test_deleted_wal_checkpoint_guard.py`, `tests/persistence_sqlite/core/test_fts_index_fail_open.py`, `tests/persistence_sqlite/core/test_fts_optimize_progress.py`, `tests/persistence_sqlite/core/test_fts_projection_integrity.py`, `tests/persistence_sqlite/core/test_fts_rank_corruption_scope.py`, `tests/persistence_sqlite/core/test_fts_rebuild_corruption_class.py`, `tests/persistence_sqlite/core/test_fts_runtime_rebuild.py`, `tests/persistence_sqlite/core/test_readonly_fts_decode_error.py`, `tests/persistence_sqlite/core/test_rebuild_table_atomic.py`, `tests/persistence_sqlite/core/test_state_db_fts_segment_collision_probe.py`, `tests/persistence_sqlite/core/test_wal_checkpoint_strategy.py`, `tests/persistence_sqlite/housekeeping/test_auto_prune_and_vacuum.py` | not translated | FTS optimize/rebuild/maintenance internals: Python-owned (`optimize-storage` is out). |
| `tests/persistence_sqlite/core/test_storage_import_boundary.py`, `tests/persistence_sqlite/housekeeping/test_delete_and_export.py`, `tests/persistence_sqlite/housekeeping/test_import_deleted_session.py`, `tests/persistence_sqlite/housekeeping/test_portability_export_precision.py`, `tests/persistence_sqlite/housekeeping/test_portability_foreign_identifier.py`, `tests/persistence_sqlite/housekeeping/test_portability_parity.py`, `tests/persistence_sqlite/housekeeping/test_session_export_batch.py`, `tests/persistence_sqlite/housekeeping/test_session_export_timings.py`, `tests/persistence_sqlite/housekeeping/test_session_import_keep_flags.py`, `tests/persistence_sqlite/housekeeping/test_session_import_value_validation.py`, `tests/persistence_sqlite/housekeeping/test_session_md_export.py` | not translated | session export/import: CLI feature (hermes-cli wave). |
| `tests/persistence_sqlite/gateway/test_delegate_child_route_guard.py`, `tests/persistence_sqlite/gateway/test_history_login_label.py`, `tests/persistence_sqlite/gateway/test_hosted_history_parity.py`, `tests/persistence_sqlite/gateway/test_local_receipt_target_lookup.py`, `tests/persistence_sqlite/gateway/test_named_profile_session_db.py`, `tests/persistence_sqlite/gateway/test_never_active_keyed_prune.py`, `tests/persistence_sqlite/gateway/test_orphan_gateway_session_repair.py`, `tests/persistence_sqlite/gateway/test_peer_identifiers.py`, `tests/persistence_sqlite/gateway/test_placeholder_provenance.py`, `tests/persistence_sqlite/gateway/test_routing_delete.py`, `tests/persistence_sqlite/gateway/test_routing_parity.py`, `tests/persistence_sqlite/gateway/test_routing_replace_delta.py`, `tests/persistence_sqlite/gateway/test_session_peer_recovery.py`, `tests/persistence_sqlite/gateway/test_telegram_topic_selfheal.py`, `tests/persistence_sqlite/gateway/test_topic_binding_extra_columns.py` | not translated | gateway routing / hosted-room persistence: hermes-gateway (Wave 3). |
| `tests/persistence_sqlite/hosted/test_attachments_files.py`, `tests/persistence_sqlite/hosted/test_attachments_parity.py`, `tests/persistence_sqlite/hosted/test_attachments_read_only.py`, `tests/persistence_sqlite/hosted/test_driver_change_rows_read_only.py`, `tests/persistence_sqlite/hosted/test_driver_live_settle.py`, `tests/persistence_sqlite/hosted/test_handoff.py`, `tests/persistence_sqlite/hosted/test_link_file_mode.py`, `tests/persistence_sqlite/hosted/test_peers_parity.py`, `tests/persistence_sqlite/hosted/test_placement.py`, `tests/persistence_sqlite/hosted/test_room_kinds.py`, `tests/persistence_sqlite/hosted/test_rooms_owner.py`, `tests/persistence_sqlite/hosted/test_shared_write_lock.py` | not translated | hosted/Desktop runtime only (out). |
| `tests/persistence_sqlite/workers/test_runtime_adoption.py`, `tests/persistence_sqlite/workers/test_runtime_worker.py`, `tests/persistence_sqlite/workers/test_runtime_worker_children.py`, `tests/persistence_sqlite/workers/test_runtime_worker_compaction.py`, `tests/persistence_sqlite/workers/test_runtime_worker_compression.py`, `tests/persistence_sqlite/workers/test_runtime_worker_compression_admission.py`, `tests/persistence_sqlite/workers/test_runtime_worker_compression_annotations.py`, `tests/persistence_sqlite/workers/test_runtime_worker_compression_cleanup.py`, `tests/persistence_sqlite/workers/test_runtime_worker_compression_flush.py`, `tests/persistence_sqlite/workers/test_runtime_worker_context.py`, `tests/persistence_sqlite/workers/test_runtime_worker_history.py`, `tests/persistence_sqlite/workers/test_runtime_worker_lifecycle.py`, `tests/persistence_sqlite/workers/test_runtime_worker_metadata.py`, `tests/persistence_sqlite/workers/test_runtime_worker_operations.py`, `tests/persistence_sqlite/workers/test_runtime_worker_read_fence.py`, `tests/persistence_sqlite/workers/test_runtime_worker_rotation_automation.py`, `tests/persistence_sqlite/workers/test_runtime_worker_summary_probe.py`, `tests/persistence_sqlite/workers/test_runtime_worker_title_retry.py`, `tests/persistence_sqlite/workers/test_runtime_worker_turn_cleanup.py`, `tests/persistence_sqlite/workers/test_runtime_worker_usage.py`, `tests/persistence_sqlite/workers/test_worker_crash_rollback.py`, `tests/persistence_sqlite/workers/test_worker_history_paints_once.py`, `tests/persistence_sqlite/workers/test_worker_leases.py`, `tests/persistence_sqlite/workers/test_worker_lineage_exclusion.py`, `tests/persistence_sqlite/workers/test_worker_lineage_index.py`, `tests/persistence_sqlite/workers/test_worker_receipts.py`, `tests/persistence_sqlite/workers/test_worker_transcript.py`, `tests/persistence_sqlite/workers/test_worker_verbs.py` | not translated | worker-execution ledger: gateway runtime (Wave 3). |
| `tests/contracts/test_replace_transcript_contract.py`, `tests/contracts/test_seam_verbs.py`, `tests/contracts/test_session_queries_contract.py` | not translated | backend-registration harness / seam verbs of the Python storage interface. |
| `tests/contracts/authority/test_admission_extras_contract.py`, `tests/contracts/authority/test_admission_gate_live_contract.py`, `tests/contracts/authority/test_admission_hosted_contract.py`, `tests/contracts/authority/test_admission_lifecycle_contract.py`, `tests/contracts/authority/test_admission_media_contract.py`, `tests/contracts/authority/test_admission_reads_contract.py`, `tests/contracts/authority/test_admissions_contract.py`, `tests/contracts/authority/test_authority_spine.py`, `tests/contracts/authority/test_binding_history_contract.py`, `tests/contracts/authority/test_binding_lineage_contract.py`, `tests/contracts/authority/test_binding_moved_store_contract.py`, `tests/contracts/authority/test_bindings_api_contract.py`, `tests/contracts/authority/test_bindings_contract.py`, `tests/contracts/authority/test_caller_gap_authority_contract.py`, `tests/contracts/authority/test_coordination.py`, `tests/contracts/authority/test_coordination_contract.py`, `tests/contracts/authority/test_delegation_ledger_contract.py`, `tests/contracts/authority/test_delegation_prune_contract.py`, `tests/contracts/authority/test_delete_footprint_contract.py`, `tests/contracts/authority/test_delivery_ledger_contract.py`, `tests/contracts/authority/test_handoff_settled_contract.py`, `tests/contracts/authority/test_mutation_commands_contract.py`, `tests/contracts/authority/test_owner_rule_contract.py`, `tests/contracts/authority/test_pending_handoff_parity.py`, `tests/contracts/authority/test_reference_admission_parity.py`, `tests/contracts/authority/test_reference_authority_parity.py`, `tests/contracts/authority/test_reference_binding_parity.py`, `tests/contracts/authority/test_reference_compression_lease_parity.py`, `tests/contracts/authority/test_reference_handoff_parity.py`, `tests/contracts/authority/test_reference_lease_reclamation_parity.py`, `tests/contracts/authority/test_reference_reset_leases_parity.py`, `tests/contracts/authority/test_rename_compressed_lineage_contract.py`, `tests/contracts/authority/test_runtime_contract.py`, `tests/contracts/authority/test_runtime_picks_contract.py`, `tests/contracts/authority/test_runtime_reads_contract.py`, `tests/contracts/authority/test_subagent_ledger_contract.py` | not translated | authority/admission protocol contracts: hermes-gateway (Wave 3). |
| `tests/contracts/conversation/test_acp_cwd_backfill_contract.py`, `tests/contracts/conversation/test_activity_vocabulary.py`, `tests/contracts/conversation/test_batch_append_progress_contract.py`, `tests/contracts/conversation/test_billing_route_contract.py`, `tests/contracts/conversation/test_caller_gap_conversation_contract.py`, `tests/contracts/conversation/test_compacted_tool_display_contract.py`, `tests/contracts/conversation/test_compaction_carried_tail_contract.py`, `tests/contracts/conversation/test_delete_empty_pinned_contract.py`, `tests/contracts/conversation/test_delete_reads_contract.py`, `tests/contracts/conversation/test_float_text_contract.py`, `tests/contracts/conversation/test_guarded_delete_contract.py`, `tests/contracts/conversation/test_held_compaction_contract.py`, `tests/contracts/conversation/test_held_coverage_markers_contract.py`, `tests/contracts/conversation/test_imported_generation_parity.py`, `tests/contracts/conversation/test_latest_todo_result.py`, `tests/contracts/conversation/test_lineage_config_parity.py`, `tests/contracts/conversation/test_lineage_content_identity_parity.py`, `tests/contracts/conversation/test_lineage_display_identity_parity.py`, `tests/contracts/conversation/test_live_message_codec_contract.py`, `tests/contracts/conversation/test_local_lineage_contract.py`, `tests/contracts/conversation/test_message_verbs_contract.py`, `tests/contracts/conversation/test_messages.py`, `tests/contracts/conversation/test_missing_transcript_parent_parity.py`, `tests/contracts/conversation/test_model_config_corrupt_contract.py`, `tests/contracts/conversation/test_onboarding_advance_contract.py`, `tests/contracts/conversation/test_owner_backfill_stamp_contract.py`, `tests/contracts/conversation/test_prompt_cache_clock_contract.py`, `tests/contracts/conversation/test_prompt_refresh_contract.py`, `tests/contracts/conversation/test_prune_rewrite_lease_contract.py`, `tests/contracts/conversation/test_reference_attribution_resolution.py`, `tests/contracts/conversation/test_reference_lineage_roots.py`, `tests/contracts/conversation/test_reference_listing_roots.py`, `tests/contracts/conversation/test_reference_message_parity.py`, `tests/contracts/conversation/test_reference_message_roots.py`, `tests/contracts/conversation/test_reference_recent_route_eligibility.py`, `tests/contracts/conversation/test_reference_retirement_collision.py`, `tests/contracts/conversation/test_reference_session_roots.py`, `tests/contracts/conversation/test_reference_session_usage_parity.py`, `tests/contracts/conversation/test_reference_usage_accounting.py`, `tests/contracts/conversation/test_refused_turn_contract.py`, `tests/contracts/conversation/test_reset_lineage_contract.py`, `tests/contracts/conversation/test_restored_from_store_contract.py`, `tests/contracts/conversation/test_rewind_refusal_text_contract.py`, `tests/contracts/conversation/test_row_snapshot_contract.py`, `tests/contracts/conversation/test_search_combining_marks.py`, `tests/contracts/conversation/test_search_quoted_prefix.py`, `tests/contracts/conversation/test_session_detail_contract.py`, `tests/contracts/conversation/test_session_reads_contract.py`, `tests/contracts/conversation/test_session_record_factory.py`, `tests/contracts/conversation/test_session_row_projection_contract.py`, `tests/contracts/conversation/test_session_summary_contract.py`, `tests/contracts/conversation/test_session_window_unbounded_contract.py`, `tests/contracts/conversation/test_sessions.py`, `tests/contracts/conversation/test_spillover_retirement_contract.py`, `tests/contracts/conversation/test_store_owner_contract.py`, `tests/contracts/conversation/test_stored_reads_contract.py`, `tests/contracts/conversation/test_summary_projection_parity.py`, `tests/contracts/conversation/test_transcript_copy_contract.py`, `tests/contracts/conversation/test_transcript_cursor_paging_contract.py`, `tests/contracts/conversation/test_usage.py`, `tests/contracts/conversation/test_usage_analytics_contract.py`, `tests/contracts/conversation/test_usage_contract.py`, `tests/contracts/conversation/test_usage_read_barrier_contract.py`, `tests/contracts/conversation/test_value_isolation_contract.py` | not translated | conversation-repository contracts run against Python's in-memory reference backend; the SQLite behaviour they pin is covered by the persistence_sqlite translations above or belongs to display/accounting/local-lineage features not ported. |
| `tests/contracts/core/test_admin_doors_contract.py`, `tests/contracts/core/test_admin_recovery_errors_contract.py`, `tests/contracts/core/test_admin_restore_checks_contract.py`, `tests/contracts/core/test_awaitable_form_contract.py`, `tests/contracts/core/test_backend_door_contract.py`, `tests/contracts/core/test_contract_accounting.py`, `tests/contracts/core/test_handle_mode_contract.py`, `tests/contracts/core/test_literal_artifacts.py`, `tests/contracts/core/test_profile_scope_contract.py`, `tests/contracts/core/test_same_store_contract.py`, `tests/contracts/core/test_spine_smoke.py`, `tests/contracts/core/test_storage_health_contract.py` | not translated | backend-door / admin / scope harness contracts of the Python storage interface. |
| `tests/contracts/gateway/test_hosted_room_attachments_contract.py`, `tests/contracts/gateway/test_hosted_room_attachments_files_contract.py`, `tests/contracts/gateway/test_hosted_room_attachments_reads_contract.py`, `tests/contracts/gateway/test_hosted_room_driver_contract.py`, `tests/contracts/gateway/test_hosted_room_driver_recovery_contract.py`, `tests/contracts/gateway/test_hosted_room_handoff_contract.py`, `tests/contracts/gateway/test_hosted_room_log_contract.py`, `tests/contracts/gateway/test_hosted_room_peers_contract.py`, `tests/contracts/gateway/test_hosted_room_policy_contract.py`, `tests/contracts/gateway/test_hosted_room_replicas_contract.py`, `tests/contracts/gateway/test_hosted_rooms_contract.py`, `tests/contracts/gateway/test_reference_activity_parity.py`, `tests/contracts/gateway/test_reference_peer_publication.py`, `tests/contracts/gateway/test_reference_routing_snapshots.py`, `tests/contracts/gateway/test_reference_topic_parent.py`, `tests/contracts/gateway/test_routing.py`, `tests/contracts/gateway/test_routing_contract.py`, `tests/contracts/gateway/test_transport_profile_contract.py` | not translated | gateway routing/hosted protocol contracts: hermes-gateway (Wave 3). |
| `tests/contracts/housekeeping/test_lineage_adoption.py`, `tests/contracts/housekeeping/test_maintenance.py`, `tests/contracts/housekeeping/test_maintenance_contract.py`, `tests/contracts/housekeeping/test_profile_identity_contract.py`, `tests/contracts/housekeeping/test_prune_reclaim_estimate_contract.py`, `tests/contracts/housekeeping/test_reference_canonical_export.py`, `tests/contracts/housekeeping/test_reference_export_parity.py`, `tests/contracts/housekeeping/test_reference_foreign_collision_parity.py`, `tests/contracts/housekeeping/test_reference_heartbeat_profile_parity.py`, `tests/contracts/housekeeping/test_reference_import_atomicity.py`, `tests/contracts/housekeeping/test_reference_import_clock_parity.py`, `tests/contracts/housekeeping/test_reference_import_concurrency_parity.py`, `tests/contracts/housekeeping/test_reference_import_publication_parity.py`, `tests/contracts/housekeeping/test_reference_profile_origins.py`, `tests/contracts/housekeeping/test_reference_profile_rekey_atomicity.py`, `tests/contracts/housekeeping/test_reference_prune_busy_parity.py`, `tests/contracts/housekeeping/test_reference_recency_parity.py`, `tests/contracts/housekeeping/test_reference_remaining_parity.py`, `tests/contracts/housekeeping/test_session_export_helpers.py`, `tests/contracts/housekeeping/test_session_retention.py`, `tests/contracts/housekeeping/test_state_meta_contract.py` | not translated | housekeeping/maintenance protocol contracts (sweeps, prunes, export): Python-owned maintenance or hermes-cli. |
| `tests/contracts/workers/test_reference_delegation_digest.py`, `tests/contracts/workers/test_reference_delegation_ledger.py`, `tests/contracts/workers/test_reference_delegation_timestamps.py`, `tests/contracts/workers/test_reference_title_precedence.py`, `tests/contracts/workers/test_reference_worker_addressing.py`, `tests/contracts/workers/test_reference_worker_append_guards.py`, `tests/contracts/workers/test_reference_worker_transcript.py`, `tests/contracts/workers/test_worker_authority_contract.py`, `tests/contracts/workers/test_worker_cache_clock_contract.py`, `tests/contracts/workers/test_worker_compaction_contract.py`, `tests/contracts/workers/test_worker_compression_contract.py`, `tests/contracts/workers/test_worker_compression_reads_contract.py`, `tests/contracts/workers/test_worker_delegation_delivery_contract.py`, `tests/contracts/workers/test_worker_delegation_identity_contract.py`, `tests/contracts/workers/test_worker_delegation_payload_order_contract.py`, `tests/contracts/workers/test_worker_delegations_contract.py`, `tests/contracts/workers/test_worker_executions_contract.py`, `tests/contracts/workers/test_worker_operations_contract.py`, `tests/contracts/workers/test_worker_receipt_contract.py`, `tests/contracts/workers/test_worker_receipts_contract.py`, `tests/contracts/workers/test_worker_sessions_contract.py`, `tests/contracts/workers/test_worker_usage_legacy_parity.py` | not translated | worker-execution protocol contracts: gateway runtime (Wave 3). |

### /branch and automation state (SlashFeatures)

| Upstream test | Rust test | Notes |
|---|---|---|
| `tests/hermes_cli/test_branch_command.py`, `tests/gateway/test_session_mutation_branch.py` (persistence parts) | `branch_test.rs::{branch_copies_visible_rows_and_links_the_parent, branch_of_an_empty_parent_creates_nothing}` | `_persist_branch`: `_branched_from`, parent system prompt, `_fork_after_row_id`, copied timestamps/reasoning, `count`, failed title rolls the child back. |
| `tests/gateway/test_branch_routing_columns.py`, `test_branch_after_compressed_root_delete.py`, `test_branch_secondary_profile_origin.py`, `tests/hermes_cli/test_branch_fork_boundary_reload.py` | not translated | routing columns / multi-profile origin / fork-boundary reload of the Python session registry. |
| `state_meta` CAS + prefix (`state_meta.replace`, `list_prefix` used by `hermes_cli/goals.py`, `loops.py`) | `branch_test.rs::meta_compare_and_set_and_prefix_listing` | own edge test |

## hermes-stt

Upstream @ b071c23b, `tests/speech/` and `tests/gateway/` (per `inv-InvSpeechRules.md` §5). The Go port has no STT tests.

| Upstream test file | Rust location | Notes |
|---|---|---|
| `tests/speech/test_transcription_command_providers.py` | `src/template.rs` tests (rendering table dumped from upstream `render_command_template`, cmd.exe refusal), `src/command.rs` tests (resolution rules, timeout/format fallbacks, output file > stdout, exit/timeout/no-output/missing-file envelopes), `src/transcriber.rs::unknown_provider_reports_not_registered` (`:303`) | |
| `tests/speech/test_transcription.py` | `src/cloud.rs` tests (OpenAI multipart shape, `languages[]` for gpt-transcribe, status error envelope, transcript normalization, keyless local base_url), `src/transcriber.rs` tests (model defaults, disabled, unsupported format) | SDK-mock specifics (client close, exception classes) not translated: no SDK. |
| `tests/speech/test_transcription_tools.py` | `src/cloud.rs` (`rest_provider_errors_and_empty_transcript`, `elevenlabs_error_detail_shapes`) | xAI OAuth refresh-retry cases skipped: provider OAuth is out (PARITY). |
| `tests/speech/test_transcription_chunking.py` | `src/chunking.rs` tests (limits, cut points, hallucination filter) | ffmpeg-driven split covered by logic tests only. |
| `tests/speech/test_stt_cloud_trim.py` | `src/audio.rs::trim_settings_defaults_and_overrides` | ffmpeg invocations not mocked. |
| `tests/speech/test_stt_language_resolution.py` | `src/settings.rs::language_resolution_order` | |
| `tests/speech/test_stt_silence_hallucinations.py` | `src/chunking.rs::hallucinations` | |
| `tests/speech/test_transcription_deepinfra.py` | `src/cloud.rs::openai_shape_sends_multipart_and_reads_json` (deepinfra label path) | Live catalog fetch not tested. |
| `tests/speech/test_stt_resolution_passive.py` | not translated | Tests faster-whisper lazy-install passivity; local faster-whisper is out. |
| `tests/speech/test_transcription_plugin_dispatch.py`, `test_pre_transcription_hook.py` | not translated | Python plugin system is out. |
| `tests/speech/test_transcription_streaming.py` | not translated | Live streaming STT belongs to voice mode, not in this crate. |
| `tests/speech/test_audio_container.py` | not translated | Container sniffing lives with gateway media handling. |
| `tests/speech/test_stt_idle_unload.py`, `test_transcription_whisper_cpp.py`, `test_transcription_dotenv_fallback.py` | not translated | internal / out (faster-whisper, managed whisper.cpp). |
| `tests/gateway/test_stt_config.py`, `test_stt_transcript_echo_config.py`, `test_stt_audio_content_dedup.py`, `test_busy_voice_note_transcribed_once.py`, `test_voice_transcode.py` | → hermes-gateway | Gateway-side behaviour. |

### Rust-own tests (local transcribe.cpp)
`src/local.rs`: platform→package mapping incl. windows arm64 error, unknown quant error text, language outside the 14 → auto, missing GGUF → `run 'hermes-rs stt install'`, config changes, FFI struct sizes vs header, SHA mismatch aborts and deletes the download (local axum server), install extracts the native tarball and deletes other quants.

Manual end-to-end: `STT_E2E_HOME=/tmp/x cargo run -p hermes-stt --example stt_e2e -- /tmp/t.aiff de` (downloads ~335 MB).

## hermes-tools approval (`crates/hermes-tools/src/approval`)

Fixtures (dumped from upstream @ pin, never hand-edited; HOME=/home/user, HERMES_HOME=/home/user/.hermes):
- `tests/fixtures/approval_parity.json` (`tools/fixtures/dump_approval.py`): 6263 commands — the Go corpus plus every
  command upstream's approval tests feed `detect_hardline_command` / `detect_dangerous_command` / `check_sudo_stdin_guard`.
- `tests/fixtures/approval_aux.json` (`tools/fixtures/dump_approval_aux.py`): 2010 helper inputs collected the same way
  (`_strip_shell_comments`, `_has_allowlist_shell_operator`, `detect_remote_writes`, `detect_content_rule_keys`,
  `_match_user_deny_rule` with the deny globs in force).
- `src/approval/patterns.json` (`tools/fixtures/dump_approval_patterns.py`): the detector's regex sources, compiled at
  runtime (not a test fixture).

| Source | Rust test | Notes |
|---|---|---|
| Go `detect_test.go::TestUpstreamParity` + `testdata/parity.json` | `approval_parity::upstream_parity_all_cases` | regenerated at the pin: 6263 cases (Go had 116), every verdict and description |
| Go `detect_test.go::TestHomeFolding` | `approval_detect::test_home_folding` | |
| Go `internal/tools/approval/approval_test.go::TestGate` | `approval_gate::test_gate_*` (floors/modes, sudo password, hardline beats allowlist, quoted prose, single-query, allowlist key/exact/glob, prompt once/deny/timeout) | |
| Go `internal/tools/approval/approval_test.go::TestGateRemembersChoices` | `approval_gate::test_gate_remembers_choices` | `always` lands in `command_allowlist` of config.yaml |
| Go `internal/tools/approval/approval_test.go::TestGateCancelled` | `approval_gate::test_cancelled_prompt_is_not_a_user_denial` | upstream `Unanswered("cancelled")` semantics |
| Go `internal/tools/approval/approval_test.go::TestScopedPrompterAnswersInsteadOfTheHuman` | `approval_gate::test_session_grant_is_per_session` | Rust scopes by `ToolCtx.session_id` + `approval_prompt`, not a context prompter |
| Go `smart_test.go::TestStripShellComments` | `approval_smart::test_strip_shell_comments` | upstream drift on blank lines (`approval/smart.py:142`) |
| Go `smart_test.go::TestParseVerdict`, `TestSmartReviewEscalatesFailures`, `TestSmartReviewWithoutClient` | `approval_gate::test_smart_escalates_and_failures_escalate` | |
| Go `smart_test.go::TestSmartReviewPrompt` | `approval_gate::test_smart_policy_goes_to_the_system_prompt_only`, `test_smart_approves_only_that_command` | task `approval`, max_tokens 16, temperature 0, reasoning off |
| Go `smart_gate_test.go` (approve/deny/escalate/timeout/breaker/per-session/disabled/hardline/off/session-skip) | `approval_gate::test_smart_*`, `test_breaker_*`, `test_human_denials_never_count_towards_the_breaker` | |
| Go `smart_gate_test.go::TestSessionContext` | — | internal (context helper) |
| `tests/approval/hardline_*`, `heredoc_*`, `test_approval_*` detection/quoting/git/carrier/windows/pipe/fetch/applescript/sql/reverse-shell/registry/docker/variation-selector/prompt-expansion/upload-owner/backtracking files, `test_hardline_*`, `test_execution_flag_detection`, `test_gnu_long_option_abbreviation_bypass`, `test_shell_bypass_denylist`, `test_wrapper_paths`, `test_docker_*`, `test_guard_invariants` | `approval_parity::upstream_parity_all_cases` | contract: their command corpora are the fixture inputs |
| `tests/tools/test_approval_lifecycle_guard_parity.py`, `test_approval_sensitive_home_writes.py`, `test_approval_provenance.py` (detection inputs) | `approval_parity::upstream_parity_all_cases` | |
| `test_smart_approval_comments.py`, `test_smart_approval_multiline.py`, `test_smart_approval_injection.py` | `approval_smart::*`, `approval_aux::upstream_helper_parity` (strip) | |
| `test_allowlist_quoted_metachars.py` | `approval_aux::upstream_helper_parity` (allowlist_op) | |
| `test_unattended_remote_vcs.py` | `approval_aux` (remote), `approval_gate::test_cron_deny_and_approve`, `test_single_query_person_may_push_but_hermes_launched_may_not` | |
| `test_approval_content_rule_keys.py` | `approval_aux` (content), `approval_gate::test_content_rules_need_their_own_consent` | |
| `test_approval_deny_rules.py` | `approval_aux` (deny), `approval_gate::test_deny_rules_block_even_under_off` | |
| `test_approval_config_readonly.py` | `approval_gate::test_unreadable_config_blocks_every_command` | |
| `test_command_guards.py` | `approval_gate::test_gate_*`, `test_deny_rules_block_even_under_off` (docker) | |
| `test_denial_circuit_breaker.py` | `approval_gate::test_breaker_*` | eviction cap (256) is internal |
| `test_cron_approval_mode.py`, `test_cron_not_interactive.py` | `approval_gate::test_cron_deny_and_approve` | |
| `test_single_query_approval_mode.py`, `test_single_query_lineage.py` | `approval_gate::test_gate_single_query_deny_and_approve`, `test_single_query_person_may_push_but_hermes_launched_may_not` | |
| `test_unattended_context_stack.py`, `test_approval_unattended_presence.py` | `approval_gate::test_unattended_platform_and_turn` | |
| `test_approval_scan_incomplete_human_only.py`, `test_approval_scan_budget_prompt.py`, `test_approval_scan_fallback_coverage.py` | `approval_gate::test_scan_incomplete_is_human_only_and_one_shot`, parity fixture | |
| `test_permanent_allowlist_live_reload.py`, `test_permanent_allowlist_reconcile.py` | `approval_gate::test_permanent_allowlist_live_reload_and_reconcile` | |
| `test_allowlist_legacy_config.py` | `approval_gate::test_allowlist_legacy_string_config` | |
| `test_approval_user_summary.py` | `approval_gate::test_gate_prompt_once_deny_timeout` | CLI display half belongs to the CLI vertical |
| `test_approval_cancelled_attribution.py` | `approval_gate::test_cancelled_prompt_is_not_a_user_denial`, `test_gateway_deny_with_reason_and_withdrawal` | |
| `test_approval_detached_fork.py` | `approval_gate::test_background_fork_cannot_ask` | maps to `ToolCtx.background_review` |
| `test_plugin_escalation_unattended_deny.py`, `tests/tools/test_request_tool_approval.py` | `approval_gate::test_plugin_escalation_fails_closed_without_a_human` | |
| `tests/tools/test_approval_provenance.py` (note text) | `approval_gate::test_preapproval_note` | |
| `test_approval_yolo.py`, `test_yolo_mode.py` | `approval_gate::test_session_yolo_bypasses_only_its_session` | process `--yolo` is frozen per process (not testable in-process) |
| `test_smart_approval_reasoning.py`, `test_smart_approval_policy.py` | `approval_gate::test_smart_reasoning_respects_operator_config`, `test_smart_policy_goes_to_the_system_prompt_only` | |
| `test_approval_mode_parity.py` | `approval_gate::test_gate_floors_and_modes` (YAML `off`) | |
| `tests/tools/test_write_approval.py` (gate + pending store) | `approval_write::*` | memory-tool / `/memory pending` halves: hermes-memory, CLI testmaps |
| `test_approval_gateway_wait_*`, `test_clarify_gateway.py`, `test_slash_confirm.py`, `tests/tools/test_async_approval_lease.py` | — | gateway vertical (queues, leases, cards) |
| `test_approval_interrupt.py`, `test_approval_timeout_overflow.py`, `test_approval_hook_session_id.py`, `test_translate_execute_context.py`, `test_approval_launchctl_performance.py` | — | internal (Python threads/contextvars/timing) |
| `test_self_repo_guard*.py` | — | skipped: guards a Python source checkout; hermes-rs runs from a binary |
| `tests/tools/test_execute_code_*`, `test_computer_use_approval_isolation.py` | — | out: execute_code / computer_use |
| `tests/tools/test_approval_plugin_hooks.py`, `test_approval_answer_allowlist.py` | — | plugin hooks/transports out (Python plugins); answer allow-list covered by `test_unrecognized_answer_is_no_consent` |
| `test_threat_patterns*.py` | hermes-memory testmap | the threat library lives in `hermes_memory::threat` |

## hermes-tools skills

| Source | Kind | Rust |
|---|---|---|
| Go `internal/skills/skills_test.go` `TestListMatchesUpstream` / `TestViewMatchesUpstream` / `TestIndexMatchesUpstream` | Go | `tests/skills_upstream.rs` `list_matches_upstream`, `view_matches_upstream`, `index_matches_upstream` (fixture `skills_upstream.json`, compared byte-for-byte; skipped with a reason when the host platform differs from the fixture's recorded one) |
| Go `TestEmptyCatalog` | Go | `skills_upstream.rs` `empty_catalog` |
| Go `TestToolsDecodeArgs` | Go | `skills_upstream.rs` `view_preprocesses_template_vars` (schema decoding is the registry's job) |
| Go `internal/skills/manage_test.go` (7 tests) | Go | `tests/skills_manage.rs` `create_lands_in_profile_category_and_create_dir`, `rejects_bad_ops_without_touching_disk`, `patch_replace_all_and_rewrite`, `support_files_write_and_remove`, `delete_is_sole_op`, `batch_is_all_or_nothing`, `legacy_flat_shape` — messages follow upstream @ pin (`// upstream drift`: Go invented its own error strings) |
| Go `cmd/hermes-go/skills_test.go` | Go | CLI; belongs to hermes-cli |
| `tests/tools/test_skill_linter.py` | contract | `tests/skills_linter.rs` (all 18 cases) |
| `tests/tools/test_skill_manage_batch.py` | contract | `skills_manage.rs` `create_plus_files_atomic`, `advisory_findings_ride_on_the_op_result`, `failed_create_batch_removes_partial_skill`, `validation_rules`, `intra_batch_conflict_guard`, `cross_skill_batch_rollback_keeps_adopted_dir`, `gated_batch_stages_once_and_replays`; `test_failed_restore_never_destroys_the_skill` needs a fault-injected copytree (not reachable without mocks) |
| `tests/tools/test_skill_size_limits.py` | contract | `skills_manage.rs` `size_limits` |
| `tests/tools/test_skill_ledger.py`, `test_skill_ledger_delta.py` | contract | `skills_manage.rs` `mutations_are_ledgered_and_rollbackable`, `ledger_delta_drops_unchanged_paths`; curator-backup tarball fill cases: out (curator) |
| `tests/tools/test_skill_view_traversal.py` | contract | `skills_upstream.rs` `view_rejects_escaping_names` |
| `tests/tools/test_skill_view_dedup.py` | contract | `skills_upstream.rs` `repeat_view_dedups_until_reset` |
| `tests/tools/test_skills_guard.py` | contract | `tests/skills_guard.rs` (policy, trust, verdict, every rule family, decoding views, Python lexer exemptions, link masking, denylist demotion, continued shell args, structure, report, cache); utf-16/idna codec decoding and 3.12 f-string tokenization cases: see `// ponytail` in `guard.rs` |
| `tests/tools/test_skills_guard_agent_config.py` | contract | covered by the generated pattern table (`guard_patterns.rs`, dumped from upstream) + `pattern_families` |
| `tests/tools/test_skill_manager_tool.py` | contract | key behaviours in `skills_manage.rs` (create/patch/edit/delete/write_file/remove_file, background-review guards in `background_review_guards`) |
| `tests/tools/test_skills_tool.py` | contract | `skills_upstream.rs` (list/view/index fixture + platform/disabled/conditional cases in `platform_disabled_and_conditional_hiding`) |
| `tests/tools/test_skill_usage.py` | contract | usage writes asserted in `repeat_view_dedups_until_reset`, `mutations_are_ledgered_and_rollbackable`; curator reporting/lifecycle: out |
| `tests/tools/test_skills_hub*.py`, `test_skills_sync.py`, curator tests | — | out (skills hub, bundled sync, curator) |
| `tests/tools/test_plugin_skills.py`, `test_skill_usage_plugin_rows.py`, `test_setup_beat_plugin_skills.py` | — | out (Python plugin system) |
| `tests/tools/test_skills_tool_discovery_cache.py`, `test_skills_runtime_cache.py`, `test_skills_signature_settling.py` | internal | caches not ported (per-call rescan) |
| `tests/skills/*` | — | bundled skill content: out |
| own | edge | `src/skills/guard.rs` `every_pattern_compiles` (all upstream regexes compile under fancy-regex) |

## hermes-tools (core)

Approval and skills have their own maps (`hermes-tools-approval.md`, `hermes-tools-skills.md`).
Tests sit in the modules they cover (`#[cfg(test)]`) and in `crates/hermes-tools/tests/`.

| Source test (Go `internal/tools/**`, upstream `tests/tools`) | Rust test | Status |
|---|---|---|
| Go `registry_test.go`, upstream `test_registry.py` (contract parts) | `registry::tests::*` | ported |
| upstream `test_toolsets.py` | `toolsets::tests::*` | ported |
| Go `todo_test.go`, upstream `test_todo_tool.py` | `todo::tests::*` | ported |
| Go `clarify_test.go`, upstream `test_clarify_tool.py` | `clarify::tests::{normalize_errors_and_marks, result_statuses, unavailable_without_hook}` | ported |
| upstream `test_fuzzy_match.py` | `fuzzy_match::tests::*` | ported |
| upstream `test_patch_parser.py` | `files::v4a::tests::*` | ported |
| Go `files_test.go`, upstream `test_file_tools*.py` (contract) | `files::{ops,safety,tracking,search,extract}::tests::*` | ported (extraction samples generated in-test) |
| upstream `test_search_native_rg.py` | `files::search::tests::*` | ported |
| Go `terminal/terminal_test.go`, upstream `test_terminal_tool.py` | `terminal::tests::*`, `terminal::guards::tests::*`, `terminal::env::tests::*` | ported |
| upstream `test_process_registry*.py` (contract) | `terminal::process::tests::*`, `terminal::process_tool::tests::actions_and_errors` | ported |
| Go `terminal/docker_test.go` | — | not ported: needs a Docker daemon; argv building covered by `env::DockerEnv::create` review only |
| upstream `test_tool_output_truncate.py`, `test_tool_result_storage.py` | `results::tests::*` | ported |
| Go `internal/tools/delegate/delegate_test.go` | `delegate::tests::limits_and_delivery_variants` | schema part ported; execution lives in hermes-agent |
| Go `sessionsearch_test.go` | `session_search::tests::*` | helper level ported; end-to-end shapes need a seeded state.db (follow hermes-state fixtures) |
| upstream `test_cronjob_tools.py` (contract) | `cronjob::tests::*` | ported |
| Go `web_test.go` (Tavily), upstream `test_web_tools_truncate.py`, `test_web_result_cache.py` | `web::tests::*`, `web::providers::tests::*` | offline parts ported (no network) |
| upstream `test_redact*.py` (derived text) | `redact::tests::*` | partial (subset redactor) |
| upstream `tests/agent/checkpoints/test_checkpoint_manager.py` (contract parts: take once per turn, list, diff, session diff, restore incl. pre-rollback snapshot, validation messages) | `checkpoint::tests::{take_list_diff_and_restore_round_trip, hash_and_path_validation_match_upstream_messages, disabled_or_broad_dirs_never_snapshot}` | ported |
| upstream `test_checkpoint_undo_hint.py` (safe restore keeps user edits), `test_rollback_all_directories.py`, refs (`agent/checkpoints/refs.py`) | `checkpoint::tests::{safe_restore_keeps_user_edits, checkpoint_ref_numbers_and_hashes}` | partial: no `undo_hint` payload (ponytail) |
| upstream `test_checkpoint_gitlinks.py`, `test_checkpoint_size_cap.py`, `test_checkpoint_store_self_exclusion.py`, `test_checkpoint_store_ownership.py`, `test_checkpoint_path_roundtrip.py`, `test_checkpoint_footprint_notice.py` | not translated | gitlink refusal / size cap / store self-exclusion are implemented; their git-edge fixtures are Python-harness specific |
| upstream `tests/agent/test_tool_executor_checkpoint_paths.py` (destructive-command heuristic) | `checkpoint::tests::destructive_command_heuristic` | ported (`_is_destructive_command`) |
| upstream `tests/agent/test_skill_bundles.py`, `tests/hermes_cli/test_bundles.py` (listing / dispatch parts) | `skills::bundles::tests::{slugs_match_upstream, bundles_load_list_and_invoke, empty_listing_names_the_directory}` | ported; `hermes bundles create` CLI CRUD out of scope |

## webui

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

### Web-UI-own tests
- `webui/tests/format.test.ts`: number/token/byte/cost/duration/relative-time formatters (en/de), config dot-path get/set/parse, i18n language detection/interpolation/reactive switch/key guard, hash routing, toast expiry.
- `webui/tests/chat.test.ts`: snapshot folding (tool rows into assistant turns), delta segments, reasoning, tool lifecycle copy-on-write, `message.complete` final text, interim commentary, approval/clarify open/settle/cancel, foreign-session filter, replay gap.

## Inventory cross-check

Upstream test files named in the inventories that the crate sections above do not list. Class: **c** = contract, **i** = internal, **out** = feature out of scope (see `docs/PARITY.md`).

| Upstream test file(s) | Class | Rust location / reason |
|---|---|---|
| `test_think_scrubber.py` | c | `hermes-llm/src/think.rs::{think_scrubber, flush_restores_boundary_for_retry}` |
| `test_tool_batch_segmentation.py`, `test_local_tool_batches.py` | c | `hermes-agent/src/planner.rs` (segment/barrier/scope/worker-cap tests) |
| `test_image_generate_parallel.py` | out | `image_generate` is out |
| `test_sequential_tool_interrupt.py`, `test_cascading_interrupt.py`, `test_concurrent_interrupt.py` | c | `hermes-agent/src/control.rs` (steer/stop/redirect/cancel tests), `tests/loop_mock.rs` interrupt cases; thread-fan-out races of the Python agent are not translated (i) |
| `test_run_budget.py`, `test_max_iteration_handoff.py` | c | `tests/loop_mock.rs` max-iteration / grace-call cases |
| `test_skip_background_review.py` | i | review skip flags are Python call-site plumbing; background review covered in hermes-agent section |
| `test_first_chunk_at_hook.py`, `test_compression_boundary_hook.py` | c | hook event payloads covered by hermes-agent hooks section (`hooks_runtime::*`); these two event-timing files are not translated one by one |
| `test_hooks_cli.py` | c | `hermes-cli/src/cmd/hooks.rs` tests |
| `test_platform_hint_overrides.py` | c | `hermes-agent/src/prompt/tests.rs::platform_hint_overrides` |
| `test_skills_index_format.py`, `test_skills_index_delta.py` | c | `hermes-tools/src/skills/index.rs`; delta-index caching not translated (i) |
| `test_hosted_room_context.py` | c | rooms: hermes-gateway `tests/multiplex.rs` |
| `test_threat_patterns_forget.py` | c | `hermes-memory/src/threat/tests.rs::forget_rules_respects_negation` |
| `test_anthropic_adapter_extra_headers.py`, `test_anthropic_thinking_block_order.py`, `test_anthropic_thinking_disable.py`, `test_transport.py`, `test_types.py`, `test_provider_wire_snapshot_variants.py` | c | `hermes-llm/tests/{wire_snapshot,go_llm_transports}.rs`, `src/resolve.rs` |
| `test_api_max_retries_config.py`, `test_provider_profiles.py` | c | `hermes-llm/tests/resolution_contract.rs` |
| `test_usage_pricing.py` | c | `hermes-llm/src/usage.rs` (`snapshot_cost_and_tiers`, `labels_round_half_even`, …) |
| `test_prompt_cache_ttl_auto.py`, `test_prompt_cache_ttl_default.py`, `test_prompt_cache_ttl_finite.py`, `test_prompt_cache_ttl_propagation.py` | c | `hermes-llm` `src/wire/cache.rs` / `src/keepalive.rs` tests |
| `test_i18n.py`, `test_i18n_languages.py`, `test_i18n_layers.py`, `test_i18n_methods.py`, `test_i18n_tui_packs.py` | c | `hermes-core/tests/i18n.rs` (fixture `i18n.json`) |
| `test_canonical_wire_contract.py`, `test_canonical_wire_contracts.py`, `test_runtime_api.py`, `test_session_commands.py`, `test_protocol.py`, `test_server_requests.py`, `test_tui_gateway_event_replay.py`, `test_tui_gateway_ws.py` | c | `hermes-gateway/tests/ws_runtime.rs::ticket_auth_session_flow_replay_and_approval` (partial, see hermes-gateway section); declared-param error reasons (unknown/missing/mistyped key → `4001 invalid_params` + `fields`): `hermes-gateway/src/maintenance.rs::tests::declared_params_gate_canonical_verbs_before_their_handlers`; profile-bound tickets → `profile_mismatch`: `tests/multiplex.rs`; `test_server_requests.py`: n/a — hermes-rs issues no server→client requests (prompts ride `approval.request`/`clarify.request` events) |
| `test_gateway_client_rpc.py`, `test_gateway_client_ws_target.py` | c | hermes-cli/TUI owner client (`hermes-cli/tests/tui_state.rs`); not translated one by one |
| `test_gateway_chat.py::test_unsupported_launch_options_fail_before_connection`, `::test_refusals_name_the_replacement_and_a_runnable_safe_mode_example` | c | `hermes-cli/src/lib.rs::tests::{unsupported_launch_options_are_refused_with_their_replacement, bypass_launch_needs_an_explicit_model}`, root `tests/cli_e2e.rs::unsupported_launch_option_exits_2_without_owner`; `--image` stays supported (hermes-rs one-shot attaches it), `-w` has no TUI replacement in hermes-rs |
| `test_gateway_chat.py::test_documented_env_opt_ins_ride_the_classic_create_and_bypass_needs_a_model`, `::test_launch_key_flags_are_never_silently_dropped` | c | `hermes-cli/src/lib.rs::tests::launch_policy_carries_every_flag_and_env_opt_in`, `hermes-cli/src/chat.rs::tests::create_params_carry_launch_overrides`; the TUI shares `create_params`, so it carries `--api-key/--base-url/--reasoning` instead of refusing them |
| `test_gateway_chat.py` (resume policy `check_resume_policy`, `/yolo`, cwd/model creation), `test_gateway_chat_flags_live.py`, `test_gateway_chat_failures.py`, `test_gateway_chat_native.py`, `test_gateway_chat_blocking_controls.py`, `test_gateway_chat_commands_live.py`, `test_gateway_chat_pending_preview.py`, `test_gateway_chat_plugin_inject.py`, `test_gateway_chat_query_file_read.py`, `test_gateway_chat_retry_*.py`, `test_gateway_chat_send_directive.py`, `test_gateway_chat_title_live.py`, `test_gateway_chat_unknown.py`, `test_gateway_chat_view_replay_gap.py` | c | owner-side refusals live in hermes-gateway (`authority.rs` create/resume validation, `tests/ws_runtime.rs`); client rendering in `hermes-cli/tests/busy_input.rs`, root `tests/cli_e2e.rs::chat_one_shot_through_the_owner`; client-side resume-policy diffing, plugin inject, retry, `/send` and Python view replay are not translated (the owner refuses resume overrides) |
| `test_retired_commands_tui.py`, `test_slash_fuzzy.py`, `test_slash_folds.py`, `test_commands_execute.py` | c | `hermes-cli/src/slash/mod.rs::{retired_names_answer_a_notice, unknown_command_suggests_close_match, prefix_expansion_prefers_unique_shortest, resolution_table}` |
| `test_cli_shift_enter_newline.py`, `test_cli_terminal_shortcuts.py` | c | `hermes-cli/tests/tui_keys.rs` |
| `test_cron.py`, `test_cron_bot_chat_delivery.py`, `test_cron_incidents.py`, `test_cron_parser_builder.py`, `test_monitor_kind.py` | c | hermes-cron section (delivery, schedule parsing); `monitor` kind is a Python-only job type (out) |
| `test_doctor.py`, `test_doctor_anthropic_base_url.py`, `test_doctor_cache_hogs.py`, `test_doctor_dedicated_provider_skip.py`, `test_doctor_exit_status.py`, `test_doctor_github_token_probe.py`, `test_doctor_ipv6_probe.py`, `test_doctor_live.py`, `test_doctor_no_proxy_ipv6.py`, `test_doctor_structural_corruption.py`, `test_doctor_terminal_backends.py`, `test_doctor_wal_checkpoint_guard.py`, `test_doctor_wal_holder_guard.py` | c | not translated: doctor output is check-by-check prose; hermes-rs runs the in-scope checks (`hermes-api/src/dashboard/routes_ops.rs`); live/network probes need the network (i) |
| `test_dashboard_auth_gate.py`, `test_dashboard_auth_ws_tickets.py`, `test_dashboard_token_auth.py`, `test_dashboard_session_token_file.py`, `test_dashboard_launch_link.py`, `test_webapp_launch.py`, `test_web_server_host_header.py` | c | `hermes-api/src/dashboard/tests.rs::{loopback_token_gate_and_public_paths, gated_mode_login_cookie_and_ws_ticket, loopback_ws_token_admission, launch_page_is_credential_free_with_nonce_csp, window_session_redeems_once_same_origin_only, expired_launch_ticket_is_refused}` |
| `test_dashboard_password_command.py`, `test_dashboard_password_env_names.py` | c | `hermes-api/src/dashboard/tests.rs::{password_line_reader, store_basic_auth_writes_hash_never_password}` |
| `test_dashboard_lifecycle_flags.py`, `test_dashboard_initial_profile_bootstrap.py`, `test_dashboard_unified_launch.py` | c | `hermes-api/src/dashboard/tests.rs::{webui_disabled_refuses_without_download_or_listener, status_shape}`; `--status`/`--stop` lifecycle not translated as unit tests |
| `test_dashboard_admin_endpoints.py`, `test_dashboard_param_clamps.py`, `test_web_routers_status_health.py`, `test_web_server_session_search.py`, `test_web_server_cron_pause_finished.py`, `test_web_server_cron_profiles.py`, `test_web_server_cron_repeat.py`, `test_web_server_messaging_profiles.py`, `test_dashboard_webhook_signature.py` | c | `hermes-api/src/dashboard/tests.rs::{status_shape, sessions_list_etag_and_empty_store, config_env_and_schema_routes, cron_routes, logs_memory_pairing_hooks_webhooks, maintenance_goes_through_the_owner}` |
| `test_web_server_skill_editor.py`, `test_web_server_user_themes.py`, `test_web_server_files.py`, `test_web_server_chat_workspaces.py`, `test_web_server_console_ws.py`, `test_web_server_pty_reconnect.py`, `test_web_server_cors_preflight.py`, `test_web_server.py` | c/out | routes the Svelte UI does not use are not served (plan: only UI routes); console/PTY, workspaces, file browser and themes are out |
| `test_web_routers_destructive_profile_scope.py` | c | `hermes-api/src/dashboard/tests.rs::destructive_routes_refuse_an_unnamed_profile_while_multiplexing` (memory reset, webhook delete, hook create/delete, sessions empty/bulk-delete/prune; credential pool, curator, checkpoints, ops import, update-check, egress, local models are out) |
| `test_dashboard_beside_gateway_after_migration.py`, `test_dashboard_port_free_parity.py`, `test_dashboard_port_held_by_gateway.py`, `test_dashboard_status_beside_gateway.py`, `test_dashboard_status_probe_scope.py`, `test_dashboard_stop_spare_caller.py`, `test_dashboard_system_gateway_elevation.py`, `test_gateway_dashboard_auth_exit.py`, `test_dashboard_procs_kill_grace.py`, `test_cron_dashboard_off_loop.py` | i | Python process supervision of the dashboard beside the gateway; hermes-rs dashboard is a separate client process of the owner |
| `test_web_server_generation_exit.py`, `test_web_server_idle_exit.py`, `test_web_server_idle_proof.py`, `test_web_server_owner_exit.py`, `test_web_server_skew_exit.py`, `test_update_system_dashboard_unit.py` | i | Python dashboard self-exit / update heuristics; not ported |
| `test_dashboard_serve_deprecation_notice.py`, `test_dashboard_tui_backcompat.py`, `test_ssh_session_token_parser.py`, `test_dashboard_plugins_update_all.py` | out | deprecated `serve` alias, desktop/SSH bridge and plugin system are out |
| `test_web_server_stt_lease.py`, `test_stt_picker.py`, `test_plugins_transcription_registration.py`, `test_voice_stop_phrase.py` | out | voice chat / STT plugin registry are out; STT is covered in the hermes-stt section |
| `test_legacy_local.py`, `test_session_ids.py` | c | session id format and legacy rows: hermes-state section (`tests/upstream_core.rs`) |
| `test_mcp_liveness_catalog.py` | c | hermes-mcp section (reconnect/park) |
| `test_cmd_update_docker.py`, `test_update_contract.py`, `test_uninstall_shell_configs.py` | out | `update`/`uninstall` are out |
| `test_docker_s6_tree_ownership.py`, `test_gateway_s6_dispatch.py`, `test_profiles_s6_hooks.py` | out | s6 supervision is not used by the hermes-rs image (`tini`) |
| `test_hooks.py`, `test_agent_loop_stopped_hook.py`, `test_session_open_hook.py`, `test_session_boundary_hooks.py`, `test_gateway_platform_event_hook.py`, `test_pre_command_hook.py` | c | event set and payloads: hermes-agent hooks section (`hooks_upstream::evaluate_matches_upstream`, `hooks_runtime::*`); agent-side fire sites: `loop_mock::pre_tool_call_block_stops_dispatch_in_the_loop` (pre_tool_call block through the real loop, on_session_start/on_session_end), `hooks_runtime::multiplex_scrubs_secrets_from_hook_env`; `pre_command` (CLI slash dispatch): `hermes-cli/src/slash/exec.rs::tests::pre_command_payload_names_canonical_command_and_alias`; owner-side fire sites (the owner's shared per-profile `Hooks`): `hermes-gateway/tests/owner_hooks.rs::messaging_fire_sites_match_upstream` (`agent_loop_stopped` on a running agent's interrupt and not without one; gateway `pre_command` with canonical name for aliases, not for plain text, not on the running-agent `/stop`; `/new` `on_session_finalize` + `on_session_reset`; shutdown `on_session_finalize`), `owner_hooks::accept_hooks_on_open_consents_and_session_open_fires` (`accept_launch_hooks`, bypass launch consents nothing, `on_session_open` reason `create`); not translated: `test_session_open_hook.py` wait-before-first-turn and hung-open bounding (ponytail in `authority.rs::fire_session_open`), `test_gateway_platform_event_hook.py` (Telegram reaction/edit `platform_event` normalization not ported) |
| `test_web_server_speak_stream.py`, `test_web_server_tts_lease.py`, `test_web_server_ssh_media_stream.py` | out | TTS and desktop SSH media are out |
