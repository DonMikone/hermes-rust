# hermes-tools test map (ToolsCore area)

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
| Go `delegate_test.go` | `delegate::tests::limits_and_delivery_variants` | schema part ported; execution lives in hermes-agent |
| Go `sessionsearch_test.go` | `session_search::tests::*` | helper level ported; end-to-end shapes need a seeded state.db (follow hermes-state fixtures) |
| upstream `test_cronjob_tools.py` (contract) | `cronjob::tests::*` | ported |
| Go `web_test.go` (Tavily), upstream `test_web_tools_truncate.py`, `test_web_result_cache.py` | `web::tests::*`, `web::providers::tests::*` | offline parts ported (no network) |
| upstream `test_redact*.py` (derived text) | `redact::tests::*` | partial (subset redactor) |
| upstream `tests/agent/checkpoints/test_checkpoint_manager.py` (contract parts: take once per turn, list, diff, session diff, restore incl. pre-rollback snapshot, validation messages) | `checkpoint::tests::{take_list_diff_and_restore_round_trip, hash_and_path_validation_match_upstream_messages, disabled_or_broad_dirs_never_snapshot}` | ported |
| upstream `test_checkpoint_undo_hint.py` (safe restore keeps user edits), `test_rollback_all_directories.py`, refs (`agent/checkpoints/refs.py`) | `checkpoint::tests::{safe_restore_keeps_user_edits, checkpoint_ref_numbers_and_hashes}` | partial: no `undo_hint` payload (ponytail) |
| upstream `test_checkpoint_gitlinks.py`, `test_checkpoint_size_cap.py`, `test_checkpoint_store_self_exclusion.py`, `test_checkpoint_store_ownership.py`, `test_checkpoint_path_roundtrip.py`, `test_checkpoint_footprint_notice.py` | not translated | gitlink refusal / size cap / store self-exclusion are implemented; their git-edge fixtures are Python-harness specific |
| upstream `tests/agent/test_tool_executor_checkpoint_paths.py` (destructive-command heuristic) | `checkpoint::tests::destructive_command_heuristic` | ported (`_is_destructive_command`) |
| upstream `tests/agent/test_skill_bundles.py`, `tests/hermes_cli/test_bundles.py` (listing / dispatch parts) | `skills::bundles::tests::{slugs_match_upstream, bundles_load_list_and_invoke, empty_listing_names_the_directory}` | ported; `hermes bundles create` CLI CRUD out of scope |
