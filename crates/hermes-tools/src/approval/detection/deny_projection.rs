//! `approvals.deny` executable projections (`approval/detection/deny_projection.py`).

use super::ansi_c::expand_ansi_c_quotes;
use super::budget::{Kind, Opts, scan_shell};
use super::env_split::env_split_payload;
use super::fetch_exec::heredoc_scan_sources;
use super::patterns::{
    Capped, MAX_EVAL_NESTING, deobfuscate, iter_shell_command_word_spans, nested_payloads,
    normalize_command_for_detection, shell_command_segment, shell_segment_tokens,
};
use super::pystr::{basename, char_at, is_py_space};
use std::collections::HashSet;

fn dequoted_escape(c: char, quote: Option<u8>) -> String {
    if c == '\n' {
        return String::new();
    }
    if quote.is_none() || "$`\"\\".contains(c) {
        c.to_string()
    } else {
        format!("\\{c}")
    }
}

/// Executable projections for `approvals.deny`; stops when `sink` says so. Sources left unread are
/// pushed to `capped`.
pub fn deny_projection_variants(
    command: &str,
    capped: &mut Capped,
    sink: &mut dyn FnMut(String) -> bool,
) {
    let mut roots: Vec<String> = Vec::new();
    for s in heredoc_scan_sources(command, true) {
        let e = expand_ansi_c_quotes(&s);
        if !roots.contains(&e) {
            roots.push(e);
        }
    }
    let mut pending: Vec<(String, usize)> = roots.iter().map(|r| (r.clone(), 0)).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut work: i64 = (MAX_EVAL_NESTING as i64 + 1) * command.chars().count() as i64 + 1024;
    while let Some((source, depth)) = pending.pop() {
        if !seen.insert(source.clone()) {
            continue;
        }
        if !roots.contains(&source) {
            work -= source.chars().count() as i64;
            if work < 0 {
                capped.push(source);
                return;
            }
        }
        for (start, end, word) in iter_shell_command_word_spans(&source) {
            let segment = shell_command_segment(&source, start);
            let executable = deobfuscate(&word);
            let tail_raw = segment.get(end - start..).unwrap_or("");
            let mut parts = String::new();
            let mut bare = String::new();
            let mut last_space = false;
            for s in scan_shell(tail_raw, 0, None, Opts::NONE) {
                let c = char_at(tail_raw, s.i).unwrap_or(' ');
                if s.kind == Kind::Char && s.quote.is_none() && is_py_space(c) {
                    if !last_space {
                        parts.push(' ');
                        bare.push(' ');
                        last_space = true;
                    }
                    continue;
                }
                last_space = &tail_raw[s.i..s.j] == " ";
                parts.push_str(&tail_raw[s.i..s.j]);
                match s.kind {
                    Kind::Esc => bare.push_str(&dequoted_escape(
                        char_at(tail_raw, s.i + 1).unwrap_or(' '),
                        s.quote,
                    )),
                    Kind::Quote => {}
                    _ => bare.push_str(&tail_raw[s.i..s.j]),
                }
            }
            let mut names = vec![executable.clone()];
            let b = basename(&executable).to_string();
            if b != executable {
                names.push(b);
            }
            for name in names {
                let candidate = format!("{name}{parts}");
                if sink(candidate.clone())
                    || sink(format!("{name}{bare}"))
                    || sink(normalize_command_for_detection(&candidate))
                {
                    return;
                }
            }
            if basename(&executable) == "env"
                && let Some(tokens) = shell_segment_tokens(&segment, 0).filter(|t| !t.is_empty())
                && let Some(p) = env_split_payload(&tokens, 0, true, capped)
                && !p.is_empty()
            {
                pending.push((p, depth));
            }
        }
        let (payloads, cap) = nested_payloads(&source, depth);
        pending.extend(payloads);
        if cap {
            capped.push(source);
        }
    }
}
