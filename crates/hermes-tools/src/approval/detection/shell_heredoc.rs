//! Conservative heredoc masking for shell-command scanners (`approval/detection/shell_heredoc.py`).

use super::pystr::{char_at, is_py_space, prev_char};
use crate::approval::pyre::Re;
use std::sync::LazyLock;

static INERT_CONSUMER_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("shell_heredoc._INERT_HEREDOC_CONSUMER_RE"));
static STRICT_CONSUMER_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("shell_heredoc._STRICT_INERT_HEREDOC_CONSUMER_RE"));
static PIPE_FILTER_RE: LazyLock<Re> = LazyLock::new(|| Re::table("shell_heredoc._PIPE_FILTER_RE"));

fn span_end(command: &str, cursor: usize, closer: u8) -> usize {
    let t = command.as_bytes();
    let mut end = cursor + 1;
    while end < t.len() {
        if t[end] == closer {
            return end + 1;
        }
        end += if t[end] == b'\\' && end + 1 < t.len() {
            2
        } else {
            1
        };
    }
    end.min(t.len())
}

fn boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

/// Blank inert quoted spans; keep `$(`/backtick-bearing ones visible.
fn mask_simple_quotes(command: &str) -> String {
    let t = command.as_bytes();
    let mut out = String::new();
    let mut cursor = 0;
    while cursor < t.len() {
        let ch = t[cursor];
        if ch == b'\'' || ch == b'"' {
            let end = if ch == b'\'' {
                command[cursor + 1..]
                    .find('\'')
                    .map_or(0, |p| cursor + 1 + p + 1)
            } else {
                boundary(command, span_end(command, cursor, b'"'))
            };
            let segment = if end > cursor {
                &command[cursor..end]
            } else {
                ""
            };
            if !segment.ends_with(ch as char) || segment.len() < 2 && ch == b'"' && end <= cursor {
                out.push_str(&command[cursor..]);
                break;
            }
            let keep = ch == b'"' && (segment.contains("$(") || segment.contains('`'));
            if keep {
                out.push_str(segment);
            } else {
                out.push(ch as char);
                out.push(ch as char);
            }
            cursor = end;
        } else if ch == b'`' {
            let end = boundary(command, span_end(command, cursor, b'`'));
            out.push_str(&command[cursor..end]);
            cursor = end;
        } else {
            let c = char_at(command, cursor).unwrap_or(' ');
            out.push(c);
            cursor += c.len_utf8();
        }
    }
    out
}

/// One `<<` opener -> `(end, delimiter, strip_tabs, quoted)`.
fn parse_heredoc_operator(command: &str, index: usize) -> Option<(usize, String, bool, bool)> {
    let t = command.as_bytes();
    if !t[index..].starts_with(b"<<") || t[index..].starts_with(b"<<<") {
        return None;
    }
    let strip_tabs = t.get(index + 2) == Some(&b'-');
    let mut cursor = index + if strip_tabs { 3 } else { 2 };
    while cursor < t.len() && matches!(t[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    if cursor >= t.len() || matches!(t[cursor], b'\r' | b'\n') {
        return None;
    }
    let mut delim = String::new();
    let mut quoted = false;
    while cursor < t.len() {
        let c = char_at(command, cursor).unwrap_or(' ');
        if is_py_space(c) || ";&|<>()".contains(c) {
            break;
        }
        if c == '$' {
            return None;
        }
        if c == '\\' {
            if cursor + 1 >= t.len() || matches!(t[cursor + 1], b'\r' | b'\n') {
                return None;
            }
            quoted = true;
            let n = char_at(command, cursor + 1).unwrap_or(' ');
            delim.push(n);
            cursor += 1 + n.len_utf8();
        } else if c == '\'' || c == '"' {
            quoted = true;
            cursor += 1;
            loop {
                if cursor >= t.len() {
                    return None;
                }
                let mut cur = char_at(command, cursor).unwrap_or(' ');
                if cur == c {
                    break;
                }
                if cur == '\r' || cur == '\n' {
                    return None;
                }
                if c == '"' && cur == '\\' {
                    if cursor + 1 >= t.len() {
                        return None;
                    }
                    if b"$`\"\\\n".contains(&t[cursor + 1]) {
                        cursor += 1;
                        cur = char_at(command, cursor).unwrap_or(' ');
                    }
                }
                delim.push(cur);
                cursor += cur.len_utf8();
            }
            cursor += 1;
        } else {
            delim.push(c);
            cursor += c.len_utf8();
        }
    }
    if delim.is_empty() && !quoted {
        return None;
    }
    Some((cursor, delim, strip_tabs, quoted))
}

fn is_fd_redirect_ampersand(command: &str, index: usize) -> bool {
    let t = command.as_bytes();
    let before = if index > 0 { t[index - 1] } else { 0 };
    let after = t.get(index + 1).copied().unwrap_or(0);
    before == b'<' || before == b'>' || after == b'>'
}

type Spec = (String, bool, bool, usize);

struct Unit {
    end: usize,
    specs: Vec<Spec>,
    unknown: bool,
    operators: Vec<(usize, &'static str)>,
    owner_start: usize,
}

fn scan_unit(command: &str, start: usize) -> Unit {
    let t = command.as_bytes();
    let mut cursor = start;
    let mut quote: Option<u8> = None;
    let mut comment = false;
    let mut u = Unit {
        end: start,
        specs: Vec::new(),
        unknown: false,
        operators: Vec::new(),
        owner_start: start,
    };
    while cursor < t.len() {
        let ch = t[cursor];
        if ch == b'\n' && (comment || quote.is_none()) {
            break;
        }
        let escaped = ch == b'\\' && quote != Some(b'\'') && !comment && cursor + 1 < t.len();
        if comment || quote.is_some() || escaped {
            if Some(ch) == quote {
                quote = None;
            }
            cursor += if escaped { 2 } else { 1 };
        } else if matches!(ch, b'\'' | b'"' | b'`') {
            quote = Some(ch);
            cursor += 1;
        } else if ch == b'#'
            && (cursor == start
                || prev_char(command, cursor)
                    .is_some_and(|p| is_py_space(p) || ";&|()".contains(p)))
        {
            comment = true;
            cursor += 1;
        } else if t[cursor..].starts_with(b"<<<") {
            cursor += 3;
        } else if t[cursor..].starts_with(b"<<") {
            match parse_heredoc_operator(command, cursor) {
                None => {
                    u.unknown = true;
                    cursor += 2;
                }
                Some((end, d, s, q)) => {
                    u.specs.push((d, s, q, cursor));
                    cursor = end;
                }
            }
        } else if matches!(ch, b';' | b'|' | b'&')
            && !(ch == b'&' && is_fd_redirect_ampersand(command, cursor))
        {
            let pair = &t[cursor..(cursor + 2).min(t.len())];
            let op: &'static str = match pair {
                b"||" => "||",
                b"|&" => "|&",
                b"&&" => "&&",
                _ => match ch {
                    b';' => ";",
                    b'|' => "|",
                    _ => "&",
                },
            };
            u.operators.push((cursor, op));
            cursor += op.len();
            if u.specs.is_empty() {
                u.owner_start = cursor;
            }
        } else {
            cursor += 1;
        }
    }
    u.end = boundary(command, cursor.min(t.len()));
    u
}

fn feeds_only_inert_owner(
    command: &str,
    start: usize,
    end: usize,
    first_opener: usize,
    ops: &[(usize, &str)],
    consumer: &Re,
) -> bool {
    let before: Vec<usize> = ops
        .iter()
        .filter(|(i, _)| *i < first_opener)
        .map(|(i, op)| i + op.len())
        .collect();
    let after: Vec<(usize, &str)> = ops
        .iter()
        .filter(|(i, _)| *i > first_opener)
        .copied()
        .collect();
    if after.iter().any(|(_, op)| *op != "|" && *op != "|&") {
        return false;
    }
    let mut bounds: Vec<usize> = after.iter().map(|(i, _)| *i).collect();
    bounds.push(end);
    let owner_from = before.last().copied().unwrap_or(start);
    if !consumer.is_match(&mask_simple_quotes(&command[owner_from..bounds[0]])) {
        return false;
    }
    after.iter().enumerate().all(|(k, (i, op))| {
        let a = boundary(command, i + op.len()).min(bounds[k + 1]);
        PIPE_FILTER_RE.is_match(&mask_simple_quotes(&command[a..bounds[k + 1]]))
    })
}

pub(super) fn trailing_backslashes(s: &str) -> usize {
    s.len() - s.trim_end_matches('\\').len()
}

/// Position after an exact heredoc terminator line.
fn find_close(
    command: &str,
    body_start: usize,
    delim: &str,
    strip_tabs: bool,
    joins: bool,
) -> Option<usize> {
    let mut cursor = body_start.min(command.len());
    let mut line = String::new();
    loop {
        let newline = command[cursor..].find('\n').map(|p| cursor + p);
        let after = newline.map_or(command.len(), |n| n + 1);
        let piece = &command[cursor..after];
        let piece = piece.strip_suffix('\n').unwrap_or(piece);
        let piece = piece.strip_suffix('\r').unwrap_or(piece);
        line.push_str(piece);
        cursor = after;
        if joins && newline.is_some() && trailing_backslashes(&line) % 2 == 1 {
            line.pop();
            continue;
        }
        let cand = if strip_tabs {
            line.trim_start_matches('\t')
        } else {
            line.as_str()
        };
        if cand == delim {
            return Some(after);
        }
        newline?;
        line.clear();
    }
}

fn rfind_newline(command: &str, from: usize, to: usize) -> Option<usize> {
    if to <= from {
        return None;
    }
    command[from..to].rfind('\n').map(|p| from + p)
}

/// `(start, end)` of every heredoc body without its terminator line; `None` when unparsable.
pub fn heredoc_body_spans(command: &str) -> Option<Vec<(usize, usize)>> {
    let mut spans = Vec::new();
    let mut start = if command.contains("<<") {
        0
    } else {
        command.len()
    };
    while start < command.len() {
        let u = scan_unit(command, start);
        if u.unknown {
            return None;
        }
        let mut body = u.end + 1;
        for (d, s, q, _) in &u.specs {
            let close = find_close(command, body, d, *s, !q)?;
            let term = rfind_newline(command, body, close.saturating_sub(1)).map_or(0, |n| n + 1);
            spans.push((body, body.max(term)));
            body = close;
        }
        start = if u.specs.is_empty() { u.end + 1 } else { body };
    }
    Some(spans)
}

fn inert_body_ranges(command: &str, consumer: &Re) -> Vec<(usize, usize)> {
    let Some(last_opener) = command.rfind("<<") else {
        return Vec::new();
    };
    let mut ranges = Vec::new();
    let mut start = 0;
    while start <= last_opener {
        let u = scan_unit(command, start);
        if u.unknown {
            return Vec::new();
        }
        if u.specs.is_empty() {
            if u.end >= command.len() {
                break;
            }
            start = u.end + 1;
            continue;
        }
        if u.end >= command.len() {
            return Vec::new();
        }
        let mut body = u.end + 1;
        let mut body_ranges = Vec::new();
        for (d, s, _, opener) in &u.specs {
            let Some(close) = find_close(command, body, d, *s, false) else {
                return Vec::new();
            };
            body_ranges.push((body, close, *opener));
            body = close;
        }
        let masked_opener = mask_simple_quotes(&command[start..u.end]);
        if u.specs.iter().all(|(_, _, q, _)| *q)
            && !["$(", "`", "<(", ">(", "(", ")", "{", "}"]
                .iter()
                .any(|m| masked_opener.contains(m))
            && feeds_only_inert_owner(command, start, u.end, u.specs[0].3, &u.operators, consumer)
        {
            ranges.extend(body_ranges.iter().map(|(a, b, _)| (*a, *b)));
        }
        start = body;
    }
    ranges
}

fn replace_ranges(command: &str, ranges: &[(usize, usize)], keep_newlines: bool) -> String {
    let mut out = String::with_capacity(command.len());
    let mut prev = 0;
    for (a, b) in ranges {
        out.push_str(&command[prev..*a]);
        if keep_newlines {
            out.push_str(&"\n".repeat(command[*a..*b].matches('\n').count()));
        }
        prev = *b;
    }
    out.push_str(&command[prev..]);
    out
}

/// Mask provably inert heredoc bodies (newlines kept).
pub fn strip_inert_heredoc_bodies(command: &str, mask_code_consumers: bool) -> String {
    let re: &Re = if mask_code_consumers {
        &INERT_CONSUMER_RE
    } else {
        &STRICT_CONSUMER_RE
    };
    replace_ranges(command, &inert_body_ranges(command, re), true)
}

/// Drop provably inert heredoc bodies (terminator lines stay) for the approval scanners.
pub fn mask_heredoc_bodies_for_shell_scan(command: &str, code_consumers: bool) -> String {
    let re: &Re = if code_consumers {
        &INERT_CONSUMER_RE
    } else {
        &STRICT_CONSUMER_RE
    };
    let bodies: Vec<(usize, usize)> = inert_body_ranges(command, re)
        .into_iter()
        .map(|(s, e)| {
            (
                s,
                s.max(rfind_newline(command, s, e.saturating_sub(1)).map_or(0, |n| n + 1)),
            )
        })
        .collect();
    replace_ranges(command, &bodies, false)
}
