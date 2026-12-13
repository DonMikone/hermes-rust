//! `config.yaml` as a YAML-1.1-resolved value tree plus typed getters, with upstream's load/save
//! pipeline (`hermes_cli/config.py`, `config_backups.py`, `config_read_errors.py`,
//! `config_backend.py`, `managed_scope.py`) and `hermes config get/set/unset` semantics.
//!
//! The tree is a `serde_json::Value` (insertion-ordered maps); YAML 1.1 scalars
//! (`on`/`off`/`yes`/`no`, `0x`, sexagesimal, ...) are resolved while loading.
//! Defaults come from upstream `hermes_cli/config_defaults.py`, generated once
//! into JSON by `tools/fixtures/dump_config.py`, plus the Rust-only `hermes_rs:` root.

use crate::dotenv;
use crate::env_registry::{PASSWORD_ENV, REGISTERED_ENV};
use crate::fsutil::{self, Mode};
use crate::home::{self, HomeError, Resolver};
use crate::i18n;
use crate::yaml_edit;
use crate::yaml11::{self, YamlError, py_repr};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// Upstream `_config_version` at the pin (`hermes_cli/config_defaults.py:2663`).
pub const CONFIG_VERSION: u64 = 57;

/// Valid `hermes_rs.stt.quant` values, smallest first.
pub const STT_QUANTS: &[&str] = &["Q4_K_M", "Q5_K_M", "Q6_K", "Q8_0", "F16", "BF16"];

static DEFAULTS: LazyLock<Value> = LazyLock::new(|| {
    let mut v: Value = serde_json::from_str(include_str!("../tests/fixtures/config_defaults.json"))
        .expect("embedded config defaults are valid JSON");
    let mut d = v["defaults"].take();
    d["hermes_rs"] = json!({
        "webui": {"enabled": false, "host": "127.0.0.1", "port": 9119},
        "memory": {"backend": "builtin", "article_char_limit": 8000},
        "agent": {"concise": false},
        "stt": {"quant": "Q8_0"},
    });
    d
});

/// Upstream `DEFAULT_CONFIG` plus the `hermes_rs:` defaults.
pub fn defaults() -> &'static Value {
    &DEFAULTS
}

/// Effective configuration: user values deep-merged over upstream defaults.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Merged tree (defaults + user file), env refs expanded.
    pub tree: Value,
}

/// `hermes_rs.memory.backend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryBackend {
    /// Upstream `MEMORY.md`/`USER.md` store.
    Builtin,
    /// OKF bundle under `memories/wiki/`.
    Okf,
    /// `memories/memory.db`.
    Sqlite,
}

impl Config {
    /// Dotted-path lookup (`"memory.memory_char_limit"`).
    pub fn get(&self, path: &str) -> Option<&Value> {
        path.split('.').try_fold(&self.tree, |v, k| v.get(k))
    }

    /// Bool at `path` (no coercion).
    pub fn get_bool(&self, path: &str) -> Option<bool> {
        self.get(path)?.as_bool()
    }

    /// Integer at `path` (no coercion).
    pub fn get_i64(&self, path: &str) -> Option<i64> {
        self.get(path)?.as_i64()
    }

    /// String at `path` (no coercion).
    pub fn get_str(&self, path: &str) -> Option<&str> {
        self.get(path)?.as_str()
    }

    /// Load the merged config of `home` (`load_config`); see [`load`] for the read state.
    pub fn load(home: &Path) -> Result<Config, ConfigError> {
        load(home).map(|l| l.config)
    }

    /// `hermes_rs.webui.enabled` (default false).
    pub fn webui_enabled(&self) -> bool {
        self.get_bool("hermes_rs.webui.enabled").unwrap_or(false)
    }

    /// `hermes_rs.webui.host` (default `127.0.0.1`).
    pub fn webui_host(&self) -> &str {
        self.get_str("hermes_rs.webui.host").unwrap_or("127.0.0.1")
    }

    /// `hermes_rs.webui.port` (default 9119).
    pub fn webui_port(&self) -> u16 {
        self.get_i64("hermes_rs.webui.port")
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(9119)
    }

    /// `hermes_rs.memory.backend`; unknown values are an error naming the valid ones.
    pub fn memory_backend(&self) -> Result<MemoryBackend, String> {
        match self
            .get_str("hermes_rs.memory.backend")
            .unwrap_or("builtin")
        {
            "builtin" => Ok(MemoryBackend::Builtin),
            "okf" => Ok(MemoryBackend::Okf),
            "sqlite" => Ok(MemoryBackend::Sqlite),
            other => Err(format!(
                "unknown hermes_rs.memory.backend '{other}' (valid: builtin, okf, sqlite)"
            )),
        }
    }

    /// `hermes_rs.memory.article_char_limit` (default 8000).
    pub fn article_char_limit(&self) -> usize {
        self.get_i64("hermes_rs.memory.article_char_limit")
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(8000)
    }

    /// `hermes_rs.agent.concise` (default false).
    pub fn concise(&self) -> bool {
        self.get_bool("hermes_rs.agent.concise").unwrap_or(false)
    }

    /// `hermes_rs.stt.quant` (default `Q8_0`); unknown values list the valid ones.
    pub fn stt_quant(&self) -> Result<&str, String> {
        let q = self.get_str("hermes_rs.stt.quant").unwrap_or("Q8_0");
        STT_QUANTS
            .iter()
            .find(|v| **v == q)
            .copied()
            .ok_or_else(|| {
                format!(
                    "unknown hermes_rs.stt.quant '{q}' (valid: {})",
                    STT_QUANTS.join(", ")
                )
            })
    }
}

/// Load/save failures with upstream's user-facing text.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Home skeleton or profile problem.
    #[error("{0}")]
    Home(#[from] HomeError),
    /// A write the guards refused; nothing was written.
    #[error("{0}")]
    Refused(String),
    /// I/O failure while writing.
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// How the user file was read by [`load`]; [`save`] refuses `Failed`, guards `Empty`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadState {
    /// A non-empty user mapping was merged.
    User,
    /// `config.yaml` absent or empty (`EmptyConfigRead`).
    Empty,
    /// `HERMES_IGNORE_USER_CONFIG=1`.
    Ignored,
    /// The file could not be read/parsed; this is the refusal a save gives (`FailedConfigRead`).
    Failed(String),
}

/// Result of [`load`].
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The effective config (or the fail-open fallback).
    pub config: Config,
    /// How the user file read.
    pub state: ReadState,
}

/// `<home>/config.yaml`.
pub fn config_path(home: &Path) -> PathBuf {
    home.join("config.yaml")
}

/// `<home>/.env`.
pub fn env_path(home: &Path) -> PathBuf {
    home.join(".env")
}

// ---------------------------------------------------------------------------------------------
// Python value semantics

/// Python truthiness.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// Python `==` (`True == 1 == 1.0`).
pub fn py_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| py_eq(v, w)))
        }
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(v, w)| py_eq(v, w))
        }
        _ => match (num(a), num(b)) {
            (Some(x), Some(y)) => x == y,
            _ => a == b,
        },
    }
}

/// Python `str()` for display (`True`, `None`, `['a', 1]`, `{'k': 'v'}`).
pub fn py_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(py_display_repr).collect::<Vec<_>>().join(", ")
        ),
        other => py_repr(other),
    }
}

fn py_display_repr(v: &Value) -> String {
    match v {
        Value::Array(_) => py_display(v),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!(
                    "{}: {}",
                    py_repr(&Value::String(k.clone())),
                    py_display_repr(v)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => py_repr(other),
    }
}

/// Recursive merge: dict-over-dict recurses, `None` over a dict is ignored, else replace (`_deep_merge`).
pub fn deep_merge(base: &mut Value, over: Value) {
    let Value::Object(over) = over else {
        *base = over;
        return;
    };
    if !base.is_object() {
        *base = Value::Object(Map::new());
    }
    let base = base.as_object_mut().expect("object");
    for (k, v) in over {
        match base.get_mut(&k) {
            Some(b) if b.is_object() && v.is_object() => deep_merge(b, v),
            Some(b) if b.is_object() && v.is_null() => {}
            _ => {
                base.insert(k, v);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Dotted keys (escape-aware, greedy literal match)

/// Split a dotted key honouring `\.` escapes (`_split_key_path`).
pub fn split_key_path(key: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut it = key.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\\' && it.peek() == Some(&'.') {
            cur.push('.');
            it.next();
        } else if c == '.' {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    parts.push(cur);
    parts
}

/// Longest dotted literal key of `map` matching the next segments (`_greedy_literal_match`).
fn greedy_literal_match(map: &Map<String, Value>, parts: &[String]) -> Option<(String, usize)> {
    (1..=parts.len()).rev().find_map(|n| {
        let k = parts[..n].join(".");
        map.contains_key(&k).then_some((k, n))
    })
}

enum Step {
    Key(String),
    Index(usize),
}

fn locate(config: &Value, parts: &[String]) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    let mut cur = config;
    let mut i = 0;
    while i < parts.len() {
        match cur {
            Value::Array(a) => {
                let idx: usize = parts[i].trim().parse().ok()?;
                cur = a.get(idx)?;
                steps.push(Step::Index(idx));
                i += 1;
            }
            Value::Object(m) => {
                let (k, n) = greedy_literal_match(m, &parts[i..])?;
                cur = &m[&k];
                steps.push(Step::Key(k));
                i += n;
            }
            _ => return None,
        }
    }
    Some(steps)
}

fn walk<'a>(v: &'a Value, steps: &[Step]) -> Option<&'a Value> {
    steps.iter().try_fold(v, |v, s| match s {
        Step::Key(k) => v.get(k),
        Step::Index(i) => v.get(i),
    })
}

fn walk_mut<'a>(v: &'a mut Value, steps: &[Step]) -> Option<&'a mut Value> {
    steps.iter().try_fold(v, |v, s| match s {
        Step::Key(k) => v.get_mut(k),
        Step::Index(i) => v.get_mut(i),
    })
}

/// Value at a dotted path, same navigation as `config set` (`_get_nested`).
pub fn get_nested<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    walk(config, &locate(config, &split_key_path(key))?)
}

/// Set a dotted path, creating mappings; numeric segments index existing list items (`_set_nested`).
pub fn set_nested(config: &mut Value, key: &str, value: Value) -> Result<(), String> {
    let parts = split_key_path(key);
    let mut cur = config;
    let mut i = 0;
    while i < parts.len() {
        let remaining = &parts[i..];
        let at_leaf = remaining.len() == 1;
        match cur {
            Value::Array(a) => {
                let part = &remaining[0];
                let idx: usize = part.trim().parse().map_err(|_| {
                    format!("Cannot navigate into list at key '{key}': segment '{part}' is not a numeric index")
                })?;
                let len = a.len();
                let slot = a
                    .get_mut(idx)
                    .ok_or_else(|| format!("list index out of range ({idx} >= {len})"))?;
                if at_leaf {
                    *slot = value;
                    return Ok(());
                }
                cur = slot;
                i += 1;
            }
            Value::Object(m) => {
                if let Some((k, n)) = greedy_literal_match(m, remaining) {
                    if i + n == parts.len() {
                        m.insert(k, value);
                        return Ok(());
                    }
                    let slot = m.get_mut(&k).expect("matched");
                    if !slot.is_object() && !slot.is_array() {
                        *slot = Value::Object(Map::new());
                    }
                    cur = slot;
                    i += n;
                    continue;
                }
                let part = &remaining[0];
                if at_leaf {
                    m.insert(part.clone(), value);
                    return Ok(());
                }
                let prefix = format!("{part}.");
                if let Some(shadowed) = m.keys().find(|k| k.starts_with(&prefix)) {
                    return Err(format!(
                        "Refusing to create nested key '{part}' in '{key}': the mapping already contains a literal key '{shadowed}' that contains a dot. If you meant that key, escape its dots with a backslash (e.g. {}).",
                        shadowed.replace('.', "\\.")
                    ));
                }
                cur = m
                    .entry(part.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
                i += 1;
            }
            other => {
                return Err(format!(
                    "Cannot navigate into {} at key '{key}'",
                    py_type(other)
                ));
            }
        }
    }
    Ok(())
}

fn py_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Remove a dotted path; emptied parent mappings are dropped (`_unset_nested`).
pub fn unset_nested(config: &mut Value, key: &str) -> bool {
    let Some(steps) = locate(config, &split_key_path(key)) else {
        return false;
    };
    let (last, parents) = steps.split_last().expect("non-empty path");
    let Some(container) = walk_mut(config, parents) else {
        return false;
    };
    match (container, last) {
        (Value::Object(m), Step::Key(k)) => {
            m.shift_remove(k);
        }
        (Value::Array(a), Step::Index(i)) => {
            a.remove(*i);
        }
        _ => return false,
    }
    for depth in (0..parents.len()).rev() {
        let empty = walk(config, &parents[..=depth])
            .is_some_and(|v| v.as_object().is_some_and(Map::is_empty));
        if !empty {
            break;
        }
        match (walk_mut(config, &parents[..depth]), &parents[depth]) {
            (Some(Value::Object(m)), Step::Key(k)) => {
                m.shift_remove(k);
            }
            (Some(Value::Array(a)), Step::Index(i)) => {
                a.remove(*i);
            }
            _ => break,
        }
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Reading

/// Why `config.yaml` could not be read.
#[derive(Debug)]
pub enum ReadError {
    /// The file exists but cannot be read.
    Io(io::Error),
    /// YAML syntax/construction error.
    Yaml(YamlError),
    /// Top level is not a mapping (`list`, `str`, ...).
    NotMapping(&'static str),
}

impl ReadError {
    fn location(&self) -> String {
        match self {
            ReadError::Yaml(e) => e.location(),
            _ => String::new(),
        }
    }

    fn details(&self) -> String {
        let text = match self {
            ReadError::Io(e) => e.to_string(),
            ReadError::Yaml(e) => e.problem.clone(),
            ReadError::NotMapping(t) => format!("top-level YAML must be a mapping, got {t}"),
        };
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// Parse a config file (`utf-8-sig`); `Ok(None)` when missing, `{}` for an empty document.
pub fn read_config_doc(path: &Path) -> Result<Option<Map<String, Value>>, ReadError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReadError::Io(e)),
    };
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    let text = std::str::from_utf8(body)
        .map_err(|e| ReadError::Io(io::Error::new(io::ErrorKind::InvalidData, e)))?;
    match yaml11::parse(text).map_err(ReadError::Yaml)? {
        Value::Null => Ok(Some(Map::new())),
        Value::Object(m) => Ok(Some(m)),
        other => Err(ReadError::NotMapping(py_type(&other))),
    }
}

fn backups_display(home: &Path) -> String {
    format!(
        "{}/backups/config/",
        home::display_hermes_home(home, &Resolver::process().user_home)
    )
}

fn refuse_overwrite(path: &Path, reason: &str, err: &ReadError, fix: &str) -> String {
    let at = err.location();
    let at = if at.is_empty() {
        String::new()
    } else {
        format!(" ({at})")
    };
    format!(
        "Your settings file ({}) {reason}{at}, so this change was not saved. {fix} Details: {}",
        path.display(),
        err.details()
    )
}

const FIX_PERMS: &str = "Fix the file permissions or move it aside first.";

fn fix_yaml(home: &Path) -> String {
    format!(
        "Fix it with `hermes config edit` and check with `hermes config check`, or copy the newest good file from {} over config.yaml.",
        backups_display(home)
    )
}

/// Fail-closed raw read before a write (`require_readable_strict_config`): the mapping, `{}` when
/// missing, or the refusal.
pub fn require_readable_before_write(home: &Path) -> Result<Map<String, Value>, ConfigError> {
    let path = config_path(home);
    match read_config_doc(&path) {
        Ok(m) => Ok(m.unwrap_or_default()),
        Err(e @ ReadError::Io(_)) => Err(ConfigError::Refused(refuse_overwrite(
            &path,
            "cannot be read",
            &e,
            FIX_PERMS,
        ))),
        Err(e @ ReadError::Yaml(_)) => {
            warn_parse_failure(home, &path, &e, "refuse-write");
            Err(ConfigError::Refused(refuse_overwrite(
                &path,
                "has a formatting error",
                &e,
                &fix_yaml(home),
            )))
        }
        Err(e @ ReadError::NotMapping(t)) => {
            warn_parse_failure(home, &path, &e, "refuse-write");
            Err(ConfigError::Refused(refuse_overwrite(
                &path,
                &format!("must start with settings names, but its top level is a {t}"),
                &e,
                &fix_yaml(home),
            )))
        }
    }
}

static PARSE_WARNED: Mutex<Option<HashSet<(PathBuf, u128, u64)>>> = Mutex::new(None);

fn file_sig(path: &Path) -> (u128, u64) {
    fs::metadata(path)
        .map(|m| {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            (mtime, m.len())
        })
        .unwrap_or((0, 0))
}

fn fallback_message(fallback: &str) -> &'static str {
    match fallback {
        "last-known-good" => {
            "Hermes is running on the settings it loaded before the edit until it is fixed, so recent changes are not applied."
        }
        "last-known-good-backup" => {
            "Hermes is running on your last good settings until it is fixed, so recent changes are not applied."
        }
        "refuse-write" => "Nothing was written, so the existing file is preserved.",
        _ => {
            "Hermes is running on default settings until it is fixed, so none of your saved settings are applied."
        }
    }
}

/// User copy for an unparseable/unreadable config (`format_config_parse_failure`).
fn format_parse_failure(path: &Path, err: &ReadError, fallback: &str) -> String {
    let msg = fallback_message(fallback);
    if let ReadError::Io(e) = err {
        let fix = if e.kind() == io::ErrorKind::PermissionDenied {
            FIX_PERMS
        } else {
            "Try again; run `hermes config check` if it keeps failing."
        };
        return format!(
            "Your settings file ({}) could not be read. {msg} {fix}",
            path.display()
        );
    }
    let where_ = err.location();
    let at = if where_.is_empty() {
        String::new()
    } else {
        format!(" at {where_}")
    };
    let repair = format!(
        "Open it with `hermes config edit`, fix {}, then run `hermes config check`.",
        if where_.is_empty() {
            "the problem"
        } else {
            &where_
        }
    );
    format!(
        "Your settings file ({}) has a formatting error{at}. {msg} {repair}",
        path.display()
    )
}

/// Loud, once-per-file-signature stderr warning plus a `corrupt` backup (`_warn_config_parse_failure`).
fn warn_parse_failure(home: &Path, path: &Path, err: &ReadError, fallback: &str) {
    let (mtime, size) = file_sig(path);
    let fresh = PARSE_WARNED
        .lock()
        .map(|mut g| {
            g.get_or_insert_with(HashSet::new)
                .insert((path.to_path_buf(), mtime, size))
        })
        .unwrap_or(true);
    if !fresh {
        return;
    }
    let backup = if matches!(err, ReadError::Io(_)) {
        None
    } else {
        backup_config(home, path, "corrupt")
    };
    let mut msg = format_parse_failure(path, err, fallback);
    if let Some(b) = backup {
        msg.push_str(&format!(
            " A copy of the broken file was saved to {}.",
            b.display()
        ));
    }
    let details = err.details();
    tracing::warn!("{msg} Details: {details}");
    eprintln!("⚠️  hermes config: {msg}\n    Details: {details}");
}

/// The refusal a save of a fallback config gives (`_refuse_failed_read`).
fn failed_read_refusal(home: &Path, path: &Path, err: &ReadError) -> String {
    match err {
        ReadError::Io(e) => refuse_overwrite(
            path,
            "could not be read",
            err,
            if e.kind() == io::ErrorKind::PermissionDenied {
                FIX_PERMS
            } else {
                "Try again; run `hermes config check` if it keeps failing."
            },
        ),
        _ => refuse_overwrite(path, "has a formatting error", err, &fix_yaml(home)),
    }
}

// ---------------------------------------------------------------------------------------------
// Env refs, canonicalization, defaults stripping

fn is_non_env_secret_ref(r: &str) -> bool {
    let Some((src, _)) = r.split_once(':') else {
        return false;
    };
    let b = src.as_bytes();
    !b.is_empty()
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// The env var a `${...}` body reads, or `None` for a non-env source / empty `env:` (`_env_ref_var_name`).
fn env_ref_var_name(r: &str) -> Option<&str> {
    let r = r.trim();
    if let Some(n) = r.strip_prefix("env:") {
        let n = n.trim();
        return (!n.is_empty()).then_some(n);
    }
    (!is_non_env_secret_ref(r)).then_some(r)
}

/// Each `${...}` in a string with its byte range and body (`\${([^}]+)}`).
fn env_refs(s: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = s[from..].find("${").map(|i| i + from) {
        match s[i + 2..].find('}') {
            Some(0) => from = i + 2,
            Some(e) => {
                out.push((i..i + 3 + e, &s[i + 2..i + 2 + e]));
                from = i + 3 + e;
            }
            None => break,
        }
    }
    out
}

fn expand_str(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let refs = env_refs(s);
    if refs.is_empty() {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (range, body) in refs {
        out.push_str(&s[last..range.start]);
        let raw = &s[range.clone()];
        let inner = body.trim();
        match env_ref_var_name(inner) {
            None => {
                if !inner.starts_with("env:") && is_non_env_secret_ref(inner) {
                    tracing::warn!(
                        "Config ref '{raw}' uses source '{}' which is not resolvable in config.yaml — external secret sources inject env vars at startup, so reference the variable as ${{env:NAME}} instead",
                        inner.split(':').next().unwrap_or_default()
                    );
                }
                out.push_str(raw);
            }
            Some(name) => match lookup(name) {
                Some(v) => out.push_str(&v),
                None => {
                    if inner.starts_with("env:") {
                        tracing::warn!(
                            "Config ref '{raw}': {name} is not set (check ~/.hermes/.env); keeping the literal placeholder"
                        );
                    }
                    out.push_str(raw);
                }
            },
        }
        last = range.end;
    }
    out.push_str(&s[last..]);
    out
}

/// Expand `${VAR}` / `${env:VAR}` in string values (`_expand_env_vars`); keys untouched.
pub fn expand_env_refs(v: Value, lookup: &dyn Fn(&str) -> Option<String>) -> Value {
    match v {
        Value::String(s) => Value::String(expand_str(&s, lookup)),
        Value::Object(m) => Value::Object(
            m.into_iter()
                .map(|(k, v)| (k, expand_env_refs(v, lookup)))
                .collect(),
        ),
        Value::Array(a) => {
            Value::Array(a.into_iter().map(|v| expand_env_refs(v, lookup)).collect())
        }
        other => other,
    }
}

fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn items_by_unique_name(v: Option<&Value>) -> Option<HashMap<String, &Value>> {
    let mut out = HashMap::new();
    for item in v?.as_array()? {
        let name = item.get("name")?.as_str()?;
        if out.insert(name.to_owned(), item).is_some() {
            return None;
        }
    }
    Some(out)
}

/// Restore raw `${VAR}` templates where the value is otherwise unchanged (`_preserve_env_ref_templates`).
fn preserve_templates(current: Value, raw: Option<&Value>, loaded: Option<&Value>) -> Value {
    match (current, raw) {
        (Value::String(c), Some(Value::String(r))) if !env_refs(r).is_empty() => {
            if &c == r
                || loaded.and_then(Value::as_str) == Some(c.as_str())
                || expand_str(r, &process_env) == c
            {
                Value::String(r.clone())
            } else {
                Value::String(c)
            }
        }
        (Value::Object(c), Some(Value::Object(r))) => Value::Object(
            c.into_iter()
                .map(|(k, v)| {
                    let lv = loaded.and_then(|l| l.get(&k));
                    let rv = r.get(&k);
                    (k, preserve_templates(v, rv, lv))
                })
                .collect(),
        ),
        (Value::Array(c), Some(Value::Array(r))) => {
            let cur_val = Value::Array(c);
            let by_name = (items_by_unique_name(Some(&cur_val)).is_some())
                .then(|| items_by_unique_name(raw))
                .flatten();
            let loaded_by_name = items_by_unique_name(loaded);
            let Value::Array(c) = cur_val else {
                unreachable!()
            };
            match by_name {
                Some(rn) => Value::Array(
                    c.into_iter()
                        .map(|item| {
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let lv = loaded_by_name.as_ref().and_then(|l| l.get(&name).copied());
                            preserve_templates(item, rn.get(&name).copied(), lv)
                        })
                        .collect(),
                ),
                None => Value::Array(
                    c.into_iter()
                        .enumerate()
                        .map(|(i, item)| {
                            let lv = loaded.and_then(|l| l.get(i));
                            preserve_templates(item, r.get(i), lv)
                        })
                        .collect(),
                ),
            }
        }
        (c, _) => c,
    }
}

/// `config[key]` as a mapping; any other non-null value warns once and reads as `{}` (`section_mapping`).
fn section_mapping(config: &Map<String, Value>, key: &str) -> Map<String, Value> {
    match config.get(key) {
        Some(Value::Object(m)) => m.clone(),
        None | Some(Value::Null) => Map::new(),
        Some(other) => {
            tracing::warn!(
                "Ignoring the '{key}' section of config.yaml: expected settings, found a value of type {}. Run `hermes config edit` to fix it.",
                py_type(other)
            );
            Map::new()
        }
    }
}

fn normalize_max_turns(mut config: Map<String, Value>) -> Map<String, Value> {
    let mut agent = section_mapping(&config, "agent");
    if let Some(mt) = config.get("max_turns")
        && !agent.contains_key("max_turns")
    {
        agent.insert("max_turns".into(), mt.clone());
    }
    if !agent.is_empty() || config.contains_key("agent") {
        config.insert("agent".into(), Value::Object(agent));
    }
    config.shift_remove("max_turns");
    config
}

fn coerce_provider_id(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        other => crate::yaml11::py_str(other).trim().to_owned(),
    }
}

/// Canonicalize the `model` section (`_normalize_root_model_keys`).
pub fn normalize_root_model_keys(config: Map<String, Value>) -> Map<String, Value> {
    let model_in = config.get("model");
    let provider_not_str = model_in
        .and_then(|m| m.get("provider"))
        .is_some_and(|p| !p.is_null() && !p.is_string());
    let needs_model_work = provider_not_str
        || model_in.and_then(Value::as_object).is_some_and(|m| {
            ["api_base", "model", "name"]
                .iter()
                .any(|k| m.get(*k).is_some_and(truthy))
                || ["default", "model", "name"]
                    .iter()
                    .any(|k| m.get(*k).is_some_and(Value::is_object))
        });
    let has_root = ["provider", "base_url", "context_length", "api_base"]
        .iter()
        .any(|k| config.get(*k).is_some_and(truthy));
    if !has_root && !needs_model_work {
        return config;
    }
    let mut config = config;
    let mut model = match config.get("model") {
        Some(Value::Object(m)) => m.clone(),
        Some(v) if truthy(v) => Map::from_iter([("default".to_owned(), v.clone())]),
        _ => Map::new(),
    };
    for key in ["default", "model", "name"] {
        let Some(Value::Object(nested)) = model.get(key).cloned() else {
            continue;
        };
        let nested_model = nested
            .get("model")
            .filter(|v| truthy(v))
            .or_else(|| nested.get("default"));
        let id = nested_model
            .filter(|v| truthy(v))
            .map(|v| crate::yaml11::py_str(v).trim().to_owned());
        model.insert(key.into(), Value::String(id.unwrap_or_default()));
        let nested_provider = nested
            .get("provider")
            .filter(|v| truthy(v))
            .map(coerce_provider_id)
            .unwrap_or_default();
        if !nested_provider.is_empty() {
            let outer = model
                .get("provider")
                .filter(|v| truthy(v))
                .map(coerce_provider_id)
                .unwrap_or_default();
            if outer.is_empty() || outer == "auto" {
                model.insert("provider".into(), Value::String(nested_provider));
            }
        }
        for extra in nested
            .keys()
            .filter(|k| !matches!(k.as_str(), "model" | "default" | "provider"))
        {
            tracing::warn!(
                "config.yaml: unsupported model.{key}.{extra} is discarded when normalizing the model ID; move it to model.{extra} if intended"
            );
        }
    }
    for key in ["provider", "base_url", "context_length"] {
        if let Some(root) = config.get(key).filter(|v| truthy(v)).cloned()
            && !model.get(key).is_some_and(truthy)
        {
            model.insert(key.into(), root);
        }
        config.shift_remove(key);
    }
    if model.get("provider").is_some_and(|p| !p.is_null()) {
        let p = coerce_provider_id(&model["provider"]);
        model.insert("provider".into(), Value::String(p));
    }
    for alias in [
        config.get("api_base").cloned(),
        model.get("api_base").cloned(),
    ]
    .into_iter()
    .flatten()
    {
        if truthy(&alias) && !model.get("base_url").is_some_and(truthy) {
            model.insert("base_url".into(), alias);
        }
    }
    config.shift_remove("api_base");
    model.shift_remove("api_base");
    let alias = model
        .get("model")
        .filter(|v| truthy(v))
        .or_else(|| model.get("name").filter(|v| truthy(v)))
        .cloned();
    if !model.get("default").is_some_and(truthy)
        && let Some(a) = alias
    {
        model.insert("default".into(), a);
    }
    if model.get("default").is_some_and(truthy) {
        model.shift_remove("model");
        model.shift_remove("name");
    }
    config.insert("model".into(), Value::Object(model));
    config
}

/// The load/save normalization pipeline: max_turns relocation, then model canon (`_canonicalize_config`).
pub fn canonicalize(config: Map<String, Value>) -> Map<String, Value> {
    normalize_root_model_keys(normalize_max_turns(config))
}

fn default_at(path: &[String]) -> Option<&'static Value> {
    path.iter().try_fold(defaults(), |v, k| v.get(k))
}

/// Leaf paths explicitly in a raw config (`_explicit_config_paths`).
fn explicit_config_paths(raw: &Map<String, Value>) -> HashSet<Vec<String>> {
    fn walk(v: &Value, path: &mut Vec<String>, out: &mut HashSet<Vec<String>>) {
        match v {
            Value::Object(m) => {
                for (k, c) in m {
                    path.push(k.clone());
                    walk(c, path, out);
                    path.pop();
                }
            }
            _ if !path.is_empty() && !default_at(path).is_some_and(Value::is_object) => {
                out.insert(path.clone());
            }
            _ => {}
        }
    }
    let mut out = HashSet::new();
    let mut path = Vec::new();
    for (k, v) in raw {
        path.push(k.clone());
        walk(v, &mut path, &mut out);
        path.pop();
    }
    out
}

/// Drop values equal to their default; explicit paths and `_config_version` are kept, emptied
/// mappings dropped (`_strip_default_values`).
fn strip_default_values(
    config: Map<String, Value>,
    preserve: &HashSet<Vec<String>>,
) -> Map<String, Value> {
    fn strip(
        v: Value,
        default: Option<&Value>,
        path: &mut Vec<String>,
        preserve: &HashSet<Vec<String>>,
    ) -> Option<Value> {
        if preserve.contains(path) || (path.len() == 1 && path[0] == "_config_version") {
            return Some(v);
        }
        match v {
            Value::Object(m) if !m.is_empty() => {
                let dm = default.and_then(Value::as_object);
                let out: Map<String, Value> = m
                    .into_iter()
                    .filter_map(|(k, c)| {
                        path.push(k.clone());
                        let r = strip(c, dm.and_then(|d| d.get(&k)), path, preserve);
                        path.pop();
                        r.map(|r| (k, r))
                    })
                    .collect();
                (!out.is_empty()).then_some(Value::Object(out))
            }
            v => (!py_eq(&v, default.unwrap_or(&Value::Null))).then_some(v),
        }
    }
    match strip(
        Value::Object(config),
        Some(defaults()),
        &mut Vec::new(),
        preserve,
    ) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// Managed scope

/// `$HERMES_MANAGED_DIR` (when it is a dir), else `/etc/hermes` on POSIX (`get_managed_dir`).
pub fn managed_dir() -> Option<PathBuf> {
    let over = std::env::var("HERMES_MANAGED_DIR").unwrap_or_default();
    let p = if !over.trim().is_empty() {
        PathBuf::from(over.trim())
    } else if cfg!(windows) {
        return None;
    } else {
        PathBuf::from("/etc/hermes")
    };
    p.is_dir().then_some(p)
}

/// The managed `config.yaml` mapping, `{}` when absent or malformed (fail-open, logged).
pub fn load_managed_config() -> Map<String, Value> {
    let Some(dir) = managed_dir() else {
        return Map::new();
    };
    let path = dir.join("config.yaml");
    match read_config_doc(&path) {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => {
            tracing::warn!(
                "managed scope: failed to parse {}: {} — IGNORING this managed file. Admin policy from this file is NOT being applied. Fix and restart.",
                path.display(),
                e.details()
            );
            Map::new()
        }
    }
}

/// Dotted leaf keys pinned by the managed config (`managed_config_keys`).
pub fn managed_config_keys() -> BTreeSet<String> {
    fn flat(m: &Map<String, Value>, prefix: &str, out: &mut BTreeSet<String>) {
        for (k, v) in m {
            let dotted = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            match v {
                Value::Object(c) if !c.is_empty() => flat(c, &dotted, out),
                _ => {
                    out.insert(dotted);
                }
            }
        }
    }
    let mut out = BTreeSet::new();
    flat(&load_managed_config(), "", &mut out);
    out
}

/// The managed `.env` assignments (`load_managed_env`).
pub fn load_managed_env() -> Vec<(String, String)> {
    managed_dir()
        .and_then(|d| dotenv::read_file_raw(&d.join(".env")).ok())
        .map(|a| a.into_iter().filter_map(|(k, v)| Some((k, v?))).collect())
        .unwrap_or_default()
}

fn merge_managed_overlay(mut expanded: Value) -> Value {
    let managed = load_managed_config();
    if managed.is_empty() {
        return expanded;
    }
    let mut managed = normalize_root_model_keys(managed);
    if let Some(Value::String(s)) = managed.get("model").cloned() {
        managed.insert("model".into(), json!({"default": s}));
    }
    if managed.get("model").is_some_and(Value::is_object)
        && let Some(Value::String(s)) = expanded.get("model").cloned()
    {
        expanded["model"] = json!({"default": s});
    }
    deep_merge(
        &mut expanded,
        expand_env_refs(Value::Object(managed), &process_env),
    );
    expanded
}

// ---------------------------------------------------------------------------------------------
// Backups (`config_backups.py`)

const KEEP_BACKUPS: usize = 5;
const LARGE_BACKUP_MIN_BYTES: u64 = 1024;

/// `<home>/backups/config/`.
pub fn backups_dir(home: &Path) -> PathBuf {
    home.join("backups").join("config")
}

/// Existing backups, newest first; filtered to `reason` when given.
pub fn list_config_backups(home: &Path, path: &Path, reason: Option<&str>) -> Vec<PathBuf> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.yaml");
    let prefix = match reason {
        Some(r) => format!("{name}.{r}."),
        None => format!("{name}."),
    };
    let Ok(rd) = fs::read_dir(backups_dir(home)) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
        })
        .collect();
    out.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    out
}

fn sweep_legacy_siblings(home: &Path, path: &Path, root: &Path) {
    let Some(dir) = path.parent() else { return };
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let legacy = name
            .strip_prefix("config.yaml.bak.")
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
            || (name.starts_with("config.yaml.corrupt.") && name.ends_with(".bak"))
            || name.starts_with("config.yaml.bak-pre-migrate-");
        let p = e.path();
        if legacy
            && p.is_file()
            && !fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink())
        {
            let dest = root.join(&name);
            if fs::rename(&p, &dest).is_ok() {
                fsutil::secure_file(&dest, home);
            }
        }
    }
}

/// Copy `path` into the backups dir (`backup_config`); skipped when missing/empty or identical
/// to the newest copy for `reason`. Never fails the caller.
pub fn backup_config(home: &Path, path: &Path, reason: &str) -> Option<PathBuf> {
    let r = (|| -> io::Result<Option<PathBuf>> {
        let meta = match fs::metadata(path) {
            Ok(m) if m.is_file() && m.len() > 0 => m,
            _ => return Ok(None),
        };
        let root = backups_dir(home);
        fs::create_dir_all(&root)?;
        sweep_legacy_siblings(home, path, &root);
        for old in list_config_backups(home, path, None) {
            if !fs::symlink_metadata(&old).is_ok_and(|m| m.file_type().is_symlink()) {
                fsutil::drop_other_access(&old, home);
            }
        }
        let existing = list_config_backups(home, path, Some(reason));
        let data = fs::read(path)?;
        if existing
            .first()
            .is_some_and(|e| fs::read(e).is_ok_and(|b| b == data))
        {
            return Ok(None);
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.yaml");
        let dest = root.join(format!(
            "{name}.{reason}.{}",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        ));
        if fs::symlink_metadata(&dest).is_ok() {
            return Ok(None);
        }
        fs::copy(path, &dest)?;
        if let Ok(mtime) = meta.modified() {
            let _ = fs::File::options()
                .write(true)
                .open(&dest)
                .and_then(|f| f.set_modified(mtime));
        }
        fsutil::secure_file(&dest, home);
        let mut all = vec![dest.clone()];
        all.extend(existing);
        prune_backups(&all, reason);
        Ok(Some(dest))
    })();
    match r {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("Could not back up {} ({reason}): {e}", path.display());
            None
        }
    }
}

fn prune_backups(backups: &[PathBuf], reason: &str) {
    if backups.len() <= KEEP_BACKUPS {
        return;
    }
    let size = |p: &PathBuf| fs::metadata(p).map_or(0, |m| m.len());
    let (kept, stale) = backups.split_at(KEEP_BACKUPS);
    let spared = (reason == "good")
        .then(|| {
            let threshold =
                LARGE_BACKUP_MIN_BYTES.max(kept.iter().map(size).max().unwrap_or(0) * 2);
            stale
                .iter()
                .filter(|p| size(p) >= threshold)
                .max_by(|a, b| (size(a), a.file_name()).cmp(&(size(b), b.file_name())))
                .cloned()
        })
        .flatten();
    for p in stale {
        if Some(p) != spared.as_ref() {
            let _ = fs::remove_file(p);
        }
    }
}

/// `pre-shrink` snapshot before a write that drops anchor sections or half the top-level keys.
pub fn backup_before_shrink(
    home: &Path,
    path: &Path,
    existing: &Map<String, Value>,
    proposed: &Map<String, Value>,
) -> Option<PathBuf> {
    if existing.is_empty() || fs::metadata(path).map_or(0, |m| m.len()) < LARGE_BACKUP_MIN_BYTES {
        return None;
    }
    let dropped: Vec<&String> = existing
        .keys()
        .filter(|k| !proposed.contains_key(*k))
        .collect();
    if dropped.is_empty() {
        return None;
    }
    let anchor = dropped
        .iter()
        .any(|k| matches!(k.as_str(), "model" | "plugins" | "delegation"));
    if !(anchor || dropped.len() * 2 >= existing.len()) {
        return None;
    }
    backup_config(home, path, "pre-shrink")
}

/// The newest `good` backup's mapping (`load_newest_good_backup`).
pub fn load_newest_good_backup(home: &Path, path: &Path) -> Option<Map<String, Value>> {
    let newest = list_config_backups(home, path, Some("good"))
        .into_iter()
        .next()?;
    match read_config_doc(&newest) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                "Last-known-good backup {} is unreadable: {}",
                newest.display(),
                e.details()
            );
            None
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Load

/// Last successfully loaded expanded config per path (`None` = an empty load's tombstone).
static LAST_EXPANDED: Mutex<Option<HashMap<PathBuf, Option<Value>>>> = Mutex::new(None);
static VERSION_WARNED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

fn last_expanded(path: &Path) -> Option<Option<Value>> {
    LAST_EXPANDED.lock().ok()?.as_ref()?.get(path).cloned()
}

fn set_last_expanded(path: &Path, v: Option<Value>) {
    if let Ok(mut g) = LAST_EXPANDED.lock() {
        g.get_or_insert_with(HashMap::new)
            .insert(path.to_path_buf(), v);
    }
}

/// `HERMES_IGNORE_USER_CONFIG == "1"` (`user_config_ignored`).
pub fn user_config_ignored() -> bool {
    std::env::var("HERMES_IGNORE_USER_CONFIG").is_ok_and(|v| v == "1")
}

/// Refusal while the user file is ignored (`ConfigIgnoredError`).
pub const IGNORED_WRITE_MESSAGE: &str = "config.yaml is ignored in this run (--ignore-user-config, --safe-mode): start Hermes without it to change settings";

/// `_config_version` stamp of a raw user mapping: missing → `None`; bool/garbage → 0 (`_coerce_config_version`).
pub fn config_version_stamp(raw: &Map<String, Value>) -> Option<i64> {
    Some(match raw.get("_config_version")? {
        Value::Bool(_) => 0,
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0)
            .max(0),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0).max(0),
        _ => 0,
    })
}

/// Below `SUPPORT_FLOOR_VERSION` (`config_migrations.support_floor_message`).
pub fn support_floor_message(home: &Path) -> String {
    let floor = crate::constants::SUPPORT_FLOOR_VERSION;
    format!(
        "This config predates version {floor} (~2 years old) and can no longer be auto-migrated. Back up {}/config.yaml and run `hermes setup` to regenerate, or manually set _config_version: {floor} after reviewing the changelog.",
        home::display_hermes_home(home, &Resolver::process().user_home)
    )
}

/// A stamp written by a newer Hermes (`newer_stamp_message`).
pub fn newer_stamp_message(stamp: i64) -> String {
    format!(
        "config.yaml is at version {stamp}, written by a newer Hermes (this build knows up to {CONFIG_VERSION}). No migration runs on it, so this build does not rewrite settings the newer one wrote. Update Hermes to migrate it."
    )
}

/// Load-time version warning for a raw user mapping: older stamps ask for an upstream migration
/// (migrations are not ported), newer ones get [`newer_stamp_message`]. No stamp → no warning.
pub fn version_warning(raw: &Map<String, Value>) -> Option<String> {
    let stamp = config_version_stamp(raw)?;
    let latest = CONFIG_VERSION as i64;
    if stamp < latest {
        Some(format!(
            "config.yaml is version {stamp}; current is {latest}. Run upstream 'hermes' once to migrate."
        ))
    } else if stamp > latest {
        Some(newer_stamp_message(stamp))
    } else {
        None
    }
}

/// Refuse a broken user config before a non-interactive run (`require_parseable_user_config`);
/// a missing or empty file and `HERMES_IGNORE_USER_CONFIG=1` pass.
pub fn require_parseable_user_config(home: &Path) -> Result<(), String> {
    if user_config_ignored() {
        return Ok(());
    }
    let path = config_path(home);
    let err = match read_config_doc(&path) {
        Ok(_) => return Ok(()),
        Err(e) => e,
    };
    let backup = backup_config(home, &path, "corrupt");
    let where_ = err.location();
    let at = if where_.is_empty() {
        String::new()
    } else {
        format!(" at {where_}")
    };
    let mut msg = format!(
        "Hermes stopped because your settings file ({}) has a formatting error{at}. Fix it with `hermes config edit` and check with `hermes config check`, or add --ignore-user-config to run once with default settings.",
        path.display()
    );
    if let Some(b) = backup {
        msg.push_str(&format!(
            " A copy of the broken file is at {}.",
            b.display()
        ));
    }
    msg.push_str(&format!(" Details: {}", err.details()));
    tracing::error!("{msg}");
    Err(msg)
}

fn agent_max_turns_fixup(user: &mut Map<String, Value>) {
    if user.contains_key("agent") || user.contains_key("max_turns") {
        let mut agent = section_mapping(user, "agent");
        if let Some(mt) = user.get("max_turns")
            && agent.get("max_turns").is_none_or(Value::is_null)
        {
            agent.insert("max_turns".into(), mt.clone());
        }
        user.insert("agent".into(), Value::Object(agent));
        user.shift_remove("max_turns");
    }
}

fn finish_pipeline(merged: Value) -> Value {
    let Value::Object(m) = merged else {
        return merged;
    };
    let normalized = canonicalize(m);
    merge_managed_overlay(expand_env_refs(Value::Object(normalized), &process_env))
}

/// Load `<home>/config.yaml` merged over the defaults (`load_config`): ensures the home skeleton,
/// writes a `good` backup on success, and fails open (last-known-good, then the newest good
/// backup, then defaults) with a loud warning when the file is broken.
pub fn load(home: &Path) -> Result<Loaded, ConfigError> {
    home::ensure_hermes_home(home)?;
    let path = config_path(home);
    let ignored = user_config_ignored();
    let mut config = defaults().clone();
    let mut user_nonempty = false;
    if !ignored && path.exists() {
        match read_config_doc(&path) {
            Ok(user) => {
                let mut user = user.unwrap_or_default();
                if let Some(w) = version_warning(&user) {
                    let first = VERSION_WARNED
                        .lock()
                        .map(|mut g| g.get_or_insert_with(HashSet::new).insert(path.clone()))
                        .unwrap_or(false);
                    if first {
                        eprintln!("{w}");
                    }
                }
                agent_max_turns_fixup(&mut user);
                user_nonempty = !user.is_empty();
                deep_merge(&mut config, Value::Object(user));
                backup_config(home, &path, "good");
            }
            Err(e) => return Ok(fail_open(home, &path, e)),
        }
    }
    let expanded = finish_pipeline(config);
    set_last_expanded(&path, user_nonempty.then(|| expanded.clone()));
    let state = if user_nonempty {
        ReadState::User
    } else if ignored {
        ReadState::Ignored
    } else {
        ReadState::Empty
    };
    Ok(Loaded {
        config: Config { tree: expanded },
        state,
    })
}

static LAST_GOOD_USER_RAW: Mutex<Option<HashMap<PathBuf, Map<String, Value>>>> = Mutex::new(None);

fn effective(mut raw: Map<String, Value>) -> Map<String, Value> {
    if raw.contains_key("agent") {
        let agent = section_mapping(&raw, "agent");
        raw.insert("agent".into(), Value::Object(agent));
    }
    match merge_managed_overlay(expand_env_refs(Value::Object(raw), &process_env)) {
        Value::Object(m) => normalize_root_model_keys(m),
        _ => Map::new(),
    }
}

/// The effective USER config (`load_user_config_effective`): `config.yaml` → `${VAR}` expansion →
/// managed overlay → model-key canonicalization, with NO defaults merged. Broken YAML serves the
/// last good parse (in-process, then the newest good backup, then `{}`) unless `fail_closed`.
/// `backup` keeps a `good` copy of a successful parse.
pub fn load_user_config_effective(
    home: &Path,
    fail_closed: bool,
    backup: bool,
) -> Result<Map<String, Value>, ReadError> {
    if user_config_ignored() {
        return Ok(effective(Map::new()));
    }
    let path = config_path(home);
    let raw = match read_config_doc(&path) {
        Ok(raw) => {
            let raw = raw.unwrap_or_default();
            if backup && path.exists() {
                if let Ok(mut g) = LAST_GOOD_USER_RAW.lock() {
                    g.get_or_insert_with(HashMap::new)
                        .insert(path.clone(), raw.clone());
                }
                backup_config(home, &path, "good");
            }
            raw
        }
        Err(e) if fail_closed => return Err(e),
        Err(e) => {
            let mem = LAST_GOOD_USER_RAW
                .lock()
                .ok()
                .and_then(|g| g.as_ref()?.get(&path).cloned());
            let (raw, fallback) = match mem {
                Some(r) => (Some(r), "last-known-good"),
                None => (
                    load_newest_good_backup(home, &path),
                    "last-known-good-backup",
                ),
            };
            warn_parse_failure(
                home,
                &path,
                &e,
                if raw.is_some() { fallback } else { "defaults" },
            );
            raw.unwrap_or_default()
        }
    };
    Ok(effective(raw))
}

fn fail_open(home: &Path, path: &Path, err: ReadError) -> Loaded {
    let refusal = failed_read_refusal(home, path, &err);
    let (tree, fallback) = match last_expanded(path) {
        Some(Some(v)) => (Some(v), "last-known-good"),
        Some(None) => (None, "defaults"),
        None => match load_newest_good_backup(home, path).filter(|m| !m.is_empty()) {
            Some(mut good) => {
                agent_max_turns_fixup(&mut good);
                let mut merged = defaults().clone();
                deep_merge(&mut merged, Value::Object(good));
                (Some(finish_pipeline(merged)), "last-known-good-backup")
            }
            None => (None, "defaults"),
        },
    };
    warn_parse_failure(home, path, &err, fallback);
    let tree = tree.unwrap_or_else(|| finish_pipeline(defaults().clone()));
    Loaded {
        config: Config { tree },
        state: ReadState::Failed(refusal),
    }
}

// ---------------------------------------------------------------------------------------------
// Save

const SECURITY_COMMENT: &str = "
# ── Security ──────────────────────────────────────────────────────────
# Secret redaction is ON by default — strings that look like API keys,
# tokens, and passwords are masked in tool output, logs, and chat
# responses before the model or user ever sees them. Set redact_secrets
# to false to disable (e.g. when developing the redactor itself).
#
# security:
#   redact_secrets: true
";

const FALLBACK_COMMENT: &str = "
# ── Fallback Model ────────────────────────────────────────────────────
# Automatic provider failover when primary is unavailable.
# Uncomment and configure to enable. Triggers on rate limits (429),
# overload (529), service errors (503), or connection failures.
#
# Supported providers:
#   openrouter   (OPENROUTER_API_KEY)  — routes to any model
#   openai-codex (OAuth — hermes auth) — OpenAI Codex
#   nous         (OAuth — hermes auth) — Nous Portal
#   zai          (ZAI_API_KEY)         — Z.AI / GLM
#   kimi-coding  (KIMI_API_KEY)        — Kimi / Moonshot
#   kimi-coding-cn (KIMI_CN_API_KEY)   — Kimi / Moonshot (China)
#   minimax      (MINIMAX_API_KEY)     — MiniMax
#   minimax-cn   (MINIMAX_CN_API_KEY)  — MiniMax (China)
#   bedrock      (AWS IAM / boto3)     — AWS Bedrock (Converse API)
#
# For custom OpenAI-compatible endpoints, add base_url and key_env.
#
# fallback_model:
#   provider: openrouter
#   model: anthropic/claude-sonnet-4
";

fn commented_sections_for_save(normalized: &Map<String, Value>) -> Option<String> {
    let mut parts = String::new();
    if normalized
        .get("security")
        .and_then(|s| s.get("redact_secrets"))
        .is_none_or(Value::is_null)
    {
        parts.push_str(SECURITY_COMMENT);
    }
    let fb = normalized.get("fallback_model");
    let entries: Vec<&Value> = match fb {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(v) => vec![v],
        None => vec![],
    };
    let configured = entries
        .iter()
        .any(|e| e.get("provider").is_some_and(truthy) && e.get("model").is_some_and(truthy));
    if !configured {
        parts.push_str(FALLBACK_COMMENT);
    }
    (!parts.is_empty()).then_some(parts)
}

/// Options of [`save_with`].
#[derive(Debug, Clone, Default)]
pub struct SaveOptions {
    /// Keep values equal to their defaults (`strip_defaults=False`).
    pub keep_defaults: bool,
    /// Dotted leaf paths always written.
    pub preserve_keys: Vec<String>,
    /// Deep-merge the on-disk raw config under `config` (`merge_existing`).
    pub merge_existing: bool,
}

/// `save_config(config)` with defaults stripped; returns stderr notes to print.
pub fn save(home: &Path, config: &Value, state: &ReadState) -> Result<Vec<String>, ConfigError> {
    save_with(home, config, state, &SaveOptions::default())
}

fn lost_on_disk_paths(
    existing: &Map<String, Value>,
    proposed: &Map<String, Value>,
    prefix: &str,
    out: &mut Vec<String>,
) {
    for (k, old) in existing {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match (old, proposed.get(k)) {
            (_, None) => out.push(path),
            (Value::Object(o), Some(Value::Object(n))) => lost_on_disk_paths(o, n, &path, out),
            (Value::Object(_), Some(_)) => out.push(path),
            (o, Some(n)) if o.is_boolean() != n.is_boolean() || !py_eq(o, n) => out.push(path),
            _ => {}
        }
    }
}

fn refuse_empty_read_overwrite(
    path: &Path,
    state: &ReadState,
    existing: &Map<String, Value>,
    proposed: &Map<String, Value>,
) -> Result<(), ConfigError> {
    if *state != ReadState::Empty || existing.is_empty() {
        return Ok(());
    }
    if user_config_ignored() {
        return Err(ConfigError::Refused(IGNORED_WRITE_MESSAGE.into()));
    }
    let mut lost = Vec::new();
    lost_on_disk_paths(existing, proposed, "", &mut lost);
    if lost.is_empty() {
        return Ok(());
    }
    let mut shown = lost.iter().take(12).cloned().collect::<Vec<_>>().join(", ");
    if lost.len() > 12 {
        shown.push_str(&format!(", +{} more", lost.len() - 12));
    }
    Err(ConfigError::Refused(format!(
        "Your settings file ({}) was empty when these settings were loaded, but now holds saved settings this write would lose or reset ({shown}), so this change was not saved. Retry once the other writer finishes.",
        path.display()
    )))
}

/// Full `save_config` (`hermes_cli/config.py:2150`).
pub fn save_with(
    home: &Path,
    config: &Value,
    state: &ReadState,
    opts: &SaveOptions,
) -> Result<Vec<String>, ConfigError> {
    let mut notes = Vec::new();
    if fsutil::managed_system(home).is_some() {
        return Err(ConfigError::Refused(fsutil::managed_message(
            home,
            "save configuration",
        )));
    }
    if let ReadState::Failed(refusal) = state {
        return Err(ConfigError::Refused(refusal.clone()));
    }
    if user_config_ignored() {
        return Err(ConfigError::Refused(IGNORED_WRITE_MESSAGE.into()));
    }
    let mut config = config.as_object().cloned().unwrap_or_default();
    let managed = managed_config_keys();
    if !managed.is_empty() {
        let mut stripped = Vec::new();
        let mut tree = Value::Object(config);
        for dotted in &managed {
            let (parents, leaf) = dotted.rsplit_once('.').unwrap_or(("", dotted));
            let node = if parents.is_empty() {
                Some(&mut tree)
            } else {
                parents.split('.').try_fold(&mut tree, |v, k| v.get_mut(k))
            };
            if let Some(Value::Object(m)) = node
                && m.shift_remove(leaf).is_some()
            {
                stripped.push(dotted.clone());
            }
        }
        config = tree.as_object().cloned().unwrap_or_default();
        if !stripped.is_empty() {
            notes.push(format!(
                "Note: {} managed setting(s) were not saved (managed by your administrator): {}",
                stripped.len(),
                stripped.join(", ")
            ));
        }
    }
    home::ensure_hermes_home(home)?;
    let path = config_path(home);
    let raw = require_readable_before_write(home)?;
    if opts.merge_existing && !raw.is_empty() {
        let mut result = config;
        for (k, v) in &raw {
            match result.get_mut(k) {
                None => {
                    result.insert(k.clone(), v.clone());
                }
                Some(r) if r.is_object() && v.is_object() => {
                    let mut base = v.clone();
                    deep_merge(&mut base, r.clone());
                    *r = base;
                }
                _ => {}
            }
        }
        config = result;
    }
    let current = canonicalize(config);
    let canonical_raw = if raw.is_empty() {
        Map::new()
    } else {
        canonicalize(raw.clone())
    };
    let mut normalized = Value::Object(current.clone());
    if !raw.is_empty() {
        let loaded = last_expanded(&path).flatten();
        normalized = preserve_templates(
            normalized,
            Some(&Value::Object(canonical_raw.clone())),
            loaded.as_ref(),
        );
    }
    let mut normalized = match normalized {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    if !opts.keep_defaults {
        let mut preserve = explicit_config_paths(&raw);
        preserve.extend(opts.preserve_keys.iter().map(|k| split_key_path(k)));
        normalized = strip_default_values(normalized, &preserve);
    }
    refuse_empty_read_overwrite(&path, state, &canonical_raw, &normalized)?;
    backup_before_shrink(home, &path, &canonical_raw, &normalized);
    let extra = commented_sections_for_save(&normalized);
    write_config_document(home, &normalized, &raw, extra.as_deref())?;
    fsutil::secure_file(&path, home);
    set_last_expanded(&path, Some(Value::Object(current)));
    Ok(notes)
}

/// Write the raw user mapping as given (`atomic_config_replace`): no defaults stripping.
pub fn write_user_config(home: &Path, user_config: &Map<String, Value>) -> Result<(), ConfigError> {
    if user_config_ignored() {
        return Err(ConfigError::Refused(IGNORED_WRITE_MESSAGE.into()));
    }
    home::ensure_hermes_home(home)?;
    let raw = require_readable_before_write(home)?;
    write_config_document(home, user_config, &raw, None)
}

fn credential_leaves<'a>(v: &'a Value, path: &mut Vec<String>, out: &mut Vec<(String, &'a str)>) {
    match v {
        Value::Object(m) => {
            for (k, c) in m {
                path.push(k.clone());
                if let Value::String(s) = c
                    && is_credential_env_name(k)
                {
                    out.push((path.join("."), s));
                }
                credential_leaves(c, path, out);
                path.pop();
            }
        }
        Value::Array(a) => {
            for (i, c) in a.iter().enumerate() {
                path.push(i.to_string());
                credential_leaves(c, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

/// Refuse writing redacted display masks as credentials (`refuse_redacted_config_credentials`).
/// ponytail: list entries match by position, not by `name`; upgrade if reordering lists with masks matters.
fn refuse_redacted_config_credentials(
    new: &Map<String, Value>,
    old: &Map<String, Value>,
) -> Result<(), ConfigError> {
    let new_v = Value::Object(new.clone());
    let mut leaves = Vec::new();
    credential_leaves(&new_v, &mut Vec::new(), &mut leaves);
    let masked: Vec<_> = leaves
        .into_iter()
        .filter(|(_, v)| is_redacted_credential_value(v))
        .collect();
    if masked.is_empty() {
        return Ok(());
    }
    let old_v = Value::Object(old.clone());
    let mut old_leaves = Vec::new();
    credential_leaves(&old_v, &mut Vec::new(), &mut old_leaves);
    let bad: Vec<String> = masked
        .into_iter()
        .filter(|(p, v)| !old_leaves.iter().any(|(op, ov)| op == p && ov == v))
        .map(|(p, _)| p)
        .collect();
    if bad.is_empty() {
        return Ok(());
    }
    let mut shown = bad.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    if bad.len() > 5 {
        shown.push_str(&format!(", +{} more", bad.len() - 5));
    }
    Err(ConfigError::Refused(format!(
        "Refusing to save redacted credential mask(s) at {shown}: a masked display value is not the credential. Enter the real secret or a ${{ENV_VAR}} reference."
    )))
}

/// Comment-preserving atomic write of `data` (`write_config_document` → `atomic_roundtrip_yaml_save`).
/// `raw` is the fail-closed read the caller already made.
fn write_config_document(
    home: &Path,
    data: &Map<String, Value>,
    raw: &Map<String, Value>,
    extra_on_create: Option<&str>,
) -> Result<(), ConfigError> {
    refuse_redacted_config_credentials(data, raw)?;
    let path = config_path(home);
    let src = match fs::read(&path) {
        Ok(b) => {
            String::from_utf8_lossy(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).into_owned()
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let creating = src.trim().is_empty();
    let mut text = match yaml_edit::merge_document(&src, data) {
        Some(t) => t,
        None => {
            // ponytail: the lossless parser could not round-trip this file; re-emit it whole (comments lost).
            eprintln!("comments in config.yaml could not be preserved for this write");
            yaml_edit::emit(&Value::Object(data.clone()))
        }
    };
    if creating && let Some(extra) = extra_on_create {
        text.push_str(extra);
    }
    let reads_back = match yaml11::parse(&text) {
        Ok(Value::Object(m)) => {
            yaml_edit::same_data(&Value::Object(m), &Value::Object(data.clone()))
        }
        Ok(Value::Null) => data.is_empty(),
        _ => false,
    };
    if !reads_back {
        return Err(ConfigError::Refused(format!(
            "Your settings file ({}) would have been rewritten incorrectly, so this change was not saved. Make this change by editing the file directly. Details: the rewritten YAML reads back as different values",
            path.display()
        )));
    }
    home::mkdir_under_hermes_home(home, &Resolver::process().default_root())?;
    fsutil::atomic_write(&path, text.as_bytes(), Mode::Preserve)?;
    fsutil::drop_other_access(&path, home);
    Ok(())
}

fn omitted_config_paths(
    existing: &Map<String, Value>,
    proposed: &Map<String, Value>,
    prefix: &str,
    out: &mut Vec<String>,
) {
    for (k, old) in existing {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match (old, proposed.get(k)) {
            (_, None) => out.push(path),
            (Value::Object(o), Some(Value::Object(n))) => omitted_config_paths(o, n, &path, out),
            (Value::Object(o), Some(_)) if !o.is_empty() => out.push(path),
            _ => {}
        }
    }
}

/// Persist `data` but refuse to delete settings by omission (`atomic_config_write`).
pub fn write_config_additive(home: &Path, data: &Map<String, Value>) -> Result<(), ConfigError> {
    if user_config_ignored() {
        return Err(ConfigError::Refused(IGNORED_WRITE_MESSAGE.into()));
    }
    home::ensure_hermes_home(home)?;
    let raw = require_readable_before_write(home)?;
    let mut omitted = Vec::new();
    omitted_config_paths(&raw, data, "", &mut omitted);
    if !omitted.is_empty() {
        let mut shown = omitted
            .iter()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if omitted.len() > 12 {
            shown.push_str(&format!(", +{} more", omitted.len() - 12));
        }
        return Err(ConfigError::Refused(format!(
            "Your settings file ({}) would lose settings omitted by this write, so this change was not saved. Pass the complete current config, or use atomic_config_replace() only when deletion by omission is deliberate. Details: omitted config paths: {shown}",
            config_path(home).display()
        )));
    }
    write_config_document(home, data, &raw, None)
}

/// Update one dotted key (`None` removes it) keeping everything else (`atomic_roundtrip_yaml_update`).
pub fn write_config_key(home: &Path, key: &str, value: Option<Value>) -> Result<(), ConfigError> {
    let mut raw = Value::Object(require_readable_before_write(home)?);
    let before = raw.as_object().cloned().unwrap_or_default();
    match value {
        Some(v) => set_nested(&mut raw, key, v).map_err(ConfigError::Refused)?,
        None => {
            if !unset_nested(&mut raw, key) {
                return Ok(());
            }
        }
    }
    let data = raw.as_object().cloned().unwrap_or_default();
    write_config_document(home, &data, &before, None)
}

// ---------------------------------------------------------------------------------------------
// Secrets / masking

/// `mask_secret`: `sk-p...7890`; shorter than `floor` → `***`; empty → `""`.
pub fn mask_secret(value: &str) -> String {
    let v: String = value
        .chars()
        .filter(|&c| {
            !(c <= '\x1f'
                || ('\x7f'..='\u{9f}').contains(&c)
                || ('\u{200b}'..='\u{200f}').contains(&c)
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2060}'..='\u{2064}').contains(&c))
        })
        .collect();
    if v.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = v.chars().collect();
    if chars.len() < 12 {
        return "***".into();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

const SECRET_CONFIG_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "key",
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "secret",
    "client_secret",
    "password",
    "passwd",
    "authorization",
    "private_key",
    "bearer",
    "jwt",
];
const SECRET_KEY_SUFFIXES: &[&str] = &[
    "_api_key",
    "_token",
    "_secret",
    "_password",
    "_key",
    "_access_key",
];
const NON_SECRET_SUFFIXES: &[&str] = &["_url", "_host", "_user", "_id", "_domain", "_scheme"];

const ENV_CONFIG_KEYS: &[&str] = &[
    "OPENROUTER_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "VOICE_TOOLS_OPENAI_KEY",
    "EXA_API_KEY",
    "PARALLEL_API_KEY",
    "FIRECRAWL_API_KEY",
    "FIRECRAWL_API_URL",
    "FIRECRAWL_GATEWAY_URL",
    "TOOL_GATEWAY_URL",
    "CONNECTOR_GATEWAY_URL",
    "TOOL_GATEWAY_DOMAIN",
    "TOOL_GATEWAY_SCHEME",
    "TOOL_GATEWAY_USER_TOKEN",
    "TAVILY_API_KEY",
    "PERPLEXITY_API_KEY",
    "API_SERVER_KEY",
    "BROWSERBASE_API_KEY",
    "BROWSERBASE_PROJECT_ID",
    "BROWSER_USE_API_KEY",
    "FAL_KEY",
    "TELEGRAM_BOT_TOKEN",
    "DISCORD_BOT_TOKEN",
    "TERMINAL_SSH_HOST",
    "TERMINAL_SSH_USER",
    "TERMINAL_SSH_KEY",
    "SUDO_PASSWORD",
    "SLACK_BOT_TOKEN",
    "SLACK_APP_TOKEN",
    "GITHUB_TOKEN",
];

/// Credential-shaped bare key `config set` routes to `.env` (`_is_env_config_key`).
pub fn is_env_config_key(key: &str) -> bool {
    if key.contains('.') {
        return false;
    }
    let up = key.to_uppercase();
    ENV_CONFIG_KEYS.contains(&up.as_str())
        || ["_API_KEY", "_TOKEN", "_SECRET"]
            .iter()
            .any(|s| up.ends_with(s))
        || up.starts_with("TERMINAL_SSH")
}

/// Registered env name (`OPTIONAL_ENV_VARS`, `_EXTRA_ENV_KEYS`, setup-hidden suffixes).
pub fn is_registered_env_name(name: &str) -> bool {
    const HIDDEN: &[&str] = &[
        "_HOME_CHANNEL",
        "_HOME_CHANNEL_NAME",
        "_HOME_CHANNEL_THREAD_ID",
        "_HOME_ADDRESS",
        "_ALLOW_ALL_USERS",
        "_REPLY_TO_MODE",
        "_REPLY_MODE",
        "_REQUIRE_MENTION",
        "_AUTO_THREAD",
        "_FREE_RESPONSE_CHANNELS",
        "_FREE_RESPONSE_ROOMS",
        "_ALLOWED_CHANNELS",
        "_PROXY",
    ];
    REGISTERED_ENV.binary_search(&name).is_ok() || HIDDEN.iter().any(|s| name.ends_with(s))
}

/// Bare key stored in `.env`: any `UPPER_SNAKE` or a registered name in any case (`is_env_setting_key`).
pub fn is_env_setting_key(key: &str) -> bool {
    if key.contains('.') {
        return false;
    }
    let b = key.as_bytes();
    let shape = !b.is_empty()
        && b[0].is_ascii_uppercase()
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_');
    shape || is_registered_env_name(&key.to_uppercase())
}

/// Whether the last segment of a key names a credential (`_is_secret_config_key`).
pub fn is_secret_config_key(key: &str) -> bool {
    let leaf = key
        .rsplit('.')
        .next()
        .unwrap_or(key)
        .to_lowercase()
        .replace('-', "_");
    if is_env_config_key(key) {
        return !NON_SECRET_SUFFIXES.iter().any(|s| leaf.ends_with(s));
    }
    SECRET_CONFIG_KEYS.contains(&leaf.as_str())
        || SECRET_KEY_SUFFIXES.iter().any(|s| leaf.ends_with(s))
}

/// A secret config key or a `password: true` registered env name (`_is_credential_env_name`).
pub fn is_credential_env_name(key: &str) -> bool {
    is_secret_config_key(key)
        || PASSWORD_ENV
            .binary_search(&key.to_uppercase().as_str())
            .is_ok()
}

fn is_env_placeholder(s: &str) -> bool {
    s.strip_prefix("${")
        .and_then(|r| r.strip_suffix('}'))
        .is_some_and(dotenv::is_env_name)
}

fn is_marker_word(c: &str) -> bool {
    let l = c.to_lowercase();
    if matches!(
        l.as_str(),
        "[redacted]" | "<redacted>" | "(redacted)" | "redacted"
    ) || l.starts_with("«redacted")
        || l.starts_with("[redacted")
    {
        return true;
    }
    // `(?i)([*#=_-])\1+\s*redacted\s*\1+`
    let Some(f) = c.chars().next().filter(|f| "*#=_-".contains(*f)) else {
        return false;
    };
    let lead = c.chars().take_while(|&x| x == f).count();
    let trail = c.chars().rev().take_while(|&x| x == f).count();
    lead >= 2
        && trail >= 2
        && c.len() > lead + trail
        && c[lead..c.len() - trail]
            .trim()
            .eq_ignore_ascii_case("redacted")
}

fn is_bare_mask(c: &str) -> bool {
    if is_marker_word(c) {
        return true;
    }
    // `\*{3,}\S{0,4}`
    let stars = c.chars().take_while(|&x| x == '*').count();
    if stars >= 3 && c[stars..].chars().count() <= 4 && !c[stars..].chars().any(char::is_whitespace)
    {
        return true;
    }
    // `\S{0,8}(?:\.\.\.|…)(?:\S{4})?`
    let (head, tail) = match (c.find("..."), c.find('…')) {
        (Some(i), _) => (&c[..i], &c[i + 3..]),
        (None, Some(i)) => (&c[..i], &c[i + '…'.len_utf8()..]),
        _ => return false,
    };
    let no_ws = |s: &str| !s.chars().any(char::is_whitespace);
    no_ws(head) && head.chars().count() <= 8 && no_ws(tail) && matches!(tail.chars().count(), 0 | 4)
}

/// A redaction/display mask rather than a usable secret (`is_redacted_credential_value`).
pub fn is_redacted_credential_value(value: &str) -> bool {
    let mut c = value.trim().trim_matches(['"', '\'']);
    for scheme in ["bearer", "basic", "token", "digest"] {
        if let (Some(head), Some(rest)) = (c.get(..scheme.len()), c.get(scheme.len()..))
            && head.eq_ignore_ascii_case(scheme)
            && rest.starts_with(char::is_whitespace)
        {
            c = rest.trim_start();
            break;
        }
    }
    if c.is_empty() || (c.starts_with("${") && c.ends_with('}') && !c[2..].contains('}')) {
        return false;
    }
    if is_marker_word(c) {
        return true;
    }
    c.split_whitespace().all(|tok| {
        if is_bare_mask(tok) {
            return true;
        }
        // `\d+:|[A-Za-z][A-Za-z0-9]{0,7}[-_]` kept prefix
        let b = tok.as_bytes();
        let digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
        let prefix = if digits > 0 && b.get(digits) == Some(&b':') {
            Some(digits + 1)
        } else if b.first().is_some_and(u8::is_ascii_alphabetic) {
            let n = b[1..]
                .iter()
                .take(7)
                .take_while(|c| c.is_ascii_alphanumeric())
                .count();
            matches!(b.get(1 + n), Some(b'-' | b'_')).then_some(n + 2)
        } else {
            None
        };
        prefix.is_some_and(|p| is_bare_mask(&tok[p..]))
    })
}

fn maskable_text(v: &Value) -> Option<String> {
    match v {
        Value::Bool(_) => None,
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// Copy of `value` with credential-shaped keys masked (`redact_config_value`).
pub fn redact_config_value(value: &Value) -> Value {
    fn go(v: &Value, depth: usize) -> Value {
        if depth > 20 {
            return v.clone();
        }
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, c)| {
                        let masked = is_secret_config_key(k)
                            .then(|| maskable_text(c))
                            .flatten()
                            .filter(|t| !is_env_placeholder(t))
                            .map(|t| Value::String(mask_secret(&t)));
                        (k.clone(), masked.unwrap_or_else(|| go(c, depth + 1)))
                    })
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(|c| go(c, depth + 1)).collect()),
            other => other.clone(),
        }
    }
    go(value, 0)
}

/// The value `config set` echoes (`masked_display_value`).
pub fn masked_display_value(key: &str, value: &Value) -> Value {
    match maskable_text(value) {
        None => redact_config_value(value),
        Some(t) if is_secret_config_key(key) && !(t.starts_with("${") && t.ends_with('}')) => {
            Value::String(mask_secret(&t))
        }
        Some(_) => value.clone(),
    }
}

/// `os.environ` value, else the raw `<home>/.env` value (`get_env_value`).
pub fn get_env_value(home: &Path, key: &str) -> Option<String> {
    std::env::var(key).ok().or_else(|| {
        dotenv::read_file_raw(&env_path(home))
            .ok()?
            .into_iter()
            .rev()
            .find_map(|(k, v)| (k == key).then_some(v).flatten())
    })
}

/// Redaction switch: `HERMES_REDACT_SECRETS` (when set), else `security.redact_secrets`, default on.
pub fn redact_enabled(config: &Config) -> bool {
    let raw = std::env::var("HERMES_REDACT_SECRETS").ok().or_else(|| {
        config
            .get("security.redact_secrets")
            .filter(|v| !v.is_null())
            .map(crate::yaml11::py_str)
    });
    raw.is_none_or(|r| {
        matches!(
            r.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

// ---------------------------------------------------------------------------------------------
// Key validation

const OPEN_DICT_TOP_LEVEL_KEYS: &[&str] = &[
    "providers",
    "credential_pool_strategies",
    "mcp_servers",
    "hooks",
    "quick_commands",
    "personalities",
    "command_allowlist",
    "model_catalog",
    "channel_prompts",
    "server_actions",
    "secrets",
    "goals",
    "loops",
];
const SCHEMA_DEFINED_DICT_KEYS: &[&str] = &[
    "discord",
    "telegram",
    "slack",
    "whatsapp",
    "signal",
    "mattermost",
    "matrix",
    "bluebubbles",
    "email",
    "sms",
    "sessions",
    "checkpoints",
    "plugins",
];
const DYNAMIC_TOP_LEVEL_KEYS: &[&str] = &["custom_providers"];
const EXTRA_KNOWN_ROOT_KEYS: &[&str] = &[
    "custom_providers",
    "fallback_model",
    "mcp_servers",
    "image_gen",
    "video_gen",
    "plugins",
    "smart_model_routing",
    "platform_toolsets",
    "known_plugin_toolsets",
    "known_builtin_toolsets",
    "tool_gateway_declined_tools",
    "group_sessions_per_user",
    "thread_sessions_per_user",
    "stt_echo_transcripts",
    "reset_triggers",
    "always_log_local",
    "filter_silence_narration",
    "multiplex_profiles",
    "profile_routes",
    "platforms",
    "require_mention",
    "unauthorized_dm_behavior",
    "signal",
    "allow_all_users",
    "timeouts",
];
const SELECTION_CONFIG_KEYS: &[&str] = &[
    "browser.cloud_provider",
    "browser.use_gateway",
    "image_gen.backend",
    "image_gen.cloud_provider",
    "image_gen.provider",
    "image_gen.use_gateway",
    "stt.backend",
    "stt.cloud_provider",
    "stt.provider",
    "stt.use_gateway",
    "tts.backend",
    "tts.cloud_provider",
    "tts.provider",
    "tts.use_gateway",
    "video_gen.backend",
    "video_gen.cloud_provider",
    "video_gen.provider",
    "video_gen.use_gateway",
    "web.backend",
    "web.extract_backend",
    "web.search_backend",
    "web.use_gateway",
];
const CORE_RUNTIME_KEYS: &[&str] = &[
    "computer_use.backend",
    "dashboard.kanban",
    "agent.personalities",
    "dashboard.sessions",
];
const MOA_PRESET_KEYS: &[&str] = &[
    "aggregator",
    "aggregator_temperature",
    "degraded_reference_policy",
    "enabled",
    "fanout",
    "reference_models",
    "reference_temperature",
    "reference_timeout",
];
const MOA_SLOT_FIELDS: &[&str] = &["model", "provider", "reasoning_effort"];
/// `left_core_migration.LEFT_CORE_TERMINAL_KEYS`.
const LEFT_CORE_TERMINAL_KEYS: &[(&str, &str)] =
    &[("terminal.singularity_image", "TERMINAL_SINGULARITY_IMAGE")];
/// Per-platform display settings (`gateway.display_config.OVERRIDEABLE_KEYS`).
const DISPLAY_OVERRIDEABLE_KEYS: &[&str] = &[
    "busy_ack_detail",
    "busy_steer_ack_enabled",
    "cleanup_progress",
    "interim_assistant_messages",
    "live_status",
    "long_running_notifications",
    "reasoning_style",
    "show_reasoning",
    "streaming",
    "suppress_warning_notifications",
    "tool_preview_length",
    "tool_progress",
    "tool_progress_grouping",
];
const TERMINAL_ENV_KEYS: &[&str] = &[
    "modal_mode",
    "degraded_mode",
    "cwd",
    "temp_dir",
    "timeout",
    "lifetime_seconds",
    "docker_image",
    "docker_forward_env",
    "modal_image",
    "daytona_image",
    "vercel_runtime",
    "vercel_image",
    "ssh_host",
    "ssh_user",
    "ssh_port",
    "ssh_key",
    "container_cpu",
    "container_memory",
    "container_disk",
    "container_persistent",
    "docker_volumes",
    "docker_env",
    "docker_mount_cwd_to_workspace",
    "docker_network",
    "docker_extra_args",
    "docker_shm_size",
    "docker_run_as_host_user",
    "docker_snap_compat",
    "docker_persist_across_processes",
    "docker_shared_container_key",
    "docker_orphan_reaper",
    "sandbox_dir",
    "persistent_shell",
    "home_mode",
];

/// Env var mirrored by a `terminal.*` key (`terminal_config_env_var_for_key`).
pub fn terminal_config_env_var_for_key(key: &str) -> Option<String> {
    let sub = key.strip_prefix("terminal.")?;
    if sub == "backend" {
        return Some("TERMINAL_ENV".into());
    }
    TERMINAL_ENV_KEYS
        .contains(&sub)
        .then(|| format!("TERMINAL_{}", sub.to_uppercase()))
}

/// Encode a terminal value for its env carrier (`terminal_env_value`).
pub fn terminal_env_value(v: &Value) -> String {
    match v {
        Value::Array(_) | Value::Object(_) => python_json_dumps(v),
        other => py_display(other),
    }
}

/// `json.dumps` with Python's default separators (`", "`, `": "`) and ASCII escapes.
pub fn python_json_dumps(v: &Value) -> String {
    match v {
        Value::Array(a) => format!(
            "[{}]",
            a.iter()
                .map(python_json_dumps)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!(
                    "{}: {}",
                    python_json_dumps(&Value::String(k.clone())),
                    python_json_dumps(v)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::String(s) => {
            let mut out = String::from("\"");
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    '\u{8}' => out.push_str("\\b"),
                    '\u{c}' => out.push_str("\\f"),
                    c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                        let mut buf = [0u16; 2];
                        for u in c.encode_utf16(&mut buf) {
                            out.push_str(&format!("\\u{u:04x}"));
                        }
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        Value::Number(n) if n.is_f64() => crate::yaml11::py_float(n.as_f64().unwrap_or_default()),
        other => other.to_string(),
    }
}

fn known_top_level_keys() -> BTreeSet<String> {
    let mut s: BTreeSet<String> = defaults()
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    s.extend(EXTRA_KNOWN_ROOT_KEYS.iter().map(|k| (*k).to_owned()));
    s.extend(open_subkey_top_level().map(str::to_owned));
    s
}

fn open_subkey_top_level() -> impl Iterator<Item = &'static str> {
    OPEN_DICT_TOP_LEVEL_KEYS
        .iter()
        .chain(DYNAMIC_TOP_LEVEL_KEYS)
        .chain(SCHEMA_DEFINED_DICT_KEYS)
        .copied()
}

fn is_runtime_read_key(parts: &[String]) -> bool {
    let is_moa = matches!(parts.len(), 4 | 5)
        && parts[0] == "moa"
        && parts[1] == "presets"
        && MOA_PRESET_KEYS.contains(&parts[3].as_str())
        && !parts[2].is_empty()
        && parts[2] == parts[2].trim()
        && (parts.len() == 4
            || (parts[3] == "aggregator" && MOA_SLOT_FIELDS.contains(&parts[4].as_str())));
    if is_moa {
        return true;
    }
    let dotted = parts.join(".");
    SELECTION_CONFIG_KEYS.contains(&dotted.as_str())
        || CORE_RUNTIME_KEYS
            .iter()
            .any(|k| dotted == *k || dotted.starts_with(&format!("{k}.")))
}

/// `(is_known, suggestion)` for a CLI key (`_validate_config_key`).
pub fn validate_config_key(key: &str) -> (bool, Option<String>) {
    let (known, suggestion) = validate_schema_key(key);
    if known || key.is_empty() {
        return (known, suggestion);
    }
    if is_runtime_read_key(&split_key_path(key)) {
        (true, None)
    } else {
        (false, suggestion)
    }
}

fn validate_schema_key(key: &str) -> (bool, Option<String>) {
    if key.is_empty() {
        return (false, None);
    }
    let segs = split_key_path(key);
    let top = segs[0].as_str();
    if top.starts_with('_')
        || top == "platforms"
        || LEFT_CORE_TERMINAL_KEYS.iter().any(|(k, _)| *k == key)
    {
        return (true, None);
    }
    let known = known_top_level_keys();
    if !known.contains(top) {
        let Some(s) = get_close_match(top, known.iter().map(String::as_str), 0.6) else {
            return (false, None);
        };
        let rest = segs[1..].join(".");
        return (
            false,
            Some(if rest.is_empty() {
                s
            } else {
                format!("{s}.{rest}")
            }),
        );
    }
    if open_subkey_top_level().any(|k| k == top) {
        return (true, None);
    }
    let mut node = defaults().get(top);
    for (consumed, seg) in (1..).zip(&segs[1..]) {
        let Some(Value::Object(m)) = node.filter(|n| n.as_object().is_some_and(|m| !m.is_empty()))
        else {
            return (true, None);
        };
        if seg == "platforms" {
            return (true, None);
        }
        let Some(next) = m.get(seg) else {
            let rest = segs[consumed..].join(".");
            let rest_top = split_key_path(&rest)[0].clone();
            let rest_root_ok = defaults().get(&rest_top).is_some()
                || open_subkey_top_level().any(|k| k == rest_top);
            if rest_root_ok && validate_config_key(&rest).0 {
                return (false, Some(rest));
            }
            return match get_close_match(seg, m.keys().map(String::as_str), 0.6) {
                Some(sib) => (false, Some(format!("{}.{sib}", segs[..consumed].join(".")))),
                None => (false, None),
            };
        };
        node = Some(next);
    }
    (true, None)
}

/// difflib `SequenceMatcher(None, a, b).ratio()`.
fn seq_ratio(a: &[char], b: &[char]) -> f64 {
    fn matches(a: &[char], b: &[char]) -> usize {
        if a.is_empty() || b.is_empty() {
            return 0;
        }
        // longest common block, earliest in a then b
        let (mut best, mut bi, mut bj) = (0usize, 0usize, 0usize);
        let mut prev = vec![0usize; b.len() + 1];
        for (i, ca) in a.iter().enumerate() {
            let mut cur = vec![0usize; b.len() + 1];
            for (j, cb) in b.iter().enumerate() {
                if ca == cb {
                    cur[j + 1] = prev[j] + 1;
                    let k = cur[j + 1];
                    let (si, sj) = (i + 1 - k, j + 1 - k);
                    if k > best || (k == best && (si < bi || (si == bi && sj < bj))) {
                        (best, bi, bj) = (k, si, sj);
                    }
                }
            }
            prev = cur;
        }
        if best == 0 {
            return 0;
        }
        best + matches(&a[..bi], &b[..bj]) + matches(&a[bi + best..], &b[bj + best..])
    }
    let total = a.len() + b.len();
    if total == 0 {
        1.0
    } else {
        2.0 * matches(a, b) as f64 / total as f64
    }
}

/// difflib `get_close_matches(word, candidates, n=1, cutoff)` → the best match.
pub fn get_close_match<'a>(
    word: &str,
    candidates: impl Iterator<Item = &'a str>,
    cutoff: f64,
) -> Option<String> {
    let w: Vec<char> = word.chars().collect();
    let mut sorted: Vec<&str> = candidates.collect();
    sorted.sort_unstable();
    sorted
        .into_iter()
        .filter_map(|c| {
            let cc: Vec<char> = c.chars().collect();
            let r = seq_ratio(&cc, &w);
            (r >= cutoff).then_some((r, c))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)))
        .map(|(_, c)| c.to_owned())
}

// ---------------------------------------------------------------------------------------------
// `hermes config set/get/unset`

/// What a `hermes config` subcommand prints and how it exits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdOutput {
    /// Lines for stdout.
    pub stdout: Vec<String>,
    /// Lines for stderr.
    pub stderr: Vec<String>,
    /// Process exit code.
    pub code: i32,
}

impl CmdOutput {
    fn fail(mut self, msg: impl Into<String>) -> Self {
        self.stderr.push(msg.into());
        self.code = 1;
        self
    }
}

fn default_value_for_key(key: &str) -> Option<&'static Value> {
    default_at(&split_key_path(key)).filter(|v| !v.is_object())
}

fn coerce_int(s: &str) -> Option<i64> {
    let (neg, body) = match s.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    if body.is_empty() || body.starts_with('_') || body.ends_with('_') || body.contains("__") {
        return None;
    }
    if !body.bytes().all(|c| c.is_ascii_digit() || c == b'_') {
        return None;
    }
    let v: i64 = body.replace('_', "").parse().ok()?;
    Some(if neg { -v } else { v })
}

/// Canonical (sign, digits without leading/trailing zeros, exponent) of a decimal literal.
fn decimal_parts(s: &str) -> Option<(bool, String, i64)> {
    let s = s.replace('_', "");
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r.to_owned()),
        None => (false, s.strip_prefix('+').unwrap_or(&s).to_owned()),
    };
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], s[i + 1..].parse::<i64>().ok()?),
        None => (s.as_str(), 0),
    };
    let (int, frac) = mant.split_once('.').unwrap_or((mant, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.bytes().chain(frac.bytes()).all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let digits = format!("{int}{frac}");
    let exp = exp - frac.len() as i64;
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some((false, "0".into(), 0));
    }
    let tz = trimmed.len() - trimmed.trim_end_matches('0').len();
    Some((
        neg,
        trimmed.trim_end_matches('0').to_owned(),
        exp + tz as i64,
    ))
}

fn coerce_float(s: &str) -> Option<f64> {
    let f: f64 = s.replace('_', "").parse().ok()?;
    if !f.is_finite() || s.to_lowercase().contains("inf") || s.to_lowercase().contains("nan") {
        return None;
    }
    (decimal_parts(s)? == decimal_parts(&crate::yaml11::py_float(f))?).then_some(f)
}

fn scalar_word(lower: &str) -> Option<Value> {
    Some(match lower {
        "true" | "yes" | "on" => Value::Bool(true),
        "false" | "no" | "off" => Value::Bool(false),
        "null" | "none" | "~" => Value::Null,
        _ => return None,
    })
}

fn looks_structured(value: &str) -> bool {
    let s = value.trim_start();
    if s.starts_with('[') || s.starts_with('{') {
        return true;
    }
    if !value.contains('\n') {
        return false;
    }
    value.lines().any(|line| {
        let item = line.trim();
        if item == "-" || item.starts_with("- ") {
            return true;
        }
        if let Some((head, _)) = item.split_once(": ")
            && !head.is_empty()
            && !head.contains(' ')
            && !head.starts_with('#')
        {
            return true;
        }
        item.strip_suffix(':')
            .is_some_and(|h| !h.is_empty() && !h.contains(' '))
    })
}

/// Auto-coerce a `config set` value (`_coerce_config_set_value`).
pub fn coerce_set_value(key: &str, value: &str) -> Result<Value, String> {
    let default = default_value_for_key(key);
    let legacy_bool = (key == "updates.pre_update_backup")
        .then(|| match value.trim().to_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        })
        .flatten();
    if default.is_some_and(Value::is_string)
        && legacy_bool.is_none()
        && !(key == "model" && looks_structured(value))
    {
        return Ok(Value::String(value.to_owned()));
    }
    let stripped = value.trim();
    if let Some(v) = scalar_word(&stripped.to_lowercase()) {
        return Ok(v);
    }
    if default.is_some_and(Value::is_boolean) {
        let b = stripped.as_bytes();
        if b.len() >= 2
            && b[0] == b[b.len() - 1]
            && (b[0] == b'\'' || b[0] == b'"')
            && let Some(Value::Bool(v)) =
                scalar_word(&stripped[1..stripped.len() - 1].trim().to_lowercase())
        {
            return Ok(Value::Bool(v));
        }
    }
    if let Some(i) = coerce_int(stripped) {
        return Ok(Value::from(i));
    }
    if let Some(f) = coerce_float(stripped) {
        return Ok(json!(f));
    }
    if !looks_structured(value) {
        return Ok(Value::String(value.to_owned()));
    }
    match yaml11::parse(value) {
        Ok(v @ (Value::Array(_) | Value::Object(_))) => Ok(v),
        Ok(_) => Ok(Value::String(value.to_owned())),
        Err(e) => Err(format!(
            "✗ Value for '{key}' looks like a list/mapping but is not valid YAML/JSON ({}) — nothing was written.\n  Fix the literal, or quote it (e.g. \"'[text'\") to store a plain string.",
            e.problem.lines().next().unwrap_or_default()
        )),
    }
}

fn expected_container_type(key: &str, user: &Value) -> Option<&'static str> {
    let parts = split_key_path(key);
    let kind = |v: &Value| match v {
        Value::Object(_) => Some("mapping"),
        Value::Array(_) => Some("list"),
        _ => None,
    };
    let schema = default_at(&parts).filter(|v| !(parts.len() == 1 && v.is_object()));
    let known = match key {
        "custom_providers"
        | "plugins.enabled"
        | "plugins.disabled"
        | "model_catalog.excluded_providers" => Some("list"),
        "providers" | "model.aliases" | "model_aliases" => Some("mapping"),
        _ => None,
    };
    schema
        .and_then(kind)
        .or(known)
        .or_else(|| get_nested(user, key).and_then(kind))
}

fn redirect_platform_display_key(key: &str) -> (String, Option<String>) {
    let mut segs = split_key_path(key);
    let mut key = key.to_owned();
    let mut note = None;
    if segs.len() >= 3 && segs[0] == "gateway" && segs[1] == "platforms" {
        segs.remove(0);
        key = segs.join(".");
        note = Some(format!(
            "  (note: the top-level platforms.{} block outranks gateway.platforms — saved as {key})",
            segs[1]
        ));
    }
    if segs.len() != 3
        || segs[0] != "platforms"
        || !DISPLAY_OVERRIDEABLE_KEYS.contains(&segs[2].as_str())
    {
        return (key, note);
    }
    let canonical = format!("display.platforms.{}.{}", segs[1], segs[2]);
    let note = format!("  (note: per-platform display setting — saved as {canonical})");
    (canonical, Some(note))
}

fn legacy_gateway_platforms_key(key: &str) -> Option<String> {
    let segs = split_key_path(key);
    (segs.len() >= 3 && segs[0] == "gateway" && segs[1] == "platforms").then(|| segs.join("."))
}

fn managed_source(file: &str) -> String {
    managed_dir().map_or_else(
        || "the managed scope".into(),
        |d| d.join(file).display().to_string(),
    )
}

fn key_managed_refusal(key: &str, action: &str) -> Option<String> {
    managed_config_keys().contains(key).then(|| {
        format!(
            "Cannot {action} '{key}': it is managed by your administrator ({}) and cannot be changed. Contact your administrator to modify it.",
            managed_source("config.yaml")
        )
    })
}

/// The `.env` write-lock refusal for `key` (`env_write_refusal`): managed install or managed-scope key.
pub fn env_write_refusal(home: &Path, key: &str, action: &str) -> Option<String> {
    if fsutil::managed_system(home).is_some() {
        return Some(fsutil::managed_message(home, &format!("{action} {key}")));
    }
    load_managed_env().iter().any(|(k, _)| k == key).then(|| {
        format!(
            "Cannot {action} {key}: it is managed by your administrator ({}) and cannot be changed.",
            managed_source(".env")
        )
    })
}

/// Drop same-named top-level `config.yaml` copies of an env setting (`_drop_config_yaml_copies`).
fn drop_config_yaml_copies(home: &Path, key: &str) -> Result<bool, ConfigError> {
    let mut user = require_readable_before_write(home)?;
    let mut stale = false;
    for name in [key.to_owned(), key.to_uppercase()] {
        stale |= user.shift_remove(&name).is_some();
    }
    if stale {
        write_user_config(home, &user)?;
    }
    Ok(stale)
}

fn guard_section_overwrite(
    key: &str,
    value: &Value,
    user: &Map<String, Value>,
    force: bool,
    out: &mut CmdOutput,
) -> Result<String, String> {
    let existing = user.get(key);
    let kind = if value.is_object() { "mapping" } else { "list" };
    if key == "model"
        && !force
        && (value.is_array() || (value.is_object() && existing.is_some_and(Value::is_object)))
    {
        return Err(format!(
            "✗ Cannot set 'model' to a {kind} — the bare 'model' shorthand takes a model id, and a container value has no slot there.\n  Set the section's keys individually instead:\n    hermes config set model.provider <provider>\n    hermes config set model.default <model-id>\n  Or replace the whole section deliberately:\n    hermes config set --force model '{{provider: <provider>, default: <model-id>}}'"
        ));
    }
    let Some(Value::Object(existing)) = existing.filter(|_| !key.contains('.')) else {
        return Ok(key.to_owned());
    };
    if key == "model" {
        if force {
            let what = if is_container(value) {
                format!("the given {kind}")
            } else {
                "a scalar".into()
            };
            out.stdout.push(format!(
                "⚠ Replacing entire 'model' section with {what} (discarding {} existing sub-key(s))",
                existing.len()
            ));
            return Ok(key.to_owned());
        }
        out.stdout.push(format!(
            "✓ Redirecting bare 'model' to 'model.default' (preserving {} existing model sub-key(s))",
            existing.len()
        ));
        return Ok("model.default".into());
    }
    if force {
        return Ok(key.to_owned());
    }
    let sub: Vec<&String> = existing.keys().collect();
    let mut err = vec![format!(
        "✗ Cannot set '{key}' to a scalar — '{key}' is a configuration section with {} sub-key(s).",
        sub.len()
    )];
    if !sub.is_empty() {
        err.push(format!(
            "  Sub-keys: {}",
            sub.iter()
                .take(8)
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        if sub.len() > 8 {
            err.push(format!("  ... and {} more", sub.len() - 8));
        }
    }
    err.push("  Use a dotted path to set a specific leaf key:".into());
    err.push(format!("    hermes config set {key}.<sub-key> <value>"));
    err.push("  Or use --force to replace the entire section:".into());
    err.push(format!(
        "    hermes config set --force {key} {}",
        py_repr(value)
    ));
    Err(err.join("\n"))
}

fn is_container(v: &Value) -> bool {
    v.is_object() || v.is_array()
}

fn refuse_container_type_mismatch(
    key: &str,
    value: Value,
    user: &Value,
    force: bool,
) -> Result<Value, String> {
    let Some(expected) = expected_container_type(key, user) else {
        return Ok(value);
    };
    if expected == "list"
        && let Value::String(s) = &value
        && matches!(key, "agent.disabled_toolsets" | "skills.disabled")
    {
        return Ok(json!([s]));
    }
    let ok = if expected == "list" {
        value.is_array()
    } else {
        value.is_object()
    };
    if ok || (expected == "mapping" && force) {
        return Ok(value);
    }
    let got = if value.is_string() {
        "string"
    } else {
        py_type(&value)
    };
    let literal = if expected == "list" {
        "[item, ...]"
    } else {
        "{key: value}"
    };
    Err(format!(
        "✗ Cannot set '{key}': it must be a {expected}, got a {got} — nothing was written.\n  Pass a YAML/JSON literal, e.g.:\n    hermes config set {key} '{literal}'\n  or edit config.yaml directly."
    ))
}

fn unknown_key_notice(key: &str, suggestion: Option<&str>, out: &mut CmdOutput) {
    out.stdout.push(format!(
        "⚠ '{key}' is not a recognized config key — it was saved anyway, but Hermes may not read it."
    ));
    if let Some(s) = suggestion {
        out.stdout.push(format!("  Did you mean: {s}"));
    }
    if split_key_path(key).len() == 1 {
        out.stdout.push(
            "  (Custom top-level keys are supported and bridged to the environment for skills/external tools. Use --force to skip this notice.)"
                .into(),
        );
    } else {
        out.stdout
            .push("  (Use --force to skip this notice.)".into());
    }
}

/// `hermes config set [--force] <key> <value>` (`set_config_value`).
pub fn set_value(home: &Path, key: &str, value: &str, force: bool) -> CmdOutput {
    let mut out = CmdOutput::default();
    if fsutil::managed_system(home).is_some() {
        out.stderr
            .push(fsutil::managed_message(home, "set configuration values"));
        return out;
    }
    let key_repr = py_repr(&Value::String(key.to_owned()));
    if key != key.trim() || key.trim().is_empty() {
        return out.fail(format!(
            "✗ Invalid config key: {key_repr} (empty or surrounding whitespace)."
        ));
    }
    if split_key_path(key).iter().any(String::is_empty) {
        return out.fail(format!(
            "✗ Invalid config key: {key_repr} — contains an empty path segment (leading, trailing, or doubled '.')."
        ));
    }
    if let Some(r) = key_managed_refusal(key, "set") {
        return out.fail(r);
    }
    let env = env_path(home);
    if is_env_config_key(key) || is_env_setting_key(key) {
        let upper = key.to_uppercase();
        if let Some(r) = env_write_refusal(home, &upper, "set") {
            return out.fail(format!("✗ {r}"));
        }
        if let Err(e) = dotenv::save_env_value(home, &upper, value) {
            return out.fail(format!("✗ {e}"));
        }
        if is_env_config_key(key) {
            out.stdout.push(format!("✓ Set {key} in {}", env.display()));
        } else {
            if let Err(e) = drop_config_yaml_copies(home, key) {
                return out.fail(e.to_string());
            }
            out.stdout
                .push(format!("✓ Set {upper} in {}", env.display()));
        }
        return out;
    }
    let legacy_key = legacy_gateway_platforms_key(key);
    let (key, note) = redirect_platform_display_key(key);
    if let Some(n) = note {
        out.stdout.push(n);
    }
    let (is_known, suggestion) = validate_config_key(&key);
    if !is_known
        && !force
        && let Some(s) = &suggestion
    {
        let (ks, ss) = (split_key_path(&key), split_key_path(s));
        if ss.len() < ks.len() && ks[ks.len() - ss.len()..] == ss[..] && validate_config_key(s).0 {
            let mut msg = vec![format!(
                "✗ '{key}' is not a recognized config key — nothing was written."
            )];
            msg.push(format!("  Did you mean: {s}"));
            msg.push(
                "  (Custom top-level keys are supported; use --force to write this path anyway.)"
                    .into(),
            );
            return out.fail(msg.join("\n"));
        }
    }
    if key == "display.language"
        && !value.trim().is_empty()
        && i18n::resolve_language_id(value, home).is_none()
    {
        return out.fail(format!(
            "✗ Unknown language {} for display.language. Available: {}.\n  Install a language pack plugin (hermes plugins install <pack>) or drop <HERMES_HOME>/locales/<id>.yaml to add one.",
            py_repr(&Value::String(value.to_owned())),
            i18n::supported_languages(home).join(", ")
        ));
    }
    let user = match require_readable_before_write(home) {
        Ok(u) => u,
        Err(e) => return out.fail(e.to_string()),
    };
    let coerced = match coerce_set_value(&key, value) {
        Ok(v) => v,
        Err(e) => return out.fail(e),
    };
    let mut user = user;
    if key.trim().to_lowercase().starts_with("model.")
        && let Some(Value::String(m)) = user.get("model").filter(|m| truthy(m)).cloned()
    {
        user.insert("model".into(), json!({"default": m}));
    }
    let mut key = match guard_section_overwrite(&key, &coerced, &user, force, &mut out) {
        Ok(k) => k,
        Err(e) => return out.fail(e),
    };
    let mut user_v = Value::Object(user);
    let coerced = match refuse_container_type_mismatch(&key, coerced, &user_v, force) {
        Ok(v) => v,
        Err(e) => return out.fail(e),
    };
    if let Err(e) = set_nested(&mut user_v, &key, coerced.clone()) {
        return out.fail(format!("✗ {e}"));
    }
    if let Some(lk) = &legacy_key
        && unset_nested(&mut user_v, lk)
    {
        out.stdout
            .push(format!("  (removed the shadowed {lk} duplicate)"));
    }
    let parts = split_key_path(&key);
    if parts.len() == 3
        && parts[0] == "mcp_servers"
        && parts[2] == "enabled"
        && let Some(Value::Object(entry)) =
            locate(&user_v, &parts[..2]).and_then(|s| walk_mut(&mut user_v, &s))
        && entry.shift_remove("disabled").is_some()
    {
        out.stdout
            .push("  (removed the legacy `disabled` key, which would keep the server off)".into());
    }
    if matches!(
        key.trim().to_lowercase().as_str(),
        "model.api_base" | "api_base"
    ) {
        if let Value::Object(m) = user_v {
            user_v = Value::Object(normalize_root_model_keys(m));
        }
        key = "model.base_url".into();
        out.stdout
            .push("  (note: 'api_base' is an alias — saved as model.base_url)".into());
    }
    if let Err(e) = write_user_config(home, user_v.as_object().expect("mapping")) {
        return out.fail(e.to_string());
    }
    if let Some(var) = terminal_config_env_var_for_key(&key).filter(|_| key != "terminal.cwd")
        && let Err(e) = dotenv::save_env_value(home, &var, &terminal_env_value(&coerced))
    {
        out.stderr.push(e);
    }
    if key == "display.skin"
        && let Value::String(s) = &coerced
    {
        let skin = home.join("skins").join(format!("{s}.yaml"));
        if skin.exists() {
            let _ = fs::File::options()
                .append(true)
                .open(&skin)
                .and_then(|f| f.set_modified(std::time::SystemTime::now()));
        }
    }
    if key == "display.language" {
        i18n::reset_cache();
    }
    out.stdout.push(format!(
        "✓ Set {key} = {} in {}",
        py_display(&masked_display_value(&key, &coerced)),
        config_path(home).display()
    ));
    if !is_known && !force {
        unknown_key_notice(&key, suggestion.as_deref(), &mut out);
    }
    out
}

/// Output format of `config get` (`_format_config_get_value`).
pub fn format_get_value(value: &Value, as_json: bool) -> String {
    if as_json {
        return serde_json::to_string(value).unwrap_or_default();
    }
    match value {
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Null => "null".into(),
        Value::Object(_) | Value::Array(_) => yaml_edit::emit(value).trim_end().to_owned(),
        other => py_display(other),
    }
}

/// `hermes config get <key> [--json] [--raw]` (`get_config_value`).
pub fn get_value(home: &Path, key: &str, as_json: bool, raw: bool) -> CmdOutput {
    let mut out = CmdOutput::default();
    let loaded = match load(home) {
        Ok(l) => l,
        Err(e) => return out.fail(e.to_string()),
    };
    let mut shown_key = key.to_owned();
    let value: Option<Value> = if is_env_config_key(key) {
        get_env_value(home, &key.to_uppercase()).map(Value::String)
    } else if is_env_setting_key(key) {
        match get_env_value(home, &key.to_uppercase()) {
            Some(v) => Some(Value::String(v)),
            None => {
                let raw_v = read_config_doc(&config_path(home))
                    .ok()
                    .flatten()
                    .and_then(|m| m.get(key).cloned());
                if raw_v.is_some() {
                    out.stderr.push(format!(
                        "  (note: {key} is a stale top-level config.yaml copy; `hermes config set {key} <value>` moves it to .env, `hermes config unset {key}` removes it)"
                    ));
                }
                raw_v.filter(|v| !v.is_null())
            }
        }
    } else {
        let legacy = legacy_gateway_platforms_key(key);
        let (k, _) = redirect_platform_display_key(key);
        shown_key = k;
        get_nested(&loaded.config.tree, &shown_key)
            .or_else(|| {
                legacy
                    .as_deref()
                    .and_then(|l| get_nested(&loaded.config.tree, l))
            })
            .cloned()
    };
    let Some(mut value) = value else {
        return out.fail(format!("Config key not set: {shown_key}"));
    };
    if !raw && redact_enabled(&loaded.config) {
        value = match maskable_text(&value) {
            Some(t) if is_secret_config_key(&shown_key) && !is_env_placeholder(&t) => {
                Value::String(mask_secret(&t))
            }
            Some(_) => value,
            None => redact_config_value(&value),
        };
    }
    out.stdout.push(format_get_value(&value, as_json));
    let top = split_key_path(&shown_key)[0].clone();
    if known_top_level_keys().contains(&top) {
        let (known, suggestion) = validate_config_key(&shown_key);
        if !known {
            out.stderr.push(format!(
                "⚠ '{shown_key}' is not a recognized config key — Hermes may not read it; the value printed above comes from your config file."
            ));
            if let Some(s) = suggestion {
                out.stderr.push(format!("  Did you mean: {s}"));
            }
        }
    }
    out
}

/// `hermes config unset <key>` (`unset_config_value`).
pub fn unset_value(home: &Path, key: &str) -> CmdOutput {
    let mut out = CmdOutput::default();
    if fsutil::managed_system(home).is_some() {
        out.stderr
            .push(fsutil::managed_message(home, "unset configuration values"));
        return out;
    }
    if let Some(r) = key_managed_refusal(key, "unset") {
        return out.fail(r);
    }
    let env = env_path(home);
    if is_env_config_key(key) || is_env_setting_key(key) {
        let upper = key.to_uppercase();
        if let Some(r) = env_write_refusal(home, &upper, "remove") {
            return out.fail(format!("✗ {r}"));
        }
        let mut found = match dotenv::remove_env_value(home, &upper) {
            Ok(f) => f,
            Err(e) => return out.fail(format!("✗ {e}")),
        };
        if !is_env_config_key(key) {
            match drop_config_yaml_copies(home, key) {
                Ok(d) => found |= d,
                Err(e) => return out.fail(e.to_string()),
            }
        }
        if !found {
            return out.fail(format!("Config key not set: {key}"));
        }
        out.stdout
            .push(format!("✓ Unset {key} from {}", env.display()));
        return out;
    }
    let mut user = match require_readable_before_write(home) {
        Ok(u) => Value::Object(u),
        Err(e) => return out.fail(e.to_string()),
    };
    let legacy = legacy_gateway_platforms_key(key);
    let (key, note) = redirect_platform_display_key(key);
    if let Some(n) = note {
        out.stdout.push(n.replace("saved as", "resolved as"));
    }
    let mut removed = unset_nested(&mut user, &key);
    if let Some(l) = &legacy {
        removed = unset_nested(&mut user, l) || removed;
    }
    let env_var = terminal_config_env_var_for_key(&key).or_else(|| {
        LEFT_CORE_TERMINAL_KEYS
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| (*v).to_owned())
    });
    if let Some(var) = env_var.filter(|_| key != "terminal.cwd") {
        removed = dotenv::remove_env_value(home, &var).unwrap_or(false) || removed;
    }
    if !removed {
        return out.fail(format!("Config key not set: {key}"));
    }
    if let Err(e) = write_user_config(home, user.as_object().expect("mapping")) {
        return out.fail(e.to_string());
    }
    out.stdout.push(format!(
        "✓ Unset {key} from {}",
        config_path(home).display()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_credential_check_handles_multibyte_values() {
        assert!(!is_redacted_credential_value("passé"));
        assert!(!is_redacted_credential_value("toké x"));
        assert!(is_redacted_credential_value("Bearer ***"));
    }

    #[test]
    fn dotted_get_walks_nested_maps() {
        let c = Config {
            tree: serde_json::json!({"memory": {"memory_char_limit": 2200}}),
        };
        assert_eq!(c.get_i64("memory.memory_char_limit"), Some(2200));
        assert_eq!(c.get("memory.missing"), None);
        assert_eq!(c.get("memory.memory_char_limit.deeper"), None);
    }

    #[test]
    fn close_match_follows_difflib() {
        let cands = ["agent", "model", "memory", "display"];
        assert_eq!(
            get_close_match("agnet", cands.iter().copied(), 0.6).as_deref(),
            Some("agent")
        );
        assert_eq!(get_close_match("zzzz", cands.iter().copied(), 0.6), None);
    }

    #[test]
    fn float_coercion_rejects_lossy_literals() {
        assert_eq!(coerce_float("1.5"), Some(1.5));
        assert_eq!(coerce_float("1e3"), Some(1000.0));
        assert_eq!(coerce_float("3.141592653589793238"), None);
        assert_eq!(coerce_float("nan"), None);
        assert_eq!(coerce_float("inf"), None);
    }

    #[test]
    fn redacted_masks_are_detected() {
        for m in [
            "***",
            "sk-p...7890",
            "[REDACTED]",
            "Bearer sk-pro...WXYZ",
            "«redacted:sk-…»",
            "==redacted==",
        ] {
            assert!(is_redacted_credential_value(m), "{m}");
        }
        for real in [
            "sk-proj-abcdef123456",
            "${OPENAI_API_KEY}",
            "hunter2 is long",
        ] {
            assert!(!is_redacted_credential_value(real), "{real}");
        }
    }
}

#[cfg(test)]
mod python_json_tests {
    #[test]
    fn escapes_match_python_json_dumps() {
        // python -c 'import json; print(json.dumps("a\b\f\x7f\x01é"))'
        let v = serde_json::Value::String("a\u{8}\u{c}\u{7f}\u{1}é".into());
        assert_eq!(
            super::python_json_dumps(&v),
            "\"a\\b\\f\\u007f\\u0001\\u00e9\""
        );
    }
}
