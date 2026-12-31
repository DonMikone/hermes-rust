//! i18n against `fixtures/i18n.json` (dumped from upstream `agent/i18n.py`).

use hermes_core::i18n;
use serde_json::Value;

/// Keys hermes-rs adds on top of upstream's catalogs (extensions and ported texts upstream keeps
/// inline); excluded from the upstream key counts.
const RUST_ONLY_KEYS: &[&str] = &[
    "gateway.pause.notice",
    "gateway.pause.notice_reason",
    "gateway.operator.denied",
    "gateway.operator.waiting",
    "gateway.email.inbox_header",
    "gateway.email.verified_yes",
    "gateway.email.verified_no",
    "gateway.email.verified_unknown",
    "gateway.clarify.batch_question",
    "gateway.clarify.batch_hint",
    "gateway.clarify.not_requester",
    "platform.mattermost.tap_approval",
];

fn upstream_key_count(c: &std::collections::HashMap<String, String>) -> u64 {
    (c.len()
        - RUST_ONLY_KEYS
            .iter()
            .filter(|k| c.contains_key(**k))
            .count()) as u64
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/i18n.json")).unwrap()
}

#[test]
fn catalogs_resolve_like_upstream() {
    let fx = fixture();
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    assert_eq!(i18n::DEFAULT_LANGUAGE, fx["default_language"]);
    let supported: Vec<String> = serde_json::from_value(fx["supported_languages"].clone()).unwrap();
    assert_eq!(i18n::supported_languages(h), supported);
    assert_eq!(
        upstream_key_count(&i18n::core_catalog(h, "en")),
        fx["en_key_count"].as_u64().unwrap()
    );
    assert_eq!(
        upstream_key_count(&i18n::core_catalog(h, "de")),
        fx["de_key_count"].as_u64().unwrap()
    );
    for (input, want) in fx["normalize"].as_object().unwrap() {
        assert_eq!(
            i18n::normalize_lang(input, h),
            want.as_str().unwrap(),
            "{input}"
        );
    }
    for (key, per_lang) in fx["strings"].as_object().unwrap() {
        for (lang, want) in per_lang.as_object().unwrap() {
            assert_eq!(
                i18n::t(h, lang, key, &[]),
                want.as_str().unwrap(),
                "{lang} {key}"
            );
        }
    }
    let f = &fx["format"];
    let key = f["key"].as_str().unwrap();
    assert_eq!(
        i18n::t(h, "en", key, &[("__unused__", "1")]),
        f["missing_kwarg"].as_str().unwrap()
    );
    let tui = i18n::surface_catalog(h, "de", "tui");
    for (k, want) in fx["tui_de_sample"].as_object().unwrap() {
        assert_eq!(tui.get(k).map(String::as_str), want.as_str(), "{k}");
    }
}

#[test]
fn profile_overlay_wins_and_adds_languages() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    std::fs::create_dir_all(h.join("locales")).unwrap();
    std::fs::write(
        h.join("locales/de.yaml"),
        "approval:\n  dangerous_header: \"Achtung: {description}\"\n",
    )
    .unwrap();
    std::fs::write(h.join("locales/pl.yaml"), "greeting: cześć\n").unwrap();
    i18n::reset_cache();
    assert_eq!(
        i18n::t(
            h,
            "de",
            "approval.dangerous_header",
            &[("description", "rm")]
        ),
        "Achtung: rm"
    );
    assert!(i18n::supported_languages(h).contains(&"pl".to_owned()));
    assert_eq!(i18n::resolve_language_id("pl-PL", h).as_deref(), Some("pl"));
    // a pack-only language still falls back to English per key
    assert_eq!(
        i18n::t(
            h,
            "pl",
            "approval.dangerous_header",
            &[("description", "x")]
        ),
        "⚠️  DANGEROUS COMMAND: x"
    );
    assert_eq!(i18n::t(h, "pl", "no.such.key", &[]), "no.such.key");
}

#[test]
fn language_precedence_is_env_then_config_then_default() {
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    assert_eq!(i18n::resolve_language(h, Some("de_DE"), Some("fr")), "de");
    assert_eq!(i18n::resolve_language(h, None, Some("Français")), "fr");
    assert_eq!(i18n::resolve_language(h, Some(""), None), "en");
}
