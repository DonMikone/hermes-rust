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
