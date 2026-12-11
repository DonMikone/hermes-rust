//! Python `re` semantics over fancy-regex, plus the upstream pattern table.
//!
//! The detector's regexes are compiled from their exact upstream sources (`patterns.json`, dumped
//! by `tools/fixtures/dump_approval_patterns.py`), translated where Python and fancy-regex syntax
//! differ: `$` (Python also matches before a final newline), `\Z`, `{,m}`, literal `{`/`}`,
//! set-operator characters inside classes and escaped punctuation.

use fancy_regex::{Captures, Match, Regex, RegexBuilder, RegexInput};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock};

pub const I: u32 = 2;
pub const M: u32 = 8;
pub const S: u32 = 16;
/// `re.IGNORECASE | re.DOTALL`, the detector's `_RE_FLAGS`.
pub const IS: u32 = I | S;

static TABLE: LazyLock<HashMap<String, Value>> = LazyLock::new(|| {
    let doc: Value = serde_json::from_str(include_str!("patterns.json")).expect("patterns.json");
    match doc.get("patterns") {
        Some(Value::Object(m)) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => HashMap::new(),
    }
});

/// A raw table entry (lists of rules, alias maps).
pub fn entry(key: &str) -> &'static Value {
    TABLE
        .get(key)
        .unwrap_or_else(|| panic!("approval pattern table lacks {key}"))
}

/// A string constant (`module.NAME`) from the table: a regex fragment or a description.
pub fn frag(key: &str) -> &'static str {
    entry(key)
        .as_str()
        .unwrap_or_else(|| panic!("{key} is not a string"))
}

/// Translate a Python regex source to fancy-regex syntax.
pub fn translate(src: &str, flags: u32) -> String {
    let multiline = flags & M != 0;
    let c: Vec<char> = src.chars().collect();
    let n = c.len();
    let mut out = String::with_capacity(src.len() + 16);
    let mut i = 0;
    let mut in_class = false;
    let mut class_start = 0;
    let mut prev_dash = false;
    while i < n {
        let ch = c[i];
        if ch == '\\' && i + 1 < n {
            let d = c[i + 1];
            i += 2;
            match d {
                'Z' if !in_class => out.push_str(r"\z"),
                'b' if in_class => out.push_str(r"\x08"),
                'A' | 'b' | 'B' | 'd' | 'D' | 's' | 'S' | 'w' | 'W' | 'n' | 't' | 'r' | 'f'
                | 'v' | 'a' => {
                    out.push('\\');
                    out.push(d);
                }
                'x' => {
                    let hex: String = c[i..(i + 2).min(n)].iter().collect();
                    i += hex.len();
                    out.push_str(&format!(r"\x{{{hex}}}"));
                }
                'u' | 'U' => {
                    let len = if d == 'u' { 4 } else { 8 };
                    let hex: String = c[i..(i + len).min(n)].iter().collect();
                    i += hex.len();
                    let cp = u32::from_str_radix(&hex, 16).unwrap_or(0);
                    out.push_str(&format!(r"\x{{{cp:X}}}"));
                }
                '0' => {
                    let mut oct = String::new();
                    while oct.len() < 2 && i < n && ('0'..='7').contains(&c[i]) {
                        oct.push(c[i]);
                        i += 1;
                    }
                    let v = u32::from_str_radix(if oct.is_empty() { "0" } else { &oct }, 8)
                        .unwrap_or(0);
                    out.push_str(&format!(r"\x{{{v:X}}}"));
                }
                '1'..='9' => {
                    out.push('\\');
                    out.push(d);
                }
                d if d.is_ascii_alphanumeric() => {
                    out.push('\\');
                    out.push(d);
                }
                d if d.is_ascii() => out.push_str(&format!(r"\x{{{:X}}}", d as u32)),
                d => out.push(d),
            }
            prev_dash = false;
            continue;
        }
        if in_class {
            match ch {
                ']' if i != class_start => {
                    in_class = false;
                    out.push(']');
                }
                ']' => out.push_str(r"\]"),
                '[' => out.push_str(r"\["),
                '&' => out.push_str(r"\&"),
                '~' => out.push_str(r"\~"),
                '-' if prev_dash || (i + 1 < n && c[i + 1] == '-') => out.push_str(r"\-"),
                _ => out.push(ch),
            }
            prev_dash = ch == '-';
            i += 1;
            continue;
        }
        match ch {
            '[' => {
                in_class = true;
                out.push('[');
                i += 1;
                if i < n && c[i] == '^' {
                    out.push('^');
                    i += 1;
                }
                class_start = i;
                prev_dash = false;
                continue;
            }
            '$' if !multiline => out.push_str(r"(?:\z|(?=\n\z))"),
            '{' => {
                // A quantifier `{n}`, `{n,}`, `{,m}`, `{n,m}`; anything else is a literal brace.
                let mut j = i + 1;
                while j < n && (c[j].is_ascii_digit() || c[j] == ',') {
                    j += 1;
                }
                let body: String = c[i + 1..j.min(n)].iter().collect();
                let valid = j < n
                    && c[j] == '}'
                    && !body.is_empty()
                    && body.matches(',').count() <= 1
                    && body != ",";
                if valid {
                    out.push('{');
                    if body.starts_with(',') {
                        out.push('0');
                    }
                    out.push_str(&body);
                    out.push('}');
                    i = j + 1;
                    continue;
                }
                out.push_str(r"\{");
            }
            '}' => out.push_str(r"\}"),
            _ => out.push(ch),
        }
        i += 1;
    }
    out
}

fn build(src: &str, flags: u32) -> Regex {
    RegexBuilder::new(src)
        .case_insensitive(flags & I != 0)
        .multi_line(flags & M != 0)
        .dot_matches_new_line(flags & S != 0)
        .backtrack_limit(50_000_000)
        .build()
        .unwrap_or_else(|e| panic!("approval regex failed to compile: {e}\n{src}"))
}

/// One compiled Python regex.
pub struct Re {
    re: Regex,
    src: String,
    flags: u32,
    full: OnceLock<Regex>,
}

/// A regex run that overran fancy-regex's backtrack limit counts as a spent scan budget.
fn ok<T>(r: Result<Option<T>, fancy_regex::Error>) -> Option<T> {
    match r {
        Ok(v) => v,
        Err(_) => {
            super::detection::budget::trip();
            None
        }
    }
}

/// `static NAME: LazyLock<Re>` compiled from the `patterns.json` table entry `key`.
macro_rules! table_re {
    ($name:ident, $key:literal) => {
        static $name: std::sync::LazyLock<$crate::approval::pyre::Re> =
            std::sync::LazyLock::new(|| $crate::approval::pyre::Re::table($key));
    };
}
pub(crate) use table_re;

impl Re {
    /// Compile a Python regex source with Python flags.
    pub fn new(py: &str, flags: u32) -> Re {
        let src = translate(py, flags);
        Re {
            re: build(&src, flags),
            src,
            flags,
            full: OnceLock::new(),
        }
    }

    /// A compiled table entry (`{"re", "flags"}`).
    pub fn table(key: &str) -> Re {
        let v = entry(key);
        let src = v
            .get("re")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{key} is not a regex"));
        let flags = v.get("flags").and_then(Value::as_u64).unwrap_or(0) as u32;
        Re::new(src, flags)
    }

    /// `re.search(text)`.
    pub fn search<'t>(&self, text: &'t str) -> Option<Match<'t>> {
        ok(self.re.find(text))
    }

    /// `pattern.search(text, pos)`.
    pub fn search_from<'t>(&self, text: &'t str, pos: usize) -> Option<Match<'t>> {
        if pos > text.len() {
            return None;
        }
        ok(self.re.find_from_pos(text, pos))
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.search(text).is_some()
    }

    /// `pattern.search(text, pos)` with groups.
    pub fn captures_from<'t>(&self, text: &'t str, pos: usize) -> Option<Captures<'t, str>> {
        if pos > text.len() {
            return None;
        }
        ok(self.re.captures_from_pos(text, pos))
    }

    pub fn captures<'t>(&self, text: &'t str) -> Option<Captures<'t, str>> {
        self.captures_from(text, 0)
    }

    /// `pattern.match(text, pos)`: anchored at `pos`, lookbehind still sees the text before it.
    pub fn match_at<'t>(&self, text: &'t str, pos: usize) -> Option<Captures<'t, str>> {
        if pos > text.len() {
            return None;
        }
        ok(self
            .re
            .captures_input(RegexInput::new(text).from_pos(pos).anchored(true)))
    }

    /// `pattern.match(text, pos)` end offset.
    pub fn match_end(&self, text: &str, pos: usize) -> Option<usize> {
        if pos > text.len() {
            return None;
        }
        ok(self
            .re
            .find_input(RegexInput::new(text).from_pos(pos).anchored(true)))
        .map(|m| m.end())
    }

    fn full_re(&self) -> &Regex {
        self.full
            .get_or_init(|| build(&format!(r"\A(?:{})\z", self.src), self.flags))
    }

    /// `pattern.fullmatch(text)`.
    pub fn fullmatch(&self, text: &str) -> bool {
        ok(self.full_re().find(text).map(|m| m.map(|_| ()))).is_some()
    }

    /// `pattern.fullmatch(text)` with groups.
    pub fn full_captures<'t>(&self, text: &'t str) -> Option<Captures<'t, str>> {
        ok(self.full_re().captures(text))
    }

    /// `pattern.finditer(text, pos)` (non-overlapping; an empty match advances one char).
    pub fn find_iter<'r, 't>(&'r self, text: &'t str, pos: usize) -> FindIter<'r, 't> {
        FindIter {
            re: self,
            text,
            pos,
            done: false,
        }
    }

    /// `pattern.finditer(text, pos)` with groups.
    pub fn captures_iter<'r, 't>(&'r self, text: &'t str, pos: usize) -> CapIter<'r, 't> {
        CapIter {
            re: self,
            text,
            pos,
            last_end: None,
        }
    }

    /// `pattern.sub(f, text)`.
    pub fn sub(&self, text: &str, mut f: impl FnMut(&Captures<'_, str>) -> String) -> String {
        let mut out = String::new();
        let mut last = 0;
        let mut any = false;
        for caps in self.captures_iter(text, 0) {
            let m = caps.get(0).expect("group 0");
            out.push_str(&text[last..m.start()]);
            out.push_str(&f(&caps));
            last = m.end();
            any = true;
        }
        if !any {
            return text.to_string();
        }
        out.push_str(&text[last..]);
        out
    }

    /// `pattern.sub(literal, text)`.
    pub fn replace_all(&self, text: &str, with: &str) -> String {
        self.sub(text, |_| with.to_string())
    }

    /// `pattern.sub(literal, text, count=1)`.
    pub fn replace_first(&self, text: &str, with: &str) -> String {
        match self.search(text) {
            Some(m) => format!("{}{}{}", &text[..m.start()], with, &text[m.end()..]),
            None => text.to_string(),
        }
    }
}

pub struct FindIter<'r, 't> {
    re: &'r Re,
    text: &'t str,
    pos: usize,
    done: bool,
}

impl<'t> Iterator for FindIter<'_, 't> {
    type Item = Match<'t>;
    fn next(&mut self) -> Option<Match<'t>> {
        if self.done || self.pos > self.text.len() {
            return None;
        }
        let m = self.re.search_from(self.text, self.pos)?;
        if m.end() == m.start() {
            self.pos = next_char(self.text, m.end());
            if m.end() >= self.text.len() {
                self.done = true;
            }
        } else {
            self.pos = m.end();
        }
        Some(m)
    }
}

pub struct CapIter<'r, 't> {
    re: &'r Re,
    text: &'t str,
    pos: usize,
    last_end: Option<usize>,
}

impl<'t> Iterator for CapIter<'_, 't> {
    type Item = Captures<'t, str>;
    fn next(&mut self) -> Option<Captures<'t, str>> {
        loop {
            if self.pos > self.text.len() {
                return None;
            }
            let caps = self.re.captures_from(self.text, self.pos)?;
            let m = caps.get(0).expect("group 0");
            if m.start() == m.end() {
                // Python skips an empty match adjacent to the previous match.
                if self.last_end == Some(m.start()) {
                    if m.start() >= self.text.len() {
                        return None;
                    }
                    self.pos = next_char(self.text, m.start());
                    continue;
                }
                self.pos = next_char(self.text, m.end());
                if m.end() >= self.text.len() {
                    self.pos = self.text.len() + 1;
                }
            } else {
                self.pos = m.end();
            }
            self.last_end = Some(m.end());
            return Some(caps);
        }
    }
}

/// Byte offset of the char after `i`.
pub fn next_char(s: &str, i: usize) -> usize {
    s[i..].chars().next().map_or(i + 1, |c| i + c.len_utf8())
}

/// `re.escape` for building a regex from literal text.
pub fn escape(s: &str) -> String {
    regex::escape(s)
}
