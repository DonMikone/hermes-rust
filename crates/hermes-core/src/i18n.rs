//! Static user-facing strings (`agent/i18n.py`, `agent/i18n_layers.py`).
//!
//! Bundled catalogs are the upstream `locales/*.yaml` files embedded at build time and parsed lazily,
//! one language at a time. Layers, top first: the profile overlay `<home>/locales/<lang>.yaml`, the
//! bundled catalog, then the same chain for `en`, then the bare key. Plugin packs are out (no
//! Python plugins).

use crate::yaml11;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Fallback language.
pub const DEFAULT_LANGUAGE: &str = "en";

/// Languages with a bundled catalog (`SUPPORTED_LANGUAGES`).
pub const SUPPORTED_LANGUAGES: &[&str] = &[
    "en", "zh", "zh-hant", "ja", "de", "es", "fr", "tr", "uk", "af", "ko", "it", "ga", "pt", "ru",
    "hu", "ar",
];

/// Surfaces a locale file may target (`SURFACES`).
pub const SURFACES: &[&str] = &["core", "tui", "desktop"];

const BUNDLED: &[(&str, &str)] = &[
    ("af.tui", include_str!("../locales/af.tui.yaml")),
    ("af", include_str!("../locales/af.yaml")),
    ("ar.tui", include_str!("../locales/ar.tui.yaml")),
    ("ar", include_str!("../locales/ar.yaml")),
    ("de.tui", include_str!("../locales/de.tui.yaml")),
    ("de", include_str!("../locales/de.yaml")),
    ("en", include_str!("../locales/en.yaml")),
    ("es.tui", include_str!("../locales/es.tui.yaml")),
    ("es", include_str!("../locales/es.yaml")),
    ("fr.tui", include_str!("../locales/fr.tui.yaml")),
    ("fr", include_str!("../locales/fr.yaml")),
    ("ga.tui", include_str!("../locales/ga.tui.yaml")),
    ("ga", include_str!("../locales/ga.yaml")),
    ("hu.tui", include_str!("../locales/hu.tui.yaml")),
    ("hu", include_str!("../locales/hu.yaml")),
    ("it.tui", include_str!("../locales/it.tui.yaml")),
    ("it", include_str!("../locales/it.yaml")),
    ("ja.tui", include_str!("../locales/ja.tui.yaml")),
    ("ja", include_str!("../locales/ja.yaml")),
    ("ko.tui", include_str!("../locales/ko.tui.yaml")),
    ("ko", include_str!("../locales/ko.yaml")),
    ("pt.tui", include_str!("../locales/pt.tui.yaml")),
    ("pt", include_str!("../locales/pt.yaml")),
    ("ru.tui", include_str!("../locales/ru.tui.yaml")),
    ("ru", include_str!("../locales/ru.yaml")),
    ("tr.tui", include_str!("../locales/tr.tui.yaml")),
    ("tr", include_str!("../locales/tr.yaml")),
    ("uk.tui", include_str!("../locales/uk.tui.yaml")),
    ("uk", include_str!("../locales/uk.yaml")),
    ("zh-hant.tui", include_str!("../locales/zh-hant.tui.yaml")),
    ("zh-hant", include_str!("../locales/zh-hant.yaml")),
    ("zh.tui", include_str!("../locales/zh.tui.yaml")),
    ("zh", include_str!("../locales/zh.yaml")),
];

const ALIASES: &[(&str, &str)] = &[
    ("english", "en"),
    ("en-us", "en"),
    ("en-gb", "en"),
    ("chinese", "zh"),
    ("mandarin", "zh"),
    ("zh-cn", "zh"),
    ("zh-hans", "zh"),
    ("zh-sg", "zh"),
    ("traditional-chinese", "zh-hant"),
    ("traditional_chinese", "zh-hant"),
    ("zh-tw", "zh-hant"),
    ("zh-hk", "zh-hant"),
    ("zh-mo", "zh-hant"),
    ("japanese", "ja"),
    ("jp", "ja"),
    ("ja-jp", "ja"),
    ("german", "de"),
    ("deutsch", "de"),
    ("de-de", "de"),
    ("de-at", "de"),
    ("de-ch", "de"),
    ("spanish", "es"),
    ("español", "es"),
    ("espanol", "es"),
    ("es-es", "es"),
    ("es-mx", "es"),
    ("es-ar", "es"),
    ("french", "fr"),
    ("français", "fr"),
    ("france", "fr"),
    ("fr-fr", "fr"),
    ("fr-be", "fr"),
    ("fr-ca", "fr"),
    ("fr-ch", "fr"),
    ("ukrainian", "uk"),
    ("ukrainisch", "uk"),
    ("українська", "uk"),
    ("uk-ua", "uk"),
    ("ua", "uk"),
    ("turkish", "tr"),
    ("türkçe", "tr"),
    ("tr-tr", "tr"),
    ("afrikaans", "af"),
    ("af-za", "af"),
    ("korean", "ko"),
    ("한국어", "ko"),
    ("ko-kr", "ko"),
    ("italian", "it"),
    ("italiano", "it"),
    ("it-it", "it"),
    ("it-ch", "it"),
    ("irish", "ga"),
    ("gaeilge", "ga"),
    ("ga-ie", "ga"),
    ("portuguese", "pt"),
    ("português", "pt"),
    ("portugues", "pt"),
    ("pt-pt", "pt"),
    ("pt-br", "pt"),
    ("brazilian", "pt"),
    ("brasileiro", "pt"),
    ("russian", "ru"),
    ("русский", "ru"),
    ("ru-ru", "ru"),
    ("hungarian", "hu"),
    ("magyar", "hu"),
    ("hu-hu", "hu"),
    ("arabic", "ar"),
    ("العربية", "ar"),
    ("ar-sa", "ar"),
    ("ar-eg", "ar"),
    ("ar-ae", "ar"),
    ("ar-ma", "ar"),
    ("ar-dz", "ar"),
];

type Catalog = Arc<HashMap<String, String>>;

static CACHE: Mutex<Option<HashMap<(PathBuf, String), Catalog>>> = Mutex::new(None);

/// Drop every cached catalog (after `display.language` changes or an overlay edit).
pub fn reset_cache() {
    if let Ok(mut c) = CACHE.lock() {
        *c = None;
    }
}

/// Lowercase, `_` → `-`, trimmed (`normalize_language_id`).
pub fn normalize_language_id(value: &str) -> String {
    value.trim().to_lowercase().replace('_', "-")
}

fn is_language_id(s: &str) -> bool {
    let mut parts = s.split('-');
    let head = parts.next().unwrap_or("");
    (2..=3).contains(&head.len())
        && head.bytes().all(|c| c.is_ascii_lowercase())
        && parts.all(|p| {
            (2..=8).contains(&p.len())
                && p.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

/// `(lang, surface)` of a locale file name (`<lang>[.<surface>].yaml|yml`).
fn locale_file(name: &str) -> Option<(String, String)> {
    let stem = name
        .strip_suffix(".yaml")
        .or_else(|| name.strip_suffix(".yml"))?;
    let (lang, surface) = match stem.split_once('.') {
        Some((l, s)) if !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase()) => (l, s),
        Some(_) => return None,
        None => (stem, "core"),
    };
    (is_language_id(lang) && SURFACES.contains(&surface))
        .then(|| (lang.to_owned(), surface.to_owned()))
}

/// Every language some layer supplies for `home`: bundled ∪ overlay, `en` first then sorted.
pub fn supported_languages(home: &Path) -> Vec<String> {
    let mut langs: BTreeSet<String> = SUPPORTED_LANGUAGES
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    if let Ok(rd) = std::fs::read_dir(home.join("locales")) {
        for e in rd.flatten() {
            if let Some((lang, _)) = e.file_name().to_str().and_then(locale_file)
                && e.path().is_file()
            {
                langs.insert(lang);
            }
        }
    }
    langs.remove(DEFAULT_LANGUAGE);
    std::iter::once(DEFAULT_LANGUAGE.to_owned())
        .chain(langs)
        .collect()
}

/// Canonical supported id for a code, alias or regional tag, or `None` (`resolve_language_id`).
pub fn resolve_language_id(value: &str, home: &Path) -> Option<String> {
    let key = normalize_language_id(value);
    if key.is_empty() {
        return None;
    }
    let supported = supported_languages(home);
    let has = |l: &str| supported.iter().any(|s| s == l);
    if has(&key) {
        return Some(key);
    }
    if let Some((_, a)) = ALIASES.iter().find(|(k, _)| *k == key)
        && has(a)
    {
        return Some((*a).to_owned());
    }
    let base = key.split('-').next().unwrap_or("");
    has(base).then(|| base.to_owned())
}

/// A supported code, else `en` (`_normalize_lang`).
pub fn normalize_lang(value: &str, home: &Path) -> String {
    resolve_language_id(value, home).unwrap_or_else(|| DEFAULT_LANGUAGE.to_owned())
}

/// Active language: `HERMES_LANGUAGE` > `display.language` > `en` (`get_language`).
pub fn resolve_language(home: &Path, env_lang: Option<&str>, config_lang: Option<&str>) -> String {
    let nonempty = |s: &&str| !s.is_empty();
    match env_lang.filter(nonempty).or(config_lang.filter(nonempty)) {
        Some(v) => normalize_lang(v, home),
        None => DEFAULT_LANGUAGE.to_owned(),
    }
}

/// Flatten a nested mapping into dotted keys, text leaves only (`flatten`).
pub fn flatten(node: &Value, prefix: &str, out: &mut HashMap<String, String>) {
    match node {
        Value::Object(m) => {
            for (k, v) in m {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten(v, &key, out);
            }
        }
        Value::String(s) => {
            out.insert(prefix.to_owned(), s.clone());
        }
        _ => {}
    }
}

fn parse_catalog(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    match yaml11::parse(text) {
        Ok(v) => flatten(&v, "", &mut out),
        Err(e) => tracing::warn!("Failed to load i18n catalog: {e}"),
    }
    out
}

fn bundled(stem: &str) -> HashMap<String, String> {
    BUNDLED
        .iter()
        .find(|(s, _)| *s == stem)
        .map(|(_, text)| parse_catalog(text))
        .unwrap_or_default()
}

fn overlay(home: &Path, stem: &str) -> HashMap<String, String> {
    let path = home.join("locales").join(format!("{stem}.yaml"));
    match std::fs::read(&path) {
        Ok(b) => parse_catalog(
            String::from_utf8_lossy(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).as_ref(),
        ),
        Err(_) => HashMap::new(),
    }
}

/// Merged catalog (overlay over bundled) for `stem` (`de`, `de.tui`), cached per (home, stem).
fn catalog(home: &Path, stem: &str) -> Catalog {
    let key = (home.to_path_buf(), stem.to_owned());
    if let Some(c) = CACHE
        .lock()
        .ok()
        .and_then(|g| g.as_ref()?.get(&key).cloned())
    {
        return c;
    }
    let mut merged = bundled(stem);
    merged.extend(overlay(home, stem));
    let c = Arc::new(merged);
    if let Ok(mut g) = CACHE.lock() {
        g.get_or_insert_with(HashMap::new).insert(key, c.clone());
    }
    c
}

/// Core catalog for `lang` (overlay over bundled), as `t` reads it.
pub fn core_catalog(home: &Path, lang: &str) -> Catalog {
    catalog(home, lang)
}

/// What `i18n.catalog` serves for a non-core surface: bundled `<lang>.<surface>.yaml` + overlay
/// (`surface_catalog`); for `core` only the overlay.
pub fn surface_catalog(home: &Path, lang: &str, surface: &str) -> HashMap<String, String> {
    let lang = normalize_lang(lang, home);
    if surface == "core" {
        return overlay(home, &lang);
    }
    let stem = format!("{lang}.{surface}");
    (*catalog(home, &stem)).clone()
}

/// Translate `key` into `lang` (already resolved), falling back to `en`, then the key itself.
/// `args` are applied like `str.format(**kwargs)`; a format failure returns the raw string.
pub fn t(home: &Path, lang: &str, key: &str, args: &[(&str, &str)]) -> String {
    let target = normalize_lang(lang, home);
    let mut value = catalog(home, &target).get(key).cloned();
    if value.is_none() && target != DEFAULT_LANGUAGE {
        value = catalog(home, DEFAULT_LANGUAGE).get(key).cloned();
    }
    let value = value.unwrap_or_else(|| key.to_owned());
    if args.is_empty() {
        return value;
    }
    format_named(&value, args).unwrap_or(value)
}

/// Python `str.format` with keyword arguments only (`{name}`, `{name:>8}`, `{{`/`}}`).
pub fn format_named(fmt: &str, args: &[(&str, &str)]) -> Option<String> {
    let mut out = String::with_capacity(fmt.len());
    let mut it = fmt.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        match c {
            '{' if it.peek().is_some_and(|(_, n)| *n == '{') => {
                it.next();
                out.push('{');
            }
            '}' if it.peek().is_some_and(|(_, n)| *n == '}') => {
                it.next();
                out.push('}');
            }
            '}' => return None,
            '{' => {
                let end = fmt[i + 1..].find('}')? + i + 1;
                let field = &fmt[i + 1..end];
                if field.contains('{') {
                    return None;
                }
                let (name, spec) = field.split_once(':').unwrap_or((field, ""));
                if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    return None;
                }
                let v = args.iter().find(|(k, _)| *k == name)?.1;
                out.push_str(&apply_spec(v, spec)?);
                while it.peek().is_some_and(|(j, _)| *j <= end) {
                    it.next();
                }
            }
            c => out.push(c),
        }
    }
    Some(out)
}

/// `[[fill]align][width]` for string arguments (Python default: left-aligned).
fn apply_spec(v: &str, spec: &str) -> Option<String> {
    if spec.is_empty() {
        return Some(v.to_owned());
    }
    let chars: Vec<char> = spec.chars().collect();
    let (fill, align, rest) = match chars.as_slice() {
        [f, a, rest @ ..] if matches!(a, '<' | '>' | '^') => (*f, *a, rest),
        [a, rest @ ..] if matches!(a, '<' | '>' | '^') => (' ', *a, rest),
        rest => (' ', '<', rest),
    };
    let width: usize = rest.iter().collect::<String>().parse().ok()?;
    let len = v.chars().count();
    if len >= width {
        return Some(v.to_owned());
    }
    let pad = width - len;
    let f = |n: usize| std::iter::repeat_n(fill, n).collect::<String>();
    Some(match align {
        '>' => format!("{}{v}", f(pad)),
        '^' => format!("{}{v}{}", f(pad / 2), f(pad - pad / 2)),
        _ => format!("{v}{}", f(pad)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_named_matches_python_str_format() {
        assert_eq!(
            format_named("a {x} {{lit}}", &[("x", "1")]).as_deref(),
            Some("a 1 {lit}")
        );
        assert_eq!(
            format_named("{verb:9}|", &[("verb", "run")]).as_deref(),
            Some("run      |")
        );
        assert_eq!(format_named("{missing}", &[("x", "1")]), None);
        assert_eq!(format_named("{!git x}", &[("x", "1")]), None);
        assert_eq!(format_named("{a: b}", &[("a", "1")]), None);
    }
}
