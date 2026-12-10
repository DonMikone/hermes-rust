//! Round-trip corpus (`cli-config.yaml.example` + the upstream comment-preservation config) and the
//! translated `test_config_yaml_comment_preservation.py`: every write keeps comments, key order and
//! quoting; setting one scalar changes exactly one line.

use hermes_core::config::{self, ReadState};
use hermes_core::yaml11;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

const CORPUS: &[(&str, &str)] = &[
    (
        "cli-config.yaml.example",
        include_str!("fixtures/config_corpus/cli-config.yaml.example"),
    ),
    (
        "comment_preservation.yaml",
        include_str!("fixtures/config_corpus/comment_preservation.yaml"),
    ),
];

/// Scalar leaves reachable through mappings only, as escaped dotted keys.
fn scalar_leaves(v: &Value, prefix: &str, out: &mut Vec<(String, Value)>) {
    if let Value::Object(m) = v {
        for (k, c) in m {
            let key = if prefix.is_empty() {
                k.replace('.', r"\.")
            } else {
                format!("{prefix}.{}", k.replace('.', r"\."))
            };
            match c {
                Value::Object(_) => scalar_leaves(c, &key, out),
                Value::Array(_) => {}
                scalar => out.push((key, scalar.clone())),
            }
        }
    }
}

fn changed(v: &Value) -> Value {
    match v {
        Value::Bool(b) => json!(!b),
        Value::Number(n) if n.is_i64() => json!(n.as_i64().unwrap() + 1),
        Value::Number(n) => json!(n.as_f64().unwrap() + 0.5),
        Value::String(s) => json!(format!("{s}x")),
        _ => json!("set"),
    }
}

fn differing_lines(a: &str, b: &str) -> Vec<(String, String)> {
    let (la, lb): (Vec<_>, Vec<_>) = (a.lines().collect(), b.lines().collect());
    assert_eq!(la.len(), lb.len(), "line count changed");
    la.iter()
        .zip(&lb)
        .filter(|(x, y)| x != y)
        .map(|(x, y)| ((*x).to_owned(), (*y).to_owned()))
        .collect()
}

#[test]
fn setting_any_scalar_changes_exactly_one_line() {
    for (name, src) in CORPUS {
        let tree = yaml11::parse(src).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut leaves = Vec::new();
        scalar_leaves(&tree, "", &mut leaves);
        assert!(!leaves.is_empty(), "{name}");
        // every 7th leaf keeps the debug run short while covering all sections of the example
        for (key, old) in leaves.iter().step_by(7) {
            let h = tempfile::tempdir().unwrap();
            fs::write(h.path().join("config.yaml"), src).unwrap();
            let new = changed(old);
            config::write_config_key(h.path(), key, Some(new.clone()))
                .unwrap_or_else(|e| panic!("{name} {key}: {e}"));
            let out = fs::read_to_string(h.path().join("config.yaml")).unwrap();
            let diff = differing_lines(src, &out);
            assert_eq!(diff.len(), 1, "{name} {key}: {diff:?}");
            let mut want = tree.clone();
            config::set_nested(&mut want, key, new).unwrap();
            assert_eq!(yaml11::parse(&out).unwrap(), want, "{name} {key}");
        }
    }
}

/// Upstream `save_config(load_config())` on the example drops exactly the sections that hold only
/// defaults (`reasoning_overrides: {}`, the empty `gateway:` and `delegation:`); everything else,
/// comments included, stays byte-identical.
#[test]
fn load_then_save_without_changes_only_drops_default_only_sections() {
    let expected_removed: &[(&str, &[&str])] = &[
        (
            "cli-config.yaml.example",
            &["  reasoning_overrides: {}", "gateway:", "delegation:"],
        ),
        ("comment_preservation.yaml", &[]),
    ];
    for ((name, src), (_, removed)) in CORPUS.iter().zip(expected_removed) {
        let h = tempfile::tempdir().unwrap();
        fs::write(h.path().join("config.yaml"), src).unwrap();
        let loaded = config::load(h.path()).unwrap();
        assert_eq!(loaded.state, ReadState::User, "{name}");
        config::save(h.path(), &loaded.config.tree, &loaded.state).unwrap();
        let out = fs::read_to_string(h.path().join("config.yaml")).unwrap();
        let want: String = src
            .split_inclusive('\n')
            .filter(|l| !removed.contains(&l.trim_end_matches('\n')))
            .collect();
        assert_eq!(out, want, "{name}");
    }
}

#[test]
fn set_via_cli_semantics_on_the_example_changes_one_line() {
    let src = CORPUS[0].1;
    let h = tempfile::tempdir().unwrap();
    fs::write(h.path().join("config.yaml"), src).unwrap();
    let out = config::set_value(
        h.path(),
        "model.default",
        "anthropic/claude-sonnet-5",
        false,
    );
    assert_eq!(out.code, 0, "{out:?}");
    let diff = differing_lines(
        src,
        &fs::read_to_string(h.path().join("config.yaml")).unwrap(),
    );
    assert_eq!(
        diff,
        [(
            "  default: \"anthropic/claude-opus-4.6\"".to_owned(),
            "  default: anthropic/claude-sonnet-5".to_owned()
        )]
    );
}

// ---- test_config_yaml_comment_preservation.py ----------------------------------------------

const COMMENTS: &[&str] = &[
    "# TOP COMMENT — rationale for this whole file must survive",
    "# pinned for eval reproducibility",
    "# rationale for the enabled list",
    "# kept for the demo account",
    "# quoted on purpose: PyYAML reads bare off as False",
    "# why this hook exists",
];
const KEY_ORDER: &[&str] = &["_config_version", "model", "plugins", "approvals", "hooks"];

fn seeded() -> tempfile::TempDir {
    let h = tempfile::tempdir().unwrap();
    fs::write(h.path().join(".env"), "").unwrap();
    fs::write(h.path().join("config.yaml"), CORPUS[1].1).unwrap();
    h
}

fn assert_preserved(home: &Path) -> Value {
    let text = fs::read_to_string(home.join("config.yaml")).unwrap();
    let missing: Vec<_> = COMMENTS.iter().filter(|c| !text.contains(*c)).collect();
    assert!(
        missing.is_empty(),
        "comments destroyed: {missing:?}\n---\n{text}"
    );
    let data = yaml11::parse(&text).unwrap();
    let top: Vec<&str> = data
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .filter(|k| KEY_ORDER.contains(k))
        .collect();
    assert_eq!(top, KEY_ORDER, "{text}");
    assert_eq!(data["approvals"]["mode"], json!("off"));
    assert!(
        !text.contains("── Security ──"),
        "boilerplate appended to an existing file"
    );
    data
}

#[test]
fn test_config_set() {
    let h = seeded();
    assert_eq!(
        config::set_value(h.path(), "streaming.enabled", "true", false).code,
        0
    );
    assert_eq!(
        assert_preserved(h.path())["streaming"]["enabled"],
        json!(true)
    );
}

#[test]
fn test_config_unset() {
    let h = seeded();
    assert_eq!(config::unset_value(h.path(), "model.default").code, 0);
    assert!(assert_preserved(h.path())["model"].get("default").is_none());
}

#[test]
fn test_save_config_plugin_enable_and_memory_provider() {
    let h = seeded();
    let loaded = config::load(h.path()).unwrap();
    let mut tree = loaded.config.tree.clone();
    tree["plugins"]["enabled"]
        .as_array_mut()
        .unwrap()
        .push(json!("beta"));
    tree["memory"]["provider"] = json!("honcho");
    config::save(h.path(), &tree, &loaded.state).unwrap();
    let data = assert_preserved(h.path());
    assert_eq!(data["plugins"]["enabled"], json!(["alpha", "beta"]));
    assert_eq!(data["memory"]["provider"], json!("honcho"));
}

#[test]
fn test_atomic_config_write_direct() {
    let h = seeded();
    let mut raw = config::read_config_doc(&h.path().join("config.yaml"))
        .unwrap()
        .unwrap();
    raw["model"]["provider"] = json!("auto");
    config::write_config_additive(h.path(), &raw).unwrap();
    assert_eq!(
        assert_preserved(h.path())["model"]["provider"],
        json!("auto")
    );
}

#[test]
fn test_boilerplate_only_on_create() {
    let h = seeded();
    fs::remove_file(h.path().join("config.yaml")).unwrap();
    config::save(
        h.path(),
        &json!({"model": {"provider": "test"}}),
        &ReadState::Empty,
    )
    .unwrap();
    let text = fs::read_to_string(h.path().join("config.yaml")).unwrap();
    assert!(text.contains("── Security ──"));
    config::save(
        h.path(),
        &json!({"model": {"provider": "test", "default": "m"}}),
        &ReadState::User,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(h.path().join("config.yaml"))
            .unwrap()
            .matches("── Security ──")
            .count(),
        1
    );
}
