//! Command-position normalization for the hardline floor (`approval/detection/wrappers.py`), plus
//! `git_options._join_escaped_word_chars`.

use super::budget::{Kind, Opts, scan_shell};
use super::env_split::env_split_payload;
use super::patterns::{
    Capped, Sink, command_detection_variants, deobfuscate, execution_flag_findings,
    is_env_assignment, iter_shell_command_starts, iter_shell_command_word_spans,
    iter_top_level_shell_segments, read_shell_word, shell_command_segment, shell_segment_tokens,
    strip_shell_word_syntax,
};
use super::pystr::{basename, is_py_space, last_path_part, splice};
use super::quoted_newlines::mask_quoted_newlines;
use crate::approval::pyre::{IS, Re, frag};
use std::collections::HashSet;
use std::sync::LazyLock;

const WRAPPER_WORDS: [&str; 18] = [
    "sudo", "doas", "env", "exec", "nohup", "setsid", "time", "command", "builtin", "nice",
    "ionice", "stdbuf", "timeout", "xargs", "prlimit", "flock", "unbuffer", "screen",
];
const MULTI_CALL_WORDS: [&str; 2] = ["busybox", "toybox"];
const MAX_CARRIER_DEPTH: usize = 3;
const MAX_RM_OPERANDS: usize = 64;

fn str_operand(base: &str) -> &'static [&'static str] {
    match base {
        "sudo" => &[
            "-u",
            "-g",
            "-h",
            "-p",
            "-U",
            "-D",
            "-R",
            "-T",
            "-a",
            "-c",
            "-r",
            "-t",
            "--user",
            "--group",
            "--host",
            "--prompt",
            "--chdir",
            "--auth-type",
            "--login-class",
            "--role",
            "--type",
            "--chroot",
            "--command-timeout",
            "--other-user",
        ],
        "doas" => &["-u", "-C"],
        "env" => &[
            "-u",
            "-C",
            "-a",
            "-S",
            "--unset",
            "--chdir",
            "--argv0",
            "--split-string",
        ],
        "exec" => &["-a"],
        "flock" => &["-w", "-E", "--wait", "--timeout", "--conflict-exit-code"],
        "prlimit" => &["-p", "--pid", "-o", "--output"],
        "screen" => &["-S", "-c", "-e", "-h", "-p", "-s", "-t", "-T"],
        "ionice" => &["-c", "-p", "--class", "--pid"],
        "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
        "time" => &["-f", "-o", "--format", "--output"],
        "timeout" => &["-s", "-k", "--signal", "--kill-after"],
        "xargs" => &[
            "-a",
            "-d",
            "-E",
            "-I",
            "-L",
            "-n",
            "-P",
            "-s",
            "--arg-file",
            "--delimiter",
            "--max-args",
            "--max-procs",
            "--max-chars",
            "--process-slot-var",
        ],
        _ => &[],
    }
}

fn num_operand(base: &str) -> &'static [&'static str] {
    match base {
        "sudo" => &["-C", "--close-from"],
        "nice" => &["-n", "--adjustment"],
        "ionice" => &["-n", "--classdata"],
        _ => &[],
    }
}

fn query_options(base: &str) -> &'static [&'static str] {
    match base {
        "command" => &["-v", "-V"],
        "ionice" => &["-p", "--pid", "--pgid", "--uid"],
        "screen" => &["-r", "-x"],
        "sudo" => &[
            "-l",
            "--list",
            "-v",
            "--validate",
            "-K",
            "--remove-timestamp",
        ],
        _ => &[],
    }
}

const SUDO_LONG_FLAGS: [&str; 14] = [
    "--askpass",
    "--background",
    "--bell",
    "--preserve-env",
    "--edit",
    "--set-home",
    "--help",
    "--login",
    "--reset-timestamp",
    "--non-interactive",
    "--preserve-groups",
    "--stdin",
    "--shell",
    "--version",
];

static SCREEN_LIST_RE: LazyLock<Re> = LazyLock::new(|| Re::table("wrappers._SCREEN_LIST_RE"));
static LEADING_REDIRECT_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("wrappers._LEADING_REDIRECT_RE"));
static DURATION_RE: LazyLock<Re> = LazyLock::new(|| Re::table("wrappers._WRAPPER_DURATION_RE"));
static NUMBER_RE: LazyLock<Re> = LazyLock::new(|| Re::table("wrappers._WRAPPER_NUMBER_RE"));
static QUOTED_HEREDOC_RE: LazyLock<Re> = LazyLock::new(|| Re::table("wrappers._QUOTED_HEREDOC_RE"));
static RM_FLAG_PREFIX_RE: LazyLock<Re> =
    LazyLock::new(|| Re::new(frag("patterns._RM_FLAG_PREFIX"), IS));
static ESCAPED_SPAN_RE: LazyLock<Re> =
    LazyLock::new(|| Re::new(r#"'[^']*'|"(?:[^"\\]|\\[\s\S])*"|\\[\s\S]"#, 0));

/// getopt walk of a short bundle -> `(leading flags, first valued option, rest of the word)`.
pub fn short_bundle(base: &str, word: &str) -> (String, Option<String>, String) {
    let valued = |o: &str| str_operand(base).contains(&o) || num_operand(base).contains(&o);
    let body = word.get(1..).unwrap_or("");
    for (off, c) in body.char_indices() {
        let opt = format!("-{c}");
        if valued(&opt) {
            return (
                body[..off].to_string(),
                Some(opt),
                body[off + c.len_utf8()..].to_string(),
            );
        }
    }
    (body.to_string(), None, String::new())
}

/// The full name of an abbreviated sudo long option; other words unchanged.
pub fn long_option(base: &str, word: &str) -> String {
    let (name, equals, value) = super::pystr::partition(word, "=");
    if base != "sudo" || !name.starts_with("--") {
        return word.to_string();
    }
    let mut known: Vec<&str> = str_operand("sudo")
        .iter()
        .chain(num_operand("sudo"))
        .chain(query_options("sudo"))
        .chain(SUDO_LONG_FLAGS.iter())
        .copied()
        .filter(|o| o.starts_with("--"))
        .collect();
    known.sort_unstable();
    known.dedup();
    let hits: Vec<&&str> = known.iter().filter(|o| o.starts_with(name)).collect();
    if !known.contains(&name) && hits.len() == 1 {
        format!("{}{}{}", hits[0], if equals { "=" } else { "" }, value)
    } else {
        word.to_string()
    }
}

/// Offset after any redirections (operator and target word) at `pos`.
pub fn skip_redirects(command: &str, mut pos: usize) -> usize {
    while let Some(end) = LEADING_REDIRECT_RE.match_end(command, pos) {
        let (ws, we, _) = read_shell_word(command, end);
        if ws == we {
            return pos;
        }
        pos = we;
    }
    pos
}

/// `str` / `num` when `word` is an option of `base` owning the next word.
pub fn option_kind(base: &str, word: &str) -> Option<&'static str> {
    let option = if word.starts_with("--") {
        word.to_string()
    } else {
        let (_, opt, attached) = short_bundle(base, word);
        match opt {
            Some(o) if attached.is_empty() => o,
            _ => return None,
        }
    };
    if str_operand(base).contains(&option.as_str()) {
        Some("str")
    } else if num_operand(base).contains(&option.as_str()) {
        Some("num")
    } else {
        None
    }
}

/// A lookup/list mode option (`command -v`, `sudo -l`, `screen -ls`).
pub fn is_query_option(base: &str, word: &str) -> bool {
    if base == "screen" && SCREEN_LIST_RE.fullmatch(word) {
        return true;
    }
    let queries = query_options(base);
    if word.starts_with("--") {
        return queries.contains(&word.split('=').next().unwrap_or(""));
    }
    let (flags, option, _) = short_bundle(base, word);
    option.is_some_and(|o| queries.contains(&o.as_str()))
        || flags
            .chars()
            .any(|c| queries.contains(&format!("-{c}").as_str()))
}

fn is_env_split_option(base: &str, word: &str) -> bool {
    if base != "env" {
        return false;
    }
    if word.starts_with("--") {
        return word.split('=').next() == Some("--split-string");
    }
    short_bundle(base, word).1.as_deref() == Some("-S")
}

fn program_after_double_dash(command: &str, base: &str, pos: usize, positionals: usize) -> usize {
    if base == "timeout" {
        let (_, end, word) = read_shell_word(command, pos);
        return if DURATION_RE.fullmatch(word) {
            end
        } else {
            pos
        };
    }
    let mut pos = pos;
    for _ in 0..positionals {
        pos = read_shell_word(command, skip_redirects(command, pos)).1;
    }
    pos
}

fn wrapper_base(word: &str) -> String {
    last_path_part(&deobfuscate(word)).to_lowercase()
}

/// Offset where the real program after any leading wrappers begins (`start` when none);
/// `wrappers` collects each wrapper word's offset.
pub fn wrapper_prefix_end(
    command: &str,
    start: usize,
    mut wrappers: Option<&mut Vec<usize>>,
) -> usize {
    let mut pos = start;
    let mut seen_prefix = false;
    loop {
        let after = skip_redirects(command, pos);
        if after != pos {
            pos = after;
            seen_prefix = true;
        }
        let (ws, we, word) = read_shell_word(command, pos);
        if ws == we {
            return start;
        }
        if is_env_assignment(word) {
            pos = we;
            seen_prefix = true;
            continue;
        }
        let base = wrapper_base(word);
        if MULTI_CALL_WORDS.contains(&base.as_str()) {
            let (nws, nwe, nword) = read_shell_word(command, we);
            if nws == nwe || nword.starts_with('-') {
                return if seen_prefix { ws } else { start };
            }
            seen_prefix = true;
            pos = we;
            continue;
        }
        if !WRAPPER_WORDS.contains(&base.as_str()) {
            return if seen_prefix { ws } else { start };
        }
        let wrapper_start = if seen_prefix { ws } else { start };
        seen_prefix = true;
        pos = we;
        if let Some(w) = wrappers.as_deref_mut() {
            w.push(ws);
        }
        let mut positionals = usize::from(base == "flock");
        loop {
            pos = skip_redirects(command, pos);
            let (ows, owe, oword) = read_shell_word(command, pos);
            let oword = long_option(&base, oword);
            if ows == owe || oword == "--" {
                pos = if ows != owe {
                    program_after_double_dash(command, &base, owe, positionals)
                } else {
                    owe
                };
                break;
            }
            if oword.starts_with('-') && oword != "-" {
                if is_query_option(&base, &oword) {
                    return start;
                }
                if is_env_split_option(&base, &oword) {
                    return wrapper_start;
                }
                if oword.contains('=') {
                    pos = owe;
                    continue;
                }
                let Some(kind) = option_kind(&base, &oword) else {
                    pos = owe;
                    continue;
                };
                let (vws, vwe, value) = read_shell_word(command, owe);
                if vws == vwe {
                    pos = owe;
                    continue;
                }
                if kind == "num" && !NUMBER_RE.fullmatch(value) {
                    return start;
                }
                pos = vwe;
                continue;
            }
            if base == "env" && is_env_assignment(&oword) {
                pos = owe;
                continue;
            }
            if positionals > 0 || (base == "timeout" && DURATION_RE.fullmatch(&oword)) {
                positionals = positionals.saturating_sub(1);
                pos = owe;
                continue;
            }
            break;
        }
    }
}

/// Blank every leading wrapper chain so the real verb sits at the command-position anchor.
pub fn strip_wrapper_prefixes(command: &str) -> String {
    let mut cuts: Vec<(usize, usize)> = iter_shell_command_starts(command)
        .into_iter()
        .filter_map(|s| {
            let e = wrapper_prefix_end(command, s, None);
            (e > s).then_some((s, e))
        })
        .collect();
    cuts.sort_unstable();
    let mut edits = Vec::new();
    let mut last_end = 0usize;
    let mut first = true;
    for (s, e) in cuts {
        if first || s >= last_end {
            edits.push((s, e, " ".to_string()));
            last_end = e;
            first = false;
        }
    }
    splice(command, &edits)
}

fn su_command_payload(args: &[String]) -> Option<String> {
    let mut index = 0;
    while index < args.len() {
        let token = &args[index];
        index += 1;
        if token == "--" {
            return None;
        }
        let (option, equals, value) = super::pystr::partition(token, "=");
        if option == "--command" || option == "--session-command" {
            return if equals {
                Some(value.to_string())
            } else {
                args.get(index).cloned()
            };
        }
        if [
            "--shell",
            "--group",
            "--supp-group",
            "--whitelist-environment",
            "--user",
        ]
        .contains(&option)
        {
            index += usize::from(!equals);
            continue;
        }
        let mut chars = token.chars();
        if chars.next() != Some('-') || !chars.next().is_some_and(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        let body = &token[1..];
        for (off, c) in body.char_indices() {
            let rest = &body[off + c.len_utf8()..];
            if c == 'c' {
                return if rest.is_empty() {
                    args.get(index).cloned()
                } else {
                    Some(rest.to_string())
                };
            }
            if "sgGwu".contains(c) {
                index += usize::from(rest.is_empty());
                break;
            }
        }
    }
    None
}

fn carried_payloads(command: &str) -> Vec<String> {
    let mut out: Vec<String> = execution_flag_findings(command)
        .into_iter()
        .filter_map(|(_, p)| p.filter(|p| !p.is_empty()))
        .collect();
    for segment in iter_top_level_shell_segments(command) {
        for (start, _, word) in iter_shell_command_word_spans(segment) {
            let name = wrapper_base(&word);
            if !matches!(name.as_str(), "env" | "su" | "runuser") {
                continue;
            }
            let Some(tokens) = shell_segment_tokens(&shell_command_segment(segment, start), 0)
                .filter(|t| !t.is_empty())
            else {
                continue;
            };
            let payload = if name == "env" {
                env_split_payload(&tokens, 0, false, &mut Capped::off())
            } else {
                su_command_payload(&tokens[1..])
            };
            if let Some(p) = payload.filter(|p| !p.is_empty()) {
                out.push(p);
            }
        }
    }
    out
}

/// Variants for literal command strings carried by env -S / su -c / runuser -c / sh -c.
pub fn carried_command_variants(command: &str, capped: &mut Capped, sink: Sink<'_>) -> bool {
    let mut seen: HashSet<String> = HashSet::from([command.to_string()]);
    let mut frontier = vec![command.to_string()];
    for _ in 0..MAX_CARRIER_DEPTH {
        let mut nested = Vec::new();
        for source in &frontier {
            for payload in carried_payloads(source) {
                if !seen.insert(payload.clone()) {
                    continue;
                }
                if command_detection_variants(&payload, 0, capped, true, sink) {
                    return true;
                }
                let payload = blank_literal_heredoc_bodies(&payload);
                let peeled = strip_wrapper_prefixes(&payload);
                nested.push(payload);
                if command_detection_variants(&peeled, 0, capped, true, sink) {
                    return true;
                }
                if seen.insert(peeled.clone()) {
                    nested.push(peeled);
                }
            }
        }
        frontier = nested;
    }
    false
}

/// The shared detection variants plus wrapper-peeled and carried-payload projections.
pub fn hardline_detection_variants(command: &str, capped: &mut Capped, sink: Sink<'_>) -> bool {
    let mut seen: HashSet<String> = HashSet::new();
    let mut emit = |variant: String| -> bool {
        let dequoted = if variant.to_lowercase().contains("rm") {
            dequote_rm_operands(&variant)
        } else {
            variant.clone()
        };
        for cand in [variant, dequoted] {
            if seen.insert(cand.clone()) && sink(cand) {
                return true;
            }
        }
        false
    };
    let masked = blank_literal_heredoc_bodies(&mask_quoted_newlines(command));
    let stripped = strip_wrapper_prefixes(&masked);
    if command_detection_variants(command, 0, capped, true, &mut emit) {
        return true;
    }
    if stripped != masked {
        if command_detection_variants(&stripped, 0, capped, true, &mut emit) {
            return true;
        }
        if carried_command_variants(&stripped, capped, &mut emit) {
            return true;
        }
    }
    carried_command_variants(&blank_literal_heredoc_bodies(command), capped, &mut emit)
}

/// `command` with literal heredoc bodies blanked (newlines kept).
pub fn blank_literal_heredoc_bodies(command: &str) -> String {
    let spans = literal_heredoc_bodies(command);
    if spans.is_empty() {
        return command.to_string();
    }
    let mut out = command.to_string();
    for (a, b) in spans.into_iter().rev() {
        let blanked: String = out[a..b]
            .chars()
            .map(|c| if c == '\n' { '\n' } else { ' ' })
            .collect();
        out = format!("{}{}{}", &out[..a], blanked, &out[b..]);
    }
    out
}

/// Each quoted operand word of an `rm` quote-removed, as the shell passes it.
pub fn dequote_rm_operands(variant: &str) -> String {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut cursor = 0;
    for m in RM_FLAG_PREFIX_RE.find_iter(variant, 0) {
        let mut pos = m.end();
        if pos < cursor {
            continue;
        }
        for _ in 0..MAX_RM_OPERANDS {
            let (ws, we, word) = read_shell_word(variant, pos);
            if ws == we {
                break;
            }
            if word.contains(['\'', '"']) {
                let quoted_glob = scan_shell(word, 0, None, Opts::NONE).any(|s| {
                    s.kind == Kind::Char
                        && s.quote.is_some()
                        && matches!(word.as_bytes()[s.i], b'*' | b'?' | b'[')
                });
                if !quoted_glob {
                    let plain = strip_shell_word_syntax(word);
                    if !plain.is_empty()
                        && !plain
                            .chars()
                            .any(|c| is_py_space(c) || ";|&()<>`".contains(c))
                    {
                        edits.push((ws, we, plain));
                    }
                }
            }
            pos = we;
        }
        cursor = pos;
    }
    if edits.is_empty() {
        variant.to_string()
    } else {
        splice(variant, &edits)
    }
}

fn continues(line: &str) -> bool {
    (line.len() - line.trim_end_matches('\\').len()) % 2 == 1
}

/// Spans of quoted-delimiter heredoc bodies that a literal reader (`cat`, `tee`) only copies.
pub fn literal_heredoc_bodies(command: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut cursor = 0;
    for c in QUOTED_HEREDOC_RE.captures_iter(command, 0) {
        let m = c.get(0).expect("group 0");
        if m.start() < cursor {
            continue;
        }
        let line_start = command[..m.start()].rfind('\n').map_or(0, |p| p + 1);
        let head = &command[line_start..m.start()];
        let last = head.rsplit([';', '&', '|', '(']).next().unwrap_or("");
        let words = super::pystr::split_ws(last);
        let Some(first) = words.first() else { continue };
        let reader = basename(first).to_lowercase();
        if reader != "cat" && reader != "tee" {
            continue;
        }
        let delim = c.get(2).map_or("", |x| x.as_str());
        let mut header = c.get(3).map_or("", |x| x.as_str()).to_string();
        let mut body_start = m.end();
        for _ in 0..9 {
            if !continues(&header) || header.contains(['|', ';', '&']) {
                break;
            }
            let line_end = command[body_start.min(command.len())..]
                .find('\n')
                .map_or(command.len(), |p| body_start + p);
            header.pop();
            header.push_str(&command[body_start.min(command.len())..line_end]);
            body_start = line_end + 1;
        }
        if header.contains(['|', ';', '&']) || continues(&header) || body_start > command.len() {
            continue;
        }
        // `^\t*DELIM$` (multiline) from body_start.
        let mut close: Option<(usize, usize)> = None;
        let mut p = body_start;
        while p <= command.len() {
            let eol = command[p..].find('\n').map_or(command.len(), |q| p + q);
            if command[p..eol].trim_start_matches('\t') == delim {
                close = Some((p, eol));
                break;
            }
            if eol >= command.len() {
                break;
            }
            p = eol + 1;
        }
        cursor = close.map_or(command.len(), |(_, e)| e);
        spans.push((body_start, close.map_or(cursor, |(s, _)| s)));
    }
    spans
}

/// Each escaped `;`/`&`/`|`, blank or quote becomes `_` so it stays inside its word after
/// normalization (`git_options._join_escaped_word_chars`).
pub fn join_escaped_word_chars(command: &str) -> String {
    ESCAPED_SPAN_RE.sub(command, |c| {
        let span = c.get(0).expect("group 0").as_str();
        let chars: &str = if span.starts_with('\'') {
            ";&|"
        } else {
            ";&| \t\"'`"
        };
        let mut out = String::with_capacity(span.len());
        let mut it = span.chars().peekable();
        while let Some(ch) = it.next() {
            if ch == '\\'
                && let Some(&n) = it.peek()
                && n != '\n'
            {
                it.next();
                if chars.contains(n) {
                    out.push('_');
                } else {
                    out.push('\\');
                    out.push(n);
                }
                continue;
            }
            out.push(ch);
        }
        out
    })
}
