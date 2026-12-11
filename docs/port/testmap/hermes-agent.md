# Testmap: hermes-agent (loop, prompt, subagents, review, titles)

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
