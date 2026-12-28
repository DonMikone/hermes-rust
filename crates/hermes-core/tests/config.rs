//! config.yaml load/save/get/set/unset: Go `internal/config/config_test.go` plus upstream contract
//! tests (`test_config.py`, `test_config_env_refs.py`, `test_config_env_expansion.py`,
//! `test_config_backups.py`, `test_config_lkg_backup.py`, `test_config_save_integrity.py`,
//! `test_config_read_guard.py`, `test_config_strict_read.py`, `test_config_agent_section.py`,
//! `test_config_dotted_key_names.py`, `test_config_set_coercion.py`, `test_config_set_list_values.py`,
//! `test_config_set_platforms_redirect.py`, `test_config_platform_env_routing.py`, `test_set_config_value.py`,
//! `test_config_put_unset.py`, `test_config_redacted_credentials.py`, `test_config_write_permissions.py`,
//! `test_config_validation.py`, `test_config_runtime_keys.py`).

use hermes_core::config::{self, Config, ConfigError, MemoryBackend, ReadState};
use hermes_core::yaml11;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

fn home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn write_cfg(h: &Path, text: &str) {
    fs::write(h.join("config.yaml"), text).unwrap();
}

fn saved(h: &Path) -> Value {
    yaml11::parse(&fs::read_to_string(h.join("config.yaml")).unwrap()).unwrap()
}

/// The user-profile variable every platform sets (`${HOME}` is unset on Windows).
const HOME_VAR: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

fn home_ref() -> String {
    format!("${{{HOME_VAR}}}")
}

fn home_val() -> String {
    std::env::var(HOME_VAR).unwrap()
}

fn set(h: &Path, key: &str, value: &str) -> config::CmdOutput {
    config::set_value(h, key, value, false)
}

// ---- Go config_test.go -----------------------------------------------------------------------

#[test]
fn test_deep_merge() {
    let cases = [
        (
            json!({"a": {"x": 1, "y": 2}}),
            json!({"a": {"y": 3}}),
            json!({"a": {"x": 1, "y": 3}}),
        ),
        (
            json!({"a": {"x": 1}}),
            json!({"a": null}),
            json!({"a": {"x": 1}}),
        ),
        (json!({"a": 1}), json!({"a": null}), json!({"a": null})),
        (
            json!({"model": {"default": "x"}}),
            json!({"model": "y"}),
            json!({"model": "y"}),
        ),
        (
            json!({}),
            json!({"future_key": ["z"]}),
            json!({"future_key": ["z"]}),
        ),
    ];
    for (mut base, over, want) in cases {
        config::deep_merge(&mut base, over);
        assert_eq!(base, want);
    }
}

#[test]
fn test_expand_env() {
    let lookup = |k: &str| match k {
        "KEY" => Some("secret".to_owned()),
        "EMPTY" => Some(String::new()),
        _ => None,
    };
    let cases = [
        ("${KEY}", "secret"),
        ("${env:KEY}", "secret"),
        ("${ env:KEY }", "secret"),
        ("pre-${KEY}-post", "pre-secret-post"),
        ("${EMPTY}", ""),
        ("${MISSING}", "${MISSING}"),
        ("${vault:KEY}", "${vault:KEY}"),
        ("${env:}", "${env:}"),
        ("$KEY", "$KEY"),
    ];
    for (input, want) in cases {
        assert_eq!(
            config::expand_env_refs(json!(input), &lookup),
            json!(want),
            "{input}"
        );
    }
    let tree = json!({"${KEY}": ["${KEY}", 3]});
    assert_eq!(
        config::expand_env_refs(tree, &lookup),
        json!({"${KEY}": ["secret", 3]})
    );
}

#[test]
fn test_parse() {
    let h = home();
    let p = h.path().join("c.yaml");
    fs::write(&p, b"\xEF\xBB\xBFmodel: x\n1: one\n").unwrap();
    let m = config::read_config_doc(&p).unwrap().unwrap();
    assert_eq!(m["model"], "x");
    assert_eq!(m["1"], "one");
    fs::write(&p, "").unwrap();
    assert!(config::read_config_doc(&p).unwrap().unwrap().is_empty());
    fs::write(&p, "- a\n- b\n").unwrap();
    assert!(matches!(
        config::read_config_doc(&p),
        Err(config::ReadError::NotMapping("list"))
    ));
    assert!(
        config::read_config_doc(&h.path().join("missing.yaml"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_load() {
    let h = home();
    write_cfg(
        h.path(),
        &format!(
            "_config_version: 5\nmodel:\n  default: claude-opus-5-5\n  provider: anthropic\nproviders:\n  local:\n    base_url: {}/v1\nagent: null\ncustom_section: {{keep: true}}\n",
            home_ref()
        ),
    );
    let loaded = config::load(h.path()).unwrap();
    let c = loaded.config;
    assert_eq!(loaded.state, ReadState::User);
    assert_eq!(c.get_str("model.default"), Some("claude-opus-5-5"));
    assert_eq!(
        c.get_str("providers.local.base_url").unwrap(),
        format!("{}/v1", home_val())
    );
    assert!(
        c.get("agent.max_turns").is_some(),
        "agent: null keeps the default section"
    );
    assert_eq!(c.get_bool("custom_section.keep"), Some(true));
    // upstream drift: the warning wording follows the plan (Go said "older than this port supports")
    let raw = config::read_config_doc(&h.path().join("config.yaml"))
        .unwrap()
        .unwrap();
    assert_eq!(
        config::version_warning(&raw).unwrap(),
        "config.yaml is version 5; current is 57. Run upstream 'hermes' once to migrate."
    );
}

#[test]
fn test_load_missing_file_gives_defaults() {
    let h = home();
    let loaded = config::load(h.path()).unwrap();
    assert_eq!(loaded.state, ReadState::Empty);
    assert_eq!(loaded.config.get("model"), Some(&json!("")));
    assert_eq!(loaded.config.tree["_config_version"], json!(57));
}

// ---- load pipeline ---------------------------------------------------------------------------

#[test]
fn legacy_root_max_turns_moves_under_agent() {
    let h = home();
    write_cfg(h.path(), "max_turns: 7\n");
    let c = config::load(h.path()).unwrap().config;
    assert_eq!(c.get_i64("agent.max_turns"), Some(7));
    assert!(c.get("max_turns").is_none());
}

#[test]
fn non_mapping_agent_section_reads_as_defaults() {
    let h = home();
    write_cfg(h.path(), "agent: fast\n");
    let c = config::load(h.path()).unwrap().config;
    assert_eq!(c.tree["agent"], config::defaults()["agent"]);
}

#[test]
fn null_section_keeps_defaults() {
    let h = home();
    write_cfg(
        h.path(),
        "model:\n  default: test/custom\nterminal:\ndisplay:\n",
    );
    let c = config::load(h.path()).unwrap().config;
    assert_eq!(c.get_str("model.default"), Some("test/custom"));
    assert_eq!(c.tree["terminal"], config::defaults()["terminal"]);
}

#[test]
fn yaml11_booleans_and_duplicates_follow_upstream() {
    let h = home();
    write_cfg(h.path(), "memory:\n  memory_enabled: off\n");
    assert_eq!(
        config::load(h.path())
            .unwrap()
            .config
            .get_bool("memory.memory_enabled"),
        Some(false)
    );
    write_cfg(h.path(), "a: 1\na: 2\n");
    assert!(matches!(
        config::load(h.path()).unwrap().state,
        ReadState::Failed(_)
    ));
}

#[test]
fn model_keys_are_canonicalized() {
    let m = |v: Value| {
        Value::Object(config::normalize_root_model_keys(
            v.as_object().unwrap().clone(),
        ))
    };
    assert_eq!(
        m(json!({"model": {"name": "m1", "provider": 2}, "base_url": "http://x"})),
        json!({"model": {"provider": "2", "base_url": "http://x", "default": "m1"}})
    );
    assert_eq!(
        m(json!({"model": {"default": {"model": "m", "provider": "p"}, "provider": "auto"}})),
        json!({"model": {"default": "m", "provider": "p"}})
    );
    assert_eq!(
        m(json!({"model": {"api_base": "u"}})),
        json!({"model": {"base_url": "u"}})
    );
    assert_eq!(m(json!({"model": "x"})), json!({"model": "x"}));
}

// ---- parse failures, backups, last-known-good -------------------------------------------------

#[test]
fn corrupt_config_is_backed_up_and_left_untouched() {
    let h = home();
    let broken = "\tmodel: test/custom\nbroken indent:\n";
    write_cfg(h.path(), broken);
    let loaded = config::load(h.path()).unwrap();
    let ReadState::Failed(refusal) = &loaded.state else {
        panic!("{:?}", loaded.state)
    };
    assert!(refusal.contains("has a formatting error"), "{refusal}");
    let backups =
        config::list_config_backups(h.path(), &h.path().join("config.yaml"), Some("corrupt"));
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read_to_string(&backups[0]).unwrap(), broken);
    assert_eq!(
        fs::read_to_string(h.path().join("config.yaml")).unwrap(),
        broken
    );
    // a fallback config is never saved
    let err = config::save(h.path(), &loaded.config.tree, &loaded.state).unwrap_err();
    assert!(
        err.to_string().contains("so this change was not saved"),
        "{err}"
    );
}

#[test]
fn last_known_good_is_retained_within_process_then_from_backup() {
    let h = home();
    write_cfg(
        h.path(),
        "model:\n  default: test/custom-model\napprovals:\n  deny:\n    - 'curl*evil.com*'\n",
    );
    let good = config::load(h.path()).unwrap().config;
    assert_eq!(good.tree["approvals"]["deny"], json!(["curl*evil.com*"]));
    write_cfg(h.path(), "approvals:\n  deny: [unclosed\n  :::bad {{{\n");
    let after = config::load(h.path()).unwrap();
    assert!(matches!(after.state, ReadState::Failed(_)));
    assert_eq!(
        after.config.get_str("model.default"),
        Some("test/custom-model")
    );
    assert_eq!(
        after.config.tree["approvals"]["deny"],
        json!(["curl*evil.com*"])
    );
    // a fresh home with only a good backup falls back to it (test_config_lkg_backup.py)
    let h2 = home();
    let dir = h2.path().join("backups/config");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("config.yaml.good.20250101-000000"),
        "model:\n  default: from-backup\n",
    )
    .unwrap();
    write_cfg(h2.path(), "model: [\n");
    assert_eq!(
        config::load(h2.path())
            .unwrap()
            .config
            .get_str("model.default"),
        Some("from-backup")
    );
}

#[test]
fn good_backups_are_deduplicated_and_rotated() {
    let h = home();
    let path = h.path().join("config.yaml");
    write_cfg(h.path(), "a: 1\n");
    config::load(h.path()).unwrap();
    config::load(h.path()).unwrap();
    assert_eq!(
        config::list_config_backups(h.path(), &path, Some("good")).len(),
        1
    );
    let h = home();
    let path = h.path().join("config.yaml");
    let dir = config::backups_dir(h.path());
    fs::create_dir_all(&dir).unwrap();
    for i in 0..7 {
        fs::write(
            dir.join(format!("config.yaml.good.20200101-00000{i}")),
            format!("old: {i}\n"),
        )
        .unwrap();
    }
    write_cfg(h.path(), "a: 2\n");
    let made = config::backup_config(h.path(), &path, "good").unwrap();
    let left = config::list_config_backups(h.path(), &path, Some("good"));
    assert_eq!(left.len(), 5);
    assert_eq!(left[0], made);
    #[cfg(unix)]
    assert_eq!(hermes_core::fsutil::file_mode(&made), Some(0o600));
    // empty files are never backed up
    write_cfg(h.path(), "");
    assert!(config::backup_config(h.path(), &path, "good").is_none());
}

#[test]
fn legacy_backup_siblings_are_swept_into_the_backups_dir() {
    let h = home();
    write_cfg(h.path(), "a: 1\n");
    fs::write(h.path().join("config.yaml.bak.1"), "x").unwrap();
    fs::write(h.path().join("config.yaml.bak-my-note"), "mine").unwrap();
    config::backup_config(h.path(), &h.path().join("config.yaml"), "good").unwrap();
    assert!(
        config::backups_dir(h.path())
            .join("config.yaml.bak.1")
            .exists()
    );
    assert!(h.path().join("config.yaml.bak-my-note").exists());
}

#[test]
fn pre_shrink_backup_only_for_large_files_losing_anchor_or_half_the_keys() {
    let h = home();
    let path = h.path().join("config.yaml");
    let big = format!("model: m\npad: '{}'\n", "x".repeat(1100));
    write_cfg(h.path(), &big);
    let existing = config::read_config_doc(&path).unwrap().unwrap();
    let mut proposed = existing.clone();
    assert!(config::backup_before_shrink(h.path(), &path, &existing, &proposed).is_none());
    proposed.shift_remove("model");
    assert!(config::backup_before_shrink(h.path(), &path, &existing, &proposed).is_some());
}

// ---- save --------------------------------------------------------------------------------------

#[test]
fn save_roundtrip_strips_defaults_and_keeps_explicit_paths() {
    let h = home();
    let loaded = config::load(h.path()).unwrap();
    let mut tree = loaded.config.tree.clone();
    tree["model"] = json!("test/custom-model");
    tree["agent"]["max_turns"] = json!(42);
    config::save(h.path(), &tree, &loaded.state).unwrap();
    let reloaded = config::load(h.path()).unwrap().config;
    assert_eq!(reloaded.get_str("model"), Some("test/custom-model"));
    assert_eq!(reloaded.get_i64("agent.max_turns"), Some(42));
    let on_disk = saved(h.path());
    assert_eq!(on_disk["agent"]["max_turns"], json!(42));
    assert!(on_disk.get("max_turns").is_none());
    assert_eq!(on_disk["_config_version"], json!(57));
    assert!(on_disk.get("terminal").is_none(), "defaults are stripped");
    let text = fs::read_to_string(h.path().join("config.yaml")).unwrap();
    assert!(
        text.contains("── Security ──"),
        "a created file gets the commented examples"
    );
    #[cfg(unix)]
    assert_eq!(
        hermes_core::fsutil::file_mode(&h.path().join("config.yaml")),
        Some(0o600)
    );

    // explicit default values already in the file survive the next save
    write_cfg(h.path(), "agent:\n  max_turns: 90\nmodel: x\n");
    let defaults_turns = config::defaults()["agent"]["max_turns"].clone();
    write_cfg(
        h.path(),
        &format!("agent:\n  max_turns: {defaults_turns}\nmodel: x\n"),
    );
    let loaded = config::load(h.path()).unwrap();
    config::save(h.path(), &loaded.config.tree, &loaded.state).unwrap();
    assert_eq!(saved(h.path())["agent"]["max_turns"], defaults_turns);
    assert_eq!(
        fs::read_to_string(h.path().join("config.yaml"))
            .unwrap()
            .matches("── Security ──")
            .count(),
        0
    );
}

#[test]
fn save_does_not_inject_max_turns_when_unset() {
    let h = home();
    write_cfg(h.path(), "model:\n  default: m\n");
    let loaded = config::load(h.path()).unwrap();
    config::save(h.path(), &loaded.config.tree, &loaded.state).unwrap();
    assert!(saved(h.path()).get("agent").is_none());
}

#[test]
fn save_restores_env_templates_for_unchanged_values() {
    let h = home();
    write_cfg(
        h.path(),
        &format!(
            "providers:\n  p:\n    base_url: {}/x\n    api_key: plain\n",
            home_ref()
        ),
    );
    let loaded = config::load(h.path()).unwrap();
    let mut tree = loaded.config.tree.clone();
    assert!(
        !tree["providers"]["p"]["base_url"]
            .as_str()
            .unwrap()
            .contains("${")
    );
    tree["providers"]["p"]["api_key"] = json!("changed");
    config::save(h.path(), &tree, &loaded.state).unwrap();
    let on_disk = saved(h.path());
    assert_eq!(
        on_disk["providers"]["p"]["base_url"],
        json!(format!("{}/x", home_ref()))
    );
    assert_eq!(on_disk["providers"]["p"]["api_key"], json!("changed"));
}

#[test]
fn empty_read_refuses_to_clobber_a_file_that_filled_meanwhile() {
    let h = home();
    let loaded = config::load(h.path()).unwrap();
    assert_eq!(loaded.state, ReadState::Empty);
    write_cfg(h.path(), "model:\n  default: other-writer\n");
    let mut tree = loaded.config.tree.clone();
    tree["display"]["skin"] = json!("x");
    let err = config::save(h.path(), &tree, &loaded.state)
        .unwrap_err()
        .to_string();
    // the loaded defaults hold `model: ""`, so the whole on-disk `model` mapping would be reset
    assert!(
        err.contains("was empty when these settings were loaded") && err.contains("(model)"),
        "{err}"
    );
    assert_eq!(saved(h.path())["model"]["default"], json!("other-writer"));
}

#[test]
fn merge_existing_preserves_sections_on_partial_write() {
    let h = home();
    write_cfg(
        h.path(),
        "platforms:\n  telegram:\n    enabled: true\nmodel:\n  default: m\n",
    );
    let opts = config::SaveOptions {
        merge_existing: true,
        ..Default::default()
    };
    config::save_with(
        h.path(),
        &json!({"model": {"default": "n"}}),
        &ReadState::User,
        &opts,
    )
    .unwrap();
    let on_disk = saved(h.path());
    assert_eq!(on_disk["platforms"]["telegram"]["enabled"], json!(true));
    assert_eq!(on_disk["model"]["default"], json!("n"));
}

#[cfg(unix)]
#[test]
fn save_refuses_to_overwrite_an_unreadable_config() {
    let h = home();
    let p = h.path().join("config.yaml");
    write_cfg(h.path(), "model: test/original\n");
    hermes_core::fsutil::set_mode(&p, 0o000).unwrap();
    if fs::read(&p).is_ok() {
        return; // running as root: permissions do not apply
    }
    let err = config::save(
        h.path(),
        &json!({"model": "test/replacement"}),
        &ReadState::User,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("this change was not saved"),
        "{err}"
    );
    hermes_core::fsutil::set_mode(&p, 0o600).unwrap();
    assert_eq!(fs::read_to_string(&p).unwrap(), "model: test/original\n");
}

#[test]
fn additive_write_refuses_omissions_and_replace_allows_them() {
    let h = home();
    write_cfg(
        h.path(),
        "model: a\nplugins:\n  enabled: [x]\n  disabled: [y]\n",
    );
    let partial = json!({"model": "b", "plugins": {"enabled": ["x"]}});
    let err = config::write_config_additive(h.path(), partial.as_object().unwrap())
        .unwrap_err()
        .to_string();
    assert!(
        err.ends_with("Details: omitted config paths: plugins.disabled"),
        "{err}"
    );
    config::write_user_config(h.path(), partial.as_object().unwrap()).unwrap();
    assert_eq!(saved(h.path()), partial);
}

#[test]
fn redacted_credential_masks_are_never_saved() {
    let h = home();
    write_cfg(h.path(), "model:\n  api_key: sk-real-0123456789\n");
    let masked = json!({"model": {"api_key": "sk-r...6789"}});
    let err = config::write_user_config(h.path(), masked.as_object().unwrap())
        .unwrap_err()
        .to_string();
    assert!(
        err.starts_with("Refusing to save redacted credential mask(s) at model.api_key"),
        "{err}"
    );
    // a mask already on disk at the same place may be written back unchanged
    write_cfg(h.path(), "model:\n  api_key: '***'\n  default: m\n");
    let same = json!({"model": {"api_key": "***", "default": "n"}});
    config::write_user_config(h.path(), same.as_object().unwrap()).unwrap();
}

#[cfg(unix)]
#[test]
fn writes_preserve_group_bits_but_drop_world_bits() {
    let h = home();
    let p = h.path().join("config.yaml");
    write_cfg(h.path(), "a: 1\n");
    hermes_core::fsutil::set_mode(&p, 0o664).unwrap();
    config::write_config_key(h.path(), "a", Some(json!(2))).unwrap();
    assert_eq!(hermes_core::fsutil::file_mode(&p), Some(0o660));
}

// ---- config set ------------------------------------------------------------------------------

#[test]
fn set_coerces_scalars_like_upstream() {
    let h = home();
    let cases: &[(&str, &str, Value)] = &[
        ("agent.max_turns", "-5", json!(-5)),
        ("agent.max_turns", " 42 ", json!(42)),
        ("compression.threshold", "-2.5", json!(-2.5)),
        ("streaming.enabled", "yes", json!(true)),
        ("agent.run_budget_seconds", "None", Value::Null),
        ("agent.run_budget_seconds", "~", Value::Null),
        ("approvals.mode", "off", json!("off")),
        (
            "custom.client_id",
            "123456789012345678901234567890.5",
            json!("123456789012345678901234567890.5"),
        ),
        ("updates.pre_update_backup", "true", json!(true)),
        ("updates.pre_update_backup", "on", json!("on")),
        ("custom.list", "[a, b]", json!(["a", "b"])),
        ("custom.map", "{k: 1}", json!({"k": 1})),
        ("custom.dash", "-x", json!("-x")),
    ];
    for (k, v, want) in cases {
        let out = set(h.path(), k, v);
        assert_eq!(out.code, 0, "{k}={v}: {out:?}");
        assert_eq!(
            config::get_nested(&saved(h.path()), k),
            Some(want),
            "{k}={v}"
        );
    }
    let bool_key = config::coerce_set_value("streaming.enabled", r#""true""#).unwrap();
    assert_eq!(bool_key, json!(true));
}

#[test]
fn set_rejects_bad_keys_and_bad_literals() {
    let h = home();
    for bad in ["agent.", ".agent", "a..b", " x", ""] {
        let out = set(h.path(), bad, "1");
        assert_eq!(out.code, 1, "{bad}");
        assert!(
            out.stderr[0].starts_with("✗ Invalid config key:"),
            "{bad}: {:?}",
            out.stderr
        );
    }
    let out = set(h.path(), "custom.list", "[unclosed");
    assert_eq!(out.code, 1);
    assert!(out.stderr[0].contains("looks like a list/mapping but is not valid YAML/JSON"));
    assert!(!h.path().join("config.yaml").exists());
}

#[test]
fn set_preserves_comments_and_reports_the_destination() {
    let h = home();
    write_cfg(
        h.path(),
        "# keep this comment\ndisplay:\n  personality: x  # inline\n",
    );
    let out = set(h.path(), "display.personality", "hacker");
    assert_eq!(
        out.stdout,
        [format!(
            "✓ Set display.personality = hacker in {}",
            h.path().join("config.yaml").display()
        )]
    );
    let text = fs::read_to_string(h.path().join("config.yaml")).unwrap();
    assert_eq!(
        text,
        "# keep this comment\ndisplay:\n  personality: hacker  # inline\n"
    );
}

#[test]
fn set_routes_env_shaped_keys_to_dotenv() {
    let h = home();
    write_cfg(h.path(), "FEISHU_HOME_CHANNEL: stale\nmodel: m\n");
    let out = set(h.path(), "FEISHU_HOME_CHANNEL", "c1");
    assert_eq!(
        out.stdout,
        [format!(
            "✓ Set FEISHU_HOME_CHANNEL in {}",
            h.path().join(".env").display()
        )]
    );
    assert!(
        saved(h.path()).get("FEISHU_HOME_CHANNEL").is_none(),
        "stale config.yaml copy dropped"
    );
    let out = set(h.path(), "zz_test_api_key", "sk-abc");
    assert_eq!(
        out.stdout,
        [format!(
            "✓ Set zz_test_api_key in {}",
            h.path().join(".env").display()
        )]
    );
    let env = fs::read_to_string(h.path().join(".env")).unwrap();
    assert!(
        env.contains("FEISHU_HOME_CHANNEL=c1\n") && env.contains("ZZ_TEST_API_KEY=sk-abc\n"),
        "{env}"
    );
    // a lowercase bare name stays a config.yaml key
    assert!(config::is_env_setting_key("TELEGRAM_GROUP_ALLOWED_USERS"));
    assert!(!config::is_env_setting_key("my_flag"));
    assert!(config::is_env_setting_key("discord_home_channel"));
}

#[test]
fn set_redirects_platform_display_and_gateway_platform_keys() {
    let h = home();
    write_cfg(
        h.path(),
        "gateway:\n  platforms:\n    telegram:\n      token_env: OLD\n",
    );
    let out = set(h.path(), "platforms.telegram.streaming", "false");
    assert!(out.stdout[0].contains("saved as display.platforms.telegram.streaming"));
    assert_eq!(
        saved(h.path())["display"]["platforms"]["telegram"]["streaming"],
        json!(false)
    );
    let out = set(h.path(), "gateway.platforms.telegram.token_env", "NEW");
    assert!(
        out.stdout[0]
            .contains("outranks gateway.platforms — saved as platforms.telegram.token_env")
    );
    assert!(out.stdout.iter().any(|l| {
        l.contains("removed the shadowed gateway.platforms.telegram.token_env duplicate")
    }));
    let on_disk = saved(h.path());
    assert_eq!(on_disk["platforms"]["telegram"]["token_env"], json!("NEW"));
    assert!(on_disk.get("gateway").is_none());
}

#[test]
fn set_guards_sections_and_container_types() {
    let h = home();
    write_cfg(
        h.path(),
        "terminal:\n  backend: local\nmodel:\n  provider: p\n  default: d\n",
    );
    let out = set(h.path(), "terminal", "docker");
    assert_eq!(out.code, 1);
    assert!(out.stderr[0].starts_with("✗ Cannot set 'terminal' to a scalar — 'terminal' is a configuration section with 1 sub-key(s)."));
    let out = set(h.path(), "model", "new-model");
    assert_eq!(
        out.stdout[0],
        "✓ Redirecting bare 'model' to 'model.default' (preserving 2 existing model sub-key(s))"
    );
    assert_eq!(
        saved(h.path())["model"],
        json!({"provider": "p", "default": "new-model"})
    );
    let out = set(h.path(), "toolsets", "x");
    assert_eq!(out.code, 1);
    assert!(
        out.stderr[0].starts_with("✗ Cannot set 'toolsets': it must be a list, got a string"),
        "{:?}",
        out.stderr
    );
    set(h.path(), "agent.disabled_toolsets", "foo");
    assert_eq!(
        saved(h.path())["agent"]["disabled_toolsets"],
        json!(["foo"])
    );
    set(h.path(), "toolsets", "[a, b]");
    assert_eq!(saved(h.path())["toolsets"], json!(["a", "b"]));
}

#[test]
fn set_scalar_model_becomes_a_mapping_before_a_subkey() {
    let h = home();
    write_cfg(h.path(), "model: some/model\n");
    set(h.path(), "model.provider", "openrouter");
    assert_eq!(
        saved(h.path())["model"],
        json!({"default": "some/model", "provider": "openrouter"})
    );
    set(h.path(), "model.api_base", "http://x/v1");
    assert_eq!(saved(h.path())["model"]["base_url"], json!("http://x/v1"));
    assert!(saved(h.path())["model"].get("api_base").is_none());
}

#[test]
fn set_respects_dotted_literal_keys() {
    let h = home();
    write_cfg(
        h.path(),
        "providers:\n  myprov:\n    models:\n      grok-4.6:\n        context_length: 500000\n      grok-4.5: {}\n",
    );
    set(
        h.path(),
        "providers.myprov.models.grok-4.6.supports_vision",
        "true",
    );
    let on_disk = saved(h.path());
    assert_eq!(
        on_disk["providers"]["myprov"]["models"]["grok-4.6"]["supports_vision"],
        json!(true)
    );
    assert!(
        on_disk["providers"]["myprov"]["models"]
            .get("grok-4")
            .is_none()
    );
    let out = set(h.path(), "providers.myprov.models.grok-4.7.x", "1");
    assert_eq!(out.code, 1);
    assert!(
        out.stderr[0].contains("Refusing to create nested key 'grok-4'"),
        "{:?}",
        out.stderr
    );
    set(h.path(), r"providers.myprov.models.grok-4\.7.x", "1");
    assert_eq!(
        saved(h.path())["providers"]["myprov"]["models"]["grok-4.7"],
        json!({"x": 1})
    );
    let out = config::get_value(
        h.path(),
        "providers.myprov.models.grok-4.6.context_length",
        false,
        false,
    );
    assert_eq!(out.stdout, ["500000"]);
}

#[test]
fn set_mirrors_terminal_keys_into_dotenv() {
    let h = home();
    set(h.path(), "terminal.backend", "docker");
    assert_eq!(saved(h.path())["terminal"]["backend"], json!("docker"));
    assert!(
        fs::read_to_string(h.path().join(".env"))
            .unwrap()
            .contains("TERMINAL_ENV=docker\n")
    );
    set(h.path(), "terminal.cwd", "/w");
    assert!(
        !fs::read_to_string(h.path().join(".env"))
            .unwrap()
            .contains("TERMINAL_CWD")
    );
}

#[test]
fn set_unknown_keys_warn_and_wrong_prefix_is_refused() {
    let h = home();
    let out = set(h.path(), "agent.max_turnz", "5");
    assert_eq!(out.code, 0);
    assert!(out.stdout.iter().any(|l| l == "⚠ 'agent.max_turnz' is not a recognized config key — it was saved anyway, but Hermes may not read it."));
    assert!(
        out.stdout
            .iter()
            .any(|l| l == "  Did you mean: agent.max_turns")
    );
    let out = set(h.path(), "agent.display.skin", "x");
    assert_eq!(out.code, 1);
    assert!(
        out.stderr[0].starts_with(
            "✗ 'agent.display.skin' is not a recognized config key — nothing was written."
        ),
        "{:?}",
        out
    );
    assert_eq!(
        config::set_value(h.path(), "agent.display.skin", "x", true).code,
        0
    );
    let out = set(h.path(), "my_custom_flag", "1");
    assert!(
        out.stdout
            .iter()
            .any(|l| l.contains("Custom top-level keys are supported and bridged"))
    );
    // runtime-read keys absent from the defaults are known
    assert!(config::validate_config_key("stt.provider").0);
    assert!(config::validate_config_key("moa.presets.review.aggregator.model").0);
    assert!(config::validate_config_key("hermes_rs.webui.port").0);
    assert!(config::validate_config_key("hermes_rs.gateway.operators.mattermost").0);
}

#[test]
fn set_validates_display_language() {
    let h = home();
    assert_eq!(set(h.path(), "display.language", "Deutsch").code, 0);
    let out = set(h.path(), "display.language", "klingon");
    assert_eq!(out.code, 1);
    assert!(
        out.stderr[0]
            .starts_with("✗ Unknown language 'klingon' for display.language. Available: en, af,")
    );
}

#[test]
fn set_and_unset_refuse_an_unparseable_or_non_mapping_config() {
    let h = home();
    for broken in ["model: [\n", "- a\n"] {
        write_cfg(h.path(), broken);
        let out = set(h.path(), "model.default", "x");
        assert_eq!(out.code, 1, "{broken}");
        assert!(
            out.stderr[0].contains("so this change was not saved"),
            "{:?}",
            out.stderr
        );
        let out = config::unset_value(h.path(), "model.default");
        assert_eq!(out.code, 1);
        assert_eq!(
            fs::read_to_string(h.path().join("config.yaml")).unwrap(),
            broken
        );
    }
    write_cfg(h.path(), "{}\n");
    assert_eq!(set(h.path(), "model.default", "x").code, 0);
}

// ---- config get / unset ------------------------------------------------------------------------

#[test]
fn get_formats_and_masks_like_upstream() {
    let h = home();
    write_cfg(
        h.path(),
        "model:\n  api_key: sk-abcdefghijklmnop\n  default: m\nflag: yes\nnothing: null\n",
    );
    let g = |k: &str, raw: bool| config::get_value(h.path(), k, false, raw);
    assert_eq!(g("model.api_key", false).stdout, ["sk-a...mnop"]);
    assert_eq!(g("model.api_key", true).stdout, ["sk-abcdefghijklmnop"]);
    assert_eq!(g("flag", false).stdout, ["true"]);
    assert_eq!(g("nothing", false).stdout, ["null"]);
    assert_eq!(
        g("model", false).stdout,
        ["api_key: sk-a...mnop\ndefault: m"]
    );
    assert_eq!(
        config::get_value(h.path(), "model.default", true, false).stdout,
        ["\"m\""]
    );
    let out = g("model.missing", false);
    assert_eq!(
        (out.code, out.stderr[0].as_str()),
        (1, "Config key not set: model.missing")
    );
    let out = g("compression.compressor.enabled", false);
    assert_eq!(out.code, 1);
}

#[test]
fn unset_removes_and_prunes_empty_parents() {
    let h = home();
    write_cfg(h.path(), "# c\nmodel:\n  default: m\ndisplay:\n  skin: x\n");
    let out = config::unset_value(h.path(), "display.skin");
    assert_eq!(
        out.stdout,
        [format!(
            "✓ Unset display.skin from {}",
            h.path().join("config.yaml").display()
        )]
    );
    let on_disk = saved(h.path());
    assert!(on_disk.get("display").is_none());
    assert!(
        fs::read_to_string(h.path().join("config.yaml"))
            .unwrap()
            .starts_with("# c\n")
    );
    let out = config::unset_value(h.path(), "display.skin");
    assert_eq!(
        (out.code, out.stderr[0].as_str()),
        (1, "Config key not set: display.skin")
    );
    fs::write(h.path().join(".env"), "FOO_SETTING=1\n").unwrap();
    assert_eq!(config::unset_value(h.path(), "FOO_SETTING").code, 0);
    assert_eq!(fs::read_to_string(h.path().join(".env")).unwrap(), "");
}

#[test]
fn nested_helpers_follow_upstream_navigation() {
    let mut cfg = json!({"a": {"b": {"c": 1}}, "custom_providers": [{"name": "p1"}]});
    assert_eq!(config::get_nested(&cfg, "a.b.c"), Some(&json!(1)));
    assert!(config::unset_nested(&mut cfg, "a.b.c"));
    assert!(cfg.get("a").is_none());
    config::set_nested(&mut cfg, "custom_providers.0.name", json!("p2")).unwrap();
    assert_eq!(cfg["custom_providers"][0]["name"], json!("p2"));
    assert!(config::set_nested(&mut cfg, "custom_providers.x.name", json!(1)).is_err());
    assert_eq!(config::split_key_path(r"a\.b.c"), ["a.b", "c"]);
}

// ---- secrets ---------------------------------------------------------------------------------

#[test]
fn secret_keys_and_masking() {
    assert!(config::is_secret_config_key(
        "mcp_servers.s.headers.X-API-Key"
    ));
    assert!(config::is_secret_config_key("model.api_key"));
    assert!(!config::is_secret_config_key("agent.token_count"));
    assert!(!config::is_secret_config_key("TERMINAL_SSH_HOST"));
    assert!(config::is_secret_config_key("TERMINAL_SSH_KEY"));
    assert_eq!(config::mask_secret("short"), "***");
    assert_eq!(config::mask_secret(""), "");
    assert_eq!(
        config::redact_config_value(
            &json!({"p": [{"api_key": "abcdefghijklmnop", "url": "u"}], "token": "${T}"})
        ),
        json!({"p": [{"api_key": "abcd...mnop", "url": "u"}], "token": "${T}"})
    );
}

// ---- hermes_rs typed getters -----------------------------------------------------------------

#[test]
fn hermes_rs_getters_have_defaults_and_validate() {
    let h = home();
    let c = config::load(h.path()).unwrap().config;
    assert!(!c.webui_enabled());
    assert_eq!((c.webui_host(), c.webui_port()), ("127.0.0.1", 9119));
    assert_eq!(c.memory_backend().unwrap(), MemoryBackend::Builtin);
    assert_eq!(c.article_char_limit(), 8000);
    assert!(!c.concise());
    assert_eq!(c.stt_quant().unwrap(), "Q8_0");
    let bad = Config {
        tree: json!({"hermes_rs": {"stt": {"quant": "Q2"}, "memory": {"backend": "redis"}}}),
    };
    assert_eq!(
        bad.stt_quant().unwrap_err(),
        "unknown hermes_rs.stt.quant 'Q2' (valid: Q4_K_M, Q5_K_M, Q6_K, Q8_0, F16, BF16)"
    );
    assert!(bad.memory_backend().is_err());
    // hermes_rs defaults are stripped on save like upstream defaults
    set(h.path(), "hermes_rs.agent.concise", "true");
    assert_eq!(
        saved(h.path())["hermes_rs"],
        json!({"agent": {"concise": true}})
    );
    assert!(config::load(h.path()).unwrap().config.concise());
}

#[test]
fn gateway_operators_restrict_only_listed_platforms() {
    let h = home();
    let load = || config::load(h.path()).unwrap().config;
    assert!(load().is_gateway_operator("telegram", Some("1")));
    assert!(load().is_gateway_operator("telegram", None));
    // an empty list survives saving: it locks the platform, unlike a missing entry
    set(h.path(), "hermes_rs.gateway.operators.telegram", "[]");
    assert_eq!(
        saved(h.path())["hermes_rs"],
        json!({"gateway": {"operators": {"telegram": []}}})
    );
    assert!(!load().is_gateway_operator("telegram", Some("1")));
    assert!(load().is_gateway_operator("mattermost", Some("1")));
    write_cfg(
        h.path(),
        "hermes_rs:\n  gateway:\n    operators:\n      telegram: [42, abc]\n      slack: U1\n",
    );
    let c = load();
    assert!(c.is_gateway_operator("telegram", Some("42")));
    assert!(c.is_gateway_operator("telegram", Some("abc")));
    assert!(!c.is_gateway_operator("telegram", Some("4")));
    assert!(!c.is_gateway_operator("telegram", Some("")));
    assert!(!c.is_gateway_operator("telegram", None));
    assert!(!c.is_gateway_operator("slack", Some("U1")), "not a list");
}

#[test]
fn config_error_wraps_home_errors() {
    let tmp = home();
    let root = tmp.path().join(".hermes");
    fs::create_dir_all(&root).unwrap();
    let ghost = root.join("profiles/ghost");
    assert!(matches!(config::load(&ghost), Err(ConfigError::Home(_))));
}

#[test]
fn get_renders_lists_with_ruamel_offsets() {
    let h = home();
    write_cfg(h.path(), "custom:\n  list: [a, 1, true]\n");
    assert_eq!(
        config::get_value(h.path(), "custom.list", false, false).stdout,
        ["  - a\n  - 1\n  - true"]
    );
}

// ---- test_config_effective.py ----------------------------------------------------------------

#[test]
fn effective_is_user_plus_env_with_no_defaults() {
    let h = home();
    write_cfg(
        h.path(),
        &format!(
            "agent: fast\nprovider: openrouter\ncustom:\n  home: {}\n",
            home_ref()
        ),
    );
    let eff = config::load_user_config_effective(h.path(), false, true).unwrap();
    assert_eq!(
        Value::Object(eff.clone())["custom"]["home"],
        json!(home_val())
    );
    assert_eq!(eff["agent"], json!({}));
    assert_eq!(eff["model"], json!({"provider": "openrouter"}));
    assert!(eff.get("terminal").is_none(), "no defaults merged");
}

#[test]
fn effective_broken_yaml_serves_last_good_and_fail_closed_raises() {
    let h = home();
    write_cfg(h.path(), "model:\n  default: good\n");
    config::load_user_config_effective(h.path(), false, true).unwrap();
    write_cfg(h.path(), "model: [\n");
    let eff = config::load_user_config_effective(h.path(), false, true).unwrap();
    assert_eq!(eff["model"]["default"], json!("good"));
    assert!(config::load_user_config_effective(h.path(), true, true).is_err());
    write_cfg(h.path(), "- a\n");
    assert!(matches!(
        config::load_user_config_effective(h.path(), true, false),
        Err(config::ReadError::NotMapping("list"))
    ));
}

// ---- test_noninteractive_config_guard.py ------------------------------------------------------

#[test]
fn noninteractive_runs_refuse_a_broken_config_with_a_backup() {
    let h = home();
    assert!(config::require_parseable_user_config(h.path()).is_ok());
    write_cfg(h.path(), "");
    assert!(config::require_parseable_user_config(h.path()).is_ok());
    write_cfg(h.path(), "model: [\n");
    let err = config::require_parseable_user_config(h.path()).unwrap_err();
    assert!(
        err.starts_with(&format!(
            "Hermes stopped because your settings file ({}) has a formatting error at line",
            h.path().join("config.yaml").display()
        )),
        "{err}"
    );
    assert!(err.contains("add --ignore-user-config to run once with default settings. A copy of the broken file is at "), "{err}");
}

#[test]
fn version_messages_match_upstream() {
    let raw = |v: Value| v.as_object().unwrap().clone();
    assert_eq!(config::config_version_stamp(&raw(json!({}))), None);
    assert_eq!(
        config::config_version_stamp(&raw(json!({"_config_version": true}))),
        Some(0)
    );
    assert_eq!(
        config::config_version_stamp(&raw(json!({"_config_version": "12"}))),
        Some(12)
    );
    assert_eq!(
        config::version_warning(&raw(json!({"_config_version": 57}))),
        None
    );
    assert!(config::version_warning(&raw(json!({"_config_version": 58})))
        .unwrap()
        .starts_with("config.yaml is at version 58, written by a newer Hermes (this build knows up to 57)."));
    assert!(config::support_floor_message(Path::new("/opt/data")).starts_with(
        "This config predates version 12 (~2 years old) and can no longer be auto-migrated. Back up /opt/data/config.yaml"
    ));
}
