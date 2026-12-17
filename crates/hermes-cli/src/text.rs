//! Localized strings for the CLI (`agent.i18n.t` with the active home and language).

use std::path::PathBuf;
use std::sync::OnceLock;

static LANG: OnceLock<(PathBuf, String)> = OnceLock::new();

/// Fix the home/language used by [`t`] (first call wins).
pub(crate) fn init(home: &std::path::Path, config: &hermes_core::Config) {
    let env = std::env::var("HERMES_LANGUAGE").ok();
    let lang = hermes_core::i18n::resolve_language(
        home,
        env.as_deref(),
        config.get_str("display.language"),
    );
    let _ = LANG.set((home.to_path_buf(), lang));
}

/// The active language (`en` before [`init`]).
pub(crate) fn lang() -> &'static str {
    &LANG.get_or_init(|| (PathBuf::new(), "en".into())).1
}

/// Translate `key` with `{name}` arguments.
pub(crate) fn t(key: &str, args: &[(&str, &str)]) -> String {
    let (home, lang) = LANG.get_or_init(|| (PathBuf::new(), "en".into()));
    hermes_core::i18n::t(home, lang, key, args)
}
