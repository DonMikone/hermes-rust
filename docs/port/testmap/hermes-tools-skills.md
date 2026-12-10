# hermes-tools: skills — test map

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
