# Testmap: hermes-cron

Upstream @ b071c23b (`tests/cron/**`) and Go `internal/cron/*_test.go` @ 2b8d070e. Rust tests live in `crates/hermes-cron/tests/` unless a `src/` path is given. The inventories carry no cron test classification, so every upstream file below was classified here: **contract** (behaviour/format the Rust store must match) or **internal / out** (Python plumbing, out-of-scope subsystems, or the caller's hook side).

## Go port

| Go test file | Rust location | Notes |
|---|---|---|
| `internal/cron/schedule_test.go` | `go_schedule_store.rs::{test_parse_schedule, test_parse_schedule_naive_timestamp_uses_now_zone, test_next_run, test_grace, test_cron_expression_bounds}` | upstream drift: weekday phrases (`every monday 9am`), 6-field croniter expressions and named weekdays are accepted (`cron/jobs.py:735-816`); error texts are upstream's (`Invalid schedule '…'`). |
| `internal/cron/store_test.go` | `go_schedule_store.rs::{test_store_round_trip_preserves_unknown_keys, test_store_load_missing_file, test_store_add_update_remove, test_store_save_is_atomic, test_new_job}` | upstream drift: the envelope is rewritten as `{"jobs", "updated_at": now}` (`_stage_jobs_payload`), so `schema_version` is not kept; `ensure_dirs()` also creates `output/`. |
| `internal/cron/ticker_test.go` | `go_ticker.rs` (all nine tests) | upstream drift: tick lock is a flock (`scheduler.py:3945`), not a stale PID file; an expired one-shot is removed with a `missed ×1` ledger row (`missed_runs.retire_expired_oneshot`); run-now is an extra fire that keeps the pending slot (`cron/extra_fire.py`). |
| `cmd/hermes-go/cron_test.go` | not here | CLI surface: owned by `hermes-cli`. |

## Upstream contract tests (translated)

| Upstream test file | Rust location |
|---|---|
| `test_compute_next_run_dst.py` | `upstream_contract.rs::{compute_next_run_dst_transition_days_fire_at_9am_local, compute_next_run_full_year_walk_never_drifts, compute_next_run_fall_back_strictly_after}` |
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

## Upstream tests not translated

| Upstream test files | Reason |
|---|---|
| `test_bot_chat_*`, `test_cron_bot_chat_*`, `test_cron_inbox_delivery.py`, `test_cron_room_delivery.py` | Desktop Bot Chat / Inbox / Rooms delivery lanes: targets resolve here (`src/delivery.rs`), sending is the gateway hook. |
| `test_canonical_*`, `test_live_firer_receipt_recovery.py`, `test_cron_recover_*`, `test_cron_journal_terminal_exits.py`, `test_cron_recovery*.py` | Admission journals / receipt recovery of the Python gateway authority: not ported (`ponytail` in `jobs.rs::mark_job_run`). |
| `test_restart_safe_worker*.py`, `test_external_worker_*`, `test_worker_adoption_contention.py`, `test_external_scheduler_multi_profile.py`, `test_upgrade_module_skew.py`, `test_stale_module_leaf_imports.py`, `test_completion_tail_imports.py`, `test_cron_tick_stale_yield.py`, `test_cron_windows_venv_abi.py` | Python process model (detached worker, module skew, PM generations): no equivalent in a single binary. |
| `test_cron_multiplex_*`, `test_cron_profile_isolation.py`, `test_cron_home_target_profile_scope.py`, `test_cron_manage_profile_scope.py`, `test_primary_routes_*`, `test_preflight_*`, `test_relay_fronted_delivery.py`, `test_cron_relay_*`, `test_cron_left_core_platform_route.py`, `test_cron_unloaded_plugin_home.py` | Multiplex/route/preflight/relay plumbing of the gateway (`hermes-gateway`); one `CronStore` per home keeps profile isolation by construction. |
| `test_cron_incidents*.py`, `test_fire_claim_loss_incident.py`, `test_delivery_failure_visibility.py`, `test_warning_*` | `cron_incidents` table and warning-notification policy not ported (failure notices always deliver). |
| `test_cron_script.py`, `test_script_claim_heartbeat.py`, `test_monitor_*`, `test_cron_context_from.py`, `test_context_from_response_extraction.py`, `test_continuity_silent_audits.py`, `test_cron_prompt_injection*.py`, `test_cron_workdir.py`, `test_cron_session_workdir.py`, `test_cron_run_time.py`, `test_cron_memory_contract.py`, `test_cron_mcp_toolset_*`, `test_cron_kanban_env_isolation.py`, `test_codex_execution_paths.py`, `test_cron_provider_pin.py`, `test_cron_pinned_job_fallback.py`, `test_cron_pre_agent_fallback_notice.py`, `test_cron_direct_api_call*.py`, `test_cron_inactivity_timeout.py`, `test_sessiondb_init_hang.py`, `test_cleanup_timeout.py`, `test_scheduler_session_*`, `test_scheduler_cron_session_isolation.py`, `test_suppressed_session_lifecycle.py`, `test_cron_run_session_delivery.py`, `test_cron_thread_seed_dm_keying.py`, `test_cron_named_dm_topic*.py`, `test_cron_fresh_thread_topic_origin.py`, `test_cron_origin_synthetic_thread.py`, `test_cron_reply_to_later_chunk.py`, `test_media_*`, `test_cron_as_document_delivery.py`, `test_scheduler_media_voice_flag.py`, `test_cron_live_*`, `test_cron_standalone_*`, `test_cron_delivery_redaction.py`, `test_cron_created_delivery.py` | The run itself (prompt assembly, scripts, monitors, agent session) and platform sending are the caller's `CronHooks::{run_job, deliver}` (gateway/agent crates). |
| `test_blueprint_catalog.py`, `test_skill_blueprints.py`, `test_suggestions.py`, `test_cron_plugin_api*.py`, `test_agent_scheduling_gate.py`, `test_cronjob_gateway_liveness.py`, `test_jobs_changed_notify.py`, `test_scheduler_provider.py`, `test_cron_persistence_handle.py`, `test_tick_without_gateway.py` | Blueprints/suggestions, plugin scheduler providers and the tool's `cron.allow_agent_scheduling` gate: tool/plugin layer, not the store. |
| `test_worktree_maintenance_*`, `test_estop.py`, `test_retirement_dispatch.py`, `test_cron_emfile_stall.py`, `test_ticker_*`, `test_cron_ticker_drift.py`, `test_scheduler_shutdown_guard.py`, `test_shutdown_interrupt.py`, `test_scheduler_storage_retry.py`, `test_due_scan_save_failure.py`, `test_ledger_write_contention.py`, `test_usage_audit_logger.py`, `test_cron_run_metrics.py`, `test_cron_execution_identity.py`, `test_execution_progress_stamp.py`, `test_inflight_stale_guard.py`, `test_cron_stop_and_missed_policy.py`, `test_cron_reconnect_only_rejection.py`, `test_cron_refusal_text.py`, `test_run_error_diagnostics.py`, `test_cron_import_error_skew_hint.py`, `test_scheduler_completion_verification.py`, `test_run_one_job.py`, `test_scheduler.py`, `test_dispatch_lateness_stamp.py`, `test_oneshot_dispatch_failure_run_claim.py`, `test_oneshot_due_during_drain_hold.py`, `test_oneshot_guard_warning.py`, `test_cron_jobs_error_redaction.py`, `test_jobs_file_ownership.py`, `test_rewrite_skill_refs.py`, `test_transfer_paused_resume.py`, `test_due_stale_cron_edit.py`, `test_cron_timezone_migration_catchup.py`, `test_fire_claim_lost_after_delivery.py`, `test_fire_forward_failure_stamp.py`, `test_delivery_queue_retention_race.py`, `test_cron_manual_run_excerpt_reach.py`, `test_cron_tick_stale_yield.py` | Internal: Python threading/monkeypatch harnesses (EMFILE, ESTOP, worktree GC, usage audit, ticker thread supervision) or behaviour already exercised through the translated tests above (lateness stamp, drain hold, stale-cron edit, skill rewrite, transfer resume logic live in `src/due.rs` / `src/jobs.rs`). |
