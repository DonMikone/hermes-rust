# Testmap: hermes-gateway (`crates/hermes-gateway`)

Upstream @ `b071c23b` is the spec; Go `internal/gateway` is translated where its scenario still applies
(Go's own `/approve` parser and prompt shapes are replaced by upstream's `/approve [session|always|all]`
and `/deny [all]` semantics: `// upstream drift`).

## Go tests

| Go test | Rust test | Notes |
|---|---|---|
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

## Upstream contract tests (logical translation)

| Upstream | Rust test |
|---|---|
| `tests/gateway/test_control_socket*.py` | `control::tests::*` |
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

## Own tests

| Area | Test |
|---|---|
| Python-owner refusal (exit 3, exact text) | `owner::tests::python_owner_refusal_text_and_exit_code` |
| Owner election race (4 processes) | `owner::tests::owner_election_race_between_processes` (+ child `election_child`) |
| Pid publish/cleanup | `owner::tests::election_publishes_pid_and_cleans_up` |
| Python JSON layout of state files | `pyjson::tests::matches_python_layout` |

## Not translated (internal / out of scope)

- `tests/gateway/platforms/*` other than Telegram/Discord/Webhook: platforms out of scope.
- Telegram/Discord/Webhook adapter tests: hermes-platforms testmap.
- Rooms, relay, Desktop hosting, s6/multiplexer supervision, Windows service/legacy migration,
  `migrate-legacy`, Kanban, voice channels, TTS, update/rollback tests: features out of scope
  (see final report / PARITY).
- Remaining `tests/gateway/*` and `tests/tui_gateway/*` files exercise Python internals
  (monkeypatched module seams, asyncio task bookkeeping, logging wording); classified `internal`.

## Multi-profile hosting (own tests)

| Area | Test |
|---|---|
| Multiplexed `start_owner` (named profile locked + own control identity, parked skipped, `served_profiles`, release on drop), `/p/<profile>/api/ws` ticket/prefix agreement, per-call `profile` routing / `profile_mismatch`, agent built in the profile's home | `tests/multiplex.rs::multiplexed_owner_serves_named_profiles_under_p_prefix` |
| Route parsing / matching, unserved-profile rejection, served set | `multiplex::tests::*` |

## Slash features at the owner (SlashFeatures)

| Upstream test / area | Rust test | Notes |
|---|---|---|
| `tests/gateway/test_session_tui_ops_rollback_voice.py`, `tests/hermes_cli/test_gateway_rollback.py` (owner side): `rollback.list/diff/restore/session_diff`, whole-tree restore rewinds the newest turn | `tests/slash_features.rs::rollback_lists_diffs_and_restores_checkpoints` | no ANSI `rendered`, no `undo_hint` (ponytail) |
| `session.branch` / `session.branch_whole` incl. idempotency key, `prompt.btw`, `/review` completion re-entry, `/bundles` + `/<bundle>`, `/autoprune` + `notification.clear` | `tests/slash_features.rs::branch_btw_review_bundles_autoprune` | |
| `tests/gateway/test_goal_continuation_drain.py`, `test_goal_max_turns_config.py`, `test_goal_status_notice.py`, `test_loop_command.py`, `test_loop_queued_turn.py` (TUI-owner parts) | `tests/slash_features.rs::goal_judges_after_each_turn_and_loop_wakes_up` | judge fails open against a refused endpoint until the budget pauses |
| `tests/gateway/test_goal_gate_access.py`, `test_local_goal_gate_owner_admin.py`, `test_goal_kickoff_media.py`, `test_goal_resume_restart.py`, `test_goal_verdict_send.py`, `test_review_command.py`, `test_local_review_*.py` | not translated | messaging-platform admin gating / media kickoff / restart resume of the Python runner |
| `tests/hermes_cli/test_prune_advisor.py` (run_command parts) | `prune_advisor::tests::{decisions_persist_and_answer_the_question, low_disk_thresholds}` | reclaim estimate / interactive offer not ported (no consumer) |
| `_fit_frame` (`gateway/session_tui_ops.py`) | `authority::features::tests::frames_cut_at_whole_lines` | own edge test |
| Real agent through the owner: a turn returns at completion; post-turn events (the model `session.title`) still reach the session stream and `session.info` | `tests/real_agent_events.rs::late_session_title_arrives_after_the_turn` | own regression test (scripted OpenAI-compatible mock) |
