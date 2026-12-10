# Testmap: hermes-tools approval (`crates/hermes-tools/src/approval`)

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
| Go `approval_test.go::TestGate` | `approval_gate::test_gate_*` (floors/modes, sudo password, hardline beats allowlist, quoted prose, single-query, allowlist key/exact/glob, prompt once/deny/timeout) | |
| Go `approval_test.go::TestGateRemembersChoices` | `approval_gate::test_gate_remembers_choices` | `always` lands in `command_allowlist` of config.yaml |
| Go `approval_test.go::TestGateCancelled` | `approval_gate::test_cancelled_prompt_is_not_a_user_denial` | upstream `Unanswered("cancelled")` semantics |
| Go `approval_test.go::TestScopedPrompterAnswersInsteadOfTheHuman` | `approval_gate::test_session_grant_is_per_session` | Rust scopes by `ToolCtx.session_id` + `approval_prompt`, not a context prompter |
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
