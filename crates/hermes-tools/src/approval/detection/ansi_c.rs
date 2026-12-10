//! Rewrite bash/zsh ANSI-C quoting (`$'...'`) into plain single quotes (`approval/detection/ansi_c.py`).

use super::pystr::{char_at, is_py_space, prev_char};

const NAMED: &[(char, char)] = &[
    ('a', '\x07'),
    ('b', '\x08'),
    ('e', '\x1b'),
    ('E', '\x1b'),
    ('f', '\x0c'),
    ('n', '\n'),
    ('r', '\r'),
    ('t', '\t'),
    ('v', '\x0b'),
    ('\\', '\\'),
    ('\'', '\''),
    ('"', '"'),
    ('?', '?'),
];

fn hex_run(c: &[char], from: usize, max: usize, radix: u32) -> usize {
    c[from..]
        .iter()
        .take(max)
        .take_while(|ch| ch.is_digit(radix))
        .count()
}

/// `_ESCAPE_RE.sub(_decode_escape, body)`.
fn decode_escapes(body: &str) -> String {
    let c: Vec<char> = body.chars().collect();
    let mut out = String::with_capacity(body.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] != '\\' || i + 1 >= c.len() {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let d = c[i + 1];
        let mut handled = None;
        match d {
            'x' | 'u' | 'U' => {
                let max = match d {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let k = hex_run(&c, i + 2, max, 16);
                if k > 0 {
                    let digits: String = c[i + 2..i + 2 + k].iter().collect();
                    let code = u32::from_str_radix(&digits, 16).unwrap_or(u32::MAX);
                    let s = match char::from_u32(code) {
                        Some(ch) if code <= 0x10FFFF => ch.to_string(),
                        _ => c[i..i + 2 + k].iter().collect(),
                    };
                    handled = Some((s, 2 + k));
                }
            }
            '0'..='7' => {
                let k = hex_run(&c, i + 1, 3, 8);
                let digits: String = c[i + 1..i + 1 + k].iter().collect();
                let v = u32::from_str_radix(&digits, 8).unwrap_or(0) & 0xFF;
                handled = Some((char::from_u32(v).unwrap_or('\0').to_string(), 1 + k));
            }
            'c' if i + 2 < c.len() => {
                let v = (c[i + 2] as u32) & 0x1F;
                handled = Some((char::from_u32(v).unwrap_or('\0').to_string(), 3));
            }
            _ => {}
        }
        if handled.is_none() {
            handled = Some(match NAMED.iter().find(|(k, _)| *k == d) {
                Some((_, v)) => (v.to_string(), 2),
                None => (c[i..i + 2].iter().collect(), 2),
            });
        }
        let (s, adv) = handled.expect("set");
        out.push_str(&s);
        i += adv;
    }
    out
}

fn single_quoted(body: &str) -> String {
    let lit = decode_escapes(body);
    let lit = lit.split('\0').next().unwrap_or("");
    format!("'{}'", lit.replace('\'', "'\"'\"'"))
}

/// Offset just past the closing quote of the `$'...'` at `start`.
fn ansi_c_span_end(text: &str, start: usize) -> Option<usize> {
    let t = text.as_bytes();
    let mut p = start + 2;
    while p < t.len() {
        match t[p] {
            b'\\' => {
                if p + 1 >= t.len() {
                    return None;
                }
                p += 1 + char_at(text, p + 1).map_or(1, char::len_utf8);
            }
            b'\'' => return Some(p + 1),
            _ => p += char_at(text, p).map_or(1, char::len_utf8),
        }
    }
    None
}

/// Whether the `#` at `index` starts a comment (it must begin a word; an escaped separator
/// before it keeps it literal).
pub fn is_shell_comment_start(command: &str, index: usize) -> bool {
    let t = command.as_bytes();
    if index >= t.len() {
        return false;
    }
    if t[index] != b'#' || index == 0 {
        return t[index] == b'#';
    }
    let prev = match prev_char(command, index) {
        Some(p) => p,
        None => return true,
    };
    if !(is_py_space(prev) || ";&|()<>".contains(prev)) {
        return false;
    }
    let mut j = index - prev.len_utf8();
    let mut count = 0;
    while j > 0 && t[j - 1] == b'\\' {
        count += 1;
        j -= 1;
    }
    count % 2 == 0
}

fn skip_continuations(command: &str, mut i: usize) -> usize {
    while command.as_bytes()[i.min(command.len())..].starts_with(b"\\\n") {
        i += 2;
    }
    i
}

#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    U,
    Dq,
    Paren(usize),
    Tick,
}

/// `expand_ansi_c_quotes`: each shell-recognized `$'...'` span rewritten as `'decoded'`.
pub fn expand_ansi_c_quotes(command: &str) -> String {
    if !command.contains('$') {
        return command.to_string();
    }
    let t = command.as_bytes();
    let n = t.len();
    let mut out = String::with_capacity(command.len());
    let mut stack = vec![Ctx::U];
    let mut i = 0;
    while i < n {
        let ch = t[i];
        let ctx = *stack.last().expect("ctx");
        if t[i..].starts_with(b"\\\n") {
            i += 2;
            continue;
        }
        let clen = char_at(command, i).map_or(1, char::len_utf8);
        if ch == b'\\' {
            let end = if i + 1 < n {
                i + 1 + char_at(command, i + 1).map_or(1, char::len_utf8)
            } else {
                n
            };
            out.push_str(&command[i..end]);
            i = end;
            continue;
        }
        let after = if ch == b'$' {
            skip_continuations(command, i + 1)
        } else {
            i + 1
        };
        let following = t.get(after).copied();
        if ch == b'$' && following == Some(b'$') {
            out.push_str("$$");
            i = after + 1;
            continue;
        }
        if ctx == Ctx::Dq {
            if ch == b'"' {
                stack.pop();
            } else if (ch == b'$' && following == Some(b'(')) || ch == b'`' {
                if ch == b'$' {
                    stack.push(Ctx::Paren(0));
                    out.push_str("$(");
                    i = after + 1;
                } else {
                    stack.push(Ctx::Tick);
                    out.push('`');
                    i += 1;
                }
                continue;
            }
            out.push_str(&command[i..i + clen]);
            i += clen;
            continue;
        }
        if ch == b'$'
            && following == Some(b'\'')
            && let Some(end) = ansi_c_span_end(command, after - 1)
        {
            out.push_str(&single_quoted(&command[after + 1..end - 1]));
            i = end;
            continue;
        }
        if ch == b'$' && following == Some(b'"') {
            i = after;
            continue;
        }
        if ch == b'\'' {
            let end = command[i + 1..].find('\'').map_or(n, |p| i + 1 + p + 1);
            out.push_str(&command[i..end]);
            i = end;
            continue;
        }
        if ch == b'#' && is_shell_comment_start(command, i) {
            let end = command[i..].find('\n').map_or(n, |p| i + p);
            out.push_str(&command[i..end]);
            i = end;
            continue;
        }
        if ch == b'"' {
            stack.push(Ctx::Dq);
        } else if ctx == Ctx::Tick && ch == b'`' {
            stack.pop();
        } else if let Ctx::Paren(depth) = ctx {
            if ch == b'(' {
                *stack.last_mut().expect("ctx") = Ctx::Paren(depth + 1);
            } else if ch == b')' {
                if depth > 0 {
                    *stack.last_mut().expect("ctx") = Ctx::Paren(depth - 1);
                } else {
                    stack.pop();
                }
            }
        }
        out.push_str(&command[i..i + clen]);
        i += clen;
    }
    out
}
