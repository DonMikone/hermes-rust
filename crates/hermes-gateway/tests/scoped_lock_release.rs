//! `--replace` cleanup (run_bootstrap.py:165-170): only the replaced owner's scoped locks go.

use hermes_gateway::status::release_all_scoped_locks;

#[test]
fn replace_releases_only_the_old_owners_scoped_locks() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: this test binary has a single test; nothing else reads the environment.
    unsafe { std::env::set_var("HERMES_GATEWAY_LOCK_DIR", dir.path()) };
    let old = dir.path().join("telegram-bot-token-a.lock");
    let other = dir.path().join("discord-bot-token-b.lock");
    std::fs::write(&old, r#"{"pid": 424242}"#).unwrap();
    std::fs::write(&other, r#"{"pid": 1}"#).unwrap();
    assert_eq!(release_all_scoped_locks(Some(424242)), 1);
    assert!(!old.exists());
    assert!(other.exists(), "another owner's lock stays");
}
