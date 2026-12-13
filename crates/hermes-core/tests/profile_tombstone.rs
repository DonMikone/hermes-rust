//! Writes never resurrect a deleted profile home (`utils/files.py:434-440`,
//! `test_retired_profile_home_guard.py`). One test in its own binary: it sets `HERMES_HOME`.

use hermes_core::config::{self, ReadState};
use hermes_core::fsutil::{self, Mode};
use hermes_core::home;
use serde_json::json;
use std::fs;

#[test]
fn deleted_profile_home_is_never_recreated() {
    let user = tempfile::tempdir().unwrap();

    // atomic_write never creates a missing parent
    let missing = user.path().join("nope").join("f.txt");
    assert!(fsutil::atomic_write(&missing, b"x", Mode::Preserve).is_err());
    assert!(!user.path().join("nope").exists());

    let root = user.path().join(".hermes");
    let gone = root.join("profiles").join("gone");
    fs::create_dir_all(&gone).unwrap();
    // SAFETY: this binary has a single test and no other threads touch the environment.
    unsafe { std::env::set_var("HERMES_HOME", &gone) };
    let cfg = json!({"model": {"default": "m"}});

    // tombstoned but still on disk: refused, nothing written
    home::mark_named_profile_deleted(&gone, false).unwrap();
    assert!(config::save(&gone, &cfg, &ReadState::Empty).is_err());
    assert!(!gone.join("config.yaml").exists());

    // removed from disk: refused, the directory stays gone
    fs::remove_dir_all(&gone).unwrap();
    assert!(config::save(&gone, &cfg, &ReadState::Empty).is_err());
    assert!(!gone.exists());
}
