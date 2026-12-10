//! The sudo stdin guard: `sudo -S` with no `SUDO_PASSWORD` configured is refused
//! (`approval/detection/sudo_stdin.py`).

use super::budget::{self, Kind, Opts, scan_shell};
use super::env;
use super::env_split::{env_split_payload, split_env_string};
use super::patterns::{
    Capped, PARSER_LIMIT_DESCRIPTION, command_parser_limit_exceeded, deobfuscate,
    is_env_assignment, iter_shell_command_starts, iter_shell_command_word_spans,
    normalize_command_for_detection, read_shell_word, shell_command_segment, shell_segment_tokens,
};
use super::pystr::last_path_part;
use super::wrappers::{
    hardline_detection_variants, long_option, option_kind, short_bundle, skip_redirects,
    wrapper_prefix_end,
};
use crate::approval::pyre::Re;
use std::sync::LazyLock;

pub const SUDO_STDIN_DESCRIPTION: &str = "sudo password guessing via stdin (sudo -S/--stdin)";

static CASE_WORD_RE: LazyLock<Re> = LazyLock::new(|| Re::table("sudo_stdin._CASE_WORD_RE"));
static ENV_EXPANSION_RE: LazyLock<Re> = LazyLock::new(|| Re::table("sudo_stdin._ENV_EXPANSION_RE"));
static FALLBACK_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("sudo_stdin._SUDO_STDIN_FALLBACK_RE"));
static HINT_RE: LazyLock<Re> = LazyLock::new(|| Re::table("sudo_stdin._STDIN_FLAG_HINT_RE"));

fn is_sudo(word: &str) -> bool {
    let n = last_path_part(&deobfuscate(word)).to_lowercase();
    n == "sudo" || n == "sudoedit"
}

fn sudo_requests_stdin(segment: &str) -> bool {
    let (_, mut pos, _) = read_shell_word(segment, 0);
    loop {
        let (start, end, word) = read_shell_word(segment, skip_redirects(segment, pos));
        pos = end;
        if start == end {
            return false;
        }
        let token = long_option("sudo", &deobfuscate(word));
        if token == "--" || token == "-" {
            return false;
        }
        if !token.starts_with('-') {
            if is_env_assignment(&token) {
                continue;
            }
            return false;
        }
        if token.starts_with("--") {
            if token.split('=').next() == Some("--stdin") {
                return true;
            }
        } else if short_bundle("sudo", &token).0.contains('S') {
            return true;
        }
        if !token.contains('=') && option_kind("sudo", &token).is_some() {
            pos = read_shell_word(segment, skip_redirects(segment, pos)).1;
        }
    }
}

fn case_bodies_marked(variant: &str) -> String {
    if !CASE_WORD_RE.is_match(variant) {
        return variant.to_string();
    }
    let t = variant.as_bytes();
    let cuts: Vec<usize> = scan_shell(variant, 0, None, Opts::NONE.u().brace().comments())
        .filter(|s| s.kind == Kind::Char && s.quote.is_none() && t[s.i] == b')')
        .map(|s| s.j)
        .collect();
    let mut bounds = vec![0];
    bounds.extend(cuts);
    bounds.push(variant.len());
    bounds
        .windows(2)
        .map(|w| &variant[w[0]..w[1]])
        .collect::<Vec<_>>()
        .join("\n")
}

fn env_split_operand(tokens: &[String]) -> Option<String> {
    let mut index = 1;
    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--" || !token.starts_with('-') {
            return None;
        }
        let following = tokens.get(index + 1).cloned().unwrap_or_default();
        if token.starts_with("--") {
            let (name, equals, value) = super::pystr::partition(token, "=");
            if name == "--split-string" {
                return Some(if equals { value.to_string() } else { following });
            }
            index += if equals || option_kind("env", token).is_none() {
                1
            } else {
                2
            };
            continue;
        }
        let (_, owner, rest) = short_bundle("env", token);
        if owner.as_deref() == Some("-S") {
            return Some(if rest.is_empty() { following } else { rest });
        }
        index += if owner.is_some() && rest.is_empty() {
            2
        } else {
            1
        };
    }
    None
}

fn unprojected_env_split_runs_sudo(variant: &str, start: usize, word: &str) -> bool {
    if last_path_part(&deobfuscate(word)).to_lowercase() != "env" {
        return false;
    }
    let Some(tokens) =
        shell_segment_tokens(&shell_command_segment(variant, start), 0).filter(|t| !t.is_empty())
    else {
        return false;
    };
    if env_split_payload(&tokens, 0, false, &mut Capped::off()).is_some() {
        return false;
    }
    let Some(operand) = env_split_operand(&tokens).filter(|o| !o.is_empty() && o.contains('$'))
    else {
        return false;
    };
    let words: Vec<String> = split_env_string(&ENV_EXPANSION_RE.replace_all(&operand, ""))
        .unwrap_or_default()
        .into_iter()
        .filter(|w| !is_env_assignment(w))
        .collect();
    words.first().is_some_and(|w| is_sudo(w))
}

fn wrapper_chain_sudo_starts(variant: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for start in iter_shell_command_starts(variant) {
        let mut wrappers = Vec::new();
        wrapper_prefix_end(variant, start, Some(&mut wrappers));
        for offset in wrappers {
            if is_sudo(read_shell_word(variant, offset).2) {
                out.push(offset);
            }
        }
    }
    out
}

fn scan_variant(variant: &str) -> bool {
    for (start, _, word) in iter_shell_command_word_spans(variant) {
        if is_sudo(&word) && sudo_requests_stdin(&shell_command_segment(variant, start)) {
            return true;
        }
        if unprojected_env_split_runs_sudo(variant, start, &word) {
            return true;
        }
    }
    wrapper_chain_sudo_starts(variant)
        .into_iter()
        .any(|s| sudo_requests_stdin(&shell_command_segment(variant, s)))
}

fn scan(command: &str) -> (bool, Option<String>) {
    if command_parser_limit_exceeded(command) {
        return (true, Some(PARSER_LIMIT_DESCRIPTION.into()));
    }
    let check = |v: &str| -> bool {
        let marked = case_bodies_marked(v);
        scan_variant(v) || (marked != v && scan_variant(&marked))
    };
    if check(command) {
        return (true, Some(SUDO_STDIN_DESCRIPTION.into()));
    }
    let mut capped = Capped::on();
    let mut hit = false;
    hardline_detection_variants(command, &mut capped, &mut |v| {
        if budget::tripped() {
            return true;
        }
        hit = check(&v);
        hit
    });
    if hit {
        return (true, Some(SUDO_STDIN_DESCRIPTION.into()));
    }
    if capped.any() {
        (true, Some(PARSER_LIMIT_DESCRIPTION.into()))
    } else {
        (false, None)
    }
}

fn may_request_sudo_stdin(command: &str) -> bool {
    if command.contains(['$', '`', '{']) {
        return true;
    }
    let text: String = normalize_command_for_detection(command)
        .chars()
        .filter(|c| !matches!(c, '\\' | '\'' | '"'))
        .collect();
    text.to_lowercase().contains("sudo") && HINT_RE.is_match(&text)
}

/// `(is_blocked, description)` for a command that makes sudo read a password from stdin.
pub fn check_sudo_stdin_guard(command: &str) -> (bool, Option<String>) {
    if !may_request_sudo_stdin(command) || env().sudo_password {
        return (false, None);
    }
    let (verdict, tripped) = budget::with_budget(command, || scan(command));
    if tripped {
        if FALLBACK_RE.is_match(command) {
            return (true, Some(SUDO_STDIN_DESCRIPTION.into()));
        }
        return (false, None);
    }
    verdict
}
