//! AppleScript / JXA (`osascript`) classification (`approval/detection/applescript.py`).

use super::ansi_c::expand_ansi_c_quotes;
use super::budget::{Kind, Opts, scan_shell};
use super::patterns::{
    deobfuscate, iter_shell_command_word_spans, shell_command_segment, shell_segment_tokens,
};
use super::pystr::last_path_part;
use crate::approval::pyre::Re;
use std::collections::BTreeSet;
use std::sync::LazyLock;

pub const OSASCRIPT_RISKY_DESCRIPTION: &str = "AppleScript can close or quit apps without saving, delete or move files, send keystrokes, or run shell commands (osascript)";
pub const OSASCRIPT_OPAQUE_DESCRIPTION: &str =
    "osascript program comes from a script file, pipe, carrier or expansion and cannot be reviewed";

static RISKY_RE: LazyLock<Re> = LazyLock::new(|| Re::table("applescript._RISKY_RE"));
static HEREDOC_RE: LazyLock<Re> = LazyLock::new(|| Re::table("applescript._HEREDOC_RE"));
static WORD_RE: LazyLock<Re> = LazyLock::new(|| Re::table("applescript._OSASCRIPT_WORD_RE"));
static LAYOUT_RE: LazyLock<Re> = LazyLock::new(|| Re::table("applescript._LAYOUT_RE"));
static BLOCK_RE: LazyLock<Re> = LazyLock::new(|| Re::table("applescript._BLOCK_RE"));
static UNESCAPED_EXPANSION_RE: LazyLock<Re> = LazyLock::new(|| Re::new(r"(?<!\\)(?:\\\\)*[$`]", 0));
static FIND_EXEC_RE: LazyLock<Re> =
    LazyLock::new(|| Re::new(r"(?:^|\s)-(?:exec|execdir|ok|okdir)\b", 0));
static ENV_SPLIT_RE: LazyLock<Re> =
    LazyLock::new(|| Re::new(r"(?:^|\s)(?:-\w*S|--split-string)", 0));

const CARRIERS: [&str; 30] = [
    "sh",
    "bash",
    "zsh",
    "ksh",
    "dash",
    "fish",
    "csh",
    "tcsh",
    "ash",
    "eval",
    "source",
    ".",
    "xargs",
    "parallel",
    "ssh",
    "doas",
    "su",
    "watch",
    "script",
    "launchctl",
    "caffeinate",
    "arch",
    "sandbox-exec",
    "unbuffer",
    "perl",
    "ruby",
    "php",
    "node",
    "nodejs",
    "automator",
];

fn value_options(program: &str) -> &'static [&'static str] {
    match program {
        "osascript" => &["-l", "-s"],
        "osacompile" => &["-l", "-o", "-r", "-t", "-c"],
        _ => &[],
    }
}

fn is_program(n: &str) -> bool {
    n == "osascript" || n == "osacompile"
}

fn program_name(word: &str) -> String {
    let a = deobfuscate(last_path_part(word));
    let d = deobfuscate(word);
    let b = d.rsplit('/').next().unwrap_or(&d).to_string();
    let mut names: Vec<String> = [a, b]
        .into_iter()
        .map(|n| {
            let l = n.trim_matches(['"', '\'']).to_lowercase();
            l.strip_suffix(".exe").map(str::to_string).unwrap_or(l)
        })
        .collect();
    names.sort();
    names.dedup();
    names
        .iter()
        .find(|n| is_program(n))
        .cloned()
        .unwrap_or_else(|| names[0].clone())
}

/// Descriptions that apply to `text`; empty when every osascript run is visible and read-only.
pub fn classify_osascript(text: &str) -> BTreeSet<&'static str> {
    let mut readings: Vec<String> = vec![text.to_string(), expand_ansi_c_quotes(text)];
    let joined: Vec<String> = readings
        .iter()
        .map(|r| r.replace("\\\r\n", "").replace("\\\n", ""))
        .collect();
    for j in joined {
        if !readings.contains(&j) {
            readings.push(j);
        }
    }
    readings.dedup();
    let mut found = BTreeSet::new();
    for r in &readings {
        found.extend(classify(r));
    }
    found
}

fn mentions_osascript(text: &str) -> bool {
    let stripped: String = text
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '\\'))
        .collect();
    WORD_RE.is_match(&stripped)
}

fn classify(text: &str) -> BTreeSet<&'static str> {
    let mut found = BTreeSet::new();
    if !mentions_osascript(text) {
        return found;
    }
    let mut body_span: (usize, usize) = (usize::MAX, usize::MAX);
    for (start, end, word) in iter_shell_command_word_spans(text) {
        if body_span.0 <= start && start < body_span.1 {
            continue;
        }
        let name = program_name(&word);
        let segment = shell_command_segment(text, start);
        let args = segment.get(end - start..).unwrap_or("");
        if !is_program(&name) {
            if (expands(&word) && (mentions_osascript(&segment) || word.starts_with(['$', '`'])))
                || (mentions_osascript(args) && runs_its_arguments(&name, args))
            {
                found.insert(OSASCRIPT_OPAQUE_DESCRIPTION);
            }
            continue;
        }
        let (mut program, mut opaque, jxa, heredoc) = osascript_program(args, value_options(&name));
        if let Some((delim, quoted, strip_tabs)) = heredoc {
            let (body, span) = heredoc_body(text, start + segment.len(), &delim, strip_tabs);
            body_span = span;
            opaque = opaque || (!quoted && UNESCAPED_EXPANSION_RE.is_match(&body));
            program.push('\n');
            program.push_str(&body);
        }
        if opaque || expands(&mask_redirect_targets(args)) {
            found.insert(OSASCRIPT_OPAQUE_DESCRIPTION);
        }
        if jxa || RISKY_RE.is_match(&program) || RISKY_RE.is_match(&strip_layout(&program)) {
            found.insert(OSASCRIPT_RISKY_DESCRIPTION);
        }
    }
    found
}

fn strip_layout(program: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    while let Some(m) = LAYOUT_RE.search_from(program, i) {
        out.push_str(&program[i..m.start()]);
        let token = m.as_str();
        i = m.end();
        if token.starts_with('"') || token.starts_with('|') {
            out.push_str(token);
            continue;
        }
        out.push(' ');
        let mut depth = i32::from(token == "(*");
        while depth > 0 {
            match BLOCK_RE.search_from(program, i) {
                Some(inner) => {
                    depth += if inner.as_str() == "(*" { 1 } else { -1 };
                    i = inner.end();
                }
                None => break,
            }
        }
        if depth > 0 {
            return out;
        }
    }
    out.push_str(&program[i.min(program.len())..]);
    out
}

fn runs_its_arguments(name: &str, args: &str) -> bool {
    if name == "find" {
        return FIND_EXEC_RE.is_match(args);
    }
    if name == "env" {
        return ENV_SPLIT_RE.is_match(args);
    }
    CARRIERS.contains(&name) || super::patterns::interpreter_family(name).is_some()
}

fn expands(raw: &str) -> bool {
    let t = raw.as_bytes();
    scan_shell(raw, 0, None, Opts::NONE)
        .any(|s| s.kind != Kind::Quote && s.quote != Some(b'\'') && matches!(t[s.i], b'$' | b'`'))
}

fn mask_redirect_targets(args: &str) -> String {
    let t = args.as_bytes();
    let steps: Vec<(usize, usize, Option<u8>)> = scan_shell(args, 0, None, Opts::NONE)
        .map(|s| (s.i, s.j, s.quote))
        .collect();
    let mut out: Vec<u8> = t.to_vec();
    let mut k = 0;
    while k < steps.len() {
        let (i, _, quote) = steps[k];
        k += 1;
        if quote.is_some() || t[i] != b'>' {
            continue;
        }
        while k < steps.len() && steps[k].2.is_none() && matches!(t[steps[k].0], b'>' | b'|' | b'&')
        {
            k += 1;
        }
        while k < steps.len() && steps[k].2.is_none() && matches!(t[steps[k].0], b' ' | b'\t') {
            k += 1;
        }
        let first = k;
        while k < steps.len() && !(steps[k].2.is_none() && b" \t\n;&|<>()".contains(&t[steps[k].0]))
        {
            k += 1;
        }
        if first == k {
            continue;
        }
        let (start, end) = (steps[first].0, steps[k - 1].1);
        let word_end = (end + 1).min(args.len());
        let word = String::from_utf8_lossy(&t[start..word_end]);
        if !word.contains("$(") && !word.contains('`') {
            out[start..end].fill(b' ');
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| args.to_string())
}

type Heredoc = (String, bool, bool);

fn osascript_program(args: &str, value_opts: &[&str]) -> (String, bool, bool, Option<Heredoc>) {
    let Some(tokens) = shell_segment_tokens(args, 0) else {
        return (String::new(), true, false, None);
    };
    let t = args.as_bytes();
    let mut pieces: Vec<String> = Vec::new();
    let mut heredoc: Option<Heredoc> = None;
    let mut jxa = false;
    let mut opaque = scan_shell(args, 0, None, Opts::NONE).any(|s| {
        s.kind == Kind::Char
            && s.quote.is_none()
            && t[s.i] == b'<'
            && !t[s.i..].starts_with(b"<<")
            && !(s.i > 0 && t[s.i - 1] == b'<')
    });
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i].as_str();
        let nxt = tokens.get(i + 1).map_or("", |s| s.as_str());
        if token.trim().is_empty() {
            i += 1;
            continue;
        }
        if [">", ">>", ">|", ">&"].contains(&token)
            || ((token.chars().all(|c| c.is_ascii_digit()) || token == "&") && nxt.starts_with('>'))
        {
            i += if token.starts_with('>') {
                if nxt == "&" || nxt == "|" { 3 } else { 2 }
            } else {
                1
            };
            continue;
        }
        if token == "<<<" {
            pieces.push(nxt.to_string());
            i += 2;
            continue;
        }
        if token == "<<" {
            if heredoc.is_some() {
                opaque = true;
            }
            heredoc = heredoc_operator(args);
            if heredoc.is_none() {
                opaque = true;
            }
            i += if nxt == "-" { 3 } else { 2 };
            continue;
        }
        if token == "<" || token == "<>" {
            return (pieces.join(" "), true, jxa, heredoc);
        }
        let tl = token.chars().count();
        if token == "-e" || value_opts.contains(&token) || (token.starts_with("-l") && tl > 2) {
            if token == "-e" {
                pieces.push(nxt.to_string());
            }
            let language = if token == "-l" {
                nxt
            } else {
                token.strip_prefix("-l").unwrap_or_default()
            };
            jxa = jxa || (!language.is_empty() && language.to_lowercase() != "applescript");
            i += if tl > 2 { 1 } else { 2 };
            continue;
        }
        if token.starts_with("-e") && tl > 2 {
            pieces.push(token[2..].to_string());
        } else if !token.starts_with('-') && (!pieces.is_empty() || heredoc.is_some()) {
            break;
        } else if token.starts_with("-i") || token == "-" || !token.starts_with('-') {
            return (pieces.join(" "), true, jxa, heredoc);
        }
        i += 1;
    }
    if pieces.is_empty() && heredoc.is_none() {
        opaque = true;
    }
    (pieces.join("\n"), opaque, jxa, heredoc)
}

fn heredoc_operator(args: &str) -> Option<Heredoc> {
    let t = args.as_bytes();
    for s in scan_shell(args, 0, None, Opts::NONE) {
        if s.kind == Kind::Char
            && s.quote.is_none()
            && t[s.i..].starts_with(b"<<")
            && !t[s.i..].starts_with(b"<<<")
            && (s.i == 0 || t[s.i - 1] != b'<')
        {
            let c = HEREDOC_RE.match_at(args, s.i)?;
            let g = |n: &str| c.name(n).map_or("", |m| m.as_str());
            return Some((
                g("delim").to_string(),
                !g("q").is_empty(),
                !g("dash").is_empty(),
            ));
        }
    }
    None
}

fn heredoc_body(
    text: &str,
    after: usize,
    delim: &str,
    strip_tabs: bool,
) -> (String, (usize, usize)) {
    let Some(newline) = text
        .get(after..)
        .and_then(|s| s.find('\n'))
        .map(|p| after + p)
    else {
        return (String::new(), (text.len(), text.len()));
    };
    let mut p = newline + 1;
    while p <= text.len() {
        let eol = text[p..].find('\n').map_or(text.len(), |q| p + q);
        let line = &text[p..eol];
        let line = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if line == delim {
            return (text[newline + 1..p].to_string(), (newline + 1, eol));
        }
        if eol >= text.len() {
            break;
        }
        p = eol + 1;
    }
    (text[newline + 1..].to_string(), (newline + 1, text.len()))
}
