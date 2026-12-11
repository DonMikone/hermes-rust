//! Markdown-aware message chunking (upstream `gateway/platforms/base_chunking.py` and the table /
//! fence helpers of `gateway/platforms/helpers.py`). Offsets are code points, like Python `str`.

use regex::Regex;
use std::sync::LazyLock;

/// Python `len(s)`: code points.
pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// UTF-16 code units (Telegram's limit unit).
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn st(c: &[char]) -> String {
    c.iter().collect()
}

/// Largest code-point offset `n` with `len_fn(s[..n]) <= budget` (upstream `_custom_unit_to_cp`).
pub fn custom_unit_to_cp(s: &str, budget: usize, len_fn: fn(&str) -> usize) -> usize {
    let chars: Vec<char> = s.chars().collect();
    unit_to_cp(&chars, budget as i64, len_fn)
}

fn unit_to_cp(s: &[char], budget: i64, len_fn: fn(&str) -> usize) -> usize {
    if len_fn(&st(s)) as i64 <= budget {
        return s.len();
    }
    let (mut lo, mut hi) = (0usize, s.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if len_fn(&st(&s[..mid])) as i64 <= budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// `text`, or its longest prefix within `budget` units plus `suffix` (upstream `fit_prefix`).
pub fn fit_prefix(text: &str, budget: usize, measure: fn(&str) -> usize, suffix: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = unit_to_cp(&chars, budget as i64, measure);
    if n == chars.len() {
        text.to_string()
    } else {
        format!("{}{suffix}", st(&chars[..n]))
    }
}

static TABLE_SEPARATOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*){1,}\|?\s*$").expect("regex")
});

fn is_table_row(line: &str) -> bool {
    line.trim().contains('|')
}

fn table_header_above(lines: &[String], mut i: usize) -> Option<usize> {
    while i >= 1 && is_table_row(&lines[i]) {
        if TABLE_SEPARATOR_RE.is_match(&lines[i]) && is_table_row(&lines[i - 1]) {
            return Some(i - 1);
        }
        i -= 1;
    }
    None
}

fn split_lines(s: &str) -> Vec<String> {
    s.split('\n').map(str::to_string).collect()
}

fn split_inside_table(head: &str, tail: &str) -> bool {
    let last = head
        .trim_end_matches('\n')
        .rsplit('\n')
        .next()
        .unwrap_or("");
    let first = tail.trim_start().split('\n').next().unwrap_or("");
    is_table_row(last) && is_table_row(first)
}

fn rfind(s: &[char], c: char, start: usize, end: usize) -> Option<usize> {
    let end = end.min(s.len());
    if start >= end {
        return None;
    }
    s[start..end]
        .iter()
        .rposition(|&x| x == c)
        .map(|i| i + start)
}

fn table_row_start(text: &[char], split_at: usize) -> usize {
    let newline = match rfind(text, '\n', 0, split_at) {
        Some(n) if n >= 1 => n,
        _ => return split_at,
    };
    if split_at >= text.len() || text[split_at] == '\n' {
        return split_at;
    }
    let line_end = text[split_at..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(text.len(), |i| i + split_at);
    let lines = split_lines(&st(&text[..line_end]));
    if table_header_above(&lines, lines.len() - 1).is_some() {
        newline
    } else {
        split_at
    }
}

fn table_rollback_point(text: &[char], split_at: usize, fits: impl Fn(&str) -> bool) -> usize {
    let split_at = split_at.min(text.len());
    let head = st(&text[..split_at]);
    let tail = st(&text[split_at..]);
    if !split_inside_table(&head, &tail) {
        return split_at;
    }
    let head_lines = split_lines(&head);
    let mut lines = head_lines.clone();
    lines.push(
        tail.trim_start()
            .split('\n')
            .next()
            .unwrap_or("")
            .to_string(),
    );
    let header = match table_header_above(&lines, lines.len() - 1) {
        Some(h) if h > 0 => h,
        _ => return split_at,
    };
    let start = char_len(&lines[..header].join("\n")) + 1;
    if header + 2 >= head_lines.len() {
        return start;
    }
    let mut end = start;
    let rest = st(&text[start.min(text.len())..]);
    for line in rest.split('\n') {
        if !is_table_row(line) {
            break;
        }
        end += char_len(line) + 1;
    }
    let block = st(&text[start.min(text.len())..end.min(text.len())]);
    if fits(block.trim_end_matches('\n')) {
        start
    } else {
        split_at
    }
}

fn table_header_to_repeat(
    chunk: &str,
    rest: &str,
    max_units: usize,
    len_fn: fn(&str) -> usize,
) -> Option<String> {
    if !split_inside_table(chunk, rest) {
        return None;
    }
    let lines = split_lines(chunk.trim_end_matches('\n'));
    let header = table_header_above(&lines, lines.len() - 1)?;
    let block = format!("{}\n{}", lines[header], lines[header + 1]);
    (len_fn(&block) <= max_units).then_some(block)
}

/// Walk `text` line by line toggling on ``` lines; the final `(in_code, lang)`.
pub fn fence_state_after(text: &str, mut in_code: bool, lang: &str) -> (bool, String) {
    let mut lang = lang.to_string();
    for line in text.split('\n') {
        let stripped = line.trim();
        if let Some(tag) = stripped.strip_prefix("```") {
            if in_code {
                in_code = false;
                lang.clear();
            } else {
                in_code = true;
                lang = tag.split_whitespace().next().unwrap_or("").to_string();
            }
        }
    }
    (in_code, lang)
}

/// Index of the `[` opening a Markdown link still unclosed at the end of `text`.
fn open_link_bracket(text: &[char]) -> Option<usize> {
    let (mut i, mut open_at, mut in_dest) = (0usize, None, false);
    while i < text.len() {
        let ch = text[i];
        if ch == '\\' {
            i += 2;
            continue;
        }
        if in_dest {
            if ch == ')' {
                in_dest = false;
                open_at = None;
            }
        } else if ch == '[' {
            if open_at.is_none() {
                open_at = Some(i);
            }
        } else if ch == ']' {
            if open_at.is_some() && text.get(i + 1) == Some(&'(') {
                in_dest = true;
                i += 1;
            } else {
                open_at = None;
            }
        }
        i += 1;
    }
    open_at
}

fn safe_space_before(c: &[char], before: usize) -> Option<usize> {
    let a = rfind(c, ' ', 0, before);
    let b = rfind(c, '\n', 0, before);
    a.max(b)
}

/// Split `content` into chunks of at most `max_length` `len_fn` units with fence reopen,
/// inline-code / link guards, table header repeat and ` (i/N)` indicators
/// (upstream `BasePlatformAdapter.truncate_message` → `chunk_markdown_message`).
pub fn truncate_message(
    content: &str,
    max_length: usize,
    len_fn: Option<fn(&str) -> usize>,
) -> Vec<String> {
    const INDICATOR_RESERVE: i64 = 12;
    const FENCE_CLOSE: &str = "\n```";
    let custom = len_fn.is_some();
    let len = len_fn.unwrap_or(char_len);
    let lenc = |c: &[char]| len(&st(c)) as i64;
    let max = max_length as i64;
    if len(content) as i64 <= max {
        return vec![content.to_string()];
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut remaining: Vec<char> = content.chars().collect();
    let mut carry_lang: Option<String> = None;
    let mut carry_header: Option<String> = None;
    while !remaining.is_empty() {
        let mut prefix = match &carry_lang {
            Some(l) => format!("```{l}\n"),
            None => String::new(),
        };
        if let Some(h) = &carry_header {
            prefix = format!("{h}\n");
        }
        let plen = len(&prefix) as i64;
        let mut headroom = max - INDICATOR_RESERVE - plen - len(FENCE_CLOSE) as i64;
        if headroom < 1 {
            headroom = (max / 2).max(1);
        }
        if plen + lenc(&remaining) <= max - INDICATOR_RESERVE {
            let rest = st(&remaining);
            let mut final_chunk = format!("{prefix}{rest}");
            if let Some(l) = &carry_lang
                && fence_state_after(&rest, true, l).0
            {
                final_chunk.push_str(FENCE_CLOSE);
            }
            chunks.push(final_chunk);
            break;
        }
        let cp_limit = if custom {
            unit_to_cp(&remaining, headroom, len)
        } else {
            headroom as usize
        };
        let region = &remaining[..cp_limit.min(remaining.len())];
        let mut split_at = rfind(region, '\n', 0, region.len()).map_or(-1, |i| i as i64);
        if split_at < (cp_limit / 2) as i64 {
            split_at = rfind(region, ' ', 0, region.len()).map_or(-1, |i| i as i64);
        }
        let mut split_at = if split_at < 1 {
            cp_limit.max(1)
        } else {
            split_at as usize
        };
        loop {
            let candidate = &remaining[..split_at.min(remaining.len())];
            let mut moved = false;
            let ticks = candidate.iter().filter(|&&c| c == '`').count();
            let escaped = candidate
                .windows(2)
                .filter(|w| w[0] == '\\' && w[1] == '`')
                .count();
            if (ticks - escaped) % 2 == 1 {
                let mut last_bt = rfind(candidate, '`', 0, candidate.len());
                while let Some(lb) = last_bt {
                    if lb > 0 && candidate[lb - 1] == '\\' {
                        last_bt = rfind(candidate, '`', 0, lb);
                    } else {
                        break;
                    }
                }
                if let Some(lb) = last_bt
                    && lb > 0
                    && let Some(safe) = safe_space_before(candidate, lb)
                    && safe > cp_limit / 4
                {
                    split_at = safe;
                    moved = true;
                }
            }
            if let Some(lb) = open_link_bracket(candidate)
                && lb > 0
                && let Some(safe) = safe_space_before(candidate, lb)
                && safe > cp_limit / 4
            {
                split_at = safe;
                moved = true;
            }
            if !moved {
                break;
            }
        }
        let split_at_c = split_at.min(remaining.len());
        if !fence_state_after(
            &st(&remaining[..split_at_c]),
            carry_lang.is_some(),
            carry_lang.as_deref().unwrap_or(""),
        )
        .0
        {
            if carry_header.is_some() {
                let pchars: Vec<char> = prefix.chars().collect();
                let mut joined = pchars.clone();
                joined.extend_from_slice(&remaining);
                let row_start =
                    table_row_start(&joined, pchars.len() + split_at) as i64 - pchars.len() as i64;
                if row_start >= 1 {
                    split_at = row_start as usize;
                }
            } else {
                split_at = table_row_start(&remaining, split_at);
            }
            split_at = table_rollback_point(&remaining, split_at, |t| {
                len(t) as i64 <= max - INDICATOR_RESERVE
            });
        }
        let split_at = split_at.min(remaining.len());
        let chunk_body = st(&remaining[..split_at]);
        let rest = st(&remaining[split_at..]);
        let rest = rest.trim_start();
        remaining = rest.chars().collect();
        let full_chunk = format!("{prefix}{chunk_body}");
        let (in_code, lang) = fence_state_after(
            &chunk_body,
            carry_lang.is_some(),
            carry_lang.as_deref().unwrap_or(""),
        );
        carry_lang = in_code.then_some(lang);
        carry_header = if in_code {
            None
        } else {
            table_header_to_repeat(&full_chunk, rest, max_length / 4, len)
        };
        chunks.push(if in_code {
            full_chunk + FENCE_CLOSE
        } else {
            full_chunk
        });
    }
    if chunks.len() > 1 {
        let n = chunks.len();
        chunks = chunks
            .into_iter()
            .enumerate()
            .map(|(i, c)| format!("{c} ({}/{n})", i + 1))
            .collect();
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_message_is_one_chunk() {
        assert_eq!(truncate_message("hello", 4096, None), vec!["hello"]);
    }

    #[test]
    fn long_text_splits_with_indicators_within_limit() {
        let text = "word ".repeat(2000);
        let chunks = truncate_message(&text, 4096, None);
        assert!(chunks.len() >= 3);
        let n = chunks.len();
        for (i, c) in chunks.iter().enumerate() {
            assert!(char_len(c) <= 4096, "chunk {i} too long");
            assert!(c.ends_with(&format!("({}/{n})", i + 1)));
        }
    }

    #[test]
    fn fence_is_closed_and_reopened_with_language() {
        let body: String = (0..400).map(|i| format!("let x{i} = {i};\n")).collect();
        let text = format!("intro\n```rust\n{body}```\nouter");
        let chunks = truncate_message(&text, 1000, None);
        assert!(chunks.len() > 1);
        assert!(chunks[0].contains("```rust\n"));
        let first = chunks[0].rsplit_once(" (1/").unwrap().0;
        assert!(
            first.ends_with("\n```"),
            "first chunk closes the fence: {first:?}"
        );
        assert!(
            chunks[1].starts_with("```rust\n"),
            "second chunk reopens: {:?}",
            &chunks[1][..20]
        );
        for c in &chunks {
            assert!(char_len(c) <= 1000);
        }
    }

    #[test]
    fn table_header_repeats_in_next_chunk() {
        let mut text = String::from("| name | value |\n|---|---|\n");
        for i in 0..200 {
            text.push_str(&format!("| row{i} | {i} |\n"));
        }
        let chunks = truncate_message(&text, 500, None);
        assert!(chunks.len() > 1);
        for c in &chunks[1..] {
            assert!(c.starts_with("| name | value |\n|---|---|\n"), "{c:?}");
        }
    }

    #[test]
    fn utf16_budget_counts_astral_chars_twice() {
        assert_eq!(utf16_len("a😀"), 3);
        let text = "😀 ".repeat(3000);
        for c in truncate_message(&text, 4096, Some(utf16_len)) {
            assert!(utf16_len(&c) <= 4096);
        }
    }

    #[test]
    fn inline_code_is_not_split() {
        let text = format!(
            "{} `{}` tail",
            "word ".repeat(6).trim_end(),
            "code ".repeat(10).trim_end()
        );
        for c in truncate_message(&text, 80, None) {
            let body = c.rsplit_once(" (").map_or(c.as_str(), |p| p.0);
            assert_eq!(body.matches('`').count() % 2, 0, "{body:?}");
        }
    }

    #[test]
    fn fit_prefix_adds_suffix_only_when_cut() {
        assert_eq!(fit_prefix("abc", 5, char_len, "..."), "abc");
        assert_eq!(fit_prefix("abcdef", 3, char_len, "..."), "abc...");
    }
}
