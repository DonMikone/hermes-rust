//! Quoted grep PCRE operand spans: inert data, not commands (`approval/detection/grep_spans.py`).

use super::patterns::{
    GREP_OPTIONS_WITH_ARG, GREP_SHORT_OPTIONS_WITH_ARG, deobfuscate, iter_shell_command_word_spans,
    iter_top_level_shell_segments,
};
use super::pystr::{basename, partition, splice};
use super::shell_tokens::shell_tokens_with_spans;

/// Quoted grep `-P` pattern operand spans -> `(spans, malformed)`.
pub fn quoted_grep_pattern_spans(command: &str) -> (Vec<(usize, usize)>, bool) {
    let mut spans = Vec::new();
    let mut offset = 0;
    for segment in iter_top_level_shell_segments(command) {
        let segment_at = command[offset..]
            .find(segment)
            .map_or(offset, |p| offset + p);
        offset = segment_at + segment.len();
        for (start, _, word) in iter_shell_command_word_spans(segment) {
            let name = basename(&deobfuscate(&word)).to_lowercase();
            if name != "grep" && name != "egrep" {
                continue;
            }
            let Some(tokens) = shell_tokens_with_spans(segment, start) else {
                return (Vec::new(), true);
            };
            let args = &tokens[tokens.len().min(1)..];
            let mut pattern_indexes: Vec<usize> = Vec::new();
            let (mut pcre, mut explicit) = (false, false);
            let mut operand_index: Option<usize> = None;
            let mut options = true;
            let mut i = 0;
            while i < args.len() {
                let token = args[i].0.as_str();
                if options && token == "--" {
                    options = false;
                } else if options && token.starts_with("--") {
                    let (option, equals, _) = partition(token, "=");
                    pcre = pcre || option == "--perl-regexp";
                    explicit = explicit || option == "--regexp" || option == "--file";
                    let takes_next = GREP_OPTIONS_WITH_ARG.contains(&option) && !equals;
                    if takes_next && i + 1 >= args.len() {
                        return (Vec::new(), true);
                    }
                    if option == "--regexp" {
                        pattern_indexes.push(if takes_next { i + 1 } else { i });
                    }
                    if takes_next {
                        i += 1;
                    }
                } else if options && token.starts_with('-') && token != "-" {
                    let chars: Vec<char> = token[1..].chars().collect();
                    for (j, &c) in chars.iter().enumerate() {
                        pcre = pcre || c == 'P';
                        explicit = explicit || c == 'e' || c == 'f';
                        if GREP_SHORT_OPTIONS_WITH_ARG.contains(c) {
                            let attached = j + 1 < chars.len();
                            if !attached && i + 1 >= args.len() {
                                return (Vec::new(), true);
                            }
                            if c == 'e' {
                                pattern_indexes.push(if attached { i } else { i + 1 });
                            }
                            if !attached {
                                i += 1;
                            }
                            break;
                        }
                    }
                } else if operand_index.is_none() {
                    operand_index = Some(i);
                }
                i += 1;
            }
            if !explicit {
                match operand_index {
                    None => return (Vec::new(), pcre),
                    Some(o) => pattern_indexes.push(o),
                }
            }
            if pcre {
                for idx in pattern_indexes {
                    if let Some((_, ts, te, quoted)) = args.get(idx)
                        && *quoted
                    {
                        spans.push((segment_at + ts, segment_at + te));
                    }
                }
            }
        }
    }
    (spans, false)
}

/// The command with quoted grep PCRE operands blanked, and whether the grep parse was malformed.
pub fn grep_safe_detection_variant(command: &str) -> (String, bool) {
    let (spans, malformed) = quoted_grep_pattern_spans(command);
    if malformed || spans.is_empty() {
        return (command.to_string(), malformed);
    }
    let edits: Vec<(usize, usize, String)> = spans
        .into_iter()
        .map(|(a, b)| (a, b, " ".repeat(b - a)))
        .collect();
    (splice(command, &edits), false)
}
