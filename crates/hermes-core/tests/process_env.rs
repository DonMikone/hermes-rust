//! Behaviour driven by the process environment (`HERMES_MANAGED_DIR`, `HERMES_IGNORE_USER_CONFIG`,
//! `HERMES_MANAGED`). One test function in its own binary, so mutating the environment cannot race:
//! `test_managed_scope_config.py`, `test_managed_scope_env.py`, `test_managed_scope_cli_config.py`,
//! `test_ignore_user_config_flags.py`, managed-install refusals (`config.py:385-396`).

use hermes_core::{config, dotenv};
use serde_json::json;
use std::fs;

fn set(k: &str, v: &str) {
    // SAFETY: this binary has a single test and no other threads touch the environment.
    unsafe { std::env::set_var(k, v) }
}

fn unset(k: &str) {
    // SAFETY: as above.
    unsafe { std::env::remove_var(k) }
}

#[test]
fn process_environment_switches() {
    let managed = tempfile::tempdir().unwrap();
    let h = tempfile::tempdir().unwrap();
    let home = h.path();

    // ---- managed scope config ----------------------------------------------------------
    set("HERMES_MANAGED_DIR", managed.path().to_str().unwrap());
    fs::write(
        home.join("config.yaml"),
        "model:\n  default: user/model\ntoolsets: [a, b]\n",
    )
    .unwrap();
    fs::write(
        managed.path().join("config.yaml"),
        "model:\n  default: managed/model\ntoolsets: [x]\n",
    )
    .unwrap();
    let c = config::load(home).unwrap().config;
    assert_eq!(
        c.get_str("model.default"),
        Some("managed/model"),
        "managed beats user"
    );
    assert_eq!(
        c.tree["toolsets"],
        json!(["x"]),
        "managed list wins wholesale"
    );

    // a user ${VAR} cannot shadow a managed literal; managed refs expand against the process env only
    set("HERMES_TEST_MANAGED_REF", "managed/locked");
    fs::write(
        managed.path().join("config.yaml"),
        "model:\n  default: ${HERMES_TEST_MANAGED_REF}\n",
    )
    .unwrap();
    assert_eq!(
        config::load(home).unwrap().config.get_str("model.default"),
        Some("managed/locked")
    );

    // nested dict / bare string managed models flatten to model.default
    fs::write(
        managed.path().join("config.yaml"),
        "model:\n  default:\n    model: managed/nested\n    provider: nous\n",
    )
    .unwrap();
    let c = config::load(home).unwrap().config;
    assert_eq!(
        (c.get_str("model.default"), c.get_str("model.provider")),
        (Some("managed/nested"), Some("nous"))
    );
    fs::write(managed.path().join("config.yaml"), "model: managed/bare\n").unwrap();
    assert_eq!(
        config::load(home).unwrap().config.get_str("model.default"),
        Some("managed/bare")
    );

    // managed keys refuse set/unset and are stripped from bulk saves with a note
    fs::write(
        managed.path().join("config.yaml"),
        "model:\n  default: managed/model\n",
    )
    .unwrap();
    let out = config::set_value(home, "model.default", "x", false);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr[0]
            .starts_with("Cannot set 'model.default': it is managed by your administrator ("),
        "{out:?}"
    );
    let loaded = config::load(home).unwrap();
    let notes = config::save(home, &loaded.config.tree, &loaded.state).unwrap();
    assert_eq!(
        notes,
        [
            "Note: 1 managed setting(s) were not saved (managed by your administrator): model.default"
        ]
    );
    // the user's copy of a managed leaf is not persisted (upstream `_strip_managed_keys_for_save`)
    assert_eq!(
        config::read_config_doc(&home.join("config.yaml"))
            .unwrap()
            .unwrap()["model"],
        json!({})
    );

    // managed .env: pinned keys refuse writes and layer last
    fs::write(
        managed.path().join(".env"),
        "SLACK_ALLOWED_USERS=admin-only\n",
    )
    .unwrap();
    let err = dotenv::save_env_value(home, "SLACK_ALLOWED_USERS", "me").unwrap_err();
    assert!(
        err.starts_with("Cannot set SLACK_ALLOWED_USERS: it is managed by your administrator ("),
        "{err}"
    );
    assert_eq!(
        config::load_managed_env(),
        [("SLACK_ALLOWED_USERS".to_owned(), "admin-only".to_owned())]
    );
    unset("HERMES_MANAGED_DIR");
    assert!(
        config::managed_dir().is_none()
            || config::managed_dir().as_deref() == Some(std::path::Path::new("/etc/hermes"))
    );

    // ---- --ignore-user-config ------------------------------------------------------------
    fs::write(
        home.join("config.yaml"),
        "model:\n  default: test-vendor/sentinel\n",
    )
    .unwrap();
    set("HERMES_IGNORE_USER_CONFIG", "true");
    assert_eq!(
        config::load(home).unwrap().config.get_str("model.default"),
        Some("test-vendor/sentinel"),
        "only exactly 1 counts"
    );
    set("HERMES_IGNORE_USER_CONFIG", "1");
    let loaded = config::load(home).unwrap();
    assert_eq!(loaded.state, config::ReadState::Ignored);
    assert_eq!(
        loaded.config.get("model"),
        Some(&json!("")),
        "defaults only"
    );
    let err = config::save(home, &loaded.config.tree, &loaded.state)
        .unwrap_err()
        .to_string();
    assert_eq!(err, config::IGNORED_WRITE_MESSAGE);
    assert!(config::require_parseable_user_config(home).is_ok());
    unset("HERMES_IGNORE_USER_CONFIG");

    // ---- managed install (HERMES_MANAGED) --------------------------------------------------
    set("HERMES_MANAGED", "true");
    let out = config::set_value(home, "display.skin", "x", false);
    assert_eq!(out.code, 0);
    assert_eq!(
        out.stderr,
        [
            "Cannot set configuration values: this Hermes installation is managed by nixos.\nUse your package manager to upgrade or reinstall Hermes."
        ]
    );
    assert!(
        dotenv::save_env_value(home, "FOO", "1")
            .unwrap_err()
            .contains("managed by nixos")
    );
    set("HERMES_MANAGED", "homebrew");
    assert!(hermes_core::fsutil::managed_system(home).is_none());
    set("HERMES_MANAGED", "off");
    assert!(hermes_core::fsutil::managed_system(home).is_none());
    unset("HERMES_MANAGED");
    fs::write(home.join(".managed"), "").unwrap();
    assert_eq!(
        hermes_core::fsutil::managed_system(home).as_deref(),
        Some("nixos")
    );
}
