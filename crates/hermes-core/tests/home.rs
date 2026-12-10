//! Home + profile resolution: Go `internal/home/home_test.go` and upstream contract tests
//! (`test_apply_profile_override.py`, `test_data_dir_suffix.py`, `test_deleted_profile_tombstone.py`,
//! `test_retired_profile_home_guard.py`, `test_profile_id_grammar_owner.py`,
//! `test_home_init_soul_symlink.py`, `test_ensure_hermes_home_memo.py`, `test_home_directory_diagnostics.py`).

use hermes_core::constants::DEFAULT_SOUL_MD;
use hermes_core::home::{self, HomeError, Resolver};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

fn resolver(windows: bool, env: &[(&str, &str)], user: &Path) -> Resolver {
    Resolver {
        windows,
        env: env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        user_home: user.to_path_buf(),
    }
}

/// A live named profile: directory plus an identity marker.
fn make_profile(root: &Path, name: &str) -> PathBuf {
    let dir = root.join("profiles").join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.yaml"), "{}\n").unwrap();
    dir
}

type Env<'a> = &'a [(&'a str, &'a str)];

fn argv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| (*s).to_owned()).collect()
}

fn home_for(r: &Resolver, a: &[&str]) -> Result<Option<PathBuf>, (i32, String)> {
    r.apply_profile_override(&argv(a))
        .map(|o| o.hermes_home)
        .map_err(|e| (e.code, e.stderr))
}

// ---- Go home_test.go -------------------------------------------------------------------------

#[test]
fn test_default() {
    let user = tempfile::tempdir().unwrap();
    let u = user.path();
    let cases: &[(bool, Env, PathBuf)] = &[
        (false, &[], u.join(".hermes")),
        (
            false,
            &[("HERMES_DATA_DIR_SUFFIX", "-dev")],
            u.join(".hermes-dev"),
        ),
        (
            true,
            &[("LOCALAPPDATA", "L")],
            Path::new("L").join("hermes"),
        ),
        (true, &[], u.join("AppData").join("Local").join("hermes")),
        // upstream: LOCALAPPDATA is stripped; blank falls back
        (
            true,
            &[("LOCALAPPDATA", "  ")],
            u.join("AppData").join("Local").join("hermes"),
        ),
        (
            true,
            &[("LOCALAPPDATA", "L"), ("HERMES_DATA_DIR_SUFFIX", "-x")],
            Path::new("L").join("hermes-x"),
        ),
    ];
    for (win, env, want) in cases {
        assert_eq!(
            &resolver(*win, env, u).platform_default_home(),
            want,
            "{env:?}"
        );
    }
}

#[test]
fn test_root_of() {
    let native = Path::new("/x/.hermes");
    let cases = [
        (None, "/x/.hermes"),
        (Some("/x/.hermes"), "/x/.hermes"),
        (Some("/x/.hermes/profiles/work"), "/x/.hermes"),
        (Some("/srv/h"), "/srv/h"),
        (Some("/srv/h/profiles/a"), "/srv/h"),
    ];
    for (env, want) in cases {
        assert_eq!(
            home::hermes_root_of(native, env.map(Path::new)),
            Path::new(want),
            "{env:?}"
        );
    }
}

#[test]
fn test_normalize_profile_name() {
    for (input, want) in [
        ("work", "work"),
        ("Work", "work"),
        ("a_b-1", "a_b-1"),
        ("DEFAULT", "default"),
        (" Dev ", "dev"),
    ] {
        assert_eq!(home::normalize_profile_name(input).unwrap(), want);
    }
    // upstream drift: hermes_cli/profiles.py:372 — normalize only lowercases; the grammar is a separate check
    assert!(home::normalize_profile_name("").is_err());
    for bad in ["-x", "a/b", "..", &"a".repeat(65)] {
        let canon = home::normalize_profile_name(bad).unwrap();
        assert!(home::validate_profile_name(&canon).is_err(), "{bad}");
    }
}

#[test]
fn test_resolve() {
    // no env, no profile → default
    let user = tempfile::tempdir().unwrap();
    let r = resolver(false, &[], user.path());
    let root = user.path().join(".hermes");
    assert_eq!(home_for(&r, &["chat"]).unwrap(), None);
    assert_eq!(r.hermes_home(), root);
    assert_eq!(r.default_root(), root);

    // explicit profile is normalized (and must be live: upstream drift hermes_constants.py:497)
    let dir = make_profile(&root, "work");
    assert_eq!(
        home_for(&r, &["-p", "Work", "chat"]).unwrap(),
        Some(dir.clone())
    );

    // explicit default maps to root
    assert_eq!(
        home_for(&r, &["--profile", "default", "chat"]).unwrap(),
        Some(root.clone())
    );

    // explicit beats sticky
    make_profile(&root, "a");
    make_profile(&root, "b");
    fs::write(root.join("active_profile"), "b").unwrap();
    assert_eq!(
        home_for(&r, &["-p", "a", "chat"]).unwrap(),
        Some(root.join("profiles/a"))
    );

    // missing explicit profile errors with upstream's message
    let (code, err) = home_for(&r, &["-p", "ghost", "chat"]).unwrap_err();
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "Error: Profile 'ghost' does not exist. Create it with: hermes profile create ghost"
    );

    // invalid explicit profile before the subcommand exits 2
    let (code, err) = home_for(&r, &["-p", "../etc", "chat"]).unwrap_err();
    assert_eq!(code, 2);
    assert!(
        err.starts_with("Error: '../etc' is not a valid profile name."),
        "{err}"
    );
    assert!(
        err.ends_with("Run `hermes profile list` to see your profiles."),
        "{err}"
    );

    // sticky active_profile with BOM
    make_profile(&root, "dev");
    fs::write(root.join("active_profile"), b"\xEF\xBB\xBFdev\n").unwrap();
    assert_eq!(
        home_for(&r, &["chat"]).unwrap(),
        Some(root.join("profiles/dev"))
    );

    // sticky default is ignored
    fs::write(root.join("active_profile"), "default\n").unwrap();
    assert_eq!(home_for(&r, &["chat"]).unwrap(), None);

    // sticky missing errors (upstream text, not Go's)
    fs::write(root.join("active_profile"), "gone").unwrap();
    let (code, err) = home_for(&r, &["chat"]).unwrap_err();
    assert_eq!(code, 1);
    assert_eq!(
        err,
        "Error: Saved profile 'gone' no longer exists. Switch back with: hermes profile use default"
    );
}

#[test]
fn test_resolve_hermes_home_env() {
    let user = tempfile::tempdir().unwrap();
    let base = tempfile::tempdir().unwrap();
    let base = base.path();
    // HERMES_HOME at a profile dir wins over sticky
    let pdir = make_profile(base, "a");
    fs::write(base.join("active_profile"), "b").unwrap();
    let r = resolver(
        false,
        &[("HERMES_HOME", pdir.to_str().unwrap())],
        user.path(),
    );
    assert_eq!(home_for(&r, &["chat"]).unwrap(), None);
    assert_eq!(r.hermes_home(), pdir);
    assert_eq!(r.default_root(), base);

    // HERMES_HOME at a root still honours sticky
    let bdir = make_profile(base, "b");
    let r = resolver(
        false,
        &[("HERMES_HOME", base.to_str().unwrap())],
        user.path(),
    );
    assert_eq!(home_for(&r, &["chat"]).unwrap(), Some(bdir));

    // vars and tilde expand
    let r = resolver(
        false,
        &[("HERMES_HOME", "~/${SUB}"), ("SUB", "custom")],
        user.path(),
    );
    assert_eq!(r.hermes_home(), user.path().join("custom"));
    assert_eq!(r.default_root(), user.path().join("custom"));

    // %VAR% expands only on Windows
    let env = [("HERMES_HOME", "%X%"), ("X", "y"), ("LOCALAPPDATA", "L")];
    assert_eq!(
        resolver(false, &env, user.path()).hermes_home(),
        PathBuf::from("%X%")
    );
    assert_eq!(
        resolver(true, &env, user.path()).hermes_home(),
        PathBuf::from("y")
    );
}

// ---- test_apply_profile_override.py ----------------------------------------------------------

#[test]
fn missing_sticky_profile_allows_recovery_commands() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("active_profile"), "ray").unwrap();
    for exported in [false, true] {
        let env: Vec<(&str, &str)> = if exported {
            vec![("HERMES_HOME", root.to_str().unwrap())]
        } else {
            vec![]
        };
        let r = resolver(false, &env, user.path());
        for a in [
            &["profile", "list"][..],
            &["profile", "use", "default"],
            &["uninstall"],
            &["uninstall", "--dry-run"],
            &["uninstall", "--help"],
        ] {
            let out = r.apply_profile_override(&argv(a)).unwrap();
            assert_eq!(out.hermes_home.as_deref(), Some(root.as_path()), "{a:?}");
            assert!(
                out.warning.unwrap().contains(
                    "saved profile 'ray' no longer exists; running this recovery command"
                )
            );
        }
    }
}

#[test]
fn missing_profile_still_blocks_other_or_explicit_commands() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("active_profile"), "ray").unwrap();
    let r = resolver(
        false,
        &[("HERMES_HOME", root.to_str().unwrap())],
        user.path(),
    );
    for (a, hint) in [
        (&["chat"][..], true),
        (&["uninstall", "--data"], true),
        (&["uninstall", "--dat", "--yes"], true),
        (&["uninstall", "--full", "--yes"], true),
        (&["uninstall", "--fu"], true),
        (&["-p", "ray", "uninstall"], false),
    ] {
        let (code, err) = home_for(&r, a).unwrap_err();
        assert_eq!(code, 1);
        assert_eq!(
            err.contains("hermes profile use default"),
            hint,
            "{a:?}: {err}"
        );
    }
}

#[test]
fn profile_home_spelled_with_dotdot_is_trusted_as_is() {
    let user = tempfile::tempdir().unwrap();
    for root in [user.path().join(".hermes"), user.path().join("deployment")] {
        for n in ["x", "w", "coder"] {
            make_profile(&root, n);
        }
        fs::write(root.join("config.yaml"), "{}\n").unwrap();
        fs::write(root.join("active_profile"), "coder").unwrap();
        let spelled = format!("{}/profiles/x/../w", root.display());
        let r = resolver(false, &[("HERMES_HOME", &spelled)], user.path());
        assert_eq!(home_for(&r, &["config", "path"]).unwrap(), None);
        assert_eq!(
            home::profile_layout_name(Path::new(&spelled)).as_deref(),
            Some("w")
        );
    }
}

#[test]
fn supervisor_markers_skip_the_sticky_profile() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    let coder = make_profile(&root, "coder");
    fs::write(root.join("active_profile"), "coder").unwrap();
    let cases: &[(Env, &[&str], bool)] = &[
        (&[], &["gateway", "run"], true),
        (
            &[("HERMES_SUPERVISED_CHILD", "1")],
            &["gateway", "run"],
            false,
        ),
        (
            &[("HERMES_S6_SUPERVISED_CHILD", "1")],
            &["gateway", "run"],
            false,
        ),
        (&[("INVOCATION_ID", "abc")], &["gateway", "run"], false),
        (&[("INVOCATION_ID", "abc")], &["chat"], true),
        (
            &[("HERMES_GATEWAY_EXTERNAL_SUPERVISOR", "yes")],
            &["gateway", "run"],
            false,
        ),
        (&[("HERMES_GATEWAY_PROFILE_PIN", "1")], &["chat"], false),
    ];
    for (env, a, follows) in cases {
        let r = resolver(false, env, user.path());
        let got = home_for(&r, a).unwrap();
        assert_eq!(
            got.as_deref() == Some(coder.as_path()),
            *follows,
            "{env:?} {a:?}"
        );
    }
    // an explicit flag still wins under a supervisor
    let r = resolver(false, &[("HERMES_SUPERVISED_CHILD", "1")], user.path());
    assert_eq!(
        home_for(&r, &["-p", "coder", "gateway", "run"]).unwrap(),
        Some(coder)
    );
}

#[test]
fn scan_profile_flag_rules() {
    let s = |a: &[&str]| home::scan_profile_flag(&argv(a));
    assert_eq!(
        s(&["chat", "-p", "Work"]).unwrap(),
        Some(("work".into(), 2, 1))
    );
    assert_eq!(
        s(&["--profile=Coder", "chat"]).unwrap(),
        Some(("coder".into(), 1, 0))
    );
    assert_eq!(s(&["chat", "--", "-p", "x"]).unwrap(), None);
    assert_eq!(
        s(&["mcp", "add", "srv", "--args", "--profile", "x"]).unwrap(),
        None
    );
    // value of a top-level flag is not a subcommand: `-m x -p 'Bad Name'` still exits 2
    assert_eq!(s(&["-m", "x", "-p", "Bad Name"]).unwrap_err().code, 2);
    // after a subcommand a bad value is skipped silently; option-like values always are
    assert_eq!(s(&["kanban", "-p", "8080:x"]).unwrap(), None);
    assert_eq!(s(&["chat", "-p", "Bad Name"]).unwrap(), None);
    assert_eq!(s(&["-p", "no:xdist"]).unwrap(), None);
    // consumed tokens are stripped from argv
    let user = tempfile::tempdir().unwrap();
    make_profile(&user.path().join(".hermes"), "work");
    let out = resolver(false, &[], user.path())
        .apply_profile_override(&argv(&["chat", "-p", "work", "-q", "x"]))
        .unwrap();
    assert_eq!(out.argv, argv(&["chat", "-q", "x"]));
    assert_eq!(out.explicit_profile.as_deref(), Some("work"));
}

// ---- test_data_dir_suffix.py ---------------------------------------------------------------

#[test]
fn data_dir_suffix_is_literal_and_feeds_the_root() {
    let user = tempfile::tempdir().unwrap();
    let r = resolver(false, &[("HERMES_DATA_DIR_SUFFIX", "_beta")], user.path());
    assert_eq!(r.hermes_home(), user.path().join(".hermes_beta"));
    assert_eq!(r.default_root(), user.path().join(".hermes_beta"));
    let p = make_profile(&user.path().join(".hermes_beta"), "w");
    assert_eq!(home_for(&r, &["-p", "w", "chat"]).unwrap(), Some(p));
}

// ---- tombstones / liveness (test_deleted_profile_tombstone.py) ---------------------------------

#[test]
fn liveness_requires_identity_and_no_tombstone() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("profiles").join("p");
    fs::create_dir_all(&dir).unwrap();
    assert!(
        !home::named_profile_is_live(&dir),
        "a bare dir is a ghost shell"
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.path().join("missing"), dir.join("auth.json")).unwrap();
        assert!(
            home::named_profile_is_live(&dir),
            "a dangling identity link still counts"
        );
        fs::remove_file(dir.join("auth.json")).unwrap();
    }
    fs::write(dir.join("SOUL.md"), "x").unwrap();
    assert!(home::named_profile_is_live(&dir));
    home::mark_named_profile_deleted(&dir, true).unwrap();
    assert_eq!(
        fs::read(root.path().join("profiles/.deleted/p")).unwrap(),
        b"incomplete\n"
    );
    assert!(!home::named_profile_is_live(&dir));
    assert!(home::named_profile_delete_incomplete(&dir));
    let msg = home::delete_incomplete_message("p", Some(&dir)).unwrap();
    assert_eq!(
        msg,
        format!(
            "Deletion of profile 'p' did not finish: {} still holds its files. Keep it with `hermes profile rename p <new-name>`, or finish deleting it with `hermes profile delete p`.",
            dir.display()
        )
    );
    // finished delete with no identity left: not incomplete any more
    fs::remove_file(dir.join("SOUL.md")).unwrap();
    home::mark_named_profile_deleted(&dir, false).unwrap();
    assert!(!home::named_profile_delete_incomplete(&dir));
    home::clear_named_profile_deleted(&dir).unwrap();
    assert!(!home::named_profile_is_deleted(&dir));
}

#[test]
fn resolve_reports_an_unfinished_delete() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    let dir = make_profile(&root, "old");
    home::mark_named_profile_deleted(&dir, true).unwrap();
    let r = resolver(false, &[], user.path());
    let err = r.resolve_profile_env("old").unwrap_err();
    assert!(
        matches!(&err, HomeError::NotFound(m) if m.starts_with("Deletion of profile 'old' did not finish")),
        "{err}"
    );
    assert!(!r.list_profile_names().contains(&"old".to_owned()));
    assert_eq!(r.named_profile_dirs(true), vec![dir]);
}

#[test]
fn list_profile_names_skips_ghosts_dotdirs_and_bad_names() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    make_profile(&root, "b");
    make_profile(&root, "a");
    fs::create_dir_all(root.join("profiles/ghost")).unwrap();
    fs::create_dir_all(root.join("profiles/.hidden")).unwrap();
    make_profile(&root, "Bad");
    make_profile(&root, "default");
    assert_eq!(
        resolver(false, &[], user.path()).list_profile_names(),
        ["default", "a", "b"]
    );
}

// ---- retired profile home guard (test_retired_profile_home_guard.py) -------------------------

#[test]
fn mkdir_never_materializes_a_deleted_or_missing_named_home() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    fs::create_dir_all(&root).unwrap();
    let gone = root.join("profiles").join("gone");
    // missing named home: refused, and nothing is created
    let err = home::mkdir_under_hermes_home(&gone.join("logs"), &root).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Named profile home does not exist: {}. Create the profile explicitly before using it.",
            gone.display()
        )
    );
    assert!(!gone.exists());
    // tombstoned home that still exists is refused too
    let live = make_profile(&root, "live");
    home::mark_named_profile_deleted(&live, false).unwrap();
    assert!(home::mkdir_under_hermes_home(&live.join("cron"), &root).is_err());
    home::clear_named_profile_deleted(&live).unwrap();
    // a live home gets descendants
    home::mkdir_under_hermes_home(&live.join("a/b"), &root).unwrap();
    assert!(live.join("a/b").is_dir());
    // default/custom homes are created with parents
    let custom = user.path().join("custom/home/logs");
    home::mkdir_under_hermes_home(&custom, &root).unwrap();
    assert!(custom.is_dir());
}

// ---- ensure_hermes_home + SOUL (test_home_init_soul_symlink.py, memo, diagnostics) -----------

#[test]
fn ensure_hermes_home_creates_skeleton_and_seeds_soul() {
    let tmp = tempfile::tempdir().unwrap();
    let home_dir = tmp.path().join("h");
    home::ensure_hermes_home(&home_dir).unwrap();
    for sub in hermes_core::constants::HOME_SUBDIRS {
        assert!(home_dir.join(sub).is_dir(), "{sub}");
    }
    assert_eq!(
        fs::read_to_string(home_dir.join("SOUL.md")).unwrap(),
        DEFAULT_SOUL_MD
    );
    #[cfg(unix)]
    {
        assert_eq!(
            hermes_core::fsutil::file_mode(&home_dir.join("SOUL.md")),
            Some(0o600)
        );
        assert_eq!(
            hermes_core::fsutil::file_mode(&home_dir.join("cron")),
            Some(0o700)
        );
    }
    // a customized SOUL.md is never touched; a legacy template is upgraded
    fs::write(home_dir.join("SOUL.md"), "my persona").unwrap();
    home::ensure_default_soul_md(&home_dir).unwrap();
    assert_eq!(
        fs::read_to_string(home_dir.join("SOUL.md")).unwrap(),
        "my persona"
    );
    fs::write(
        home_dir.join("SOUL.md"),
        DEFAULT_SOUL_MD.replace('\u{2014}', "--"),
    )
    .unwrap();
    home::ensure_default_soul_md(&home_dir).unwrap();
    assert_eq!(
        fs::read_to_string(home_dir.join("SOUL.md")).unwrap(),
        DEFAULT_SOUL_MD
    );
}

#[cfg(unix)]
#[test]
fn soul_seed_replaces_a_dangling_or_cyclic_link_instead_of_writing_through_it() {
    let tmp = tempfile::tempdir().unwrap();
    let h = tmp.path();
    std::os::unix::fs::symlink(h.join("missing-dir/SOUL.md"), h.join("SOUL.md")).unwrap();
    home::ensure_default_soul_md(h).unwrap();
    let meta = fs::symlink_metadata(h.join("SOUL.md")).unwrap();
    assert!(!meta.file_type().is_symlink());
    assert_eq!(
        fs::read_to_string(h.join("SOUL.md")).unwrap(),
        DEFAULT_SOUL_MD
    );
    assert!(!h.join("missing-dir").exists());
    fs::remove_file(h.join("SOUL.md")).unwrap();
    std::os::unix::fs::symlink("SOUL.md", h.join("SOUL.md")).unwrap();
    home::ensure_default_soul_md(h).unwrap();
    assert_eq!(
        fs::read_to_string(h.join("SOUL.md")).unwrap(),
        DEFAULT_SOUL_MD
    );
}

#[cfg(unix)]
#[test]
fn ensure_hermes_home_reports_an_unavailable_directory_link() {
    let tmp = tempfile::tempdir().unwrap();
    let h = tmp.path().join("h");
    fs::create_dir_all(&h).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("unmounted"), h.join("sessions")).unwrap();
    let err = home::ensure_hermes_home(&h).unwrap_err().to_string();
    assert!(
        err.starts_with(&format!(
            "Cannot initialize Hermes directory {}: Directory link is unavailable:",
            h.join("sessions").display()
        )),
        "{err}"
    );
    assert!(err.contains("Directory links: "), "{err}");
    assert!(
        err.ends_with("Hermes has not replaced the link or created its missing target."),
        "{err}"
    );
    assert!(!tmp.path().join("unmounted").exists());
}

#[test]
fn ensure_hermes_home_refuses_a_missing_named_profile() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join(".hermes");
    fs::create_dir_all(&root).unwrap();
    let missing = root.join("profiles/ghost");
    assert!(matches!(
        home::ensure_hermes_home(&missing),
        Err(HomeError::NotFound(_))
    ));
    assert!(!missing.exists());
}

// ---- misc ------------------------------------------------------------------------------------

#[test]
fn active_profile_round_trip_is_atomic_and_default_removes_it() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    make_profile(&root, "coder");
    let r = resolver(false, &[], user.path());
    r.set_active_profile("Coder").unwrap();
    assert_eq!(
        fs::read_to_string(root.join("active_profile")).unwrap(),
        "coder\n"
    );
    assert_eq!(r.active_profile(), "coder");
    assert!(matches!(
        r.set_active_profile("nope"),
        Err(HomeError::NotFound(_))
    ));
    assert!(
        matches!(r.set_active_profile("hermes"), Err(HomeError::Invalid(m)) if m.contains("is reserved"))
    );
    r.set_active_profile("default").unwrap();
    assert!(!root.join("active_profile").exists());
    assert_eq!(r.active_profile(), "default");
}

#[test]
fn active_profile_name_is_default_named_or_custom() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    let p = make_profile(&root, "work");
    assert_eq!(
        resolver(false, &[], user.path()).active_profile_name(),
        "default"
    );
    assert_eq!(
        resolver(false, &[("HERMES_HOME", p.to_str().unwrap())], user.path()).active_profile_name(),
        "work"
    );
    let custom = user.path().join("elsewhere");
    fs::create_dir_all(&custom).unwrap();
    assert_eq!(
        resolver(
            false,
            &[("HERMES_HOME", custom.to_str().unwrap())],
            user.path()
        )
        .active_profile_name(),
        "default"
    );
}

#[test]
fn fallback_warning_names_the_sticky_profile() {
    let user = tempfile::tempdir().unwrap();
    let root = user.path().join(".hermes");
    fs::create_dir_all(&root).unwrap();
    let r = resolver(false, &[], user.path());
    assert_eq!(r.fallback_warning(), None);
    fs::write(root.join("active_profile"), "coder\n").unwrap();
    let w = r.fallback_warning().unwrap();
    assert!(w.starts_with(&format!(
        "[HERMES_HOME fallback] HERMES_HOME is unset but active profile is 'coder'. Falling back to {}, which is the DEFAULT profile — not 'coder'.",
        root.display()
    )));
}

#[test]
fn root_for_environment_uses_only_the_given_environment() {
    let env = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    };
    let f = |e: &HashMap<String, String>| Resolver::root_for_environment(false, e);
    assert_eq!(
        f(&env(&[("HOME", "/u")])),
        Some(PathBuf::from("/u/.hermes"))
    );
    assert_eq!(
        f(&env(&[
            ("HOME", "/u"),
            ("HERMES_HOME", "/srv/h/profiles/a")
        ])),
        Some(PathBuf::from("/srv/h"))
    );
    assert_eq!(
        f(&env(&[("HOME", "/u"), ("HERMES_HOME", "~/x")])),
        Some(PathBuf::from("/u/x"))
    );
    assert_eq!(
        f(&env(&[
            ("HOME", "/u"),
            ("HERMES_HOME", "${BASE}/h"),
            ("base", "/b")
        ])),
        Some(PathBuf::from("/b/h"))
    );
    assert_eq!(
        f(&env(&[("HOME", "/u"), ("HERMES_HOME", "$MISSING/h")])),
        None
    );
    assert_eq!(
        f(&env(&[("HOME", "/u"), ("HERMES_HOME", "relative")])),
        None
    );
    assert_eq!(f(&env(&[])), None);
}

#[test]
fn display_hermes_home_uses_tilde_inside_home() {
    let u = Path::new("/home/me");
    assert_eq!(
        home::display_hermes_home(&u.join(".hermes/profiles/coder"), u),
        "~/.hermes/profiles/coder"
    );
    assert_eq!(
        home::display_hermes_home(Path::new("/opt/data"), u),
        "/opt/data"
    );
}
