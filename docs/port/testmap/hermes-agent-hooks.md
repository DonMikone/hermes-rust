# Testmap: hermes-agent hooks (`crates/hermes-agent/src/hooks`)

| Source | Rust test | Notes |
|---|---|---|
| Go `internal/hooks/hooks_test.go::TestSplitCommandMatchesUpstream` | `hooks_upstream::split_command_matches_upstream` | POSIX + Windows columns |
| Go `hooks_test.go::TestEvaluateMatchesUpstream` | `hooks_upstream::evaluate_matches_upstream` | all 224 cases (pre_tool_call, post_tool_call, pre_llm_call, pre_verify × fail_closed) |
| Go `hooks_test.go::TestParse` | `hooks_runtime::parse` | upstream drift: `pre_compress` is no longer a valid event (`hermes_cli/plugins.py:114`) |
| Go `hooks_test.go::TestConsent` | `hooks_runtime::consent_allowlist_reading` | |
| Go `hooks_test.go::TestWrapPayloadsAndModify` | `hooks_runtime::payloads_delivered_and_modify_merged` | payload separators/order follow upstream `json.dumps` |
| Go `hooks_test.go::TestWrapBlocks` | `hooks_runtime::blocks_and_timeouts` | approve gate itself lives in the loop (AgentLoop) |
| Go `hooks_test.go::TestWrapWithoutHooks` | — | wiring only |
| Go `hooks_test.go::TestObserverFields` | — | post_tool_call status fields are built at the loop's fire site (AgentLoop) |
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
