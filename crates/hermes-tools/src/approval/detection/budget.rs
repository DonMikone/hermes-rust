//! Work bounds for the shell scanners and the budgeted lexer (`approval/detection/parser_budget.py`).
//!
//! Upstream raises `ParserBudgetExceeded` from deep inside the scanners. Here a spent budget sets a
//! thread-local flag instead: every scanner stops yielding once it is set, and each budgeted entry
//! point ([`with_budget`]) reports it, so the verdict is the one the exception path gives.

use super::ansi_c::is_shell_comment_start;
use crate::approval::pyre::Re;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};

/// Scanner steps allowed per detection call: a fixed allowance plus a linear one per char.
pub const MAX_SCAN_UNITS: i64 = 4_000_000;
pub const SCAN_UNITS_PER_CHAR: i64 = 16;

struct Budget {
    remaining: i64,
    tripped: bool,
    deob: HashMap<String, String>,
    ends: HashMap<(u64, usize, usize, bool), Option<usize>>,
}

thread_local! {
    static ACTIVE: RefCell<Option<Budget>> = const { RefCell::new(None) };
}

/// Run `f` under a scan budget for `command` (a nested call shares the outer one). Returns `f`'s
/// value and whether the budget ran out while it ran (`ParserBudgetExceeded`).
pub fn with_budget<T>(command: &str, f: impl FnOnce() -> T) -> (T, bool) {
    let outer = ACTIVE.with(|a| a.borrow().is_some());
    if outer {
        let v = f();
        return (v, tripped());
    }
    let limit = MAX_SCAN_UNITS + SCAN_UNITS_PER_CHAR * command.chars().count() as i64;
    ACTIVE.with(|a| {
        *a.borrow_mut() = Some(Budget {
            remaining: limit,
            tripped: false,
            deob: HashMap::new(),
            ends: HashMap::new(),
        })
    });
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ACTIVE.with(|a| *a.borrow_mut() = None);
        }
    }
    let _reset = Reset;
    let v = f();
    (v, tripped())
}

/// Whether the active budget is spent (always false outside one).
pub fn tripped() -> bool {
    ACTIVE.with(|a| a.borrow().as_ref().is_some_and(|b| b.tripped))
}

/// Mark the active budget spent (a regex that overran its backtrack limit).
pub fn trip() {
    ACTIVE.with(|a| {
        if let Some(b) = a.borrow_mut().as_mut() {
            b.tripped = true;
            b.remaining = -1;
        }
    });
}

/// Spend `units` of the active budget (no-op outside one).
pub fn charge(units: usize) {
    ACTIVE.with(|a| {
        if let Some(b) = a.borrow_mut().as_mut() {
            b.remaining -= units as i64;
            if b.remaining < 0 {
                b.tripped = true;
            }
        }
    });
}

/// `memo(_deobfuscate_shell_word, word)`.
pub fn memo_deob(word: &str, f: impl FnOnce(&str) -> String) -> String {
    let hit = ACTIVE.with(|a| {
        let mut a = a.borrow_mut();
        let b = a.as_mut()?;
        b.remaining -= 1;
        if b.remaining < 0 {
            b.tripped = true;
        }
        b.deob.get(word).cloned()
    });
    if let Some(v) = hit {
        return v;
    }
    let v = f(word);
    ACTIVE.with(|a| {
        if let Some(b) = a.borrow_mut().as_mut() {
            b.deob.insert(word.to_string(), v.clone());
        }
    });
    v
}

fn memo_end(
    text: &str,
    start: usize,
    backtick: bool,
    f: impl FnOnce() -> Option<usize>,
) -> Option<usize> {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    let key = (h.finish(), text.len(), start, backtick);
    let hit = ACTIVE.with(|a| {
        let mut a = a.borrow_mut();
        let b = a.as_mut()?;
        b.remaining -= 1;
        if b.remaining < 0 {
            b.tripped = true;
        }
        b.ends.get(&key).copied()
    });
    if let Some(v) = hit {
        return v;
    }
    let v = f();
    ACTIVE.with(|a| {
        if let Some(b) = a.borrow_mut().as_mut() {
            b.ends.insert(key, v);
        }
    });
    v
}

// --- recorded hardline scans -----------------------------------------------------------------

const MAX_RECORDED_SCANS: usize = 256;
static SCANS: Mutex<VecDeque<([u8; 32], bool)>> = Mutex::new(VecDeque::new());

fn scan_key(command: &str) -> [u8; 32] {
    Sha256::digest(command.as_bytes()).into()
}

/// Remember whether the hardline scan of `command` read all of it.
pub fn record_scan(command: &str, complete: bool) {
    let key = scan_key(command);
    let mut s = SCANS.lock().unwrap_or_else(|e| e.into_inner());
    s.retain(|(k, _)| *k != key);
    s.push_back((key, complete));
    while s.len() > MAX_RECORDED_SCANS {
        s.pop_front();
    }
}

/// What [`record_scan`] last stored for `command`.
pub fn recorded_scan(command: &str) -> Option<bool> {
    let key = scan_key(command);
    let s = SCANS.lock().unwrap_or_else(|e| e.into_inner());
    s.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

// --- the lexer -------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Char,
    Esc,
    Quote,
    Subst,
    Comment,
}

/// One lexical step: `kind`, span `i..j`, and the quote state it was read in. `open` marks an
/// unterminated substitution (`j` is then the scan end; upstream yields `None`).
#[derive(Clone, Copy, Debug)]
pub struct Step {
    pub kind: Kind,
    pub i: usize,
    pub j: usize,
    pub quote: Option<u8>,
    pub open: bool,
}

/// `_scan_shell` options. `subst_u`/`subst_q`: recognize substitutions unquoted / in double quotes.
#[derive(Clone, Copy, Default)]
pub struct Opts {
    pub subst_u: bool,
    pub subst_q: bool,
    pub brace: bool,
    pub stop_unterminated: bool,
    pub naive_backtick: bool,
    pub comments: bool,
}

impl Opts {
    pub const NONE: Opts = Opts {
        subst_u: false,
        subst_q: false,
        brace: false,
        stop_unterminated: false,
        naive_backtick: false,
        comments: false,
    };
    pub fn u(mut self) -> Self {
        self.subst_u = true;
        self
    }
    pub fn q(mut self) -> Self {
        self.subst_q = true;
        self
    }
    pub fn brace(mut self) -> Self {
        self.brace = true;
        self
    }
    pub fn stop(mut self) -> Self {
        self.stop_unterminated = true;
        self
    }
    pub fn naive(mut self) -> Self {
        self.naive_backtick = true;
        self
    }
    pub fn comments(mut self) -> Self {
        self.comments = true;
        self
    }
}

pub struct Scan<'a> {
    text: &'a str,
    i: usize,
    n: usize,
    quote: Option<u8>,
    opts: Opts,
    done: bool,
}

/// `_scan_shell(text, start, end, ...)`.
pub fn scan_shell(text: &str, start: usize, end: Option<usize>, opts: Opts) -> Scan<'_> {
    Scan {
        text,
        i: start,
        n: end.unwrap_or(text.len()).min(text.len()),
        quote: None,
        opts,
        done: false,
    }
}

#[inline]
fn char_len(b: u8) -> usize {
    match b {
        0..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

impl Iterator for Scan<'_> {
    type Item = Step;
    fn next(&mut self) -> Option<Step> {
        if self.done || self.i >= self.n {
            return None;
        }
        // one unit per lexed char
        let spent = ACTIVE.with(|a| {
            let mut a = a.borrow_mut();
            match a.as_mut() {
                Some(b) => {
                    b.remaining -= 1;
                    if b.remaining < 0 {
                        b.tripped = true;
                    }
                    b.tripped
                }
                None => false,
            }
        });
        if spent {
            self.done = true;
            return None;
        }
        let t = self.text.as_bytes();
        let i = self.i;
        let n = self.n;
        let ch = t[i];
        let mut kind = Kind::Char;
        let mut j = i + char_len(ch);
        let quote = self.quote;
        if self.opts.comments && quote.is_none() && is_shell_comment_start(self.text, i) {
            kind = Kind::Comment;
            j = self.text[i..n].find('\n').map_or(n, |p| i + p);
        } else if quote != Some(b'\'') && ch == b'\\' && i + 1 < n {
            kind = Kind::Esc;
            j = i + 1 + char_len(t[i + 1]);
        } else if Some(ch) == quote || (quote.is_none() && (ch == b'\'' || ch == b'"')) {
            kind = Kind::Quote;
        } else if quote != Some(b'\'')
            && (if quote.is_some() {
                self.opts.subst_q
            } else {
                self.opts.subst_u
            })
            && (ch == b'`'
                || t[i..].starts_with(b"$(")
                || (self.opts.brace && quote.is_none() && t[i..].starts_with(b"${")))
        {
            let close = if ch == b'`' {
                if self.opts.naive_backtick {
                    self.text[i + 1..].find('`').map(|p| i + 1 + p + 1)
                } else {
                    scan_backtick_end(self.text, i)
                }
            } else if t[i + 1] == b'(' {
                scan_dollar_paren_end(self.text, i)
            } else {
                self.text[i + 2..].find('}').map(|p| i + 2 + p + 1)
            };
            match close {
                Some(c) => {
                    kind = Kind::Subst;
                    j = c;
                }
                None if self.opts.stop_unterminated => {
                    self.done = true;
                    return Some(Step {
                        kind: Kind::Subst,
                        i,
                        j: n,
                        quote,
                        open: true,
                    });
                }
                None => {}
            }
        }
        if kind == Kind::Quote {
            self.quote = if quote.is_some() { None } else { Some(ch) };
        }
        self.i = j;
        Some(Step {
            kind,
            i,
            j,
            quote,
            open: false,
        })
    }
}

/// Offset after a balanced `$(...)` starting at `start`.
pub fn scan_dollar_paren_end(command: &str, start: usize) -> Option<usize> {
    memo_end(command, start, false, || dollar_paren_end(command, start))
}

fn dollar_paren_end(command: &str, start: usize) -> Option<usize> {
    let t = command.as_bytes();
    let mut depth: i64 = 1;
    for s in scan_shell(command, start + 2, None, Opts::NONE) {
        if s.kind == Kind::Char && s.quote.is_none() {
            depth += i64::from(t[s.i..].starts_with(b"$(")) - i64::from(t[s.i] == b')');
            if depth == 0 {
                return Some(s.i + 1);
            }
        }
    }
    None
}

/// Offset after the backtick closing the one at `start` (only a backslash escapes).
pub fn scan_backtick_end(command: &str, start: usize) -> Option<usize> {
    memo_end(command, start, true, || backtick_end(command, start))
}

fn backtick_end(command: &str, start: usize) -> Option<usize> {
    let t = command.as_bytes();
    let mut p = start + 1;
    let found = loop {
        if p >= t.len() {
            break None;
        }
        match t[p] {
            b'\\' => {
                if p + 1 >= t.len() {
                    break None;
                }
                p += 1 + char_len(t[p + 1]);
            }
            b'`' => break Some(p + 1),
            b => p += char_len(b),
        }
    };
    charge(found.unwrap_or(command.len()) - start);
    found
}

// --- substitution depth ----------------------------------------------------------------------

static HEREDOC_RE: LazyLock<Re> = LazyLock::new(|| Re::table("parser_budget._HEREDOC_RE"));

fn trailing_backslashes(s: &str) -> usize {
    s.len() - s.trim_end_matches('\\').len()
}

fn quoted_heredoc_body_spans(
    command: &str,
    mut newline: usize,
    pending: &[(String, bool, bool)],
) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let n = command.len();
    for (delimiter, strip_tabs, quoted) in pending {
        let body_start = newline + 1;
        let mut line = String::new();
        while newline < n {
            let end = command[(newline + 1).min(n)..]
                .find('\n')
                .map_or(n, |p| newline + 1 + p);
            line.push_str(&command[(newline + 1).min(n)..end]);
            newline = end;
            if !quoted && end < n && trailing_backslashes(&line) % 2 == 1 {
                line.pop();
                continue;
            }
            let cmp = if *strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if cmp == delimiter {
                break;
            }
            line.clear();
        }
        if *quoted {
            spans.push((body_start, newline));
        }
        if newline == n {
            break;
        }
    }
    spans
}

/// Deepest `$(` nesting under shell quoting of the raw command.
pub fn substitution_depth(command: &str) -> usize {
    struct Frame {
        quote: Option<u8>,
        parens: usize,
        arith: bool,
    }
    let t = command.as_bytes();
    let n = t.len();
    let mut frames = vec![Frame {
        quote: None,
        parens: 0,
        arith: false,
    }];
    let mut heredocs: Vec<(String, bool, bool)> = Vec::new();
    let mut skip: VecDeque<(usize, usize)> = VecDeque::new();
    let mut deepest = 0usize;
    let mut i = 0usize;
    while i < n {
        if let Some(&(a, b)) = skip.front()
            && i == a
        {
            skip.pop_front();
            i = b;
            continue;
        }
        let ch = t[i];
        let fq = frames.last().map(|f| f.quote).unwrap_or(None);
        let farith = frames.last().is_some_and(|f| f.arith);
        if ch == b'#'
            && fq.is_none()
            && !(i > 0 && t[i - 1] == b')')
            && is_shell_comment_start(command, i)
        {
            match command[i..].find('\n') {
                Some(p) => {
                    i += p;
                    continue;
                }
                None => break,
            }
        }
        if t[i..].starts_with(b"<<<") {
            i += 3;
            continue;
        }
        if ch == b'<'
            && fq.is_none()
            && !farith
            && let Some(c) = HEREDOC_RE.match_at(command, i)
        {
            let word = c.get(2).map_or("", |m| m.as_str());
            let quoted = word.contains(['\'', '"', '\\']);
            let mut delim = String::new();
            let mut it = word.chars();
            while let Some(c) = it.next() {
                if c == '\\' {
                    if let Some(d) = it.next() {
                        delim.push(d);
                    } else {
                        delim.push('\\');
                    }
                } else {
                    delim.push(c);
                }
            }
            let delim: String = delim.chars().filter(|c| *c != '\'' && *c != '"').collect();
            let dash = c.get(1).is_some_and(|m| !m.as_str().is_empty());
            heredocs.push((delim, dash, quoted));
            i = c.get(0).map_or(i + 1, |m| m.end());
            continue;
        }
        if ch == b'\n' && fq.is_none() && !heredocs.is_empty() {
            skip.extend(quoted_heredoc_body_spans(command, i, &heredocs));
            heredocs.clear();
        }
        let depth_now = frames.len() - 1;
        let frame = frames.last_mut().expect("frame");
        if ch == b'\'' && frame.quote.is_none() {
            let end = command[i + 1..].find('\'').map_or(n, |p| i + 1 + p);
            deepest = deepest.max(depth_now + substitution_depth(&command[i + 1..end]));
            i = end;
        } else if ch == b'\\' {
            i += 1;
        } else if ch == b'$' && t.get(i + 1) == Some(&b'(') {
            let arith = t[i + 1..].starts_with(b"((");
            frames.push(Frame {
                quote: None,
                parens: 0,
                arith,
            });
            deepest = deepest.max(frames.len() - 1);
            i += 1;
        } else if frame.quote == Some(b'"') {
            frame.quote = if ch == b'"' { None } else { Some(b'"') };
        } else if ch == b'"' {
            frame.quote = Some(ch);
        } else if ch == b'(' {
            frame.parens += 1;
        } else if ch == b')' {
            if frame.parens > 0 {
                frame.parens -= 1;
            } else if frames.len() > 1 {
                frames.pop();
            }
        }
        i += 1;
        // Keep `i` on a char boundary (the walk is byte-wise; only ASCII is structural).
        while i < n && !command.is_char_boundary(i) {
            i += 1;
        }
    }
    deepest
}
