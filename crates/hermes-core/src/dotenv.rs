//! `.env` files: python-dotenv grammar (`dotenv/parser.py`, `dotenv/variables.py`), Hermes decoding
//! (`hermes_cli/dotenv_parser.py`), load-time sanitize (`env_loader._sanitize_env_file_if_needed`) and
//! the locked writers `save_env_value` / `remove_env_value` (`hermes_cli/config.py`).

use crate::constants::is_launch_only_env_key;
use crate::env_registry::PASSWORD_ENV;
use crate::fsutil::{self, Mode};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

/// One python-dotenv binding: an assignment, a comment/blank stretch, or an unparseable line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    /// Assigned name (`None` for comments, blanks and errors).
    pub key: Option<String>,
    /// Raw value; `None` for a bare `KEY` line.
    pub value: Option<String>,
    /// Byte range of the binding's source text (leading whitespace included).
    pub span: std::ops::Range<usize>,
    /// True when python-dotenv could not parse the statement.
    pub error: bool,
}

/// Decode `.env` bytes: UTF-16 BOM → UTF-16, else `utf-8-sig`, invalid UTF-8 → latin-1, NULs stripped
/// (`decode_dotenv_bytes`).
pub fn decode(raw: &[u8]) -> String {
    let text = if raw.starts_with(b"\xFF\xFE") || raw.starts_with(b"\xFE\xFF") {
        let le = raw[0] == 0xFF;
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        match String::from_utf16(&units) {
            // newline=None: universal newlines
            Ok(s) => s.replace("\r\n", "\n").replace('\r', "\n"),
            Err(_) => latin1(raw),
        }
    } else {
        let body = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw);
        match std::str::from_utf8(body) {
            Ok(s) => s.to_owned(),
            Err(_) => latin1(body),
        }
    };
    if text.contains('\0') {
        text.replace('\0', "")
    } else {
        text
    }
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| char::from(c)).collect()
}

/// Python `str.isspace` on one char (Unicode whitespace plus `\x1c`-`\x1f`).
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn is_inline_space(c: char) -> bool {
    is_space(c) && c != '\r' && c != '\n'
}

struct Reader<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Reader<'a> {
    fn peek(&self) -> Option<char> {
        self.s[self.pos..].chars().next()
    }
    fn rest(&self) -> &'a str {
        &self.s[self.pos..]
    }
    fn skip_while(&mut self, f: impl Fn(char) -> bool) -> &'a str {
        let start = self.pos;
        let n: usize = self
            .rest()
            .chars()
            .take_while(|&c| f(c))
            .map(char::len_utf8)
            .sum();
        self.pos += n;
        &self.s[start..self.pos]
    }
    /// Quoted value `q((?:\\.|[^q\\])*)q` (DOTALL); `None` when unterminated.
    fn quoted(&mut self, q: char) -> Option<&'a str> {
        let body_start = self.pos + 1;
        let mut it = self.s[body_start..].char_indices();
        while let Some((i, c)) = it.next() {
            if c == '\\' {
                it.next()?;
            } else if c == q {
                self.pos = body_start + i + 1;
                return Some(&self.s[body_start..body_start + i]);
            }
        }
        None
    }
}

fn decode_escapes(s: &str, double: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(&n) = it.peek() else {
            out.push(c);
            break;
        };
        let rep = match n {
            '\\' => Some('\\'),
            '\'' => Some('\''),
            '"' if double => Some('"'),
            'a' if double => Some('\x07'),
            'b' if double => Some('\x08'),
            'f' if double => Some('\x0c'),
            'n' if double => Some('\n'),
            'r' if double => Some('\r'),
            't' if double => Some('\t'),
            'v' if double => Some('\x0b'),
            _ => None,
        };
        match rep {
            Some(r) => {
                out.push(r);
                it.next();
            }
            None => out.push(c),
        }
    }
    out
}

fn parse_binding(r: &mut Reader) -> Binding {
    let start = r.pos;
    let parsed = (|| -> Option<(Option<String>, Option<String>)> {
        r.skip_while(is_space);
        if r.pos >= r.s.len() {
            return Some((None, None));
        }
        // `(?:export[^\S\r\n]+)?`
        if let Some(after) = r.rest().strip_prefix("export") {
            let ws: usize = after
                .chars()
                .take_while(|&c| is_inline_space(c))
                .map(char::len_utf8)
                .sum();
            if ws > 0 {
                r.pos += 6 + ws;
            }
        }
        let key = match r.peek() {
            Some('#') => None,
            Some('\'') => {
                let body = r.rest()[1..].find('\'').filter(|&e| e > 0)?;
                let k = r.rest()[1..1 + body].to_owned();
                r.pos += body + 2;
                Some(k)
            }
            _ => {
                let k = r.skip_while(|c| c != '=' && c != '#' && !is_space(c));
                if k.is_empty() {
                    return None;
                }
                Some(k.to_owned())
            }
        };
        r.skip_while(is_inline_space);
        let value = if r.peek() == Some('=') {
            r.pos += 1;
            let eq_ws = r.skip_while(is_inline_space);
            if !eq_ws.is_empty() && r.peek() == Some('#') {
                Some(String::new())
            } else {
                Some(match r.peek() {
                    Some(q @ ('\'' | '"')) => decode_escapes(r.quoted(q)?, q == '"'),
                    None | Some('\n' | '\r') => String::new(),
                    _ => {
                        let part = r.skip_while(|c| c != '\r' && c != '\n');
                        strip_inline_comment(part)
                            .trim_end_matches(is_space)
                            .to_owned()
                    }
                })
            }
        } else {
            None
        };
        // `(?:[^\S\r\n]*#[^\r\n]*)?`
        let save = r.pos;
        r.skip_while(is_inline_space);
        if r.peek() == Some('#') {
            r.skip_while(|c| c != '\r' && c != '\n');
        } else {
            r.pos = save;
        }
        // `[^\S\r\n]*(?:\r\n|\n|\r|$)`
        r.skip_while(is_inline_space);
        let rest = r.rest();
        if rest.starts_with("\r\n") {
            r.pos += 2;
        } else if rest.starts_with('\n') || rest.starts_with('\r') {
            r.pos += 1;
        } else if !rest.is_empty() {
            return None;
        }
        Some((key, value))
    })();
    match parsed {
        Some((key, value)) => Binding {
            key,
            value,
            span: start..r.pos,
            error: false,
        },
        None => {
            // `[^\r\n]*(?:\r|\n|\r\n)?` from where the statement failed
            r.skip_while(|c| c != '\r' && c != '\n');
            if r.rest().starts_with('\r') || r.rest().starts_with('\n') {
                r.pos += 1;
            }
            Binding {
                key: None,
                value: None,
                span: start..r.pos,
                error: true,
            }
        }
    }
}

/// `re.sub(r"\s+#.*", "", part)`: drop the first whitespace-then-`#` and everything after.
fn strip_inline_comment(part: &str) -> &str {
    let mut prev_space_start: Option<usize> = None;
    for (i, c) in part.char_indices() {
        if is_space(c) {
            prev_space_start.get_or_insert(i);
        } else if c == '#' {
            if let Some(s) = prev_space_start {
                return &part[..s];
            }
        } else {
            prev_space_start = None;
        }
    }
    part
}

/// All bindings of a document in file order (`parse_stream`); a leading BOM is ignored.
pub fn bindings(text: &str) -> Vec<Binding> {
    let offset = if text.starts_with('\u{feff}') { 3 } else { 0 };
    let mut r = Reader {
        s: text,
        pos: offset,
    };
    let mut out = Vec::new();
    while r.pos < text.len() {
        out.push(parse_binding(&mut r));
    }
    out
}

/// `(name, raw value)` assignments, uninterpolated, in file order (`parse_dotenv_text`).
pub fn parse(text: &str) -> Vec<(String, Option<String>)> {
    bindings(text)
        .into_iter()
        .filter_map(|b| Some((b.key?, b.value)))
        .collect()
}

/// One `parse_variables` atom: literal text, or `${name}` / `${name:-default}`.
enum Atom<'a> {
    Lit(&'a str),
    Var(&'a str, Option<&'a str>),
}

/// `_posix_variable`: `\$\{(?P<name>[^}:]*)(?::-(?P<default>[^}]*))?\}`.
fn atoms(value: &str) -> Vec<Atom<'_>> {
    let mut out = Vec::new();
    let rest = value;
    let mut lit_start = 0;
    let mut pos = 0;
    while let Some(i) = rest[pos..].find("${").map(|i| i + pos) {
        let body = &rest[i + 2..];
        let name_end = body.find(['}', ':']).unwrap_or(body.len());
        let after = &body[name_end..];
        let parsed = if let Some(d) = after.strip_prefix(":-") {
            d.find('}').map(|e| (Some(&d[..e]), name_end + 2 + e))
        } else if after.starts_with('}') {
            Some((None, name_end))
        } else {
            None
        };
        match parsed {
            Some((default, close)) => {
                if i > lit_start {
                    out.push(Atom::Lit(&rest[lit_start..i]));
                }
                out.push(Atom::Var(&body[..name_end], default));
                pos = i + 2 + close + 1;
                lit_start = pos;
            }
            None => pos = i + 2,
        }
    }
    if lit_start < rest.len() {
        out.push(Atom::Lit(&rest[lit_start..]));
    }
    out
}

/// Resolve `${NAME}` / `${NAME:-default}` against `lookup` (`Variable.resolve`: unset → default or `""`).
pub fn expand(value: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    for a in atoms(value) {
        match a {
            Atom::Lit(l) => out.push_str(l),
            Atom::Var(name, default) => {
                out.push_str(&lookup(name).unwrap_or_else(|| default.unwrap_or("").to_owned()))
            }
        }
    }
    out
}

/// For each assigned name, the external env vars its final value reads (`outside_env_reads`).
pub fn outside_env_reads(
    assignments: &[(String, Option<String>)],
) -> HashMap<String, std::collections::BTreeSet<String>> {
    let mut outside: HashMap<String, std::collections::BTreeSet<String>> = HashMap::new();
    for (name, value) in assignments {
        let Some(value) = value else { continue };
        let mut reads = std::collections::BTreeSet::new();
        for a in atoms(value) {
            if let Atom::Var(v, _) = a {
                match outside.get(v) {
                    Some(r) => reads.extend(r.iter().cloned()),
                    None => {
                        reads.insert(v.to_owned());
                    }
                }
            }
        }
        outside.insert(name.clone(), reads);
    }
    outside
}

/// Expand assignments against `lookup` and earlier lines (`resolve_dotenv_assignments`). Under
/// `override_`, earlier lines beat `lookup`; bare keys stay `None` without masking `lookup`.
/// Returns first-seen order with the last value of each name.
pub fn resolve(
    assignments: &[(String, Option<String>)],
    lookup: &dyn Fn(&str) -> Option<String>,
    override_: bool,
) -> Vec<(String, Option<String>)> {
    let mut order: Vec<(String, Option<String>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut resolved_values: HashMap<String, String> = HashMap::new();
    for (name, value) in assignments {
        let Some(value) = value else {
            if !index.contains_key(name) {
                index.insert(name.clone(), order.len());
                order.push((name.clone(), None));
            }
            continue;
        };
        let get = |k: &str| {
            if override_ {
                resolved_values.get(k).cloned().or_else(|| lookup(k))
            } else {
                lookup(k).or_else(|| resolved_values.get(k).cloned())
            }
        };
        let val = expand(value, &get);
        resolved_values.insert(name.clone(), val.clone());
        match index.get(name) {
            Some(&i) => order[i].1 = Some(val),
            None => {
                index.insert(name.clone(), order.len());
                order.push((name.clone(), Some(val)));
            }
        }
    }
    order
}

/// Read and resolve one file; missing/unreadable → empty; bare keys dropped (`load_dotenv_dict`).
pub fn load_file(
    path: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
    override_: bool,
) -> Vec<(String, String)> {
    let Ok(raw) = fs::read(path) else {
        return Vec::new();
    };
    resolve(&parse(&decode(&raw)), lookup, override_)
        .into_iter()
        .filter_map(|(k, v)| Some((k, v?)))
        .collect()
}

/// Uninterpolated assignments of a file (`profile_env.load_env_file` input).
pub fn read_file_raw(path: &Path) -> io::Result<Vec<(String, Option<String>)>> {
    Ok(parse(&decode(&fs::read(path)?)))
}

/// Normalize line formatting (`_sanitize_env_lines`): non-comment lines trimmed, `\n` endings.
pub fn sanitize_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    lines
        .map(|line| {
            let raw = line.trim_end_matches(['\r', '\n']);
            let stripped = raw.trim_matches(is_space);
            let kept = if stripped.is_empty() || stripped.starts_with('#') {
                raw
            } else {
                stripped
            };
            format!("{kept}\n")
        })
        .collect()
}

/// Python `readlines()` with universal newlines.
fn split_lines_keepends(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if c == '\n' {
            out.push(&text[start..=i]);
            start = i + 1;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// Pre-sanitize a `.env` before loading (`_sanitize_env_file_if_needed`): UTF-16 rewritten as UTF-8,
/// UTF-32 left alone, NULs stripped, lines normalized. Best effort; atomic rewrite only on change.
pub fn sanitize_file_if_needed(path: &Path) {
    let Ok(raw) = fs::read(path) else { return };
    if raw.starts_with(b"\xFF\xFE\0\0") || raw.starts_with(b"\0\0\xFE\xFF") {
        tracing::warn!(
            "Skipping .env sanitize for {}: UTF-32 BOM detected; leaving file untouched to avoid corruption",
            path.display()
        );
        return;
    }
    let (text, force) = if raw.starts_with(b"\xFF\xFE") || raw.starts_with(b"\xFE\xFF") {
        let le = raw[0] == 0xFF;
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        let Ok(s) = String::from_utf16(&units) else {
            return;
        };
        (s.replace("\r\n", "\n").replace('\r', "\n"), true)
    } else {
        let body = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw);
        let s = String::from_utf8_lossy(body).into_owned();
        if s.starts_with('\u{fffd}') {
            return;
        }
        (s.replace("\r\n", "\n").replace('\r', "\n"), false)
    };
    let original = split_lines_keepends(&text);
    let stripped: Vec<String> = original.iter().map(|l| l.replace('\0', "")).collect();
    let sanitized = sanitize_lines(stripped.iter().map(String::as_str));
    let changed =
        sanitized.len() != original.len() || sanitized.iter().zip(&original).any(|(a, b)| a != b);
    if changed || force {
        let _ = fsutil::atomic_write(path, sanitized.concat().as_bytes(), Mode::Preserve);
    }
}

/// `^[A-Za-z_][A-Za-z0-9_]*$`.
pub fn is_env_name(key: &str) -> bool {
    let b = key.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

const DENY_PREFIXES: &[&str] = &["LD_", "DYLD_", "GIT_CONFIG_"];
const DENYLIST: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DEBUG",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "DYLD_FALLBACK_FRAMEWORK_PATH",
    "PYTHONPATH",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "PYTHONUSERBASE",
    "PYTHONEXECUTABLE",
    "PYTHONNOUSERSITE",
    "PYTHONBREAKPOINT",
    "PYTHONCASEOK",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "RUBYOPT",
    "RUBYLIB",
    "CLASSPATH",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "GOFLAGS",
    "RUSTFLAGS",
    "PATH",
    "SHELL",
    "BROWSER",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "MANPAGER",
    "GIT_SSH_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_SHELL",
    "GIT_SSH",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SUDO_ASKPASS",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_EXTERNAL_DIFF",
    "GIT_PROXY_COMMAND",
    "GIT_TEMPLATE_DIR",
    "GIT_DIR",
    "BASH_ENV",
    "ENV",
    "ZDOTDIR",
    "PROMPT_COMMAND",
    "VIMINIT",
    "EXINIT",
    "HERMES_HOME",
    "HERMES_PROFILE",
    "HERMES_CONFIG",
    "HERMES_ENV",
    "HERMES_CONFIG_PATH",
    "HERMES_ENV_PATH",
    "HERMES_OPTIONAL_MCPS",
    "HERMES_YOLO_MODE",
    "HERMES_ACCEPT_HOOKS",
    "HERMES_REDACT_SECRETS",
    "HERMES_INTERACTIVE",
    "HERMES_EXEC_ASK",
    "HERMES_GATEWAY_SESSION",
    "HERMES_CRON_SESSION",
    "HERMES_SINGLE_QUERY_SESSION",
    "HERMES_SESSION_KEY",
    "HERMES_SESSION_PLATFORM",
];

fn policy_name(key: &str) -> String {
    if cfg!(windows) {
        key.to_uppercase()
    } else {
        key.to_owned()
    }
}

/// Name check before a persistence write (`validate_env_var_name_for_write`).
pub fn validate_name_for_write(key: &str) -> Result<(), String> {
    if !is_env_name(key) {
        return Err(format!("Invalid environment variable name: '{key}'"));
    }
    let p = policy_name(key);
    if DENYLIST.contains(&p.as_str())
        || is_launch_only_env_key(&p)
        || DENY_PREFIXES.iter().any(|d| p.starts_with(d))
    {
        return Err(format!(
            "Environment variable '{key}' is on the writer denylist. Names that influence subprocess execution (LD_PRELOAD, PYTHONPATH, PATH, EDITOR, ...) or Hermes runtime location and security policy (HERMES_HOME, HERMES_YOLO_MODE, ...) cannot be persisted via the env writer. If you really need this, edit ~/.hermes/.env directly."
        ));
    }
    Ok(())
}

fn is_password_env(key: &str) -> bool {
    PASSWORD_ENV
        .binary_search(&key.to_uppercase().as_str())
        .is_ok()
}

/// The value `save_env_value` persists (`normalize_env_value_for_write`): no CR/LF/NUL/C0 (TAB kept
/// except for credentials), no DEL/NEL/LS/PS; credentials also lose non-ASCII (with a warning) and
/// redacted display masks are refused.
pub fn normalize_value_for_write(key: &str, value: &str) -> Result<String, String> {
    let upper = key.to_uppercase();
    let credential = is_password_env(key)
        || ["_API_KEY", "_TOKEN", "_SECRET"]
            .iter()
            .any(|s| upper.ends_with(s));
    let v: String = value
        .chars()
        .filter(|&c| {
            (c >= ' ' || (c == '\t' && !credential))
                && !matches!(c, '\x7f' | '\u{85}' | '\u{2028}' | '\u{2029}')
        })
        .collect();
    if crate::config::is_credential_env_name(key) && crate::config::is_redacted_credential_value(&v)
    {
        return Err(format!(
            "Refusing to save {upper}: the value is a redacted display mask, not the credential. Enter the real secret (or leave it unchanged)."
        ));
    }
    if credential && !v.is_ascii() {
        let clean: String = v.chars().filter(char::is_ascii).collect();
        eprintln!(
            "  Warning: {key} contained {} non-ASCII character(s); they were removed before saving.",
            v.chars().count() - clean.chars().count()
        );
        return Ok(clean);
    }
    Ok(v)
}

/// Quote a value with `#`, quotes or whitespace (`_quote_env_value`).
pub fn quote_value(value: &str) -> String {
    if value.is_empty()
        || !value
            .chars()
            .any(|c| c == '#' || c == '"' || c == '\'' || is_space(c))
    {
        return value.to_owned();
    }
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// True when a line assigns `key`: `KEY=`, `export KEY=`, `KEY = v` (`_env_line_defines_key`).
pub fn line_defines_key(line: &str, key: &str) -> bool {
    let mut s = line.trim_matches(is_space);
    if let Some(rest) = s.strip_prefix("export ") {
        s = rest.trim_start_matches(is_space);
    }
    match s.split_once('=') {
        Some((k, _)) => policy_name(k.trim_matches(is_space)) == policy_name(key),
        None => false,
    }
}

/// Lock `<env>.lock` for a read-modify-write (`_env_write_lock`, 15 s).
pub fn write_lock(env_path: &Path) -> io::Result<fsutil::FileLock> {
    let mut lock = env_path.as_os_str().to_owned();
    lock.push(".lock");
    fsutil::lock_exclusive(
        Path::new(&lock),
        Duration::from_secs(15),
        &format!(
            "Timed out waiting for the environment file lock ({})",
            env_path.display()
        ),
    )
}

fn read_lines(env_path: &Path) -> io::Result<Vec<String>> {
    let raw = fs::read(env_path)?;
    let body = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw);
    let text = String::from_utf8_lossy(body)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    Ok(sanitize_lines(split_lines_keepends(&text).into_iter()))
}

fn write_lines(env_path: &Path, home: &Path, data: &str, preserve_mode: bool) -> io::Result<()> {
    let existed = env_path.exists();
    fsutil::atomic_write(
        env_path,
        data.as_bytes(),
        if preserve_mode {
            Mode::Preserve
        } else {
            Mode::Force(0o600)
        },
    )?;
    if !(preserve_mode && existed) {
        fsutil::secure_file(env_path, home);
    }
    Ok(())
}

/// Set `key` in `<home>/.env` (`save_env_value`): validate, normalize, lock, replace the defining
/// line in place or append, atomic write (mode kept; new file 0600). Returns the stored value;
/// the caller publishes it to its environment/scope.
pub fn save_env_value(home: &Path, key: &str, value: &str) -> Result<String, String> {
    if let Some(r) = crate::config::env_write_refusal(home, key, "set") {
        return Err(r);
    }
    validate_name_for_write(key)?;
    let value = normalize_value_for_write(key, value)?;
    let env_path = home.join(".env");
    let s = |e: io::Error| e.to_string();
    fs::create_dir_all(home).map_err(s)?;
    let _lock = write_lock(&env_path).map_err(s)?;
    let existed = env_path.exists();
    let mut lines = if existed {
        read_lines(&env_path).map_err(s)?
    } else {
        Vec::new()
    };
    let entry = format!("{key}={}\n", quote_value(&value));
    match lines.iter().position(|l| line_defines_key(l, key)) {
        Some(i) => lines[i] = entry,
        None => lines.push(entry),
    }
    write_lines(&env_path, home, &lines.concat(), existed).map_err(s)?;
    Ok(value)
}

/// Remove `key` from `<home>/.env` (`remove_env_value`); `Ok(true)` when it was present. Files with
/// multi-line quoted values (or a quoted name) lose whole python-dotenv assignments, others whole lines.
pub fn remove_env_value(home: &Path, key: &str) -> Result<bool, String> {
    if let Some(r) = crate::config::env_write_refusal(home, key, "remove") {
        return Err(r);
    }
    if !is_env_name(key) {
        return Err(format!("Invalid environment variable name: '{key}'"));
    }
    let env_path = home.join(".env");
    if !env_path.exists() {
        return Ok(false);
    }
    let s = |e: io::Error| e.to_string();
    let _lock = write_lock(&env_path).map_err(s)?;
    let raw = fs::read(&env_path).map_err(s)?;
    if let Some(found) = remove_whole_assignments(&env_path, home, &raw, key)? {
        return Ok(found);
    }
    let lines = read_lines(&env_path).map_err(s)?;
    let kept: Vec<&String> = lines.iter().filter(|l| !line_defines_key(l, key)).collect();
    if kept.len() == lines.len() {
        return Ok(false);
    }
    let data: String = kept.into_iter().map(String::as_str).collect();
    write_lines(&env_path, home, &data, true).map_err(s)?;
    Ok(true)
}

/// `remove_whole_dotenv_assignments`: `None` when the file has no multi-line value and no quoted
/// name for `key` (line-by-line removal is exact then).
fn remove_whole_assignments(
    env_path: &Path,
    home: &Path,
    raw: &[u8],
    key: &str,
) -> Result<Option<bool>, String> {
    let latin = latin1(raw);
    let latin = latin.strip_prefix("\u{ef}\u{bb}\u{bf}").unwrap_or(&latin);
    let bs = bindings(latin);
    let multiline = bs.iter().any(|b| {
        b.key.is_some() && !b.error && latin[b.span.clone()].trim_matches(is_space).contains('\n')
    });
    let quoted_name = bs.iter().any(|b| {
        b.key.as_deref() == Some(key) && !b.error && {
            let t = latin[b.span.clone()].trim_matches(is_space);
            t.strip_prefix("export")
                .unwrap_or(t)
                .trim_start_matches(is_space)
                .starts_with('\'')
        }
    });
    if !multiline && !quoted_name {
        return Ok(None);
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        if bs.iter().any(|b| b.key.as_deref() == Some(key) && !b.error) {
            return Err(format!(
                "{} is not UTF-8 text, so {key} cannot be removed from it safely: remove it there by hand",
                env_path.display()
            ));
        }
        return Ok(Some(false));
    };
    let (bom, body) = match text.strip_prefix('\u{feff}') {
        Some(b) => ("\u{feff}", b),
        None => ("", text),
    };
    let mut kept = String::from(bom);
    let mut found = false;
    for b in bindings(body) {
        let src = &body[b.span.clone()];
        if b.key.as_deref() == Some(key) && !b.error {
            let lead_len = src.len() - src.trim_start_matches(is_space).len();
            let lead = &src[..lead_len];
            kept.push_str(&lead[..lead.rfind('\n').map_or(0, |i| i + 1)]);
            found = true;
        } else {
            kept.push_str(src);
        }
    }
    if found {
        write_lines(env_path, home, &kept, true).map_err(|e| e.to_string())?;
    }
    Ok(Some(found))
}

/// Names whose non-ASCII is stripped after load (`_CREDENTIAL_SUFFIXES`).
const CREDENTIAL_SUFFIXES: &[&str] = &["_API_KEY", "_TOKEN", "_SECRET", "_KEY"];

/// The env assignments `load_hermes_dotenv` publishes for `home`, in order: `.env` (override),
/// `.op.env` (no override, only without `OP_SERVICE_ACCOUNT_TOKEN`), then `<managed_dir>/.env`
/// (override). `${VAR}` resolves against `base` (the pre-dotenv environment) plus earlier layers.
/// Launch-only keys are skipped with a warning; credential values lose non-ASCII.
pub fn hermes_dotenv_assignments(
    home: &Path,
    managed_dir: Option<&Path>,
    base: &HashMap<String, String>,
) -> Vec<(String, String)> {
    let mut env = base.clone();
    let mut out: Vec<(String, String)> = Vec::new();
    let user_env = home.join(".env");
    if user_env.exists() {
        sanitize_file_if_needed(&user_env);
    }
    let layer = |path: &Path,
                 override_: bool,
                 env: &mut HashMap<String, String>,
                 out: &mut Vec<(String, String)>| {
        let snapshot = env.clone();
        let lookup = |k: &str| snapshot.get(k).cloned();
        for (name, value) in load_file(path, &lookup, override_) {
            if !override_ && env.contains_key(&name) {
                continue;
            }
            if is_launch_only_env_key(&name) {
                tracing::warn!(
                    "Ignoring launch-only key {name} from dotenv {}",
                    path.display()
                );
                continue;
            }
            let value = clean_credential(&name, value);
            env.insert(name.clone(), value.clone());
            out.push((name, value));
        }
    };
    layer(&user_env, true, &mut env, &mut out);
    let op_env = home.join(".op.env");
    if op_env.exists()
        && env
            .get("OP_SERVICE_ACCOUNT_TOKEN")
            .is_none_or(String::is_empty)
    {
        layer(&op_env, false, &mut env, &mut out);
    }
    if let Some(dir) = managed_dir {
        layer(&dir.join(".env"), true, &mut env, &mut out);
    }
    out
}

fn clean_credential(key: &str, value: String) -> String {
    if value.is_ascii() || !CREDENTIAL_SUFFIXES.iter().any(|s| key.ends_with(s)) {
        return value;
    }
    let clean: String = value.chars().filter(char::is_ascii).collect();
    let stripped = value.chars().count() - clean.chars().count();
    eprintln!(
        "  Warning: {key} contained {stripped} non-ASCII character{} — stripped so the key can be sent as an HTTP header.",
        if stripped == 1 { "" } else { "s" }
    );
    clean
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_handles_defaults_and_unterminated_refs() {
        let get = |k: &str| (k == "A").then(|| "1".to_owned());
        assert_eq!(expand("x${A}y", &get), "x1y");
        assert_eq!(expand("${B:-dflt}", &get), "dflt");
        assert_eq!(expand("${B}", &get), "");
        assert_eq!(expand("${A:-z}", &get), "1");
        assert_eq!(expand("${A", &get), "${A");
        assert_eq!(expand("$A", &get), "$A");
    }

    #[test]
    fn strip_inline_comment_needs_whitespace() {
        assert_eq!(strip_inline_comment("b # note"), "b");
        assert_eq!(strip_inline_comment("b#c"), "b#c");
        assert_eq!(strip_inline_comment("b#c #d"), "b#c");
    }
}
