//! Fold the resolved user home and HERMES_HOME to `~/` / `~/.hermes/` (`approval/detection/home_fold.py`).

use super::env;
use crate::approval::pyre::Re;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

const PATH_TOKEN_STOP: &str = r#"\s'"`;|&<>()"#;

/// Python 3.7+ `re.escape`.
pub fn py_re_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for c in s.chars() {
        if "()[]{}?*+-|^$\\.&~# \t\n\r\x0b\x0c".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn spell_component(c: &str) -> String {
    py_re_escape(c).replace(r"\ ", r"\\? ")
}

fn components(path: &str) -> Vec<&str> {
    path.split(['/', '\\']).filter(|c| !c.is_empty()).collect()
}

fn is_drive(c: &str) -> bool {
    let b = c.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

type Cache = Mutex<HashMap<(String, bool), Option<Arc<Re>>>>;
static PREFIX_CACHE: LazyLock<Cache> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached(path: &str, bare: bool, build: impl FnOnce() -> Option<String>) -> Option<Arc<Re>> {
    let key = (path.to_string(), bare);
    if let Some(v) = PREFIX_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
    {
        return v.clone();
    }
    let v = build().map(|src| Arc::new(Re::new(&src, 0)));
    let mut c = PREFIX_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if c.len() > 64 {
        c.clear();
    }
    c.insert(key, v.clone());
    v
}

fn home_prefix_fold_regex(path: &str) -> Option<Arc<Re>> {
    cached(path, false, || {
        let comps = components(path);
        if comps.is_empty() || (comps.len() == 1 && is_drive(comps[0])) {
            return None;
        }
        let single_posix = comps.len() == 1 && !cfg!(windows) && path.starts_with('/');
        let sep = if single_posix { r"(?:\\?/)" } else { r"[/\\]" };
        let lead = if comps.len() == 1 {
            format!(r"(?<![\w.~$}}/\\-]){sep}+")
        } else {
            format!("{sep}*")
        };
        let tail = if sep == r"[/\\]" {
            format!(r"(?P<tail>(?:[/\\][^/\\{PATH_TOKEN_STOP}]*)+)")
        } else {
            format!(r"(?P<tail>(?:\\?/[^/\\{PATH_TOKEN_STOP}]*)+)")
        };
        let body: Vec<String> = comps.iter().map(|c| spell_component(c)).collect();
        Some(format!("{lead}{}{tail}", body.join(&format!("{sep}+"))))
    })
}

fn bare_home_fold_regex(path: &str) -> Option<Arc<Re>> {
    cached(path, true, || {
        let comps = components(path);
        if comps.len() < 2 {
            return None;
        }
        let body: Vec<String> = comps.iter().map(|c| spell_component(c)).collect();
        Some(format!(
            r#"(?<![^\s'"`=;|&<>(])[/\\]*{}[/\\]?(?=[{PATH_TOKEN_STOP}*]|$)"#,
            body.join(r"[/\\]+")
        ))
    })
}

/// `_fold_matches`: `pattern.sub` except where a match ends on the odd backslash of a `\ `.
fn fold_matches(
    pattern: &Re,
    command: &str,
    replace: &dyn Fn(&fancy_regex::Captures<'_, str>) -> String,
) -> String {
    pattern.sub(command, |m| {
        let whole = m.get(0).expect("group 0");
        let text = whole.as_str();
        let trailing = text.len() - text.trim_end_matches('\\').len();
        let next_blank = command[whole.end()..].starts_with([' ', '\t']);
        if !(next_blank && trailing % 2 == 1) {
            return replace(m);
        }
        let tail = m.name("tail").map_or("", |t| t.as_str());
        if !tail.trim_matches('\\').is_empty()
            && let Some(shorter) = pattern.match_at(&command[..whole.end() - 1], whole.start())
        {
            let end = shorter.get(0).map_or(whole.start(), |s| s.end());
            return format!("{}{}", replace(&shorter), &command[end..whole.end()]);
        }
        text.to_string()
    })
}

fn unique_by_len_desc(paths: &[String]) -> Vec<String> {
    let mut sorted: Vec<&String> = paths.iter().filter(|p| !p.is_empty()).collect();
    sorted.sort_by_key(|p| std::cmp::Reverse(p.chars().count()));
    let mut out: Vec<String> = Vec::new();
    for p in sorted {
        if !out.contains(p) {
            out.push(p.clone());
        }
    }
    out
}

fn fold_home_prefixes(command: &str, paths: &[String], replacement: &str) -> String {
    let mut command = command.to_string();
    for path in unique_by_len_desc(paths) {
        if let Some(re) = home_prefix_fold_regex(&path) {
            command = fold_matches(&re, &command, &|m| {
                let tail = m.name("tail").map_or("", |t| t.as_str());
                format!(
                    "{replacement}{}",
                    tail.replace("\\/", "/").replace('\\', "/")
                )
            });
        }
    }
    command
}

fn msys_drive_spellings(path: &str) -> Vec<String> {
    let b = path.as_bytes();
    if b.len() >= 4 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
    {
        let letter = path[..1].to_string();
        let rest = &path[3..];
        if !rest.is_empty() && !rest.contains('\n') {
            return vec![
                format!("/{}/{rest}", letter.to_lowercase()),
                format!("/{}/{rest}", letter.to_uppercase()),
            ];
        }
    }
    Vec::new()
}

fn path_below(root: &str, path: &str) -> Option<String> {
    let root_parts = components(root);
    let path_parts = components(path);
    if root_parts.is_empty() || path_parts.len() <= root_parts.len() {
        return None;
    }
    let head = &path_parts[..root_parts.len()];
    let equal = if cfg!(windows) {
        head.iter()
            .zip(&root_parts)
            .all(|(a, b)| a.to_lowercase() == b.to_lowercase())
    } else {
        head == root_parts.as_slice()
    };
    equal.then(|| path_parts[root_parts.len()..].join("/"))
}

fn push_unique(v: &mut Vec<String>, s: String) {
    if !v.contains(&s) {
        v.push(s);
    }
}

fn home_spellings(paths: &[String], command: &str) -> Vec<String> {
    let mut absolute = Vec::new();
    for p in paths {
        push_unique(&mut absolute, p.clone());
        for s in msys_drive_spellings(p) {
            push_unique(&mut absolute, s);
        }
    }
    if !command.contains(['~', '$', '%']) {
        return absolute;
    }
    let e = env();
    let named = [
        ("HOME", e.home.as_str()),
        ("LOCALAPPDATA", e.local_appdata.as_str()),
        ("APPDATA", e.appdata.as_str()),
        ("USERPROFILE", e.userprofile.as_str()),
    ];
    let mut roots: Vec<(String, String)> = vec![("~".into(), e.home.clone())];
    for (name, root) in named {
        for spelled in [
            format!("${name}"),
            format!("${{{name}}}"),
            format!("%{name}%"),
        ] {
            roots.push((spelled, root.to_string()));
        }
    }
    let mut relative = Vec::new();
    for (prefix, root) in &roots {
        let mut spelled_roots = vec![root.clone()];
        for s in msys_drive_spellings(root) {
            push_unique(&mut spelled_roots, s);
        }
        for spelled_root in &spelled_roots {
            for candidate in &absolute {
                if let Some(tail) = path_below(spelled_root, candidate)
                    && !tail.is_empty()
                {
                    push_unique(&mut relative, format!("{prefix}/{tail}"));
                }
            }
        }
    }
    absolute.extend(relative);
    absolute
}

/// `os.path.realpath`: symlinks resolved over the longest existing prefix, the rest appended.
pub fn realpath(p: &str) -> String {
    if p.is_empty() {
        return String::new();
    }
    let path = Path::new(p);
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = std::fs::canonicalize(&existing) {
            let mut out: PathBuf = c;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out.to_string_lossy().into_owned();
        }
        match (
            existing.file_name().map(|f| f.to_os_string()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return p.to_string(),
        }
    }
}

/// User home (`expanduser` / `realpath` / `$HOME`) -> `~/`.
pub fn rewrite_resolved_user_home(command: &str) -> String {
    let e = env();
    if e.home.is_empty() {
        return command.to_string();
    }
    let mut paths = vec![e.home.clone(), e.home_real.clone(), e.home.clone()];
    let extra: Vec<String> = paths.iter().flat_map(|p| msys_drive_spellings(p)).collect();
    paths.extend(extra);
    fold_home_prefixes(command, &paths, "~")
}

/// Resolved HERMES_HOME (every spelling) -> `~/.hermes`.
pub fn rewrite_resolved_hermes_home(command: &str) -> String {
    let e = env();
    if e.hermes_home.is_empty() {
        return command.to_string();
    }
    let paths = home_spellings(
        &[e.hermes_home.clone(), e.hermes_home_real.clone()],
        command,
    );
    let mut command = fold_home_prefixes(command, &paths, "~/.hermes");
    for path in unique_by_len_desc(&paths) {
        if let Some(re) = bare_home_fold_regex(&path) {
            command = fold_matches(&re, &command, &|_| "~/.hermes".to_string());
        }
    }
    command
}
