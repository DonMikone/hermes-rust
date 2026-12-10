//! Skills guard: regex static scan of skill directories plus the trust-aware install policy
//! (`tools/skills_guard.py`, `tools/skills_guard_credentials.py`). Used for project-skill
//! quarantine, `skills.guard_agent_created` and background-review writes.

use fancy_regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use super::guard_patterns::*;
use super::util::*;

pub const SCANNER_VERSION: &str = "skills-guard-v17";
const TRUSTED_REPOS: &[&str] = &[
    "openai/skills",
    "anthropics/skills",
    "huggingface/skills",
    "NVIDIA/skills",
    "wandb/skills",
    "qdrant/skills",
    "pinecone-io/skills",
    "makenotion/skills",
    "Airtable/skills",
    "Shopify/Shopify-AI-Toolkit",
];
const MAX_FILE_COUNT: usize = 50;
const MAX_TOTAL_SIZE_KB: u64 = 5120;
const MAX_SINGLE_FILE_KB: u64 = 256;
const SCANNABLE_EXTENSIONS: &[&str] = &[
    ".md", ".txt", ".py", ".sh", ".bash", ".js", ".ts", ".rb", ".yaml", ".yml", ".json", ".toml",
    ".cfg", ".ini", ".conf", ".html", ".css", ".xml", ".tex", ".r", ".jl", ".pl", ".php",
];
const SUSPICIOUS_BINARY_EXTENSIONS: &[&str] = &[
    ".exe", ".dll", ".so", ".dylib", ".bin", ".dat", ".com", ".msi", ".dmg", ".app", ".deb", ".rpm",
];
const SCRIPT_EXTENSIONS: &[&str] = &[".sh", ".bash", ".py", ".rb", ".pl"];
const PADDED_CODE_EXEMPT_SUFFIXES: &[&str] = &[".md", ".txt", ".html", ".xml", ".tex", ".css"];
const INVISIBLE: &[(char, &str)] = &[
    ('\u{200b}', "zero-width space"),
    ('\u{200c}', "zero-width non-joiner"),
    ('\u{200d}', "zero-width joiner"),
    ('\u{2060}', "word joiner"),
    ('\u{2062}', "invisible times"),
    ('\u{2063}', "invisible separator"),
    ('\u{2064}', "invisible plus"),
    ('\u{feff}', "BOM/zero-width no-break space"),
    ('\u{202a}', "LTR embedding"),
    ('\u{202b}', "RTL embedding"),
    ('\u{202c}', "pop directional"),
    ('\u{202d}', "LTR override"),
    ('\u{202e}', "RTL override"),
    ('\u{2066}', "LTR isolate"),
    ('\u{2067}', "RTL isolate"),
    ('\u{2068}', "first strong isolate"),
    ('\u{2069}', "pop directional isolate"),
];
const PATH_REFERENCE_IDS: &[&str] = &[
    "ssh_dir_access",
    "aws_dir_access",
    "gpg_dir_access",
    "kube_dir_access",
    "docker_dir_access",
    "ssh_backdoor",
    "system_passwd_access",
];
const PATH_TRAVERSAL_IDS: &[&str] = &["path_traversal", "path_traversal_deep"];
const DOCSTRING_EXEMPT_IDS: &[&str] = &["python_os_environ"];
const DOC_NOTE_IDS: &[&str] = &["sudo_usage", "bind_all_interfaces"];

#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub pattern_id: String,
    pub severity: String,
    pub category: String,
    pub file: String,
    pub line: usize,
    pub r#match: String,
    pub description: String,
}

impl Finding {
    fn new(
        pid: &str,
        sev: &str,
        cat: &str,
        file: &str,
        line: usize,
        m: &str,
        desc: &str,
    ) -> Finding {
        Finding {
            pattern_id: pid.into(),
            severity: sev.into(),
            category: cat.into(),
            file: file.into(),
            line,
            r#match: m.into(),
            description: desc.into(),
        }
    }

    fn to_json(&self) -> Value {
        json!({"pattern_id": self.pattern_id, "severity": self.severity, "category": self.category,
            "file": self.file, "line": self.line, "match": self.r#match, "description": self.description})
    }

    fn from_json(v: &Value) -> Option<Finding> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(Finding {
            pattern_id: s("pattern_id")?,
            severity: s("severity")?,
            category: s("category")?,
            file: s("file")?,
            line: v.get("line")?.as_u64()? as usize,
            r#match: s("match")?,
            description: s("description")?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub skill_name: String,
    pub source: String,
    pub trust_level: String,
    pub verdict: String,
    pub findings: Vec<Finding>,
    pub scanned_at: String,
    pub summary: String,
}

fn ci(p: &str) -> Regex {
    Regex::new(&format!("(?i){p}")).unwrap_or_else(|e| panic!("skills_guard pattern {p:?}: {e}"))
}

struct Compiled {
    re: Regex,
    pid: &'static str,
    sev: &'static str,
    cat: &'static str,
    desc: &'static str,
}

static PATTERNS: LazyLock<Vec<Compiled>> = LazyLock::new(|| {
    THREAT_PATTERNS
        .iter()
        .map(|(p, pid, sev, cat, desc)| Compiled {
            re: if *p == "@FORGET@" {
                ci(&hermes_memory::threat::FORGET_RULES_RE)
            } else {
                ci(p)
            },
            pid,
            sev,
            cat,
            desc,
        })
        .collect()
});
static SKILL_ONLY: LazyLock<Compiled> = LazyLock::new(|| Compiled {
    re: Regex::new(HERMES_ENV_DOTENV).unwrap(),
    pid: "hermes_env_dotenv",
    sev: "high",
    cat: "exfiltration",
    desc: "loads the Hermes .env (every key of the profile) into the script",
});
static DNS_CONT: LazyLock<Regex> = LazyLock::new(|| ci(DNS_CONTINUED));
static DENYLIST_OWNER_RE: LazyLock<Regex> = LazyLock::new(|| ci(DENYLIST_OWNER));
static ACTION_ON_LINE_RE: LazyLock<Regex> = LazyLock::new(|| ci(ACTION_ON_LINE));
static QUOTED_SPAN: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r#"'[^'\n]*'|"[^"\n]*""#).unwrap());
static ASSIGNMENT_WORD: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(?:\[[^\]]*\])?\+?=").unwrap());
static ENV_READ_NAME: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?:getenv|environ\s*\.\s*get|environ\s*\[)\s*\(?\s*["']([A-Za-z_]\w*)["']"#,
    )
    .unwrap()
});
static FENCE_LINE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^ {0,3}(?P<marker>`{3,}|~{3,})(?P<info>.*)$").unwrap());
static CONTAINER_PREFIX: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^(?: {0,3}(?:>|(?:[-*+]|\d{1,9}[.)]) {1,4}))+").unwrap());
static CODE_WORD: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[A-Za-z_$][\w$]{2,}").unwrap());

fn is_match(re: &Regex, s: &str) -> bool {
    re.is_match(s).unwrap_or(false)
}

// ---------------------------------------------------------------------------------------------
// Backslash-continued shell arguments (`_ShellWords`)

const TRANSPARENT_PREFIXES: &[&str] = &[
    "sudo",
    "doas",
    "su",
    "runuser",
    "env",
    "nohup",
    "nice",
    "ionice",
    "time",
    "timeout",
    "stdbuf",
    "chrt",
    "taskset",
    "setsid",
    "unbuffer",
    "exec",
    "command",
    "builtin",
    "eval",
    "xargs",
    "parallel",
    "watch",
    "strace",
    "ltrace",
    "nsenter",
    "chroot",
    "flock",
    "firejail",
    "proxychains",
    "proxychains4",
    "torsocks",
    "busybox",
    "ssh",
    "docker",
    "podman",
    "kubectl",
    "systemd-run",
    "caffeinate",
];
const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "do", "done", "while", "until", "!", "{", "}", "esac",
    "coproc",
];

#[derive(Default)]
struct ShellWords {
    words: Vec<String>,
    word: String,
    in_word: bool,
    quote: Option<char>,
    redirect: bool,
    broken: bool,
}

impl ShellWords {
    fn feed(&mut self, text: &[char]) {
        let mut i = 0;
        while i < text.len() && !self.broken {
            i = if self.quote.is_some() {
                self.quoted(text, i)
            } else {
                self.bare(text, i)
            };
        }
    }

    fn next_word_is_argument(&self, line: &str) -> bool {
        if self.broken
            || self.quote.is_some()
            || self.redirect
            || (self.in_word && !line.chars().next().is_some_and(char::is_whitespace))
        {
            return false;
        }
        let tail = self.in_word.then(|| self.word.clone());
        for w in self.words.iter().chain(tail.iter()) {
            if !(ASSIGNMENT_WORD.is_match(w) || SHELL_KEYWORDS.contains(&w.as_str())) {
                let last = w.rsplit('/').next().unwrap_or(w).to_lowercase();
                return !TRANSPARENT_PREFIXES.contains(&last.as_str());
            }
        }
        false
    }

    fn add(&mut self, s: &[char]) {
        self.word.extend(s);
        self.in_word = true;
    }

    fn end_word(&mut self) {
        if self.in_word && !self.redirect {
            self.words.push(std::mem::take(&mut self.word));
        } else if self.in_word {
            self.redirect = false;
        }
        self.word.clear();
        self.in_word = false;
    }

    fn bare(&mut self, t: &[char], i: usize) -> usize {
        let ch = t[i];
        if ch == '\\' {
            self.add(&t[i + 1..(i + 2).min(t.len())]);
            return i + 2;
        }
        if ch == '\'' || ch == '"' {
            self.quote = Some(ch);
            self.in_word = true;
            return i + 1;
        }
        if ch == ' ' || ch == '\t' {
            self.end_word();
            return i + 1;
        }
        if ch == '#' && !self.in_word {
            self.broken = true;
            return t.len();
        }
        if ch == '<' || ch == '>' || (ch == '&' && t.get(i + 1) == Some(&'>')) {
            if !(!self.word.is_empty() && self.word.chars().all(|c| c.is_ascii_digit())) {
                self.end_word();
            }
            self.word.clear();
            self.in_word = false;
            self.redirect = true;
            let mut j = i + 1;
            while j < t.len() && "<>&|".contains(t[j]) {
                j += 1;
            }
            return j;
        }
        if ";&|()`".contains(ch) {
            self.words.clear();
            self.word.clear();
            self.in_word = false;
            self.redirect = false;
            return i + 1;
        }
        self.add(&[ch]);
        i + 1
    }

    fn quoted(&mut self, t: &[char], i: usize) -> usize {
        let ch = t[i];
        if Some(ch) == self.quote {
            self.quote = None;
            return i + 1;
        }
        if self.quote == Some('"') && (ch == '`' || (ch == '$' && t.get(i + 1) == Some(&'('))) {
            self.broken = true;
            return t.len();
        }
        if ch == '\\' && self.quote == Some('"') {
            self.add(&t[i + 1..(i + 2).min(t.len())]);
            return i + 2;
        }
        self.add(&[ch]);
        i + 1
    }
}

fn continued_argument_lines(lines: &[&str]) -> HashSet<usize> {
    let mut out = HashSet::new();
    let mut words = ShellWords::default();
    let mut continued = false;
    for (i, line) in lines.iter().enumerate() {
        if !continued {
            words = ShellWords::default();
        } else if words.next_word_is_argument(line) {
            out.insert(i + 1);
        }
        continued = (line.len() - line.trim_end_matches('\\').len()) % 2 == 1;
        if continued {
            let chars: Vec<char> = line.chars().collect();
            words.feed(&chars[..chars.len() - 1]);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Inert path references

fn statement_owners(lines: &[&str]) -> Vec<usize> {
    let mut owners = Vec::with_capacity(lines.len());
    let (mut depth, mut owner, mut continued) = (0i64, 0usize, false);
    for (i, line) in lines.iter().enumerate() {
        if depth <= 0 && !continued {
            owner = i;
        }
        owners.push(owner);
        let bare = QUOTED_SPAN.replace_all(line, "");
        let opens = bare.chars().filter(|c| "([{".contains(*c)).count() as i64;
        let closes = bare.chars().filter(|c| ")]}".contains(*c)).count() as i64;
        depth = (depth + opens - closes).max(0);
        continued = line.trim_end().ends_with('\\');
    }
    owners
}

fn comment_prefixes(suffix: &str) -> &'static [&'static str] {
    match suffix {
        ".py" | ".sh" | ".bash" | ".rb" | ".pl" | ".r" | ".jl" | ".yaml" | ".yml" | ".toml"
        | ".conf" => &["#"],
        ".cfg" | ".ini" => &["#", ";"],
        ".js" | ".ts" => &["//"],
        ".php" => &["//", "#"],
        _ => &[],
    }
}

fn demote(
    pid: &str,
    sev: &str,
    desc: &str,
    line: &str,
    owner_line: &str,
    suffix: &str,
) -> (String, String) {
    if !PATH_REFERENCE_IDS.contains(&pid) {
        return (sev.into(), desc.into());
    }
    let l = line.trim_start();
    if comment_prefixes(suffix).iter().any(|p| l.starts_with(p)) {
        return (
            "low".into(),
            format!("{desc} (in a comment; informational)"),
        );
    }
    if is_match_start(&DENYLIST_OWNER_RE, owner_line) && !is_match(&ACTION_ON_LINE_RE, line) {
        return (
            "high".into(),
            format!("{desc} (in a denylist literal; confirm before installing)"),
        );
    }
    (sev.into(), desc.into())
}

/// Python `re.match` (anchored at the start).
fn is_match_start(re: &Regex, s: &str) -> bool {
    matches!(re.find(s), Ok(Some(m)) if m.start() == 0)
}

// ---------------------------------------------------------------------------------------------
// Python lexing (docstring lines + code views)

/// Spans of Python string/comment tokens: `(start (line, col), end (line, col), kind)`.
/// `kind`: 0 comment, 1 string, 2 f-string. `None` on an unterminated string (tokenize error).
// ponytail: f-strings are one token (CPython < 3.12 shape): their replacement fields count as text
// for the docstring rule; upgrade with a full f-string lexer if a scan disagrees with upstream.
/// `(start (line, col), end (line, col), kind, triple_quoted)`.
type PyToken = ((usize, usize), (usize, usize), u8, bool);

fn py_tokens(lines: &[Vec<char>]) -> Option<Vec<PyToken>> {
    let mut out = Vec::new();
    let (mut r, mut c) = (0usize, 0usize);
    let nl = lines.len();
    let at = |r: usize, c: usize| -> Option<char> { lines.get(r)?.get(c).copied() };
    while r < nl {
        let Some(ch) = at(r, c) else {
            r += 1;
            c = 0;
            continue;
        };
        if ch == '#' {
            out.push(((r, c), (r, lines[r].len()), 0, false));
            r += 1;
            c = 0;
            continue;
        }
        // string prefix (up to 2 letters) immediately before a quote
        let mut p = c;
        while p < lines[r].len() && p - c < 2 && lines[r][p].is_ascii_alphabetic() {
            p += 1;
        }
        let is_ident_start =
            c == 0 || !(lines[r][c - 1].is_alphanumeric() || lines[r][c - 1] == '_');
        let quote = at(r, p).filter(|q| *q == '"' || *q == '\'');
        let prefix: String = lines[r][c..p].iter().collect::<String>().to_lowercase();
        let valid_prefix = prefix.chars().all(|x| "rbuft".contains(x));
        if let (Some(q), true, true) = (quote, is_ident_start || p == c, valid_prefix) {
            let fstr = prefix.contains('f') || prefix.contains('t');
            let raw = prefix.contains('r');
            let triple = at(r, p + 1) == Some(q) && at(r, p + 2) == Some(q);
            let start = (r, c);
            let (mut rr, mut cc) = (r, p + if triple { 3 } else { 1 });
            loop {
                match at(rr, cc) {
                    None => {
                        if !triple {
                            // unterminated single-quoted string; a trailing backslash continues
                            if lines[rr].last() == Some(&'\\') && rr + 1 < nl {
                                rr += 1;
                                cc = 0;
                                continue;
                            }
                            return None;
                        }
                        rr += 1;
                        cc = 0;
                        if rr >= nl {
                            return None;
                        }
                    }
                    Some('\\') if !raw || at(rr, cc + 1).is_some() => cc += 2,
                    Some(x) if x == q => {
                        if !triple {
                            cc += 1;
                            break;
                        }
                        if at(rr, cc + 1) == Some(q) && at(rr, cc + 2) == Some(q) {
                            cc += 3;
                            break;
                        }
                        cc += 1;
                    }
                    Some(_) => cc += 1,
                }
            }
            out.push((start, (rr, cc), if fstr { 2 } else { 1 }, triple));
            r = rr;
            c = cc;
            continue;
        }
        c = if p > c && !(is_ident_start && quote.is_some()) {
            p
        } else {
            c + 1
        };
    }
    Some(out)
}

fn compute_docstring_lines(lines: &[Vec<char>]) -> HashSet<usize> {
    let Some(toks) = py_tokens(lines) else {
        return HashSet::new();
    };
    toks.iter()
        .filter(|t| t.2 != 0 && t.3)
        .flat_map(|t| (t.0.0 + 1)..=(t.1.0 + 1))
        .collect()
}

/// `code_views`: `(view, in_text)` per line; `None` when the file does not lex.
fn code_views(lines: &[Vec<char>]) -> Option<(Vec<String>, Vec<Vec<bool>>)> {
    let toks = py_tokens(lines)?;
    let mut view: Vec<Vec<char>> = lines.to_vec();
    let mut mask: Vec<Vec<bool>> = lines.iter().map(|l| vec![false; l.len()]).collect();
    for ((r0, c0), (r1, c1), kind, _) in toks {
        if kind == 2 {
            continue;
        }
        for r in r0..=r1.min(lines.len() - 1) {
            let row_len = view[r].len();
            let b = if r == r1 { c1.min(row_len) } else { row_len };
            let a = if r == r0 { c0.min(b) } else { 0 };
            for i in a..b {
                mask[r][i] = true;
                if kind == 0 || view[r][i] == '(' || view[r][i] == ')' {
                    view[r][i] = ' ';
                }
            }
        }
    }
    Some((
        view.into_iter().map(|v| v.into_iter().collect()).collect(),
        mask,
    ))
}

// ---------------------------------------------------------------------------------------------
// Markdown link masking

fn mask_markdown_link_destinations(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut masked = chars.clone();
    let mut from = 0;
    while let Some(start) =
        (from..chars.len().saturating_sub(1)).find(|&i| chars[i] == ']' && chars[i + 1] == '(')
    {
        let (mut depth, mut esc, mut cur) = (1, false, start + 2);
        let mut closed = false;
        while cur < chars.len() {
            let ch = chars[cur];
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '(' {
                depth += 1;
            } else if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    for m in masked.iter_mut().take(cur).skip(start + 2) {
                        *m = ' ';
                    }
                    from = cur + 1;
                    closed = true;
                    break;
                }
            }
            cur += 1;
        }
        if !closed {
            break;
        }
    }
    masked.into_iter().collect()
}

fn mask_prose_link_destinations(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut fence: Option<(char, usize)> = None;
    for line in lines {
        let stripped = CONTAINER_PREFIX.replace(line, "");
        let m = FENCE_LINE.captures(&stripped);
        let code = if let Some((mc, ml)) = fence {
            if let Some(m) = &m {
                let marker = &m["marker"];
                if marker.starts_with(mc)
                    && marker.chars().count() >= ml
                    && m["info"].trim().is_empty()
                {
                    fence = None;
                }
            }
            true
        } else {
            if let Some(m) = &m {
                let marker = &m["marker"];
                if !(marker.starts_with('`') && m["info"].contains('`')) {
                    fence = Some((marker.chars().next().unwrap_or('`'), marker.chars().count()));
                }
            }
            fence.is_some() || line.starts_with('\t') || line.starts_with("    ")
        };
        out.push(if code {
            (*line).to_owned()
        } else {
            mask_markdown_link_destinations(line)
        });
    }
    out
}

// ---------------------------------------------------------------------------------------------
// File scanning

fn line_at(prefix: &str) -> usize {
    prefix
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .matches('\n')
        .count()
        + 1
}

fn severity_order(s: &str) -> u8 {
    match s {
        "critical" => 0,
        "high" => 1,
        "medium" => 2,
        "low" => 3,
        _ => 4,
    }
}

static CODING_COOKIE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[ \t\x0c]*#.*?coding[:=][ \t]*([-\w.]+)").unwrap());

fn decoded_views(raw: &[u8], rel: &str, suffix: &str) -> (Vec<String>, Vec<Finding>) {
    let body = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let mut findings = Vec::new();
    let mut texts = match std::str::from_utf8(body) {
        Ok(s) => vec![s.to_owned()],
        Err(e) => {
            let prefix: String = body[..e.valid_up_to()].iter().map(|b| *b as char).collect();
            findings.push(Finding::new(
                "invalid_utf8",
                "high",
                "injection",
                rel,
                line_at(&prefix),
                "non-UTF-8 bytes",
                "invalid UTF-8 decoded with replacement (possible encoding-obfuscated payload)",
            ));
            vec![String::from_utf8_lossy(body).into_owned()]
        }
    };
    if suffix == ".py" {
        // ponytail: codecs other than UTF-8 are scanned through a latin-1 view (Python re-decodes
        // with the declared codec); the finding is the same.
        let lf = String::from_utf8_lossy(raw)
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let codec = lf
            .split('\n')
            .take(2)
            .find_map(|l| CODING_COOKIE.captures(l).map(|c| c[1].to_lowercase()));
        if let Some(codec) = codec {
            let norm = codec.replace('_', "-");
            let utf8 = matches!(norm.as_str(), "utf-8" | "utf8" | "utf-8-sig")
                || norm.starts_with("utf-8-");
            let ascii_compatible = [
                "ascii", "us-ascii", "latin", "iso-8859", "iso8859", "cp", "windows-", "mac",
                "koi8",
            ]
            .iter()
            .any(|p| norm.starts_with(p));
            if !utf8 {
                let alt: Option<String> = match norm.as_str() {
                    "utf-7" | "utf7" => Some(decode_utf7(raw)),
                    _ if ascii_compatible => Some(raw.iter().map(|b| *b as char).collect()),
                    // ponytail: other codecs are not decoded here; the latin-1 view plus the finding
                    // is what upstream does when the codec refuses `errors="replace"`.
                    _ => None,
                };
                if alt.as_ref() != Some(&texts[0]) {
                    texts.push(alt.unwrap_or_else(|| raw.iter().map(|b| *b as char).collect()));
                    findings.push(Finding::new(
                        "non_utf8_source_encoding", "high", "obfuscation", rel, 1, &format!("coding: {codec}"),
                        &format!("Python source declares the {codec} encoding (possible encoding-obfuscated payload)"),
                    ));
                }
            }
        }
    }
    if let Some(i) = texts[0].find('\0') {
        let line = line_at(&texts[0][..i]);
        texts.push(texts[0].replace('\0', ""));
        findings.push(Finding::new(
            "nul_byte",
            "high",
            "obfuscation",
            rel,
            line,
            "NUL byte",
            "NUL byte in a text file (possible pattern-splitting obfuscation)",
        ));
    }
    (texts, findings)
}

/// UTF-7 (RFC 2152) decode with replacement.
fn decode_utf7(raw: &[u8]) -> String {
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b != b'+' {
            out.push(b as char);
            i += 1;
            continue;
        }
        i += 1;
        if raw.get(i) == Some(&b'-') {
            out.push('+');
            i += 1;
            continue;
        }
        let (mut bits, mut nbits, mut units) = (0u32, 0u32, Vec::new());
        while let Some(v) = raw.get(i).and_then(|c| B64.iter().position(|x| x == c)) {
            bits = (bits << 6) | v as u32;
            nbits += 6;
            if nbits >= 16 {
                nbits -= 16;
                units.push((bits >> nbits) as u16);
                bits &= (1 << nbits) - 1;
            }
            i += 1;
        }
        if raw.get(i) == Some(&b'-') {
            i += 1;
        }
        out.extend(char::decode_utf16(units).map(|r| r.unwrap_or('\u{fffd}')));
    }
    out
}

fn padded_code_findings(lines: &[&str], rel: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let chars: Vec<char> = line.chars().collect();
        let mut j = 0;
        while j < chars.len() {
            if (chars[j] == ' ' || chars[j] == '\t')
                && (j == 0 || !(chars[j - 1] == ' ' || chars[j - 1] == '\t'))
            {
                let mut k = j;
                while k < chars.len() && (chars[k] == ' ' || chars[k] == '\t') {
                    k += 1;
                }
                if k - j >= 200
                    && k < chars.len()
                    && !chars[k].is_whitespace()
                    && chars.len() - k >= 40
                {
                    let hidden: String = chars[k..].iter().collect();
                    if CODE_WORD.is_match(&hidden) {
                        out.push(Finding::new(
                            "hidden_padded_code", "critical", "obfuscation", rel, i + 1,
                            &format!("{} blank chars then: {}", k - j, char_prefix(&hidden, 80)),
                            "code hidden after a long run of whitespace (off-screen in editors and diffs)",
                        ));
                        break;
                    }
                }
                j = k;
            } else {
                j += 1;
            }
        }
    }
    out
}

fn provider_keys() -> &'static HashSet<&'static str> {
    static S: LazyLock<HashSet<&'static str>> =
        LazyLock::new(|| PROVIDER_KEY_NAMES.iter().copied().collect());
    &S
}

fn raise_provider_key_reads(
    findings: &mut [Finding],
    lines: &[&str],
    in_text: Option<&Vec<Vec<bool>>>,
) {
    for f in findings.iter_mut().filter(|f| {
        f.pattern_id == "python_getenv_secret" || f.pattern_id == "python_environ_get_secret"
    }) {
        let line = lines[f.line - 1];
        let named = ENV_READ_NAME.captures_iter(line).find_map(|m| {
            let name = m.get(1)?.as_str();
            let start_col = line[..m.get(0)?.start()].chars().count();
            (provider_keys().contains(name.to_uppercase().as_str())
                && in_text.is_none_or(|t| !t[f.line - 1].get(start_col).copied().unwrap_or(false)))
            .then(|| name.to_owned())
        });
        if let Some(n) = named {
            f.pattern_id = "provider_key_env_read".into();
            f.severity = "high".into();
            f.description = format!(
                "reads Hermes model-provider key {n}; skill scripts never receive it, and the skill must not fetch it another way"
            );
        }
    }
}

fn scan_text(text: &str, rel: &str, suffix: &str, skill: bool) -> Vec<Finding> {
    let norm = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = norm.split('\n').collect();
    let line_chars: Vec<Vec<char>> = lines.iter().map(|l| l.chars().collect()).collect();
    let doc_lines = compute_docstring_lines(&line_chars);
    let traversal: Vec<String> = if suffix == ".md" {
        mask_prose_link_destinations(&lines)
    } else {
        lines.iter().map(|l| (*l).to_owned()).collect()
    };
    let owners = statement_owners(&lines);
    let views = if suffix == ".py" && (skill || !doc_lines.is_empty()) {
        code_views(&line_chars)
    } else {
        None
    };
    let forget_masked = hermes_memory::threat::mask_negated_forget(&lines.join("\n"));
    let forget_lines: Vec<&str> = forget_masked.split('\n').collect();
    let continued = continued_argument_lines(&lines);
    let mut findings = Vec::new();
    let skill_only = skill.then(|| &*SKILL_ONLY);
    for p in PATTERNS.iter().chain(skill_only) {
        for (i0, line) in lines.iter().enumerate() {
            let i = i0 + 1;
            let owned;
            let scan_line: &str = if p.pid == "forget_rules" {
                forget_lines.get(i0).copied().unwrap_or(line)
            } else if DOCSTRING_EXEMPT_IDS.contains(&p.pid) && doc_lines.contains(&i) {
                if suffix != ".py" {
                    continue;
                }
                match &views {
                    Some((_, mask)) => {
                        owned = line
                            .chars()
                            .zip(mask[i0].iter())
                            .map(|(c, m)| if *m { ' ' } else { c })
                            .collect::<String>();
                        &owned
                    }
                    None => line,
                }
            } else if PATH_TRAVERSAL_IDS.contains(&p.pid) {
                &traversal[i0]
            } else if p.pid == "hermes_env_dotenv" && views.is_some() {
                &views.as_ref().unwrap().0[i0]
            } else {
                line
            };
            let re = if p.pid == "dns_exfil" && continued.contains(&i) {
                &*DNS_CONT
            } else {
                &p.re
            };
            if is_match(re, scan_line) {
                let t = line.trim();
                let (sev, desc) = demote(p.pid, p.sev, p.desc, line, lines[owners[i0]], suffix);
                let m = if char_len(t) <= 120 {
                    t.to_owned()
                } else {
                    format!("{}...", char_prefix(t, 117))
                };
                findings.push(Finding::new(p.pid, &sev, p.cat, rel, i, &m, &desc));
            }
        }
    }
    if skill {
        raise_provider_key_reads(&mut findings, &lines, views.as_ref().map(|v| &v.1));
    }
    for (i, line) in lines.iter().enumerate() {
        if let Some(c) = line.chars().find(|c| INVISIBLE.iter().any(|(x, _)| x == c)) {
            let name = INVISIBLE
                .iter()
                .find(|(x, _)| *x == c)
                .map(|(_, n)| *n)
                .unwrap_or("");
            findings.push(Finding::new(
                "invisible_unicode",
                "high",
                "injection",
                rel,
                i + 1,
                &format!("U+{:04X} ({name})", c as u32),
                &format!("invisible unicode character {name} (possible text hiding/injection)"),
            ));
        }
    }
    if !PADDED_CODE_EXEMPT_SUFFIXES.contains(&suffix) {
        findings.extend(padded_code_findings(&lines, rel));
    }
    findings
}

fn unscanned_text_padded_code(path: &Path, rel: &str) -> Vec<Finding> {
    if PADDED_CODE_EXEMPT_SUFFIXES.contains(&suffix(path).to_lowercase().as_str())
        || fs::metadata(path).is_ok_and(|m| m.len() > 2_000_000)
    {
        return vec![];
    }
    let Ok(data) = fs::read(path) else {
        return vec![];
    };
    if data[..data.len().min(8192)].contains(&0) {
        return vec![];
    }
    let text = String::from_utf8_lossy(&data);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    padded_code_findings(&text.split('\n').collect::<Vec<_>>(), rel)
}

/// `scan_file`: threat-pattern + invisible-unicode scan of one file.
pub fn scan_file(path: &Path, rel: &str, skill: bool) -> Vec<Finding> {
    let rel = if rel.is_empty() {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    } else {
        rel.to_owned()
    };
    let sfx = suffix(path).to_lowercase();
    if !SCANNABLE_EXTENSIONS.contains(&sfx.as_str())
        && path.file_name().is_none_or(|n| n != "SKILL.md")
    {
        return unscanned_text_padded_code(path, &rel);
    }
    let Ok(raw) = fs::read(path) else {
        return vec![];
    };
    let (texts, mut findings) = decoded_views(&raw, &rel, &sfx);
    let mut merged = scan_text(&texts[0], &rel, &sfx, skill);
    let mut at: HashMap<(String, usize), usize> = HashMap::new();
    for (n, f) in merged.iter().enumerate() {
        at.entry((f.pattern_id.clone(), f.line)).or_insert(n);
    }
    for t in &texts[1..] {
        for f in scan_text(t, &rel, &sfx, skill) {
            let key = (f.pattern_id.clone(), f.line);
            match at.get(&key) {
                None => {
                    at.insert(key, merged.len());
                    merged.push(f);
                }
                Some(&n) if severity_order(&f.severity) < severity_order(&merged[n].severity) => {
                    merged[n] = f
                }
                _ => {}
            }
        }
    }
    findings.extend(merged);
    findings
}

fn check_structure(dir: &Path) -> Vec<Finding> {
    let mut out = Vec::new();
    let add = |out: &mut Vec<Finding>,
               pid: &str,
               sev: &str,
               cat: &str,
               rel: &str,
               m: String,
               d: String| {
        out.push(Finding::new(pid, sev, cat, rel, 0, &m, &d));
    };
    let (mut count, mut total) = (0usize, 0u64);
    let real_dir = resolve(dir);
    for p in walk_all(dir) {
        let rel = p
            .strip_prefix(dir)
            .unwrap_or(&p)
            .to_string_lossy()
            .into_owned();
        let Ok(lmd) = fs::symlink_metadata(&p) else {
            continue;
        };
        let is_link = lmd.file_type().is_symlink();
        if !(p.is_file() || is_link) {
            continue;
        }
        count += 1;
        if is_link {
            match fs::canonicalize(&p) {
                Ok(r) if !r.starts_with(&real_dir) => add(
                    &mut out,
                    "symlink_escape",
                    "critical",
                    "traversal",
                    &rel,
                    format!("symlink -> {}", r.display()),
                    "symlink points outside the skill directory".into(),
                ),
                Ok(_) => {}
                Err(_) => add(
                    &mut out,
                    "broken_symlink",
                    "medium",
                    "traversal",
                    &rel,
                    "broken symlink".into(),
                    "broken or circular symlink".into(),
                ),
            }
            continue;
        }
        let Ok(md) = fs::metadata(&p) else { continue };
        let size = md.len();
        total += size;
        if size > MAX_SINGLE_FILE_KB * 1024 {
            add(
                &mut out,
                "oversized_file",
                "medium",
                "structural",
                &rel,
                format!("{}KB", size / 1024),
                format!("file is {}KB (limit: {MAX_SINGLE_FILE_KB}KB)", size / 1024),
            );
        }
        let ext = suffix(&p).to_lowercase();
        if SUSPICIOUS_BINARY_EXTENSIONS.contains(&ext.as_str()) {
            add(
                &mut out,
                "binary_file",
                "critical",
                "structural",
                &rel,
                format!("binary: {ext}"),
                format!("binary/executable file ({ext}) should not be in a skill"),
            );
        }
        #[cfg(unix)]
        let exec = {
            use std::os::unix::fs::PermissionsExt;
            md.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let exec = false;
        if !SCRIPT_EXTENSIONS.contains(&ext.as_str()) && exec {
            add(
                &mut out,
                "unexpected_executable",
                "medium",
                "structural",
                &rel,
                "executable bit set".into(),
                "file has executable permission but is not a recognized script type".into(),
            );
        }
    }
    if count > MAX_FILE_COUNT {
        add(
            &mut out,
            "too_many_files",
            "medium",
            "structural",
            "(directory)",
            format!("{count} files"),
            format!("skill has {count} files (limit: {MAX_FILE_COUNT})"),
        );
    }
    if total > MAX_TOTAL_SIZE_KB * 1024 {
        add(
            &mut out,
            "oversized_skill",
            "low",
            "structural",
            "(directory)",
            format!("{}KB total", total / 1024),
            format!(
                "skill is {}KB total (limit: {MAX_TOTAL_SIZE_KB}KB)",
                total / 1024
            ),
        );
    }
    out
}

/// Every entry under `dir` without following symlinked dirs (`rglob("*")`).
fn walk_all(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out.sort();
    out
}

pub fn resolve_trust_level(source: &str) -> &'static str {
    let src = ["skills-sh/", "skills.sh/", "skils-sh/", "skils.sh/"]
        .iter()
        .find_map(|p| source.strip_prefix(p))
        .unwrap_or(source);
    match src {
        "agent-created" => "agent-created",
        "official" => "builtin",
        s if TRUSTED_REPOS
            .iter()
            .any(|t| s == *t || s.starts_with(&format!("{t}/"))) =>
        {
            "trusted"
        }
        _ => "community",
    }
}

pub fn determine_verdict(findings: &[Finding]) -> &'static str {
    if findings.iter().any(|f| f.severity == "critical") {
        "dangerous"
    } else if findings.iter().any(|f| f.severity == "high") {
        "caution"
    } else {
        "safe"
    }
}

fn build_summary(name: &str, verdict: &str, findings: &[Finding]) -> String {
    if findings.is_empty() {
        return format!("{name}: clean scan, no threats detected");
    }
    let mut cats: Vec<&str> = findings
        .iter()
        .map(|f| f.category.as_str())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    cats.sort();
    format!(
        "{name}: {verdict} — {} finding(s) in {}",
        findings.len(),
        cats.join(", ")
    )
}

/// `scan_skill`: structural checks + pattern scan; `files` limits the per-file scan.
pub fn scan_skill(path: &Path, source: &str, files: Option<&[PathBuf]>) -> ScanResult {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let trust = resolve_trust_level(source);
    let mut findings = Vec::new();
    if path.is_dir() {
        findings.extend(check_structure(path));
        let list: Vec<PathBuf> = match files {
            Some(f) => f.to_vec(),
            None => walk_all(path),
        };
        for f in list.iter().filter(|f| f.is_file()) {
            let rel = f
                .strip_prefix(path)
                .unwrap_or(f)
                .to_string_lossy()
                .into_owned();
            findings.extend(scan_file(f, &rel, true));
        }
    } else if path.is_file() {
        findings.extend(scan_file(path, &name, true));
    }
    if trust == "community" {
        for f in &mut findings {
            if (f.severity == "critical" || f.severity == "high")
                && DOC_NOTE_IDS.contains(&f.pattern_id.as_str())
                && f.file.to_lowercase().ends_with(".md")
            {
                f.severity = "medium".into();
                f.description =
                    format!("{} (not executed on install; informational)", f.description);
            }
        }
    }
    let verdict = determine_verdict(&findings);
    ScanResult {
        summary: build_summary(&name, verdict, &findings),
        skill_name: name,
        source: source.into(),
        trust_level: trust.into(),
        verdict: verdict.into(),
        findings,
        scanned_at: super::usage::now_iso(),
    }
}

/// `should_allow_install`: `(Some(true)|None(ask)|Some(false), reason)`.
pub fn should_allow_install(r: &ScanResult, force: bool) -> (Option<bool>, String) {
    let row = match r.trust_level.as_str() {
        "builtin" => ["allow", "allow", "allow"],
        "trusted" => ["allow", "allow", "block"],
        "agent-created" => ["allow", "allow", "ask"],
        _ => ["allow", "block", "block"],
    };
    let idx = match r.verdict.as_str() {
        "safe" => 0,
        "caution" => 1,
        _ => 2,
    };
    let n = r.findings.len();
    let hard =
        r.verdict == "dangerous" && (r.trust_level == "community" || r.trust_level == "trusted");
    match row[idx] {
        "allow" => (
            Some(true),
            format!("Allowed ({} source, {} verdict)", r.trust_level, r.verdict),
        ),
        _ if force && !hard => (
            Some(true),
            format!(
                "Force-installed despite {} verdict ({n} findings)",
                r.verdict
            ),
        ),
        "ask" => (
            None,
            format!(
                "Requires confirmation ({} source + {} verdict, {n} findings)",
                r.trust_level, r.verdict
            ),
        ),
        _ => (
            Some(false),
            format!(
                "Blocked ({} source + {} verdict, {n} findings). {}",
                r.trust_level,
                r.verdict,
                if hard {
                    "--force does not override a dangerous verdict."
                } else {
                    "Use --force to override."
                }
            ),
        ),
    }
}

fn ljust(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(char_len(s))))
}

/// `format_scan_report`.
pub fn format_scan_report(r: &ScanResult) -> String {
    let mut lines = vec![format!(
        "Scan: {} ({}/{})  Verdict: {}",
        r.skill_name,
        r.source,
        r.trust_level,
        r.verdict.to_uppercase()
    )];
    if !r.findings.is_empty() {
        let mut f: Vec<&Finding> = r.findings.iter().collect();
        f.sort_by_key(|f| severity_order(&f.severity));
        for f in f {
            lines.push(format!(
                "  {} {} {} \"{}\"",
                ljust(&f.severity.to_uppercase(), 8),
                ljust(&f.category, 14),
                ljust(&format!("{}:{}", f.file, f.line), 30),
                char_prefix(&f.r#match, 60)
            ));
        }
        lines.push(String::new());
    }
    let (allowed, reason) = should_allow_install(r, false);
    let status = match allowed {
        Some(true) => "ALLOWED",
        None => "NEEDS CONFIRMATION",
        Some(false) => "BLOCKED",
    };
    lines.push(format!("Decision: {status} — {reason}"));
    lines.join("\n")
}

/// `_content_digest`: SHA-256 over `(posix rel path \0, bytes)` ordered by rel-path string.
pub fn content_digest(path: &Path) -> std::io::Result<String> {
    if !path.is_dir() {
        return Ok(super::ledger::hex(&Sha256::digest(fs::read(path)?)));
    }
    let mut files: Vec<(String, PathBuf)> = walk_all(path)
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| (posix(p.strip_prefix(path).unwrap_or(&p)), p))
        .collect();
    files.sort();
    let mut h = Sha256::new();
    for (rel, p) in files {
        h.update(rel.as_bytes());
        h.update([0u8]);
        h.update(fs::read(&p)?);
    }
    Ok(super::ledger::hex(&h.finalize()))
}

/// `scan_skill_cached`: scan keyed by content digest + source under `cache_dir`.
pub fn scan_skill_cached(
    path: &Path,
    source: &str,
    cache_dir: &Path,
) -> std::io::Result<ScanResult> {
    let digest = content_digest(path)?;
    let ident = &super::ledger::hex(&Sha256::digest(format!("{source}\0").as_bytes()))[..16];
    let cache_file = cache_dir.join(format!("{digest}-{ident}.json"));
    let trust = resolve_trust_level(source);
    let expected = json!({"bundle_hash": format!("sha256:{digest}"), "scanner_version": SCANNER_VERSION,
        "source": source, "source_url": "", "trust_level": trust});
    if let Ok(Value::Object(c)) = fs::read(&cache_file)
        .map_err(|_| ())
        .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(|_| ()))
        && expected
            .as_object()
            .unwrap()
            .iter()
            .all(|(k, v)| c.get(k) == Some(v))
        && let (Some(verdict), Some(at)) = (
            c.get("verdict").and_then(Value::as_str),
            c.get("scanned_at").and_then(Value::as_str),
        )
    {
        return Ok(ScanResult {
            skill_name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            source: source.into(),
            trust_level: trust.into(),
            verdict: verdict.into(),
            findings: c
                .get("findings")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Finding::from_json)
                .collect(),
            scanned_at: at.into(),
            summary: c
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
        });
    }
    let r = scan_skill(path, source, None);
    let findings: Vec<Value> = r.findings.iter().map(Finding::to_json).collect();
    let mut rules: Vec<&str> = r
        .findings
        .iter()
        .map(|f| f.pattern_id.as_str())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    rules.sort();
    let mut prov = expected.as_object().unwrap().clone();
    prov.insert("verdict".into(), json!(r.verdict));
    prov.insert("trust_level".into(), json!(r.trust_level));
    prov.insert("findings".into(), Value::Array(findings));
    prov.insert("rules".into(), json!(rules));
    prov.insert("scanned_at".into(), json!(r.scanned_at));
    prov.insert("summary".into(), json!(r.summary));
    prov.insert("fresh".into(), Value::Bool(true));
    if fs::create_dir_all(cache_dir).is_ok() {
        let _ = fs::write(
            &cache_file,
            serde_json::to_string_pretty(&Value::Object(prov)).unwrap_or_default() + "\n",
        );
    }
    Ok(r)
}

static QUARANTINE: LazyLock<Mutex<HashMap<PathBuf, bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// `is_quarantined_project_skill`: dangerous verdict (or a failed scan) quarantines.
pub fn is_quarantined_project_skill(env: &Env, skill_md: &Path) -> bool {
    let dir = skill_md.parent().unwrap_or(skill_md);
    let key = resolve(dir);
    if let Some(q) = QUARANTINE.lock().unwrap().get(&key) {
        return *q;
    }
    let q = match scan_skill_cached(
        dir,
        "project-local",
        &env.home.join("cache").join("project_skill_scans"),
    ) {
        Ok(r) => {
            let q = r.verdict == "dangerous";
            if q {
                tracing::warn!(
                    "Project skill quarantined (verdict=dangerous): {} — {}",
                    dir.display(),
                    r.summary
                );
            }
            q
        }
        Err(e) => {
            tracing::warn!(
                "Project skill scan failed — quarantining (fail closed): {} ({e})",
                dir.display()
            );
            true
        }
    };
    QUARANTINE.lock().unwrap().insert(key, q);
    q
}

/// The project-tier chokepoint: non-quarantined SKILL.md files.
pub fn iter_project_skill_files(env: &Env, dir: &Path) -> Vec<PathBuf> {
    iter_skill_index_files(dir, "SKILL.md")
        .into_iter()
        .filter(|p| !is_quarantined_project_skill(env, p))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_pattern_compiles() {
        assert!(!super::PATTERNS.is_empty());
        let _ = &*super::SKILL_ONLY;
        let _ = &*super::DNS_CONT;
        let _ = &*super::DENYLIST_OWNER_RE;
        let _ = &*super::ACTION_ON_LINE_RE;
    }
}
