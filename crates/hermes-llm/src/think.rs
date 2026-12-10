//! Streaming `<think>`-block scrubber (`agent/think_scrubber.py`): hides inline reasoning from
//! visible text, holding partial tags across delta boundaries.

use regex::Regex;
use std::sync::LazyLock;

/// Reasoning tag names (`THINK_TAG_NAMES`).
pub const THINK_TAG_NAMES: &[&str] = &[
    "think",
    "thinking",
    "reasoning",
    "thought",
    "REASONING_SCRATCHPAD",
    "思考",
    "反思",
    "推理",
    "推敲",
    "mm:think",
];

static OPEN: LazyLock<Vec<String>> = LazyLock::new(|| {
    THINK_TAG_NAMES
        .iter()
        .map(|n| format!("<{}>", n.to_lowercase()))
        .collect()
});
static CLOSE: LazyLock<Vec<String>> = LazyLock::new(|| {
    THINK_TAG_NAMES
        .iter()
        .map(|n| format!("</{}>", n.to_lowercase()))
        .collect()
});
static MAX_TAG_CHARS: LazyLock<usize> = LazyLock::new(|| {
    CLOSE
        .iter()
        .chain(OPEN.iter())
        .map(|t| t.chars().count())
        .max()
        .unwrap_or(0)
});
static ORPHAN_CLOSE: LazyLock<Regex> = LazyLock::new(|| {
    let alts: Vec<String> = CLOSE.iter().map(|t| regex::escape(t)).collect();
    Regex::new(&format!("(?i)(?:{})[ \\t\\n\\r]*", alts.join("|"))).unwrap()
});

/// Stateful scrubber; `reset()` at the top of every turn.
#[derive(Debug, Clone)]
pub struct ThinkScrubber {
    in_block: bool,
    buf: String,
    last_ended_newline: bool,
}

impl Default for ThinkScrubber {
    fn default() -> Self {
        Self {
            in_block: false,
            buf: String::new(),
            last_ended_newline: true,
        }
    }
}

fn strip_orphans(text: &str) -> String {
    if text.contains("</") {
        ORPHAN_CLOSE.replace_all(text, "").into_owned()
    } else {
        text.to_string()
    }
}

fn find_first(lower: &str, tags: &[String]) -> Option<(usize, usize)> {
    tags.iter()
        .filter_map(|t| lower.find(t.as_str()).map(|i| (i, t.len())))
        .min()
}

impl ThinkScrubber {
    /// Fresh scrubber at a block boundary.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset all state.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    fn emit(&mut self, out: &mut String, text: &str) {
        let t = strip_orphans(text);
        if !t.is_empty() {
            self.last_ended_newline = t.ends_with('\n');
            out.push_str(&t);
        }
    }

    /// Feed one delta → `(visible, hidden)`.
    pub fn feed(&mut self, text: &str) -> (String, String) {
        if text.is_empty() {
            return (String::new(), String::new());
        }
        let mut buf = std::mem::take(&mut self.buf) + text;
        let (mut out, mut hidden) = (String::new(), String::new());
        let mut emitted_any = false;
        while !buf.is_empty() {
            let lower = buf.to_ascii_lowercase();
            if self.in_block {
                match find_first(&lower, &CLOSE) {
                    None => {
                        let keep = self.hold_partial(&buf, &CLOSE);
                        hidden.push_str(&keep);
                        break;
                    }
                    Some((i, l)) => {
                        hidden.push_str(&buf[..i]);
                        buf = buf[i + l..].to_string();
                        self.in_block = false;
                        continue;
                    }
                }
            }
            let prior_newline = if emitted_any {
                out.ends_with('\n')
            } else {
                self.last_ended_newline
            };
            let pair = OPEN
                .iter()
                .zip(CLOSE.iter())
                .filter_map(|(o, c)| {
                    let oi = lower.find(o.as_str())?;
                    let ci = lower[oi + o.len()..].find(c.as_str())? + oi + o.len();
                    Some((oi, ci + c.len()))
                })
                .min();
            let open = OPEN
                .iter()
                .filter_map(|t| {
                    let mut from = 0;
                    while let Some(rel) = lower[from..].find(t.as_str()) {
                        let idx = from + rel;
                        if is_boundary(&buf, idx, prior_newline) {
                            return Some((idx, t.len()));
                        }
                        from = idx + lower[idx..].chars().next().map_or(1, char::len_utf8);
                    }
                    None
                })
                .min();
            if let Some((ps, pe)) = pair
                && open.is_none_or(|(oi, _)| ps <= oi)
            {
                let before = buf[..ps].to_string();
                let before_len = out.len();
                self.emit(&mut out, &before);
                emitted_any |= out.len() != before_len;
                let inner_start = buf[ps..].find('>').map_or(ps, |i| ps + i + 1);
                let inner_end = buf[ps..pe].rfind('<').map_or(pe, |i| ps + i);
                hidden.push_str(&buf[inner_start..inner_end]);
                buf = buf[pe..].to_string();
                continue;
            }
            if let Some((oi, ol)) = open {
                let before = buf[..oi].to_string();
                let before_len = out.len();
                self.emit(&mut out, &before);
                emitted_any |= out.len() != before_len;
                self.in_block = true;
                buf = buf[oi + ol..].to_string();
                continue;
            }
            let rest = self.hold_partial(&buf, &[OPEN.as_slice(), CLOSE.as_slice()].concat());
            self.emit(&mut out, &rest);
            break;
        }
        (out, hidden)
    }

    /// Move a trailing partial-tag prefix of `buf` into the hold buffer; return the remainder.
    fn hold_partial(&mut self, buf: &str, tags: &[String]) -> String {
        let lower = buf.to_ascii_lowercase();
        let starts: Vec<usize> = lower.char_indices().map(|(i, _)| i).collect();
        let max = starts.len().min(MAX_TAG_CHARS.saturating_sub(1));
        for n in (1..=max).rev() {
            let at = starts[starts.len() - n];
            let suffix = &lower[at..];
            if tags
                .iter()
                .any(|t| t.len() > suffix.len() && t.starts_with(suffix))
            {
                self.buf = buf[at..].to_string();
                return buf[..at].to_string();
            }
        }
        self.buf.clear();
        buf.to_string()
    }

    /// End of stream: an unterminated block's held text is dropped, otherwise the tail is released.
    pub fn flush(&mut self) -> String {
        let tail = if self.in_block {
            String::new()
        } else {
            std::mem::take(&mut self.buf)
        };
        self.buf.clear();
        self.in_block = false;
        self.last_ended_newline = true;
        if tail.is_empty() {
            tail
        } else {
            strip_orphans(&tail)
        }
    }
}

fn is_boundary(buf: &str, idx: usize, prior_newline: bool) -> bool {
    if idx == 0 {
        return prior_newline;
    }
    let preceding = &buf[..idx];
    match preceding.rfind('\n') {
        None => prior_newline && preceding.trim().is_empty(),
        Some(nl) => preceding[nl + 1..].trim().is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrub_all(deltas: &[&str]) -> (String, String) {
        let mut s = ThinkScrubber::new();
        let (mut v, mut h) = (String::new(), String::new());
        for d in deltas {
            let (a, b) = s.feed(d);
            v += &a;
            h += &b;
        }
        v += &s.flush();
        (v, h)
    }

    #[test]
    fn think_scrubber() {
        let cases: &[(&str, &[&str], &str, &str)] = &[
            ("no tags", &["hello ", "world"], "hello world", ""),
            (
                "whole block",
                &["<think>plan</think>answer"],
                "answer",
                "plan",
            ),
            (
                "open tag alone then text",
                &["<think>", "Let me check", "</think>", "done"],
                "done",
                "Let me check",
            ),
            (
                "tag split across deltas",
                &["<thi", "nk>secret</th", "ink>ok"],
                "ok",
                "secret",
            ),
            ("case insensitive", &["<THINK>x</Think>y"], "y", "x"),
            (
                "inline pair removed",
                &["a <thinking>x</thinking> b"],
                "a  b",
                "x",
            ),
            (
                "mention mid-line kept",
                &["use the <think> tag"],
                "use the <think> tag",
                "",
            ),
            (
                "open after newline starts block",
                &["intro\n<reasoning>", "hidden"],
                "intro\n",
                "hidden",
            ),
            (
                "unterminated block dropped at flush",
                &["<think>never closed"],
                "",
                "never closed",
            ),
            (
                "orphan close stripped",
                &["text</think>\nmore"],
                "textmore",
                "",
            ),
            ("cjk tags", &["<思考>想</思考>答"], "答", "想"),
            ("partial non-tag released at flush", &["a <th"], "a <th", ""),
        ];
        for (name, deltas, vis, hid) in cases {
            assert_eq!(
                scrub_all(deltas),
                (vis.to_string(), hid.to_string()),
                "{name}"
            );
        }
    }

    #[test]
    fn flush_restores_boundary_for_retry() {
        let mut s = ThinkScrubber::new();
        let _ = s.feed("partial answer");
        let _ = s.flush();
        assert_eq!(s.feed("<think>x</think>y").0, "y");
    }
}
