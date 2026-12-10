# Testmap: hermes-agent compression (`crates/hermes-agent/src/compress`)

Fixture: `crates/hermes-agent/tests/fixtures/compress_upstream.json`, dumped by `tests/fixtures/dump_compress.py`
against upstream @ pin (real `ContextCompressor.compress` with a stubbed `call_llm`).

| Source | Rust test | Notes |
|---|---|---|
| Go `compress_test.go::TestThresholdTokens` | `compress::threshold_tokens` | |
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
