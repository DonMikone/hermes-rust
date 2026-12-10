//! GNU `env -S` / `--split-string` projection (`approval/detection/env_split.py`).

use super::budget;
use super::patterns::{Capped, command_wrapper_options_with_arg};
use super::shlex;
use super::wrappers::short_bundle;
use crate::approval::pyre::Re;
use std::sync::LazyLock;

static EXPANSION_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("env_split._ENV_SPLIT_EXPANSION_RE"));
static ASSIGNMENT_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("env_split._ENV_SPLIT_ASSIGNMENT_RE"));
static MARKER_RE: LazyLock<Re> = LazyLock::new(|| Re::table("env_split._ENV_SPLIT_MARKER_RE"));

/// GNU env -S literal argv (not POSIX shell words); `None` when env would reject it.
pub fn split_env_string(payload: &str) -> Option<Vec<String>> {
    let c: Vec<char> = payload.chars().collect();
    let mut args = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        i += 1;
        if ch == '\\' {
            if i == c.len() {
                return None;
            }
            let e = c[i];
            if quote == Some('\'') && e != '\'' && e != '\\' {
                word.push(ch);
                started = true;
                continue;
            }
            i += 1;
            if e == 'c' {
                if quote.is_some() {
                    return None;
                }
                break;
            }
            if e == '_' && quote.is_none() {
                if started {
                    args.push(std::mem::take(&mut word));
                }
                word.clear();
                started = false;
                continue;
            }
            let mapped = match e {
                'f' => '\x0c',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\x0b',
                '#' | '$' | '"' | '\'' | '\\' => e,
                '_' => ' ',
                _ => return None,
            };
            word.push(mapped);
            started = true;
            continue;
        }
        if (ch == '\'' || ch == '"') && (quote.is_none() || quote == Some(ch)) {
            quote = if quote.is_none() { Some(ch) } else { None };
            started = true;
            continue;
        }
        if quote.is_none() && " \t\n\r\x0b\x0c".contains(ch) {
            if started {
                args.push(std::mem::take(&mut word));
            }
            word.clear();
            started = false;
            continue;
        }
        if quote.is_none() && ch == '#' && !started {
            break;
        }
        if ch == '$' && quote != Some('\'') {
            return None;
        }
        word.push(ch);
        started = true;
    }
    if quote.is_some() {
        return None;
    }
    if started {
        args.push(word);
    }
    Some(args)
}

fn split_env_string_unresolved(payload: &str) -> Option<Vec<String>> {
    budget::charge(payload.chars().count());
    let t = payload.as_bytes();
    let mut out = String::new();
    let mut names: Vec<String> = Vec::new();
    let mut quote: Option<u8> = None;
    let mut index = 0;
    let mut word_start = true;
    while index < t.len() {
        let ch = t[index];
        if quote.is_none() && ((ch == b'#' && word_start) || t[index..].starts_with(b"\\c")) {
            out.push_str(if ch == b'\\' { "\\c" } else { "#" });
            break;
        }
        if ch == b'\\' {
            let end = (index + 2).min(t.len());
            let end = (end..=t.len())
                .find(|e| payload.is_char_boundary(*e))
                .unwrap_or(t.len());
            out.push_str(&payload[index..end]);
            word_start = quote.is_none() && t[index..].starts_with(b"\\_");
            index = end;
            continue;
        }
        word_start = quote.is_none() && b" \t\n\r\x0b\x0c".contains(&ch);
        if (ch == b'\'' || ch == b'"') && (quote.is_none() || quote == Some(ch)) {
            if quote.is_none() {
                out.push(ch as char);
                out.push_str("\0Q\0");
                quote = Some(ch);
                index += 1;
                continue;
            }
            quote = None;
        } else if ch == b'$' && quote != Some(b'\'') {
            let end = EXPANSION_RE.match_end(payload, index)?;
            out.push_str(&format!("\0{}\0", names.len()));
            names.push(payload[index..end].to_string());
            index = end;
            continue;
        }
        let clen = payload[index..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&payload[index..index + clen]);
        index += clen;
    }
    budget::charge(out.chars().count());
    let mut args = split_env_string(&out)?;
    let first = executable_field(&mut args);
    Some(
        args[first..]
            .iter()
            .map(|a| {
                MARKER_RE.sub(a, |m| {
                    let g = m.get(1).map_or("", |x| x.as_str());
                    if g == "Q" {
                        String::new()
                    } else {
                        g.parse::<usize>()
                            .ok()
                            .and_then(|i| names.get(i).cloned())
                            .unwrap_or_default()
                    }
                })
            })
            .collect(),
    )
}

fn executable_field(args: &mut [String]) -> usize {
    let mut first = 0;
    while first < args.len() {
        if ASSIGNMENT_RE.match_end(&args[first], 0).is_some() {
            first += 1;
            continue;
        }
        let caps: Vec<String> = MARKER_RE
            .captures_iter(&args[first], 0)
            .map(|c| c.get(1).map_or("", |m| m.as_str()).to_string())
            .collect();
        if caps.is_empty() {
            break;
        }
        let literal = MARKER_RE.replace_all(&args[first], "");
        if !literal.is_empty() {
            args[first] = literal;
            break;
        }
        if caps.iter().any(|g| g == "Q") {
            break;
        }
        first += 1;
    }
    first
}

/// The argv an env -S string runs, joined with literal separators protected.
pub fn env_split_payload(
    tokens: &[String],
    depth: usize,
    unresolved: bool,
    capped: &mut Capped,
) -> Option<String> {
    let mut index = 1;
    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--" || !token.starts_with('-') {
            return None;
        }
        let (option, equals, value) = super::pystr::partition(token, "=");

        let attached: Option<String> = if option == "--split-string" {
            equals.then(|| value.to_string())
        } else if token.starts_with("--") {
            index += if !equals && command_wrapper_options_with_arg("env").contains(&option) {
                2
            } else {
                1
            };
            continue;
        } else {
            let (_, owner, rest) = short_bundle("env", token);
            if owner.as_deref() != Some("-S") {
                index += if owner.is_some() && rest.is_empty() {
                    2
                } else {
                    1
                };
                continue;
            }
            (!rest.is_empty()).then_some(rest)
        };
        if attached.is_none() {
            index += 1;
        }
        let payload = match &attached {
            Some(a) => a.clone(),
            None => tokens.get(index).cloned().unwrap_or_default(),
        };
        let mut args = split_env_string(&payload);
        if args.is_none() && unresolved {
            args = split_env_string_unresolved(&payload);
        }
        let args = args?;
        let mut rebuilt = args;
        rebuilt.extend(tokens[(index + 1).min(tokens.len())..].iter().cloned());
        if rebuilt.first().is_some_and(|r| r.starts_with('-')) {
            if depth < 8 {
                let mut nested_tokens = vec!["env".to_string()];
                nested_tokens.extend(rebuilt.iter().cloned());
                if let Some(n) = env_split_payload(&nested_tokens, depth + 1, unresolved, capped) {
                    return Some(n);
                }
            } else if capped.on {
                capped.push(shlex::join(&rebuilt));
                return None;
            }
        }
        return Some(shlex::join(&rebuilt));
    }
    None
}
