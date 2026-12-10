//! Quote-aware newline masking (`approval/detection/quoted_newlines.py`).

use super::budget::{Kind, Opts, scan_shell};

/// Replace raw newlines (and CRs) inside quotes with a space; substitutions in double quotes are
/// executable and keep their own newlines.
pub fn mask_quoted_newlines(command: &str) -> String {
    if !command.contains(['\n', '\r']) {
        return command.to_string();
    }
    mask_span(command, 0, command.len())
}

fn mask_span(command: &str, start: usize, end: usize) -> String {
    let t = command.as_bytes();
    let mut out = String::with_capacity(end - start);
    let mut last = start;
    for s in scan_shell(command, start, Some(end), Opts::NONE.q().comments()) {
        if s.kind == Kind::Subst {
            let body_start = s.i + if t[s.i..].starts_with(b"$(") { 2 } else { 1 };
            let body_end = s.j - 1;
            out.push_str(&command[s.i..body_start]);
            out.push_str(&mask_span(command, body_start, body_end));
            out.push_str(&command[body_end..s.j]);
        } else if s.quote.is_some() && s.kind == Kind::Char && matches!(t[s.i], b'\r' | b'\n') {
            out.push(' ');
        } else {
            out.push_str(&command[s.i..s.j]);
        }
        last = s.j;
    }
    out.push_str(&command[last.min(end)..end]);
    out
}
