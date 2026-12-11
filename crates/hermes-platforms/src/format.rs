//! Platform-neutral text helpers shared by the adapters: GFM tables to bullet groups
//! (`gateway/platforms/helpers.py::convert_table_to_bullets`, `agent/markdown_tables.py`) and the
//! Python string predicates the ports need byte-for-byte.

use regex::Regex;
use std::sync::LazyLock;

/// Python `str.isspace` for one char (Rust's `is_whitespace` misses `\x1c`-`\x1f`).
pub(crate) fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// The char ending at byte `pos` (Python `s[pos - 1]`).
pub(crate) fn char_before(s: &str, pos: usize) -> Option<char> {
    s[..pos].chars().next_back()
}

/// The char starting at byte `pos` (Python `s[pos]`).
pub(crate) fn char_at(s: &str, pos: usize) -> Option<char> {
    s.get(pos..).and_then(|r| r.chars().next())
}

/// Python `str.strip()`.
pub(crate) fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

static TABLE_SEPARATOR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*){1,}\|?\s*$").unwrap());
static CONTRACTION_TAIL_RE: LazyLock<fancy_regex::Regex> =
    LazyLock::new(|| fancy_regex::Regex::new(r"(?i)^(?:[stdm]|ll|re|ve)(?![A-Za-z])").unwrap());

fn is_space_at(row: &str, pos: Option<usize>) -> bool {
    match pos {
        None => true,
        Some(p) => char_at(row, p).is_none_or(py_isspace),
    }
}

fn is_space_before(row: &str, pos: usize) -> bool {
    char_before(row, pos).is_none_or(py_isspace)
}

/// The backtick run `row[start..end]` is a whole cell.
fn fills_cell(row: &str, start: usize, end: usize) -> bool {
    let mut left = start;
    while let Some(c) = char_before(row, left).filter(|c| py_isspace(*c)) {
        left -= c.len_utf8();
    }
    let mut right = end;
    while let Some(c) = char_at(row, right).filter(|c| py_isspace(*c)) {
        right += c.len_utf8();
    }
    (left == 0 || (char_before(row, left) == Some('|') && left < start))
        && (right == row.len() || (char_at(row, right) == Some('|') && right > end))
}

fn is_apostrophe(row: &str, start: usize, end: usize) -> bool {
    end - start == 1
        && start > 0
        && char_before(row, start).is_some_and(|c| c.is_ascii() && c.is_alphabetic())
        && CONTRACTION_TAIL_RE.is_match(&row[end..]).unwrap_or(false)
}

fn not_a_code_span(row: &str, opener: usize, opener_end: usize, closing_end: usize) -> bool {
    let closer = closing_end - (opener_end - opener);
    is_apostrophe(row, opener, opener_end)
        || (is_space_at(row, Some(opener_end))
            && !is_space_before(row, opener)
            && char_before(row, opener) != Some('|'))
        || (is_space_before(row, closer) && !is_space_at(row, Some(closing_end)))
        || (fills_cell(row, opener, opener_end) && fills_cell(row, closer, closing_end))
}

/// Split a GFM row on unescaped pipes outside matched inline-code spans (`split_table_row`).
pub fn split_table_row(row: &str) -> Vec<String> {
    let b = row.as_bytes();
    let mut next_run: std::collections::HashMap<usize, usize> = Default::default();
    let mut matching_ends: std::collections::HashMap<usize, usize> = Default::default();
    let mut scan = b.len() as isize - 1;
    while scan >= 0 {
        if b[scan as usize] != b'`' {
            scan -= 1;
            continue;
        }
        let end = (scan + 1) as usize;
        while scan >= 0 && b[scan as usize] == b'`' {
            scan -= 1;
        }
        let start = (scan + 1) as usize;
        let width = end - start;
        if width > 1 {
            if let Some(&e) = next_run.get(&(width - 1)) {
                matching_ends.insert(start + 1, e);
            }
        }
        if let Some(&e) = next_run.get(&width) {
            matching_ends.insert(start, e);
        }
        next_run.insert(width, end);
    }
    let cell_edges: Vec<usize> = row.match_indices(" | ").map(|(i, _)| i + 1).collect();
    let mut separators = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            let slash_start = i;
            while i < b.len() && b[i] == b'\\' {
                i += 1;
            }
            if (i - slash_start) % 2 == 1 && i < b.len() {
                i += char_at(row, i).map_or(1, char::len_utf8);
            }
            continue;
        }
        if b[i] == b'`' {
            let mut end = i + 1;
            while end < b.len() && b[end] == b'`' {
                end += 1;
            }
            if let Some(&closing_end) = matching_ends.get(&i) {
                let edge = cell_edges.partition_point(|&e| e < end);
                let within_cell =
                    edge == cell_edges.len() || cell_edges[edge] >= closing_end - (end - i);
                if within_cell || !not_a_code_span(row, i, end, closing_end) {
                    i = closing_end;
                    continue;
                }
            }
            i = end;
            continue;
        }
        if b[i] == b'|' {
            separators.push(i);
        }
        i += 1;
    }
    let (mut start, mut end) = (0, row.len());
    if let (Some(&first), Some(&last)) = (separators.first(), separators.last()) {
        if py_strip(&row[..first]).is_empty() {
            start = first + 1;
        }
        if py_strip(&row[last + 1..]).is_empty() {
            end = last;
        }
    }
    if start > end {
        return vec![String::new()];
    }
    let mut cells = Vec::new();
    let mut cell_start = start;
    for &sep in &separators {
        if start <= sep && sep < end {
            cells.push(py_strip(&row[cell_start..sep]).to_string());
            cell_start = sep + 1;
        }
    }
    cells.push(py_strip(&row[cell_start..end]).to_string());
    cells
}

fn render_table_block(block: &[&str]) -> String {
    let headers = if block.len() >= 3 {
        split_table_row(block[0])
    } else {
        Vec::new()
    };
    if headers.len() < 2 {
        return block.join("\n");
    }
    let has_row_label_col = split_table_row(block[2]).len() == headers.len() + 1;
    let mut groups = Vec::new();
    for (index, row) in block[2..].iter().enumerate() {
        let index = index + 1;
        let cells = split_table_row(row);
        let (heading, mut data) = if has_row_label_col {
            let heading = match cells.first() {
                Some(c) if !c.is_empty() => c.clone(),
                _ => format!("Row {index}"),
            };
            (heading, cells.get(1..).unwrap_or_default().to_vec())
        } else {
            let heading = cells
                .iter()
                .find(|c| !c.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("Row {index}"));
            (heading, cells.clone())
        };
        data.resize(data.len().max(headers.len()), String::new());
        data.truncate(headers.len());
        let mut lines = vec![format!("**{heading}**")];
        for (h, v) in headers.iter().zip(&data) {
            if has_row_label_col || *v != heading {
                lines.push(format!("• {h}: {v}"));
            }
        }
        groups.push(lines.join("\n"));
    }
    groups.join("\n\n")
}

/// GFM pipe tables become bold-heading + bullet groups; fenced code is left alone.
pub fn convert_table_to_bullets(text: &str) -> String {
    if !text.contains('|') || !text.contains('-') {
        return text.to_string();
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_fence = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let is_fence_line = line.trim_start_matches(py_isspace).starts_with("```");
        in_fence ^= is_fence_line;
        if !(in_fence || is_fence_line)
            && line.contains('|')
            && i + 1 < lines.len()
            && TABLE_SEPARATOR_RE.is_match(lines[i + 1])
        {
            let mut j = i + 2;
            while j < lines.len() && py_strip(lines[j]).contains('|') {
                j += 1;
            }
            out.push(render_table_block(&lines[i..j]));
            i = j;
        } else {
            out.push(line.to_string());
            i += 1;
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_span_with_spaced_pipe_stays_one_cell() {
        assert_eq!(
            split_table_row("| `ls | grep x` | y |"),
            vec!["`ls | grep x`", "y"]
        );
        assert_eq!(split_table_row("| don`t | it`s |"), vec!["don`t", "it`s"]);
    }
}
