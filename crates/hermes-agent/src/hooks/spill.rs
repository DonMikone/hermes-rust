//! Oversized hook context → disk with a head/tail preview (`agent/hook_output_spill.py`).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use hermes_core::config::truthy;
use serde_json::Value;
use tracing::warn;

use super::spawn::expanduser;
use super::spec::py_int;

pub const DEFAULT_MAX_CHARS: usize = 10_000;
pub const DEFAULT_PREVIEW_HEAD: usize = 500;
pub const DEFAULT_PREVIEW_TAIL: usize = 500;

/// Resolved `hooks.output_spill`.
#[derive(Debug, Clone, PartialEq)]
pub struct SpillConfig {
    pub enabled: bool,
    pub max_chars: usize,
    pub preview_head: usize,
    pub preview_tail: usize,
    pub directory: Option<String>,
}

impl Default for SpillConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_chars: DEFAULT_MAX_CHARS,
            preview_head: DEFAULT_PREVIEW_HEAD,
            preview_tail: DEFAULT_PREVIEW_TAIL,
            directory: None,
        }
    }
}

fn coerce(v: Option<&Value>, default: usize, minimum: i64) -> usize {
    match v.and_then(py_int) {
        Some(i) if i >= minimum => i as usize,
        _ => default,
    }
}

impl SpillConfig {
    /// From the merged config tree (`get_spill_config`).
    pub fn from_tree(tree: &Value) -> Self {
        let section = tree
            .get("hooks")
            .and_then(|h| h.get("output_spill"))
            .filter(|s| s.is_object());
        let Some(s) = section else {
            return Self::default();
        };
        Self {
            enabled: match s.get("enabled") {
                None | Some(Value::Null) => true,
                Some(v) => truthy(v),
            },
            max_chars: coerce(s.get("max_chars"), DEFAULT_MAX_CHARS, 1),
            preview_head: coerce(s.get("preview_head"), DEFAULT_PREVIEW_HEAD, 0),
            preview_tail: coerce(s.get("preview_tail"), DEFAULT_PREVIEW_TAIL, 0),
            directory: s
                .get("directory")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }
}

/// Per-session spill directory; the session id is sanitized so it cannot escape the base.
pub fn spill_dir(home: &Path, cfg: &SpillConfig, session_id: Option<&str>) -> PathBuf {
    let base = match cfg.directory.as_deref().filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(expanduser(d)),
        None => home.join("hook_outputs"),
    };
    let seg = session_id
        .filter(|s| !s.is_empty())
        .unwrap_or("no-session")
        .replace(['/', '\\'], "_")
        .replace("..", "_");
    base.join(seg)
}

/// `ensure_spill_dir(private=True)` + `write_text_exclusive(private=True)`.
fn write_private(dir: &Path, text: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::other(format!(
            "spill dir is not a directory (symlink?): {}",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o7777 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    let path = dir.join(format!("{}.txt", uuid::Uuid::new_v4().simple()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true); // O_EXCL: never follows a pre-planted link
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&path)?;
    f.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        f.write_all(b"\n")?;
    }
    Ok(path)
}

/// `text` unchanged (under cap, disabled, empty) or a preview pointing at the spilled file.
/// Never fails: a disk error still yields a preview.
pub fn spill_if_oversized(
    text: &str,
    home: &Path,
    session_id: Option<&str>,
    source: &str,
    cfg: &SpillConfig,
) -> String {
    if !cfg.enabled {
        return text.to_owned();
    }
    let max = if cfg.max_chars == 0 {
        DEFAULT_MAX_CHARS
    } else {
        cfg.max_chars
    };
    let total = text.chars().count();
    if total <= max {
        return text.to_owned();
    }
    let saved = match write_private(&spill_dir(home, cfg, session_id), text) {
        Ok(p) => Some(p),
        Err(e) => {
            warn!("hook output spill failed: {e}");
            None
        }
    };
    let mut parts = vec![format!(
        "[{source} output truncated — {} chars; full content {}",
        thousands(total),
        match &saved {
            Some(p) => format!("saved to {}]", p.display()),
            None => "unavailable — spill write failed]".to_owned(),
        }
    )];
    let (head, tail) = (cfg.preview_head, cfg.preview_tail);
    if head > 0 {
        parts.push("--- head ---".into());
        parts.push(text.chars().take(head).collect());
    }
    if tail > 0 && total > head {
        parts.push("--- tail ---".into());
        parts.push(text.chars().skip(total.saturating_sub(tail)).collect());
    }
    parts.join("\n")
}

/// Python `f"{n:,}"`.
fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}
