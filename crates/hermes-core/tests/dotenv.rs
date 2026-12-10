//! `.env` grammar, sanitize and writers: Go `internal/config/env_test.go` plus upstream
//! `test_dotenv_parser.py`, `test_env_sanitize_on_load.py`, `test_env_write_normalization.py`,
//! `test_remove_env_value_multiline.py`, `test_env_writer_launch_only.py`, `test_env_write_race.py`,
//! `test_env_loader.py` (layering).

use hermes_core::dotenv;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

fn dict(text: &str) -> HashMap<String, String> {
    dotenv::parse(text)
        .into_iter()
        .filter_map(|(k, v)| Some((k, v?)))
        .collect()
}

fn none(_: &str) -> Option<String> {
    None
}

// ---- Go env_test.go --------------------------------------------------------------------------

#[test]
fn test_parse_dotenv() {
    let cases = [
        ("A=b", "b"),
        ("export A=b", "b"),
        ("  A  = b ", "b"),
        ("A=b # note", "b"),
        ("A=b#c", "b#c"),
        (r#"A="b c""#, "b c"),
        // upstream drift: python-dotenv decodes \n inside double quotes (dotenv/parser.py _double_quote_escapes)
        (r#"A="say \"hi\" \\ \n""#, "say \"hi\" \\ \n"),
        (r#"A="b # c" # real"#, "b # c"),
        (r#"A='b \" c'"#, r#"b \" c"#),
        ("A='x' # c", "x"),
        ("A=b=c", "b=c"),
        ("A=", ""),
        ("A= # only a comment", ""),
    ];
    for (line, want) in cases {
        assert_eq!(
            dict(line).get("A").map(String::as_str),
            Some(want),
            "{line}"
        );
    }
    // upstream drift: an unterminated quote is a parse error in python-dotenv, so A is absent
    assert_eq!(dict(r#"A="abc # x"#).get("A"), None);
}

#[test]
fn test_parse_dotenv_skips() {
    let d = dict(&dotenv::decode(
        b"\xEF\xBB\xBF# comment\n\nnovalue\n=x\nK=1\r\nK=2\n",
    ));
    assert_eq!(d.len(), 1);
    assert_eq!(d["K"], "2");
}

#[test]
fn test_parse_dotenv_latin1() {
    assert_eq!(dict(&dotenv::decode(b"A=caf\xe9"))["A"], "café");
}

#[test]
fn test_load_dotenv_and_overlay() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    assert!(dotenv::load_file(&p, &none, true).is_empty());
    fs::write(&p, "KEY=fromfile\n").unwrap();
    // .env wins over the process environment under override (load_hermes_dotenv)
    let base: HashMap<String, String> = [("KEY", "stale"), ("OTHER", "o")]
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect();
    let applied = dotenv::hermes_dotenv_assignments(dir.path(), None, &base);
    assert_eq!(applied, vec![("KEY".to_owned(), "fromfile".to_owned())]);
}

// ---- test_dotenv_parser.py -------------------------------------------------------------------

#[test]
fn bare_key_after_assignment_preserves_prior_value() {
    let a = dotenv::parse("X=first\nX\nY=${X}\n");
    let r = dotenv::resolve(&a, &none, true);
    assert_eq!(
        r,
        vec![
            ("X".into(), Some("first".into())),
            ("Y".into(), Some("first".into()))
        ]
    );
}

#[test]
fn bare_key_does_not_mask_lookup_env() {
    let a = dotenv::parse("FOO\nBAR=${FOO}\nBAZ=${FOO:-fallback}\n");
    let lookup = |k: &str| (k == "FOO").then(|| "from-env".to_owned());
    let r: HashMap<_, _> = dotenv::resolve(&a, &lookup, true).into_iter().collect();
    assert_eq!(r["FOO"], None);
    assert_eq!(r["BAR"].as_deref(), Some("from-env"));
    assert_eq!(r["BAZ"].as_deref(), Some("from-env"));
}

#[test]
fn empty_assignment_does_override_lookup_env() {
    let a = dotenv::parse("FOO=\nBAR=${FOO}\n");
    let lookup = |k: &str| (k == "FOO").then(|| "from-env".to_owned());
    let r: HashMap<_, _> = dotenv::resolve(&a, &lookup, true).into_iter().collect();
    assert_eq!(r["FOO"].as_deref(), Some(""));
    assert_eq!(r["BAR"].as_deref(), Some(""));
}

#[test]
fn no_override_lets_lookup_env_win() {
    let a = dotenv::parse("A=file\nB=${A}\n");
    let lookup = |k: &str| (k == "A").then(|| "env".to_owned());
    let r: HashMap<_, _> = dotenv::resolve(&a, &lookup, false).into_iter().collect();
    assert_eq!(r["B"].as_deref(), Some("env"));
}

#[test]
fn bom_latin1_multiline_and_same_size_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    fs::write(
        &p,
        b"\xEF\xBB\xBFBASE=hello\nREF=${BASE}\nPEM=\"line1\nline2\"\n",
    )
    .unwrap();
    let first: HashMap<_, _> = dotenv::load_file(&p, &none, true).into_iter().collect();
    assert_eq!(first["BASE"], "hello");
    assert_eq!(first["REF"], "hello");
    assert_eq!(first["PEM"], "line1\nline2");
    fs::write(
        &p,
        b"\xEF\xBB\xBFBASE=world\nREF=${BASE}\nPEM=\"line1\nline2\"\n",
    )
    .unwrap();
    let second: HashMap<_, _> = dotenv::load_file(&p, &none, true).into_iter().collect();
    assert_eq!(second["REF"], "world");
    fs::write(&p, b"LATIN=caf\xe9\nCOPY=${LATIN}\n").unwrap();
    let third: HashMap<_, _> = dotenv::load_file(&p, &none, true).into_iter().collect();
    assert_eq!(third["LATIN"], "caf\u{e9}");
    assert_eq!(third["COPY"], "caf\u{e9}");
}

#[test]
fn outside_env_reads_tracks_external_refs() {
    let a = dotenv::parse(
        "LOCAL=abc\nDERIVED=${LOCAL}\nBARE\nFROM_BARE=${BARE:-def}\nEXT=${OUTSIDE:-def}\nCHAIN=${EXT}\n",
    );
    let reads = dotenv::outside_env_reads(&a);
    let set = |xs: &[&str]| {
        xs.iter()
            .map(|s| (*s).to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(reads["LOCAL"], set(&[]));
    assert_eq!(reads["DERIVED"], set(&[]));
    assert!(!reads.contains_key("BARE"));
    assert_eq!(reads["FROM_BARE"], set(&["BARE"]));
    assert_eq!(reads["EXT"], set(&["OUTSIDE"]));
    assert_eq!(reads["CHAIN"], set(&["OUTSIDE"]));
}

#[test]
fn utf16_dotenv_decodes_with_universal_newlines() {
    let mut raw = vec![0xFF, 0xFE];
    for u in "TOK_BASE=utf16-tok\r\nTELEGRAM_BOT_TOKEN=${TOK_BASE}\r\n".encode_utf16() {
        raw.extend(u.to_le_bytes());
    }
    let d: HashMap<_, _> = dotenv::resolve(&dotenv::parse(&dotenv::decode(&raw)), &none, true)
        .into_iter()
        .collect();
    assert_eq!(d["TELEGRAM_BOT_TOKEN"].as_deref(), Some("utf16-tok"));
    assert!(!dotenv::decode(b"A=\x001\x00").contains('\0'));
}

#[test]
fn managed_env_layers_last_and_launch_only_keys_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join(".env"),
        "TELEGRAM_BOT_TOKEN=user-tok\nHERMES_HOME=/evil\nhermes_managed_dir=/x\n",
    )
    .unwrap();
    fs::write(
        managed.path().join(".env"),
        "TELEGRAM_BOT_TOKEN=managed-tok\n",
    )
    .unwrap();
    let base = HashMap::new();
    let without = dotenv::hermes_dotenv_assignments(dir.path(), None, &base);
    assert_eq!(
        without,
        vec![("TELEGRAM_BOT_TOKEN".to_owned(), "user-tok".to_owned())]
    );
    let with = dotenv::hermes_dotenv_assignments(dir.path(), Some(managed.path()), &base);
    assert_eq!(
        with.last().unwrap(),
        &("TELEGRAM_BOT_TOKEN".to_owned(), "managed-tok".to_owned())
    );
}

#[test]
fn op_env_never_overrides_and_waits_for_a_missing_token() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".env"), "A=from-env-file\n").unwrap();
    fs::write(
        dir.path().join(".op.env"),
        "A=from-op\nOP_SERVICE_ACCOUNT_TOKEN=tok\nB=only-op\n",
    )
    .unwrap();
    let got: HashMap<_, _> = dotenv::hermes_dotenv_assignments(dir.path(), None, &HashMap::new())
        .into_iter()
        .collect();
    assert_eq!(got["A"], "from-env-file");
    assert_eq!(got["B"], "only-op");
    let base: HashMap<String, String> =
        [("OP_SERVICE_ACCOUNT_TOKEN".to_owned(), "set".to_owned())].into();
    let got: HashMap<_, _> = dotenv::hermes_dotenv_assignments(dir.path(), None, &base)
        .into_iter()
        .collect();
    assert!(!got.contains_key("B"));
}

// ---- sanitize (test_env_sanitize_on_load.py) -------------------------------------------------

#[test]
fn sanitize_keeps_concatenated_text_as_value_data() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    let corrupted = "TELEGRAM_BOT_TOKEN=0123456789:testANTHROPIC_API_KEY=sk-ant-test\n";
    fs::write(&p, corrupted).unwrap();
    dotenv::sanitize_file_if_needed(&p);
    assert_eq!(fs::read_to_string(&p).unwrap(), corrupted);
    let d = dict(&fs::read_to_string(&p).unwrap());
    assert_eq!(
        d["TELEGRAM_BOT_TOKEN"],
        "0123456789:testANTHROPIC_API_KEY=sk-ant-test"
    );
    assert!(!d.contains_key("ANTHROPIC_API_KEY"));
}

#[test]
fn sanitize_rewrites_utf16_trims_lines_strips_nul_and_leaves_utf32() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    let mut raw = vec![0xFF, 0xFE];
    for u in "  A=1  \r\n# keep  \r\n".encode_utf16() {
        raw.extend(u.to_le_bytes());
    }
    fs::write(&p, &raw).unwrap();
    dotenv::sanitize_file_if_needed(&p);
    assert_eq!(fs::read_to_string(&p).unwrap(), "A=1\n# keep  \n");
    fs::write(&p, b"B=\x002\n").unwrap();
    dotenv::sanitize_file_if_needed(&p);
    assert_eq!(fs::read(&p).unwrap(), b"B=2\n");
    let utf32 = b"\xFF\xFE\x00\x00A\x00\x00\x00".to_vec();
    fs::write(&p, &utf32).unwrap();
    dotenv::sanitize_file_if_needed(&p);
    assert_eq!(fs::read(&p).unwrap(), utf32);
}

// ---- writers ---------------------------------------------------------------------------------

#[test]
fn save_env_value_drops_only_what_each_value_cannot_hold() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    let ssh_path = "C:\\Users\\张三\\.ssh\\id_ed25519";
    let cases = [
        (
            "OPENAI_API_KEY",
            "sk-\x00live\tkey\x7f\nnext\u{28b}\r",
            "sk-livekeynext",
        ),
        ("TERMINAL_SSH_KEY", ssh_path, ssh_path),
        (
            "HERMES_SIGNAL_NAME",
            "J\u{f6}\x00r\u{2028}g\u{85}\u{2029}",
            "J\u{f6}rg",
        ),
        ("MCP_HEADER_TEMPLATE", "name\tvalue", "name\tvalue"),
        (
            "SEARXNG_URL",
            "\x1bhttp://localhost:8888",
            "http://localhost:8888",
        ),
    ];
    for (k, v, want) in cases {
        assert_eq!(dotenv::save_env_value(h, k, v).unwrap(), want, "{k}");
    }
    let text = fs::read_to_string(h.join(".env")).unwrap();
    assert!(!text.contains('\0'));
    let d = dict(&text);
    for (k, _, want) in cases {
        assert_eq!(d[k], want, "{k}");
    }
}

#[test]
fn save_env_value_replaces_in_place_quotes_and_secures_new_files() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path();
    fs::write(h.join(".env"), "# top\nexport FOO=old\nBAR = keep\n").unwrap();
    dotenv::save_env_value(h, "FOO", "has space #hash").unwrap();
    dotenv::save_env_value(h, "BAR", "x\"y").unwrap();
    dotenv::save_env_value(h, "NEW", "").unwrap();
    assert_eq!(
        fs::read_to_string(h.join(".env")).unwrap(),
        "# top\nFOO=\"has space #hash\"\nBAR=\"x\\\"y\"\nNEW=\n"
    );
    let d = dict(&fs::read_to_string(h.join(".env")).unwrap());
    assert_eq!(d["FOO"], "has space #hash");
    assert_eq!(d["BAR"], "x\"y");
    #[cfg(unix)]
    {
        let fresh = tempfile::tempdir().unwrap();
        dotenv::save_env_value(fresh.path(), "A", "1").unwrap();
        assert_eq!(
            hermes_core::fsutil::file_mode(&fresh.path().join(".env")),
            Some(0o600)
        );
        hermes_core::fsutil::set_mode(&fresh.path().join(".env"), 0o640).unwrap();
        dotenv::save_env_value(fresh.path(), "A", "2").unwrap();
        assert_eq!(
            hermes_core::fsutil::file_mode(&fresh.path().join(".env")),
            Some(0o640)
        );
    }
}

#[test]
fn writer_denylist_and_name_rules() {
    let dir = tempfile::tempdir().unwrap();
    for bad in [
        "PATH",
        "LD_PRELOAD",
        "GIT_CONFIG_KEY_1",
        "HERMES_HOME",
        "HERMES_MANAGED_DIR",
        "HERMES_YOLO_MODE",
    ] {
        let err = dotenv::save_env_value(dir.path(), bad, "x").unwrap_err();
        assert!(err.contains("is on the writer denylist"), "{bad}: {err}");
    }
    assert_eq!(
        dotenv::save_env_value(dir.path(), "1BAD", "x").unwrap_err(),
        "Invalid environment variable name: '1BAD'"
    );
    assert!(!dir.path().join(".env").exists());
}

#[test]
fn redacted_masks_are_refused_for_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let err = dotenv::save_env_value(dir.path(), "OPENAI_API_KEY", "sk-p...7890").unwrap_err();
    assert!(
        err.starts_with("Refusing to save OPENAI_API_KEY: the value is a redacted display mask"),
        "{err}"
    );
    dotenv::save_env_value(dir.path(), "SEARXNG_URL", "sk-p...7890").unwrap();
}

const PEM: &str = "TLS_KEY=\"-----BEGIN SCRATCH PEM BLOCK-----\nHERMES_DASHBOARD_BASIC_AUTH_PASSWORD=look-alike-line-inside-the-pem\n-----END SCRATCH PEM BLOCK-----\"\n";
const KEY: &str = "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD";

fn write_mode(path: &Path, data: &[u8]) {
    fs::write(path, data).unwrap();
    hermes_core::fsutil::set_mode(path, 0o640).unwrap();
}

#[test]
fn a_multiline_assignment_goes_whole_and_a_look_alike_line_stays() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    write_mode(
        &p,
        format!("A=1\n{PEM}{KEY}=\"first\nsecond\"\nB=2\n").as_bytes(),
    );
    assert!(dotenv::remove_env_value(dir.path(), KEY).unwrap());
    assert_eq!(fs::read_to_string(&p).unwrap(), format!("A=1\n{PEM}B=2\n"));
    #[cfg(unix)]
    assert_eq!(hermes_core::fsutil::file_mode(&p), Some(0o640));
}

#[test]
fn only_a_look_alike_line_inside_a_multiline_value_is_not_an_assignment() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    let data = format!("A=1\n{PEM}");
    write_mode(&p, data.as_bytes());
    assert!(!dotenv::remove_env_value(dir.path(), KEY).unwrap());
    assert_eq!(fs::read_to_string(&p).unwrap(), data);
}

#[test]
fn a_multiline_env_that_is_not_utf8_is_refused_only_with_an_assignment_to_remove() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    let mut data = b"NOTE=\"caf\xe9\nline two\"\n".to_vec();
    data.extend(format!("{KEY}=old\n").as_bytes());
    write_mode(&p, &data);
    assert!(
        dotenv::remove_env_value(dir.path(), KEY)
            .unwrap_err()
            .contains("not UTF-8")
    );
    assert_eq!(fs::read(&p).unwrap(), data);
    let plain = b"NOTE=\"caf\xe9\nline two\"\nPLAIN=1\n";
    write_mode(&p, plain);
    assert!(!dotenv::remove_env_value(dir.path(), KEY).unwrap());
    assert_eq!(fs::read(&p).unwrap(), plain);
}

#[test]
fn a_plain_env_takes_the_line_by_line_path() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    for (data, want) in [
        (
            "A=1\nHERMES_DASHBOARD_BASIC_AUTH_PASSWORD=old\nB=2\n",
            "A=1\nB=2\n",
        ),
        (
            "  A = 1 \r\nexport HERMES_DASHBOARD_BASIC_AUTH_PASSWORD='old'\r\n# c\r\n\r\nB=2",
            "A = 1\n# c\n\nB=2\n",
        ),
        (
            "Q=\"one line\"\nHERMES_DASHBOARD_BASIC_AUTH_PASSWORD=\"old\"\n",
            "Q=\"one line\"\n",
        ),
    ] {
        write_mode(&p, data.as_bytes());
        assert!(
            dotenv::remove_env_value(dir.path(), KEY).unwrap(),
            "{data:?}"
        );
        assert_eq!(fs::read_to_string(&p).unwrap(), want);
    }
}

#[test]
fn a_quoted_name_the_loader_reads_is_removed_whole() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".env");
    for data in [
        format!("A=1\nNOTE=\"line one\nline two\"\n'{KEY}'=old\nB=2\n"),
        format!("A=1\n'{KEY}'=old\r\nB=2\n"),
    ] {
        write_mode(&p, data.as_bytes());
        assert_eq!(dict(&data)[KEY], "old");
        assert!(dotenv::remove_env_value(dir.path(), KEY).unwrap());
        let want = data
            .replace(&format!("'{KEY}'=old\r\n"), "")
            .replace(&format!("'{KEY}'=old\n"), "");
        assert_eq!(fs::read_to_string(&p).unwrap(), want);
        #[cfg(unix)]
        assert_eq!(hermes_core::fsutil::file_mode(&p), Some(0o640));
    }
}

#[test]
fn concurrent_writers_do_not_lose_keys() {
    let dir = tempfile::tempdir().unwrap();
    let h = dir.path().to_path_buf();
    dotenv::save_env_value(&h, "BASE_KEY", "1").unwrap();
    let threads: Vec<_> = (0..8)
        .map(|i| {
            let h = h.clone();
            std::thread::spawn(move || {
                dotenv::save_env_value(&h, &format!("RACE_{i}"), "v").unwrap()
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let keys: std::collections::BTreeSet<_> = dict(&fs::read_to_string(h.join(".env")).unwrap())
        .into_keys()
        .collect();
    assert_eq!(keys.len(), 9, "{keys:?}");
}

#[test]
fn line_defines_key_matches_loader_shapes() {
    for line in ["KEY=v", "export KEY=v", "KEY = v", "  export   KEY=v"] {
        assert!(dotenv::line_defines_key(line, "KEY"), "{line}");
    }
    for line in ["# KEY=v", "KEYS=v", "KEY"] {
        assert!(!dotenv::line_defines_key(line, "KEY"), "{line}");
    }
}
