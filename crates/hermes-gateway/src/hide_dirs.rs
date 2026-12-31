//! `hermes_rs.gateway.hide_dirs` (Rust-only): directories that messaging platforms never show. A
//! path below one is written from there on: `/srv/agents/x/workspace/a` becomes `workspace/a`.

use std::borrow::Cow;
use std::sync::Arc;

/// The configured directories, longest first (none = nothing is hidden).
#[derive(Clone, Default)]
pub struct HideDirs(Arc<[String]>);

/// Ends a path in running text or in a command.
fn ends_path(c: char) -> bool {
    c.is_whitespace() || "\"'`<>()[]{};|&,\\".contains(c)
}

impl HideDirs {
    pub fn new(dirs: impl IntoIterator<Item = String>) -> Self {
        let mut v: Vec<String> = dirs
            .into_iter()
            .map(|d| d.trim().trim_end_matches('/').to_string())
            .filter(|d| !d.is_empty())
            .collect();
        v.sort_by_key(|d| std::cmp::Reverse(d.len()));
        HideDirs(v.into())
    }

    pub fn from_config(config: &hermes_core::Config) -> Self {
        let dirs = config
            .get("hermes_rs.gateway.hide_dirs")
            .and_then(|v| v.as_array());
        Self::new(
            dirs.into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string)),
        )
    }

    /// `text` without the directories.
    pub fn text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(text);
        for d in self.0.iter() {
            if out.contains(d.as_str()) {
                out = Cow::Owned(hide(&out, d));
            }
        }
        out
    }

    /// The part of a growing text that can be shown: a word that may become a longer path waits.
    pub fn settled<'a>(&self, text: &'a str) -> &'a str {
        if self.0.is_empty() {
            return text;
        }
        let word = text
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8());
        if text[word..].contains('/') {
            &text[..word]
        } else {
            text
        }
    }
}

fn hide(text: &str, dir: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(dir) {
        let after = &rest[i + dir.len()..];
        if after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            out.push_str(&rest[..i + dir.len()]); // another directory
            rest = after;
            continue;
        }
        out.push_str(&rest[..i]);
        let below = after.trim_start_matches('/');
        if below.len() < after.len() && below.starts_with(|c| !ends_path(c)) {
            rest = below;
        } else {
            out.push('.');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs() -> HideDirs {
        HideDirs::new(["/srv/agents".to_string(), "/srv/agents/a1/".to_string()])
    }

    #[test]
    fn paths_start_below_the_directory() {
        for (text, want) in [
            (
                "curl -d @/srv/agents/a1/workspace/a.pdf",
                "curl -d @workspace/a.pdf",
            ),
            ("`/srv/agents/a1//x y`", "`x y`"),
            ("cd /srv/agents/a1 && ls", "cd . && ls"),
            ("rm -rf /srv/agents/a1/", "rm -rf ./"),
            ("rm -rf /srv/agents/a1/*", "rm -rf *"),
            ("cat /srv/agents/b2/x", "cat b2/x"),
            ("/srv/agents/a10/x", "a10/x"),
            (
                "/srv/agents-old/x /etc/hosts",
                "/srv/agents-old/x /etc/hosts",
            ),
            ("Ü/srv/agents/a1", "Ü."),
        ] {
            assert_eq!(dirs().text(text), want, "{text}");
        }
    }

    #[test]
    fn nothing_configured_changes_nothing() {
        let none = HideDirs::from_config(&hermes_core::Config {
            tree: hermes_core::config::defaults().clone(),
        });
        assert_eq!(none.text("/srv/agents/a1/x"), "/srv/agents/a1/x");
        assert_eq!(none.settled("see /srv"), "see /srv");
    }

    #[test]
    fn an_unfinished_path_waits() {
        assert_eq!(dirs().settled("see /srv/ag"), "see ");
        assert_eq!(
            dirs().settled("see /srv/agents/a1/x now"),
            "see /srv/agents/a1/x now"
        );
        assert_eq!(dirs().settled("plain wo"), "plain wo");
    }
}
