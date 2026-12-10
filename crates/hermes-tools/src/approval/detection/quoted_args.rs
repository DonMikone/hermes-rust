//! Quoted command and option words as the shell passes them (`approval/detection/quoted_args.py`).

use super::ansi_c::expand_ansi_c_quotes;
use super::budget::{Kind, Opts, scan_shell};
use super::patterns::{
    iter_shell_command_word_spans, mark_command_starts, normalize_command_for_detection,
};
use super::quoted_newlines::mask_quoted_newlines;
use super::shell_heredoc::heredoc_body_spans;
use crate::approval::pyre::Re;
use std::collections::HashSet;
use std::sync::LazyLock;

static ASSIGNMENT_RE: LazyLock<Re> = LazyLock::new(|| Re::table("quoted_args._ASSIGNMENT_RE"));
const WORD_BREAKS: &[u8] = b" \t\r\n;&|()<>";
const RESERVED: [&str; 17] = [
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "in", "function", "select", "time", "coproc",
];

fn is_literal(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_./:@%+=,-".contains(c)
}

struct Word {
    keys: Vec<usize>,
    pieces: Vec<String>,
    quotes: Vec<usize>,
    plain: bool,
    value: String,
}

struct Rw<'a> {
    scanned: &'a str,
    words: Option<HashSet<usize>>,
}

impl Rw<'_> {
    fn command_words(&mut self) -> &HashSet<usize> {
        let scanned = self.scanned;
        self.words.get_or_insert_with(|| {
            iter_shell_command_word_spans(scanned)
                .into_iter()
                .map(|(s, _, _)| s)
                .collect()
        })
    }

    fn text(&mut self, mut w: Word, redirect_target: bool) -> String {
        if !w.quotes.is_empty() && w.plain && !redirect_target {
            let unquote = w.value.starts_with('-') || {
                let keys = w.keys.clone();
                let words = self.command_words();
                keys.iter().any(|k| words.contains(k))
                    && ASSIGNMENT_RE.match_end(&w.value, 0).is_none()
                    && !RESERVED.contains(&w.value.as_str())
            };
            if unquote {
                for &i in &w.quotes {
                    w.pieces[i].clear();
                }
            }
        }
        w.pieces.concat()
    }

    fn rewrite(&mut self, command: &str, start: usize, end: usize, out: &mut Vec<String>) -> bool {
        let script = &command[start..end];
        let bodies = if script.contains("<<") {
            let src = if script.contains("$((") {
                blank_arithmetic(script)
            } else {
                script.to_string()
            };
            match heredoc_body_spans(&src) {
                Some(b) => b,
                None => return false,
            }
        } else {
            Vec::new()
        };
        let mut cursor = start;
        let mut all: Vec<(usize, usize)> = bodies
            .into_iter()
            .map(|(a, b)| (start + a, start + b))
            .collect();
        all.push((end, end));
        for (bs, be) in all {
            if !self.rewrite_words(command, cursor, bs, out) {
                return false;
            }
            let term_end = if be < end {
                command[be..end].find('\n').map_or(end, |p| be + p)
            } else {
                end
            };
            out.push(command[bs..term_end].to_string());
            cursor = term_end;
        }
        true
    }

    fn rewrite_words(
        &mut self,
        command: &str,
        start: usize,
        end: usize,
        out: &mut Vec<String>,
    ) -> bool {
        let t = command.as_bytes();
        let mut word: Option<Word> = None;
        let mut redirect_target = false;
        let mut closed = true;
        for s in scan_shell(command, start, Some(end), Opts::NONE.u().q().comments()) {
            let (i, j) = (s.i, s.j);
            if s.kind == Kind::Char && s.quote.is_none() && WORD_BREAKS.contains(&t[i]) {
                if let Some(w) = word.take() {
                    let txt = self.text(w, redirect_target);
                    out.push(txt);
                    redirect_target = false;
                }
                redirect_target = redirect_target || matches!(t[i], b'<' | b'>');
                out.push(command[i..j].to_string());
                continue;
            }
            if s.kind == Kind::Comment
                || (word.is_none() && s.kind == Kind::Esc && t[i + 1] == b'\n')
            {
                out.push(command[i..j].to_string());
                continue;
            }
            let w = word.get_or_insert_with(|| {
                let mut keys = vec![i];
                if out.last().is_some_and(|l| l.starts_with("\\\n")) {
                    keys.push(i.wrapping_sub(2));
                }
                Word {
                    keys,
                    pieces: Vec::new(),
                    quotes: Vec::new(),
                    plain: true,
                    value: String::new(),
                }
            });
            if s.kind == Kind::Quote {
                closed = s.quote.is_some();
                w.quotes.push(w.pieces.len());
                w.pieces.push(command[i..j].to_string());
                continue;
            }
            if s.kind == Kind::Subst && !s.open && t[i..].starts_with(b"$((") {
                w.pieces.push(command[i..j].to_string());
                w.plain = false;
                continue;
            }
            if s.kind == Kind::Subst && !s.open {
                let body = i + if t[i..].starts_with(b"$(") { 2 } else { 1 };
                w.pieces.push(command[i..body].to_string());
                let mut inner = Vec::new();
                if !self.rewrite(command, body, j - 1, &mut inner) {
                    return false;
                }
                let w = word.as_mut().expect("word");
                w.pieces.extend(inner);
                w.pieces.push(command[j - 1..j].to_string());
                w.plain = false;
                continue;
            }
            w.pieces.push(command[i..j].to_string());
            let esc = s.kind == Kind::Esc;
            let ch = if esc {
                command[i + 1..].chars().next().unwrap_or(' ')
            } else {
                command[i..].chars().next().unwrap_or(' ')
            };
            if (s.quote.is_some() && (esc || !is_literal(ch))) || ch == '$' || ch == '`' {
                w.plain = false;
            }
            if w.value.chars().count() < 64 && !(esc && ch == '\n') {
                w.value.push(ch);
            }
        }
        if let Some(w) = word.take() {
            let txt = self.text(w, redirect_target);
            out.push(txt);
        }
        closed
    }
}

/// `script` with every `$((...))` blanked byte for byte (its `<<` is a shift, not a heredoc).
fn blank_arithmetic(script: &str) -> String {
    let t = script.as_bytes();
    let mut out: Vec<u8> = t.to_vec();
    for s in scan_shell(script, 0, None, Opts::NONE.u().q()) {
        if s.kind == Kind::Subst && !s.open {
            if t[s.i..].starts_with(b"$((") {
                out[s.i..s.j].fill(b' ');
            } else {
                let body = s.i + if t[s.i..].starts_with(b"$(") { 2 } else { 1 };
                let inner = blank_arithmetic(&script[body..s.j - 1]);
                out[body..s.j - 1].copy_from_slice(inner.as_bytes());
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| script.to_string())
}

/// `command` with its quoted command and option words unquoted, normalized and start-marked;
/// `""` when nothing unquotes or the words cannot be told apart.
pub fn unquoted_word_variant(command: &str) -> String {
    if !command.contains(['\'', '"']) {
        return String::new();
    }
    let src = if command.contains("$((") {
        blank_arithmetic(command)
    } else {
        command.to_string()
    };
    let Some(bodies) = heredoc_body_spans(&src) else {
        return String::new();
    };
    let mut blanked = String::with_capacity(command.len());
    let mut prev = 0;
    for (a, b) in bodies {
        blanked.push_str(&command[prev..a]);
        blanked.extend(
            command[a..b]
                .chars()
                .map(|c| if c == '\n' { '\n' } else { ' ' }),
        );
        prev = b;
    }
    blanked.push_str(&command[prev..]);
    let scanned = mask_quoted_newlines(&expand_ansi_c_quotes(&blanked));
    let mut rw = Rw {
        scanned: &scanned,
        words: None,
    };
    let mut pieces = Vec::new();
    if !rw.rewrite(&scanned, 0, scanned.len(), &mut pieces) {
        return String::new();
    }
    let unquoted = pieces.concat();
    if unquoted.len() == scanned.len() {
        return String::new();
    }
    normalize_command_for_detection(&mark_command_starts(&unquoted, " \n", &[]))
}
