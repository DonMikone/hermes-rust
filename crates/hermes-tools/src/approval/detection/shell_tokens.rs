//! Span-keeping shell word lexer for quoted grep operands (`approval/detection/shell_tokens.py`).

use super::budget::{Kind, Opts, scan_shell};
use super::pystr::{char_at, is_py_space};

/// One word: `(value, start, end, inert)`; `inert` = a wholly single-quoted operand.
pub type Token = (String, usize, usize, bool);

fn backtick_end_from(segment: &str, i: usize) -> Option<usize> {
    let b = segment.as_bytes();
    let mut j = segment[i + 1..].find('`').map(|p| i + 1 + p);
    while let Some(k) = j {
        if b[k - 1] != b'\\' {
            break;
        }
        j = segment[k + 1..].find('`').map(|p| k + 1 + p);
    }
    j
}

/// Shell words of the simple command starting at `start`, or `None` on malformed quoting.
pub fn shell_tokens_with_spans(segment: &str, start: usize) -> Option<Vec<Token>> {
    let t = segment.as_bytes();
    let mut tokens: Vec<Token> = Vec::new();
    let mut value = String::new();
    let mut token_start: Option<usize> = None;
    let mut quote: Option<u8> = None;
    let mut depth = 0usize;
    let mut in_backtick = false;
    let flush = |tokens: &mut Vec<Token>, value: &str, ts: usize, end: usize| {
        let raw = &segment[ts..end];
        let inert = (raw.starts_with('\'') && raw.ends_with('\'') && !raw.is_empty())
            || (raw.contains("='") && raw.ends_with('\''));
        tokens.push((value.to_string(), ts, end, inert));
    };
    let mut end_at = segment.len();
    for s in scan_shell(segment, start, None, Opts::NONE) {
        let i = s.i;
        let ch = t[i];
        if s.kind == Kind::Char && quote.is_none() {
            let c = char_at(segment, i).unwrap_or(' ');
            if is_py_space(c) && c != '\n' {
                if let Some(ts) = token_start.take() {
                    flush(&mut tokens, &value, ts, i);
                    value.clear();
                }
                continue;
            }
            if t[i..].starts_with(b"$(") {
                depth += 1;
            } else if ch == b'`' {
                if in_backtick {
                    in_backtick = false;
                } else if depth == 0 && backtick_end_from(segment, i).is_none() {
                    end_at = i;
                    break;
                } else {
                    in_backtick = true;
                }
            } else if ch == b')' {
                if depth == 0 {
                    end_at = i;
                    break;
                }
                depth -= 1;
            } else if matches!(ch, b';' | b'|' | b'&' | b'\n') {
                end_at = i;
                break;
            }
        }
        if token_start.is_none() {
            token_start = Some(i);
        }
        if s.kind == Kind::Quote {
            quote = if quote.is_some() { None } else { Some(ch) };
        } else if s.kind == Kind::Esc {
            value.push(char_at(segment, i + 1).unwrap_or(' '));
        } else if ch == b'\\' && quote.is_none() {
            return None;
        } else {
            value.push(char_at(segment, i).unwrap_or(' '));
        }
    }
    if quote.is_some() {
        return None;
    }
    if let Some(ts) = token_start {
        flush(&mut tokens, &value, ts, end_at);
    }
    Some(tokens)
}
