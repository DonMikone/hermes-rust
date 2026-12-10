//! Detector behaviour that depends on host facts (Go `detect_test.go` TestHomeFolding; upstream
//! `test_approval_hermes_home_spellings.py`, sudo stdin guard with `SUDO_PASSWORD`, the
//! profile-flag gateway lifecycle rule). Corpus verdicts are in `approval_parity.rs`.

use hermes_tools::approval::detection::{
    DetectEnv, check_sudo_stdin_guard, detect_dangerous_command, detect_hardline_command, with_env,
};

fn env(home: &str, hermes_home: &str) -> DetectEnv {
    DetectEnv {
        home: home.into(),
        hermes_home: hermes_home.into(),
        profile: Some("default".into()),
        ..Default::default()
    }
}

#[test]
fn test_home_folding() {
    let e = env(r"C:\Users\alice", r"C:\Users\alice\AppData\Local\hermes");
    with_env(&e, || {
        for cmd in [
            r"sed -i s/a/b/ C:\Users\alice\.bashrc",
            "sed -i s/a/b/ C:/Users/alice/.bashrc",
        ] {
            assert!(detect_dangerous_command(cmd).0, "{cmd:?} not flagged");
        }
        assert!(
            detect_dangerous_command("echo x > /c/Users/alice/AppData/Local/hermes/config.yaml").0
        );
    });
    with_env(&env("/home/alice", "/srv/hermes"), || {
        let (d, key, _) = detect_dangerous_command("sed -i s/x/y/ /srv/hermes/config.yaml");
        assert!(
            d && key.as_deref() == Some("in-place edit of Hermes config/env"),
            "{key:?}"
        );
        assert!(detect_dangerous_command("echo k >> /home/alice/.ssh/authorized_keys").0);
        assert!(!detect_dangerous_command("cat /home/alice/notes.txt").0);
    });
}

#[test]
fn test_sudo_stdin_guard_respects_sudo_password() {
    let mut e = env("/home/user", "/home/user/.hermes");
    with_env(&e, || {
        assert!(check_sudo_stdin_guard("echo pw | sudo -S id").0)
    });
    e.sudo_password = true;
    with_env(&e, || {
        assert!(!check_sudo_stdin_guard("echo pw | sudo -S id").0)
    });
}

#[test]
fn test_profile_flag_lifecycle_only_for_this_profile() {
    let mut e = env("/home/user", "/home/user/.hermes");
    e.profile = Some("zeus".into());
    let spliced = |cmd: &str| with_env(&e, || detect_dangerous_command(cmd).1);
    assert_eq!(
        spliced("hermes -p zeus gateway restart").as_deref(),
        Some("stop/restart hermes gateway (kills running agents)")
    );
    with_env(&e, || {
        assert_eq!(
            detect_dangerous_command("launchctl kick\"start\" -k gui/501/ai.hermes.gateway")
                .1
                .as_deref(),
            Some("stop/restart hermes gateway via shell-spliced verb (kills running agents)")
        );
        assert!(!detect_hardline_command("echo reboot").0);
    });
}
