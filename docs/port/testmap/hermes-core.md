# Testmap: hermes-core

Upstream @ b071c23b (`tests/hermes_cli/**`, classified per `inv-InvCoreConfig.md` §5) and Go `internal/home`, `internal/config` @ 2b8d070e. Rust tests live in `crates/hermes-core/tests/` unless a `src/` path is given. Fixtures: `tests/fixtures/yaml11_cases.json` (tools/fixtures/dump_yaml11.py), `config_defaults.json` (dump_config.py), `i18n.json` (dump_i18n.py); `tests/fixtures/config_corpus/` holds `cli-config.yaml.example` and the `COMMENTED` config of `test_config_yaml_comment_preservation.py`, copied verbatim (upstream ships no other config fixtures under `tests/`).

## Go port

| Go test file | Rust location | Notes |
|---|---|---|
| `internal/home/home_test.go` | `home.rs` (`test_default`, `test_root_of`, `test_normalize_profile_name`, `test_resolve`, `test_resolve_hermes_home_env`) | upstream drift: named profiles must be live (identity marker, no tombstone — `hermes_constants.py:497`); sticky-stale text is upstream's (`main.py:487`); `normalize_profile_name` only lowercases, the grammar is `validate_profile_name` (`profiles.py:372-418`); `-p` with an invalid value exits 2 (`_parser.py:426`). |
| `internal/config/config_test.go` | `config.rs` (`test_deep_merge`, `test_expand_env`, `test_parse`, `test_load`, `test_load_missing_file_gives_defaults`) | upstream drift: version warning wording is the plan's (`config.yaml is version N; current is 57 …`). `TestDeepMergeDoesNotMutateBase`: not translated — `deep_merge` takes `&mut base` by signature (tautology in Rust). `TestAsInt`: no Rust counterpart (Go-only coercion helper; `Config::get_i64` is typed). |
| `internal/config/env_test.go` | `dotenv.rs` (`test_parse_dotenv`, `test_parse_dotenv_skips`, `test_parse_dotenv_latin1`, `test_load_dotenv_and_overlay`) | upstream drift: python-dotenv decodes `\n` inside double quotes and drops an unterminated quote as a parse error (`dotenv/parser.py`). |
| `cmd/hermes-go/doctor_test.go`, `version_test.go`, `run_test.go::TestVersion` | hermes-cli (Wave 4) | doctor / `--version` are CLI surfaces. |

## Upstream contract tests

| Upstream test file | Rust location | Notes |
|---|---|---|
| `test_apply_profile_override.py` | `home.rs` (`missing_sticky_profile_allows_recovery_commands`, `missing_profile_still_blocks_other_or_explicit_commands`, `profile_home_spelled_with_dotdot_is_trusted_as_is`, `supervisor_markers_skip_the_sticky_profile`, `scan_profile_flag_rules`) | Desktop-SSH and s6 `gateway run` skips are out (desktop/s6 not ported); systemd/launchd marker export belongs to the gateway unit generator; the sudo invoker branch is implemented (`Resolver::sudo_profile_home`) but needs root to test. |
| `test_data_dir_suffix.py` | `home.rs::{test_default, data_dir_suffix_is_literal_and_feeds_the_root}` | |
| `test_deleted_profile_tombstone.py` | `home.rs::{liveness_requires_identity_and_no_tombstone, resolve_reports_an_unfinished_delete, list_profile_names_skips_ghosts_dotdirs_and_bad_names}` | Delete/rename flows themselves are `hermes profile` (hermes-cli). |
| `test_retired_profile_home_guard.py` | `home.rs::mkdir_never_materializes_a_deleted_or_missing_named_home` | Python's `sys.addaudithook` guard has no Rust analogue; every Rust home mkdir goes through `mkdir_under_hermes_home`. |
| `test_profile_id_grammar_owner.py` | `src/constants.rs::profile_id_grammar`, `home.rs::test_normalize_profile_name` | |
| `test_parser_help_home.py`, `test_argparse_flag_propagation.py`, `test_top_level_value_flags_parity.py` | hermes-cli | Parser surface; core exports `TOP_LEVEL_VALUE_FLAGS` for `scan_profile_flag`. |
| `test_home_init_soul_symlink.py` | `home.rs::{soul_seed_replaces_a_dangling_or_cyclic_link_instead_of_writing_through_it, ensure_hermes_home_creates_skeleton_and_seeds_soul}` | |
| `test_ensure_hermes_home_memo.py` (contract part) | `home.rs::ensure_hermes_home_refuses_a_missing_named_profile` | Tombstone check runs before the memo. |
| `test_ensure_hermes_home_uid.py` | not translated | `HERMES_UID`/`HERMES_GID` chown needs root; implemented in `fsutil::secure_dir`. |
| `test_home_directory_diagnostics.py` | `home.rs::ensure_hermes_home_reports_an_unavailable_directory_link` | |
| `test_dotenv_parser.py` (first 6 cases) | `dotenv.rs::{bare_key_after_assignment_preserves_prior_value, bare_key_does_not_mask_lookup_env, empty_assignment_does_override_lookup_env, bom_latin1_multiline_and_same_size_rewrite, outside_env_reads_tracks_external_refs, utf16_dotenv_decodes_with_universal_newlines}` | Routed-profile secret-scope parity cases belong to hermes-agent's secret scope. |
| `test_env_loader.py` | `dotenv.rs::{test_load_dotenv_and_overlay, managed_env_layers_last_and_launch_only_keys_are_skipped, op_env_never_overrides_and_waits_for_a_missing_token}` | Project `.env` layer is out (inventory §4); external secret sources and per-turn reload bookkeeping are Python-process internals. |
| `test_env_loader_self_reference.py` | not translated | Python reloads `.env` many times per process and peels earlier passes; hermes-rs resolves the layers once against the launch environment (`hermes_dotenv_assignments`). |
| `test_env_sanitize_on_load.py` | `dotenv.rs::{sanitize_keeps_concatenated_text_as_value_data, sanitize_rewrites_utf16_trims_lines_strips_nul_and_leaves_utf32}` | |
| `test_env_write_normalization.py` | `dotenv.rs::save_env_value_drops_only_what_each_value_cannot_hold` | Bitwarden token case is out (secret plugins). |
| `test_remove_env_value_multiline.py` | `dotenv.rs::{a_multiline_assignment_goes_whole_and_a_look_alike_line_stays, only_a_look_alike_line_inside_a_multiline_value_is_not_an_assignment, a_multiline_env_that_is_not_utf8_is_refused_only_with_an_assignment_to_remove, a_plain_env_takes_the_line_by_line_path, a_quoted_name_the_loader_reads_is_removed_whole}` | Dashboard password case → hermes-api. |
| `test_env_writer_launch_only.py` | `dotenv.rs::writer_denylist_and_name_rules`, `process_env.rs` | |
| `test_env_write_race.py` | `dotenv.rs::concurrent_writers_do_not_lose_keys`, `src/fsutil.rs::lock_times_out_while_held` | |
| `test_config.py` | `config.rs` (load/save/round-trip/parse-failure/null-section/agent-section/save-integrity tests), `home.rs` (SOUL seeding) | Migration, provider-compat and denylist-per-OS cases: migrations are out; provider helpers live in hermes-llm. |
| `test_config_env_expansion.py`, `test_config_env_refs.py`, `test_config_env_ref_parity.py` | `config.rs::{test_expand_env, save_restores_env_templates_for_unchanged_values, test_load}` | |
| `test_config_backups.py` | `config.rs::{good_backups_are_deduplicated_and_rotated, legacy_backup_siblings_are_swept_into_the_backups_dir, pre_shrink_backup_only_for_large_files_losing_anchor_or_half_the_keys}` | |
| `test_config_lkg_backup.py` | `config.rs::last_known_good_is_retained_within_process_then_from_backup` | |
| `test_config_save_integrity.py` | `config.rs::{empty_read_refuses_to_clobber_a_file_that_filled_meanwhile, additive_write_refuses_omissions_and_replace_allows_them, merge_existing_preserves_sections_on_partial_write}` | |
| `test_config_yaml_comment_preservation.py` | `config_corpus.rs` (5 writer tests + corpus round trip) | Migration writer case is out; the static PyYAML guard is Python-only. |
| `test_config_write_permissions.py`, `test_config_copy_permissions.py` | `config.rs::{writes_preserve_group_bits_but_drop_world_bits, save_roundtrip_strips_defaults_and_keeps_explicit_paths, good_backups_are_deduplicated_and_rotated}` | |
| `test_config_read_guard.py`, `test_config_strict_read.py` | `config.rs::{set_and_unset_refuse_an_unparseable_or_non_mapping_config, save_refuses_to_overwrite_an_unreadable_config, corrupt_config_is_backed_up_and_left_untouched}` | No strict-read cache in Rust (one parse per write). |
| `test_config_agent_section.py` | `config.rs::{non_mapping_agent_section_reads_as_defaults, legacy_root_max_turns_moves_under_agent, effective_is_user_plus_env_with_no_defaults}` | |
| `test_config_dotted_key_names.py` | `config.rs::{set_respects_dotted_literal_keys, nested_helpers_follow_upstream_navigation}` | |
| `test_config_set_coercion.py`, `test_config_set_list_values.py`, `test_set_config_value.py` | `config.rs::{set_coerces_scalars_like_upstream, set_rejects_bad_keys_and_bad_literals, set_guards_sections_and_container_types, set_scalar_model_becomes_a_mapping_before_a_subkey, set_mirrors_terminal_keys_into_dotenv, set_preserves_comments_and_reports_the_destination}` | Secret-ref and stale-route notices need the provider registry (hermes-cli wires them). |
| `test_config_set_platforms_redirect.py` | `config.rs::set_redirects_platform_display_and_gateway_platform_keys` | |
| `test_config_put_unset.py` | `config.rs::unset_removes_and_prunes_empty_parents` | |
| `test_config_platform_env_routing.py` | `config.rs::set_routes_env_shaped_keys_to_dotenv` | Credential-pool rotation is out. |
| `test_config_redacted_credentials.py` | `config.rs::redacted_credential_masks_are_never_saved`, `dotenv.rs::redacted_masks_are_refused_for_credentials`, `src/config.rs::redacted_masks_are_detected` | |
| `test_config_runtime_keys.py`, `test_config_validation.py` | `config.rs::set_unknown_keys_warn_and_wrong_prefix_is_refused`, `src/config.rs::close_match_follows_difflib` | Plugin-declared keys are out (no Python plugins). |
| `test_config_effective.py` | `config.rs::{effective_is_user_plus_env_with_no_defaults, effective_broken_yaml_serves_last_good_and_fail_closed_raises}` | Cache/lock timing cases are Python internals. |
| `test_config_loader_e2e.py` | `config.rs::{test_load, yaml11_booleans_and_duplicates_follow_upstream}`, `yaml11.rs` | |
| `test_ignore_user_config_flags.py`, `test_managed_scope_config.py`, `test_managed_scope_env.py`, `test_managed_scope_cli_config.py` | `process_env.rs::process_environment_switches` | Flag parsing (`--ignore-user-config`, `--safe-mode`) is hermes-cli. |
| `test_noninteractive_config_guard.py` | `config.rs::noninteractive_runs_refuse_a_broken_config_with_a_backup` | |
| `test_config_unversioned_migration.py` (stamp reading) | `config.rs::version_messages_match_upstream` | |
| `test_config_edit_seed.py`, `test_show_config_credential.py`, `test_config_check_diagnostics.py` | hermes-cli | `config edit/show/check` surfaces; core supplies `redact_config_value`, `mask_secret`, `get_env_value`. |
| doctor contract files (`test_doctor*.py`), `test_version_command.py`, `test_version_info.py` | hermes-cli | |
| `tests/agent/test_prompt_builder.py` (context files), `test_context_file_sources.py`, `test_soul_md_profile_isolation.py` | hermes-agent | Prompt builder. |
| YAML 1.1 (`hermes_yaml.safe_load`) | `yaml11.rs::yaml11_cases_match_upstream` (all 97 fixture cases pass), `src/yaml_edit.rs` tests | Dates stay their text (Python `str(date)`); `.inf`/`.nan` become the strings `inf`/`-inf`/`nan` (JSON has no non-finite numbers). |
| i18n (`agent/i18n.py`) | `i18n.rs` (fixture: counts, normalization, sampled strings, missing-kwarg format, TUI sample), overlay + precedence tests | Plugin language packs are out. |

## Upstream internal tests (not translated)

| File(s) | Reason |
|---|---|
| `test_config_cache_signature.py`, `test_config_lock_free_cache_hit.py`, `test_read_raw_config_readonly.py`, `test_config_rmw_lock.py` | Python in-process caches/locks; Rust re-reads per call. |
| `test_config_backend*.py`, `test_config_worker_save_deletion.py` | Remote config backend and frozen safe-worker snapshots are Python plugins/out. |
| `test_config_migration_*.py`, `test_config_retired_key_migrations.py`, `test_config_stamp_independent_migrations.py` | Config migrations are out (`doctor --fix` points to upstream). |
| `test_web_*`, `test_profile_*` create/delete/rename/distribution/service | Dashboard / `hermes profile` commands (hermes-api, hermes-cli). |
| `test_doctor_web_dashboard_import.py`, `test_doctor_pm_store_probe.py`, `test_doctor_update_provenance.py`, `test_doctor_legacy_checkout.py`, `test_doctor_s6_supervision.py`, `test_doctor_relay_plugins.py`, `test_doctor_plugins_in_both_lists.py`, `test_doctor_bedrock_imds.py`, `test_doctor_azure_foundry_probe.py`, `test_doctor_npm*`, `audit_remedy`, `test_plugin_doctor_*` | Python/desktop/plugin-specific doctor checks (inventory §2f skips). |

## Regenerating `src/env_registry.rs`

```sh
cd /tmp/hermes-upstream && /tmp/hermes-py/bin/python - > <repo>/crates/hermes-core/src/env_registry.rs <<'EOF'
import sys; sys.path.insert(0,'.')
import warnings; warnings.simplefilter("ignore")
from hermes_cli.config import OPTIONAL_ENV_VARS, _EXTRA_ENV_KEYS
names = sorted(set(OPTIONAL_ENV_VARS) | set(_EXTRA_ENV_KEYS))
pw = sorted(k for k, v in OPTIONAL_ENV_VARS.items() if isinstance(v, dict) and v.get("password") is True)
# print the two sorted `&[&str]` constants REGISTERED_ENV / PASSWORD_ENV with the file header
EOF
```
