# Test map: hermes-cli (non-TUI)

| Source | Rust test | Status |
|---|---|---|
| Go `cmd/hermes-go/version_test.go` (`TestModuleVersion`) | `version::tests::version_line_format`, `tests/cli_e2e.rs::version_does_not_touch_home` | translated (format is upstream's `--version` with the hermes-rs build line) |
| Go `run_test.go` (`TestVersion`, flag parsing) | `cli::tests::parses_upstream_spellings`, `cli::tests::tree_is_consistent`, `lib::tests::version_flag_only_at_top_level`, `lib::tests::chat_flags_inherit_top_level` | translated |
| Go `tui_test.go` (launch selection) | `lib::tests::tui_precedence` | translated to upstream `_resolve_use_tui` precedence |
| Go `repl_test.go` (slash dispatch, history) | `slash::tests::*`, `history::tests::*`, `repl::tests::*` | translated (registry is upstream's full table) |
| Go `chat_session_test.go` (one-shot exit, session flow) | `chat::tests::*`, `tests/cli_e2e.rs::chat_one_shot_through_the_owner` | translated; turns run through the owner |
| Go `approval_test.go` (prompt answers) | `repl::tests::approval_input_maps_to_offered_choices`, `clarify_number_picks_choice` | translated |
| Go `cron_test.go` | `hermes-cron` crate tests; CLI mutations go through owner verbs (`cron.*`) | covered by hermes-cron / hermes-gateway |
| Go `doctor_test.go` | — | not translated: Go checks differ; doctor output is exercised manually |
| Go `hooks_test.go` | `cmd::hooks::tests::default_payloads_cover_tool_events`; hook engine in hermes-agent tests | partial |
| Go `mcp_test.go` | hermes-mcp crate tests | covered there |
| Go `serve_test.go` | hermes-api crate tests | covered there |
| Go `skills_test.go`, `delegate_test.go`, `compress_test.go`, `fallback_test.go`, `gateway_test.go` | hermes-tools / hermes-agent / hermes-llm / hermes-gateway tests | covered in owning crates |
| upstream `tests/hermes_cli/test_commands.py`, `test_slash_dispatch_table.py`, `test_cli_prefix_matching.py` | `slash::tests::resolution_table`, `retired_names_answer_a_notice`, `registry_invariants`, `prefix_expansion_prefers_unique_shortest`, `unknown_command_suggests_close_match`, `completion_names_aliases_and_subcommands`, `help_lists_usage_and_aliases` | translated |
| own: setup answers → config diff | `setup::tests::*` | new |
| own: markdown renderer | `markdown::tests::*` | new |
| own: webhook CLI, logs filters, sessions formatting | `cmd::webhook::tests::*`, `cmd::logs::tests::*`, `cmd::sessions::tests::*` | new |
| plan Verification §3 | `tests/cli_e2e.rs` (YAML 1.1 `off`, one-line `config set`, `memory backend okf --import`, dashboard disabled, `chat -q`/`-z` against an inline mock provider, `state.db` v35) | new |
