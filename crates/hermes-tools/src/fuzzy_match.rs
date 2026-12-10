//! Fuzzy find-and-replace for model-generated edits (`tools/fuzzy_match.py` +
//! `tools/escape_drift_autocorrect.py`): an ordered chain of increasingly permissive matching
//! strategies, escape-drift guards, re-indentation and "did you mean" hints. Spans are byte
//! offsets; every transform keeps them on char boundaries.

use std::sync::LazyLock;

use regex::Regex;

use crate::difflib::{SequenceMatcher, Tag, ratio};

type Span = (usize, usize);
type Strategy = (&'static str, fn(&str, &str) -> Vec<Span>);

pub const IDENTICAL_STRINGS_ERROR: &str = "No edit was applied because old_string and new_string are identical. Provide the existing text to replace in old_string and the changed replacement text in new_string.";

pub const GUTTER_STRIPPED_NOTE: &str = "old_string carried read_file's line-number prefixes (`N|`); they were stripped before matching. Send file text without the `N|` gutter next time.";
pub const GUTTER_NEW_STRING_ERROR: &str = "old_string looks like read_file output with its `N|` line-number prefixes, but new_string's `N|` prefixes are not a clean read_file gutter (missing on some non-blank lines, or not numbered consecutively), so the intended replacement text is ambiguous. Resend both strings without any `N|` prefixes.";
pub const GUTTER_MISS_SUFFIX: &str = " (its read_file `N|` line-number prefixes were stripped first; only an exact or whitespace-tolerant match of the remaining text is accepted)";

const UNICODE_MAP: &[(char, &str)] = &[
    ('\u{201c}', "\""),
    ('\u{201d}', "\""),
    ('\u{2018}', "'"),
    ('\u{2019}', "'"),
    ('\u{2014}', "--"),
    ('\u{2013}', "-"),
    ('\u{2026}', "..."),
    ('\u{00a0}', " "),
    ('\u{2212}', "-"),
    ('\u{2000}', " "),
    ('\u{2001}', " "),
    ('\u{2002}', " "),
    ('\u{2003}', " "),
    ('\u{2004}', " "),
    ('\u{2005}', " "),
    ('\u{2006}', " "),
    ('\u{2007}', " "),
    ('\u{2008}', " "),
    ('\u{2009}', " "),
    ('\u{200a}', " "),
    ('\u{202f}', " "),
    ('\u{205f}', " "),
    ('\u{3000}', " "),
];

fn unicode_repl(c: char) -> Option<&'static str> {
    UNICODE_MAP.iter().find(|(k, _)| *k == c).map(|(_, v)| *v)
}

fn unicode_normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match unicode_repl(c) {
            Some(r) => out.push_str(r),
            None => out.push(c),
        }
    }
    out
}

/// Python `str.strip()` (Unicode whitespace).
fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

fn py_lstrip(s: &str) -> &str {
    s.trim_start_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

// ── Position helpers ─────────────────────────────────────────────────────

fn line_positions(lines: &[&str], start: usize, end: usize, content_len: usize) -> Span {
    let start_pos: usize = lines[..start].iter().map(|l| l.len() + 1).sum();
    let end_pos = lines[..end]
        .iter()
        .map(|l| l.len() + 1)
        .sum::<usize>()
        .saturating_sub(1);
    (start_pos, content_len.min(end_pos))
}

fn window_spans(
    content: &str,
    lines: &[&str],
    n: usize,
    mut accept: impl FnMut(usize) -> bool,
) -> Vec<Span> {
    if n > lines.len() {
        return vec![];
    }
    (0..=lines.len() - n)
        .filter(|&i| accept(i))
        .map(|i| line_positions(lines, i, i + n, content.len()))
        .collect()
}

fn match_transformed_lines(
    content: &str,
    pattern: &str,
    transform: fn(&[&str]) -> Vec<String>,
) -> Vec<Span> {
    let lines: Vec<&str> = content.split('\n').collect();
    let pat_lines: Vec<&str> = pattern.split('\n').collect();
    let pat = transform(&pat_lines);
    let n = pat.len();
    window_spans(content, &lines, n, |i| transform(&lines[i..i + n]) == pat)
}

fn strip_boundary(lines: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = lines.iter().map(|s| (*s).to_owned()).collect();
    out[0] = py_strip(&out[0]).to_owned();
    let last = out.len() - 1;
    if last > 0 {
        out[last] = py_strip(&out[last]).to_owned();
    }
    out
}

/// Per original byte: position in `unicode_normalize(original)`; continuation bytes share
/// their char's value; one sentinel at the end.
fn orig_to_norm_map(original: &str) -> Vec<usize> {
    let mut result = Vec::with_capacity(original.len() + 1);
    let mut norm = 0;
    for c in original.chars() {
        let n = c.len_utf8();
        result.extend(std::iter::repeat_n(norm, n));
        norm += unicode_repl(c).map_or(n, str::len);
    }
    result.push(norm);
    result
}

fn norm_end_to_orig(map: &[usize], orig_start: usize, norm_end: usize) -> usize {
    let orig_len = map.len() - 1;
    let mut e = orig_start;
    while e < orig_len && map[e] < norm_end {
        e += 1;
    }
    e
}

fn map_norm_to_orig(original: &str, map: &[usize], norm_matches: &[Span]) -> Vec<Span> {
    let mut inverted = std::collections::HashMap::new();
    for (pos, _) in original.char_indices() {
        inverted.entry(map[pos]).or_insert(pos);
    }
    norm_matches
        .iter()
        .filter_map(|&(ns, ne)| {
            inverted
                .get(&ns)
                .map(|&os| (os, norm_end_to_orig(map, os, ne)))
        })
        .collect()
}

fn map_normalized_positions(original: &str, normalized: &str, matches: &[Span]) -> Vec<Span> {
    let (o, n) = (original.as_bytes(), normalized.as_bytes());
    let mut o2n: Vec<usize> = Vec::with_capacity(o.len());
    let (mut oi, mut ni) = (0, 0);
    while oi < o.len() && ni < n.len() {
        if o[oi] == n[ni] {
            o2n.push(ni);
            oi += 1;
            ni += 1;
        } else if (o[oi] == b' ' || o[oi] == b'\t') && n[ni] == b' ' {
            o2n.push(ni);
            oi += 1;
            if oi < o.len() && o[oi] != b' ' && o[oi] != b'\t' {
                ni += 1;
            }
        } else {
            o2n.push(ni);
            oi += 1;
        }
    }
    o2n.extend(std::iter::repeat_n(n.len(), o.len() - oi));
    let mut start_of = std::collections::HashMap::new();
    let mut end_of = std::collections::HashMap::new();
    for (op, &np) in o2n.iter().enumerate() {
        start_of.entry(np).or_insert(op);
        end_of.insert(np, op);
    }
    matches
        .iter()
        .map(|&(ns, ne)| {
            let os = start_of
                .get(&ns)
                .copied()
                .unwrap_or_else(|| o2n.iter().position(|&x| x >= ns).unwrap_or(o.len()));
            let mut oe = match ne.checked_sub(1).and_then(|k| end_of.get(&k)) {
                Some(&e) => e + 1,
                None => os + (ne - ns),
            };
            if ne < n.len() && ne > 0 && n[ne - 1] == b' ' {
                while oe < o.len() && (o[oe] == b' ' || o[oe] == b'\t') {
                    oe += 1;
                }
            }
            (os, oe.min(o.len()))
        })
        .collect()
}

// ── Strategies ───────────────────────────────────────────────────────────

fn strategy_exact(content: &str, pattern: &str) -> Vec<Span> {
    if pattern.is_empty() {
        return vec![];
    }
    content
        .match_indices(pattern)
        .map(|(i, m)| (i, i + m.len()))
        .collect()
}

fn strategy_line_trimmed(content: &str, pattern: &str) -> Vec<Span> {
    match_transformed_lines(content, pattern, |ls| {
        ls.iter().map(|l| py_strip(l).to_owned()).collect()
    })
}

static WS_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]+").unwrap());
static ANY_WS_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

fn strategy_whitespace_normalized(content: &str, pattern: &str) -> Vec<Span> {
    let cn = WS_RUN.replace_all(content, " ");
    let m = strategy_exact(&cn, &WS_RUN.replace_all(pattern, " "));
    if m.is_empty() {
        return vec![];
    }
    map_normalized_positions(content, &cn, &m)
}

fn strategy_whitespace_collapsed(content: &str, pattern: &str) -> Vec<Span> {
    if pattern != py_strip(pattern) {
        return vec![];
    }
    let matches = strategy_exact(
        &ANY_WS_RUN.replace_all(content, " "),
        &ANY_WS_RUN.replace_all(pattern, " "),
    );
    if matches.is_empty() {
        return vec![];
    }
    let mut run_starts = Vec::new();
    let mut shrunk = vec![0usize];
    for run in ANY_WS_RUN.find_iter(content) {
        if run.len() > 1 {
            let last = *shrunk.last().unwrap_or(&0);
            run_starts.push(run.start() - last);
            shrunk.push(last + run.len() - 1);
        }
    }
    let to_orig = |np: usize| np + shrunk[run_starts.partition_point(|&s| s < np)];
    matches
        .into_iter()
        .map(|(s, e)| (to_orig(s), to_orig(e)))
        .collect()
}

fn strategy_indentation_flexible(content: &str, pattern: &str) -> Vec<Span> {
    match_transformed_lines(content, pattern, |ls| {
        ls.iter().map(|l| py_lstrip(l).to_owned()).collect()
    })
}

fn strategy_escape_normalized(content: &str, pattern: &str) -> Vec<Span> {
    let un = pattern
        .replace("\\n", "\n")
        .replace("\\t", "\t")
        .replace("\\r", "\r");
    if un == pattern {
        return vec![];
    }
    strategy_exact(content, &un)
}

fn strategy_trimmed_boundary(content: &str, pattern: &str) -> Vec<Span> {
    match_transformed_lines(content, pattern, strip_boundary)
}

fn strategy_unicode_normalized(content: &str, pattern: &str) -> Vec<Span> {
    let np = unicode_normalize(pattern);
    let nc = unicode_normalize(content);
    if nc == content && np == pattern {
        return vec![];
    }
    let mut m = strategy_exact(&nc, &np);
    if m.is_empty() {
        m = strategy_line_trimmed(&nc, &np);
    }
    if m.is_empty() {
        return vec![];
    }
    map_norm_to_orig(content, &orig_to_norm_map(content), &m)
}

fn chars(s: &str) -> Vec<char> {
    s.chars().collect()
}

fn strategy_block_anchor(content: &str, pattern: &str) -> Vec<Span> {
    let np = unicode_normalize(pattern);
    let pl: Vec<&str> = np.split('\n').collect();
    if pl.len() < 2 {
        return vec![];
    }
    let (first, last, n) = (py_strip(pl[0]), py_strip(pl[pl.len() - 1]), pl.len());
    let nc = unicode_normalize(content);
    let ncl: Vec<&str> = nc.split('\n').collect();
    let potential: Vec<usize> = if n > ncl.len() {
        vec![]
    } else {
        (0..=ncl.len() - n)
            .filter(|&i| py_strip(ncl[i]) == first && py_strip(ncl[i + n - 1]) == last)
            .collect()
    };
    let threshold = if potential.len() == 1 { 0.50 } else { 0.70 };
    let pm = chars(&pl[1..n - 1].join("\n"));
    let lines: Vec<&str> = content.split('\n').collect();
    window_spans(content, &lines, n, |i| {
        if !potential.contains(&i) {
            return false;
        }
        if n <= 2 {
            return true;
        }
        let cm = chars(&ncl[i + 1..i + n - 1].join("\n"));
        SequenceMatcher::new(&cm, &pm).ratio() >= threshold
    })
}

fn strategy_context_aware(content: &str, pattern: &str) -> Vec<Span> {
    let pl: Vec<&str> = pattern.split('\n').collect();
    let cl: Vec<&str> = content.split('\n').collect();
    let n = pl.len();
    if n > cl.len() {
        return vec![];
    }
    let first = py_strip(pl[0]);
    let last = py_strip(pl[n - 1]);
    let sim = |a: &str, b: &str| if a == b { 1.0 } else { ratio(a, b) };
    window_spans(content, &cl, n, |i| {
        let block = &cl[i..i + n];
        sim(first, py_strip(block[0])) >= 0.80
            && sim(last, py_strip(block[n - 1])) >= 0.80
            && pl
                .iter()
                .zip(block)
                .all(|(p, c)| py_strip(p).is_empty() || sim(py_strip(p), py_strip(c)) >= 0.80)
    })
}

/// Ordered chain: precise strategies first, similarity-based last.
pub const STRATEGIES: [Strategy; 10] = [
    ("exact", strategy_exact),
    ("line_trimmed", strategy_line_trimmed),
    ("whitespace_normalized", strategy_whitespace_normalized),
    ("indentation_flexible", strategy_indentation_flexible),
    ("escape_normalized", strategy_escape_normalized),
    ("trimmed_boundary", strategy_trimmed_boundary),
    ("unicode_normalized", strategy_unicode_normalized),
    ("whitespace_collapsed", strategy_whitespace_collapsed),
    ("block_anchor", strategy_block_anchor),
    ("context_aware", strategy_context_aware),
];

pub const SIMILARITY_STRATEGIES: [&str; 2] = ["block_anchor", "context_aware"];

fn precise() -> Vec<Strategy> {
    STRATEGIES
        .iter()
        .copied()
        .filter(|(n, _)| !SIMILARITY_STRATEGIES.contains(n))
        .collect()
}

fn similarity_tier() -> Vec<Strategy> {
    STRATEGIES
        .iter()
        .copied()
        .filter(|(n, _)| SIMILARITY_STRATEGIES.contains(n))
        .collect()
}

fn whole_line() -> Vec<Strategy> {
    STRATEGIES
        .iter()
        .copied()
        .filter(|(n, _)| *n == "line_trimmed")
        .collect()
}

/// `boundary_note`: the note for an edit whose span came from a similarity strategy.
pub fn boundary_note<'a>(
    strategies: impl IntoIterator<Item = Option<&'a str>>,
    target: &str,
    location: &str,
) -> Option<String> {
    let mut used: Vec<&str> = Vec::new();
    for s in strategies.into_iter().flatten() {
        if SIMILARITY_STRATEGIES.contains(&s) && !used.contains(&s) {
            used.push(s);
        }
    }
    if used.is_empty() {
        return None;
    }
    Some(format!(
        "Non-exact match (strategy: {}){location}. The edit span was located approximately, not matched to {target} literal boundaries — review the diff below to confirm the change landed exactly where intended (a shifted boundary can duplicate or drop a line just outside the edited region).",
        used.join(", ")
    ))
}

/// `is_already_applied`.
pub fn is_already_applied(content: &str, old: &str, new: &str) -> bool {
    if new.is_empty() || py_strip(new).chars().count() < 8 || !content.contains(new) {
        return false;
    }
    old == new || !content.contains(old)
}

fn matched_regions(content: &str, matches: &[Span]) -> String {
    matches.iter().map(|&(s, e)| &content[s..e]).collect()
}

fn format_match_locations(content: &str, matches: &[Span], cap: usize) -> String {
    let mut rows = Vec::new();
    for &(start, _) in matches.iter().take(cap) {
        let line_no = content[..start].matches('\n').count() + 1;
        let ls = content[..start].rfind('\n').map_or(0, |i| i + 1);
        let le = content[ls..].find('\n').map_or(content.len(), |i| ls + i);
        let snippet = py_strip(&content[ls..le]);
        let snippet = if snippet.chars().count() > 80 {
            snippet.chars().take(77).collect::<String>() + "..."
        } else {
            snippet.to_owned()
        };
        rows.push(format!("  L{line_no}: {snippet}"));
    }
    if matches.len() > cap {
        rows.push(format!("  ... and {} more", matches.len() - cap));
    }
    rows.join("\n")
}

/// `(new_content, match_count, strategy, error)`.
pub type FuzzyResult = (String, usize, Option<String>, Option<String>);

/// `fuzzy_find_and_replace`. On failure returns `(content, 0, None, Some(error))`.
pub fn fuzzy_find_and_replace(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    correction_notes: Option<&mut Vec<String>>,
) -> FuzzyResult {
    let fail = |e: &str| (content.to_owned(), 0, None, Some(e.to_owned()));
    if old.is_empty() {
        return fail(
            "old_string is empty — nothing to match. Set old_string to the exact existing text the replacement should replace (read the file first if unsure). To create a new file or fully rewrite one, use write_file instead. Do not re-send this call unchanged.",
        );
    }
    if py_strip(old).is_empty() {
        return fail(
            "old_string is only whitespace — provide non-blank text to match. Set it to the exact existing text the replacement should replace (read the file first if unsure). Do not re-send this call unchanged.",
        );
    }
    let (old, new, correction) = match maybe_correct_escape_drift(old, new, content) {
        Ok(v) => v,
        Err(e) => return fail(&e),
    };
    if old == new {
        return fail(IDENTICAL_STRINGS_ERROR);
    }
    let mut notes = correction_notes;
    let mut result = run_chain(content, &old, &new, replace_all, &precise());
    let stripped = if result.is_some() {
        None
    } else {
        gutter_stripped_old(content, &old)
    };
    if result.is_none() {
        result = match &stripped {
            Some((s_old, strategies)) => gutter_recovery(
                content,
                s_old,
                strategies,
                &new,
                replace_all,
                notes.as_deref_mut(),
            ),
            None => run_chain(content, &old, &new, replace_all, &similarity_tier()),
        };
    }
    let Some(result) = result else {
        let suffix = if stripped.is_some() {
            GUTTER_MISS_SUFFIX
        } else {
            ""
        };
        return fail(&format!(
            "Could not find a match for old_string in the file{suffix}"
        ));
    };
    if result.3.is_none()
        && let (Some(note), Some(n)) = (correction, notes)
    {
        n.push(note.to_owned());
    }
    result
}

fn run_chain(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
    strategies: &[Strategy],
) -> Option<FuzzyResult> {
    for &(name, f) in strategies {
        let matches = f(content, old);
        if matches.is_empty() {
            continue;
        }
        let fail = |e: String| Some((content.to_owned(), 0, None, Some(e)));
        if matches.len() > 1 && !replace_all {
            return fail(format!(
                "Found {} matches for old_string. Provide more context to make it unique, or use replace_all=True. Matches:\n{}",
                matches.len(),
                format_match_locations(content, &matches, 5)
            ));
        }
        if replace_all && matches.len() > 1 && SIMILARITY_STRATEGIES.contains(&name) {
            return fail(format!(
                "Found {} approximate matches via the '{name}' strategy; replace_all only applies to exact matches. Provide the precise text (whitespace included) so an exact/line-trimmed match can be made.",
                matches.len()
            ));
        }
        if name != "exact"
            && let Some(e) = detect_escape_drift(content, &matches, old, new)
        {
            return fail(e);
        }
        let effective = maybe_unescape_new_string(new, content, &matches, old);
        let plan = (name == "unicode_normalized").then(|| unicode_edit_plan(old, &effective));
        let new_content = apply_replacements(
            content,
            &matches,
            &effective,
            (name != "exact").then_some(old),
            plan.as_ref(),
        );
        return Some((new_content, matches.len(), Some(name.to_owned()), None));
    }
    None
}

// ── read_file gutter recovery ────────────────────────────────────────────

static GUTTER_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^([0-9]+)\|").unwrap());

fn strip_line_number_gutter(text: &str, min_numbered: usize) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    let mut expected: Option<u64> = None;
    let mut numbered = 0;
    for line in text.split('\n') {
        let m = GUTTER_LINE
            .captures(line)
            .filter(|c| c.get(0).is_some_and(|m| m.start() == 0));
        let mut line = line;
        match m {
            None if !py_strip(line).is_empty() => return None,
            None => {}
            Some(c) => {
                let num: u64 = c[1].parse().ok()?;
                if expected.is_some_and(|e| e != num) {
                    return None;
                }
                expected = Some(num);
                numbered += 1;
                line = &line[c.get(0)?.end()..];
            }
        }
        if let Some(e) = expected.as_mut() {
            *e += 1;
        }
        out.push(line);
    }
    (numbered >= min_numbered).then(|| out.join("\n"))
}

fn gutter_stripped_old(content: &str, old: &str) -> Option<(String, Vec<Strategy>)> {
    let stripped = strip_line_number_gutter(old, 1)?;
    if py_strip(&stripped).is_empty() || GUTTER_LINE.is_match(content) {
        return None;
    }
    if strip_line_number_gutter(old, 2).is_none() {
        return Some((stripped, whole_line()));
    }
    Some((stripped, precise()))
}

fn gutter_recovery(
    content: &str,
    stripped_old: &str,
    strategies: &[Strategy],
    new: &str,
    replace_all: bool,
    notes: Option<&mut Vec<String>>,
) -> Option<FuzzyResult> {
    let stripped_new = match strip_line_number_gutter(new, 1) {
        Some(s) => s,
        None if GUTTER_LINE.is_match(new) => {
            return Some((
                content.to_owned(),
                0,
                None,
                Some(GUTTER_NEW_STRING_ERROR.to_owned()),
            ));
        }
        None => new.to_owned(),
    };
    if stripped_old == stripped_new {
        return Some((
            content.to_owned(),
            0,
            None,
            Some(IDENTICAL_STRINGS_ERROR.to_owned()),
        ));
    }
    let r = run_chain(
        content,
        stripped_old,
        &stripped_new,
        replace_all,
        strategies,
    );
    if let (Some(r), Some(n)) = (&r, notes)
        && r.3.is_none()
    {
        n.push(GUTTER_STRIPPED_NOTE.to_owned());
    }
    r
}

// ── Escape-drift auto-correction (`escape_drift_autocorrect.py`) ─────────

static BACKSLASH_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\+").unwrap());

fn halve_backslash_runs(s: &str) -> String {
    BACKSLASH_RUN
        .replace_all(s, |c: &regex::Captures| "\\".repeat(c[0].len() / 2))
        .into_owned()
}

fn correct_backslash_doubling(
    old: &str,
    new: &str,
    content: &str,
) -> Result<(String, String), String> {
    if !old.contains('\\')
        || content.contains(old)
        || BACKSLASH_RUN.find_iter(old).any(|m| m.len() % 2 != 0)
    {
        return Ok((old.into(), new.into()));
    }
    let halved = halve_backslash_runs(old);
    if !content.contains(&halved) {
        return Ok((old.into(), new.into()));
    }
    if new.contains('\\') {
        return Err("Escape-drift detected: halving old_string's backslashes matches the file, but correcting new_string could remove intentional backslashes. Re-read the file and resend old_string/new_string with their intended escaping.".into());
    }
    Ok((halved, new.into()))
}

fn quote_escapes_all_spurious(strings: &[&str]) -> bool {
    for q in ['\'', '"'] {
        let esc = format!("\\{q}");
        if !strings.iter().any(|s| s.contains(&esc)) {
            continue;
        }
        for s in strings {
            let b = s.as_bytes();
            for (i, ch) in s.char_indices() {
                if ch != q {
                    continue;
                }
                let run = b[..i].iter().rev().take_while(|&&c| c == b'\\').count();
                if run != 1 {
                    return false;
                }
            }
        }
    }
    true
}

fn strip_quote_escapes(s: &str) -> String {
    s.replace("\\'", "'").replace("\\\"", "\"")
}

fn correct_quote_escaping(old: &str, new: &str, content: &str) -> Result<(String, String), String> {
    let suspect = (old.contains("\\'") && new.contains("\\'"))
        || (old.contains("\\\"") && new.contains("\\\""));
    if !suspect || content.contains(old) || !quote_escapes_all_spurious(&[old, new]) {
        return Ok((old.into(), new.into()));
    }
    let stripped = strip_quote_escapes(old);
    if !content.contains(&stripped) {
        return Ok((old.into(), new.into()));
    }
    let unproven: Vec<String> = ['\'', '"']
        .iter()
        .map(|q| format!("\\{q}"))
        .filter(|e| new.contains(e.as_str()) && !old.contains(e.as_str()))
        .collect();
    if !unproven.is_empty() {
        return Err(format!(
            "Escape-drift detected: removing the spurious quote escapes in old_string matches the file, but new_string also contains {}, which old_string gives no evidence for. Re-read the file and resend old_string/new_string with their intended escaping.",
            unproven.join(" and ")
        ));
    }
    Ok((stripped, strip_quote_escapes(new)))
}

/// `maybe_correct_escape_drift` → (old, new, note).
pub fn maybe_correct_escape_drift(
    old: &str,
    new: &str,
    content: &str,
) -> Result<(String, String, Option<&'static str>), String> {
    let (co, cn) = correct_quote_escaping(old, new, content)?;
    if co != old {
        return Ok((
            co,
            cn,
            Some(
                "escape-drift auto-corrected: stripped a spurious backslash before a quote/apostrophe in old_string/new_string (a JSON-double-escaping wire artifact) before matching.",
            ),
        ));
    }
    let (co, cn) = correct_backslash_doubling(old, new, content)?;
    if co != old {
        return Ok((
            co,
            cn,
            Some(
                "escape-drift auto-corrected: halved doubled backslash runs in old_string before matching; new_string has no backslashes and was left unchanged.",
            ),
        ));
    }
    Ok((old.into(), new.into(), None))
}

// ── Escape-drift guards ──────────────────────────────────────────────────

fn detect_newline_literal_drift(
    content: &str,
    matches: &[Span],
    old: &str,
    new: &str,
) -> Option<String> {
    if !new.contains("\\n") {
        return None;
    }
    let old_literals = old.matches("\\n").count();
    for &(s, e) in matches {
        let region = &content[s..e];
        if region.contains('\n') && old_literals > region.matches("\\n").count() {
            return Some("Escape-drift detected: old_string contains more literal '\\\\n' sequences than the matched region of the file, which has real line breaks there instead. This is almost always a tool-call serialization artifact where a line break got escaped one extra time; new_string would write it as backslash + n. Re-read the file with read_file and pass old_string/new_string with actual line breaks, keeping only the '\\\\n' sequences that appear literally in the file.".into());
        }
    }
    None
}

fn detect_escape_drift(content: &str, matches: &[Span], old: &str, new: &str) -> Option<String> {
    let quote_suspects = new.contains("\\'") || new.contains("\\\"");
    if !quote_suspects && !old.contains('\\') {
        return None;
    }
    let regions = matched_regions(content, matches);
    if quote_suspects {
        for (suspect, repr, plain) in [("\\'", "\"\\\\'\"", "\"'\""), ("\\\"", "'\\\\\"'", "'\"'")]
        {
            if new.contains(suspect) && old.contains(suspect) && !regions.contains(suspect) {
                return Some(format!(
                    "Escape-drift detected: old_string and new_string contain the literal sequence {repr} but the matched region of the file does not. This is almost always a tool-call serialization artifact where an apostrophe or quote got prefixed with a spurious backslash. Re-read the file with read_file and pass old_string/new_string without backslash-escaping {plain} characters."
                ));
            }
        }
    }
    if let Some(e) = detect_newline_literal_drift(content, matches, old, new) {
        return Some(e);
    }
    detect_backslash_doubling(&regions, old, new)
}

fn backslash_runs(s: &str) -> Vec<usize> {
    BACKSLASH_RUN.find_iter(s).map(|m| m.len()).collect()
}

fn detect_backslash_doubling(regions: &str, old: &str, new: &str) -> Option<String> {
    let o = backslash_runs(old);
    let f = backslash_runs(regions);
    if o.is_empty()
        || f.is_empty()
        || o.len() != f.len()
        || o == f
        || o.iter().zip(&f).any(|(a, b)| *a != b * 2)
        || !(f.iter().any(|&x| x >= 2) || f.len() >= 2)
        || backslash_runs(new) == f
    {
        return None;
    }
    Some("Escape-drift detected: every backslash run in old_string is exactly twice as long as in the matched region of the file (e.g. the file has `\\\\` where old_string has `\\\\\\\\`). The tool-call arguments were JSON-escaped one extra time; applying new_string verbatim would double every backslash in the file. Re-read the file with read_file and resend old_string/new_string with the backslash counts exactly as they appear in the file.".into())
}

fn maybe_unescape_new_string(new: &str, content: &str, matches: &[Span], old: &str) -> String {
    if !new.contains("\\t") && !new.contains("\\r") {
        return new.to_owned();
    }
    let regions = matched_regions(content, matches);
    let mut out = new.to_owned();
    if out.contains("\\t") && regions.contains('\t') && (old.contains("\\t") || old.contains('\t'))
    {
        out = out.replace("\\t", "\t");
    }
    let lone_cr = |s: &str| {
        s.as_bytes()
            .iter()
            .enumerate()
            .any(|(i, &c)| c == b'\r' && s.as_bytes().get(i + 1) != Some(&b'\n'))
    };
    if out.contains("\\r") && regions.contains('\r') && (old.contains("\\r") || lone_cr(old)) {
        out = out.replace("\\r", "\r");
    }
    out
}

// ── Replacement shaping ──────────────────────────────────────────────────

fn leading_ws(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

fn first_meaningful_line(text: &str) -> Option<&str> {
    text.split('\n').find(|l| !py_strip(l).is_empty())
}

fn match_starts_mid_line(content: &str, start: usize, end: usize) -> bool {
    let mut fls = start;
    for line in content[start..end].split('\n') {
        if !py_strip(line).is_empty() {
            let ls = content[..fls].rfind('\n').map_or(0, |i| i + 1);
            return !content[ls..fls].trim_matches([' ', '\t', '\r']).is_empty();
        }
        fls += line.len() + 1;
    }
    false
}

fn reindent_replacement(region: &str, old: &str, new: &str, mid_line: bool) -> String {
    if new.is_empty() || mid_line {
        return new.to_owned();
    }
    let (Some(of), Some(ff)) = (first_meaningful_line(old), first_meaningful_line(region)) else {
        return new.to_owned();
    };
    let (oi, fi) = (leading_ws(of), leading_ws(ff));
    if oi == fi {
        return new.to_owned();
    }
    new.split('\n')
        .map(|line| {
            if py_strip(line).is_empty() {
                line.to_owned()
            } else if leading_ws(line).starts_with(oi) {
                format!("{fi}{}", &line[oi.len()..])
            } else {
                format!("{fi}{}", line.trim_start_matches([' ', '\t']))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

type UnicodePlan = (String, Vec<(Tag, usize, usize, usize, usize)>);

fn unicode_edit_plan(old: &str, new: &str) -> UnicodePlan {
    let norm_old = unicode_normalize(old);
    let (a, b) = (chars(&norm_old), chars(new));
    let ops = SequenceMatcher::new(&a, &b).opcodes();
    (norm_old, ops)
}

fn preserve_unicode_in_replacement(region: &str, new: &str, plan: &UnicodePlan) -> String {
    let (norm_old, ops) = plan;
    if *norm_old != unicode_normalize(region) {
        return new.to_owned();
    }
    // Char-indexed orig→norm map of the region.
    let rc: Vec<char> = region.chars().collect();
    let mut map = Vec::with_capacity(rc.len() + 1);
    let mut np = 0;
    for &c in &rc {
        map.push(np);
        np += unicode_repl(c).map_or(1, |r| r.chars().count());
    }
    map.push(np);
    let nc: Vec<char> = new.chars().collect();
    let mut out = String::new();
    for &(tag, i1, i2, j1, j2) in ops {
        match tag {
            Tag::Equal => {
                let os = map.partition_point(|&x| x <= i1) - 1;
                let mut oe = os;
                while oe < rc.len() && map[oe] < i2 {
                    oe += 1;
                }
                out.extend(&rc[os..oe]);
            }
            Tag::Delete => {}
            _ => out.extend(&nc[j1..j2]),
        }
    }
    out
}

fn apply_replacements(
    content: &str,
    matches: &[Span],
    new: &str,
    old: Option<&str>,
    plan: Option<&UnicodePlan>,
) -> String {
    let mut sorted = matches.to_vec();
    sorted.sort_by_key(|m| std::cmp::Reverse(m.0));
    let mut result = content.to_owned();
    for (s, e) in sorted {
        let mut adjusted = new.to_owned();
        if let Some(old) = old {
            let region = &content[s..e];
            if let Some(p) = plan {
                adjusted = preserve_unicode_in_replacement(region, &adjusted, p);
            }
            adjusted =
                reindent_replacement(region, old, &adjusted, match_starts_mid_line(content, s, e));
        }
        result.replace_range(s..e, &adjusted);
    }
    result
}

// ── "Did you mean?" diagnostics ──────────────────────────────────────────

fn visualize_ws(line: &str) -> String {
    let ws = leading_ws(line);
    format!(
        "{}{}",
        ws.replace('\t', "→").replace(' ', "·"),
        &line[ws.len()..]
    )
}

/// Python `str.splitlines()`.
pub(crate) fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let b = s.as_bytes();
    let mut iter = s.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        let brk = matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if brk {
            out.push(&s[start..i]);
            let mut next = i + c.len_utf8();
            if c == '\r' && b.get(next) == Some(&b'\n') {
                iter.next();
                next += 1;
            }
            start = next;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `find_closest_lines`.
pub fn find_closest_lines(
    old: &str,
    content: &str,
    context_lines: usize,
    max_results: usize,
) -> String {
    if old.is_empty() || content.is_empty() {
        return String::new();
    }
    let ol = splitlines(old);
    let cl = splitlines(content);
    if ol.is_empty() || cl.is_empty() {
        return String::new();
    }
    let anchor = match py_strip(ol[0]) {
        "" => ol
            .iter()
            .map(|l| py_strip(l))
            .find(|l| !l.is_empty())
            .unwrap_or(""),
        a => a,
    };
    if anchor.is_empty() {
        return String::new();
    }
    let ac = chars(anchor);
    let mut scored: Vec<(f64, usize)> = cl
        .iter()
        .enumerate()
        .filter(|(_, l)| !py_strip(l).is_empty())
        .map(|(i, l)| (SequenceMatcher::new(&ac, &chars(py_strip(l))).ratio(), i))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let top: Vec<(f64, usize)> = scored
        .into_iter()
        .filter(|s| s.0 > 0.3)
        .take(max_results)
        .collect();
    if top.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for &(_, idx) in &top {
        let start = idx.saturating_sub(context_lines);
        let end = cl.len().min(idx + ol.len() + context_lines);
        if !seen.insert((start, end)) {
            continue;
        }
        parts.push(
            (start..end)
                .map(|k| format!("{:4}| {}", k + 1, cl[k]))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    let mut result = parts.join("\n---\n");
    let best = cl[top[0].1];
    if py_strip(best) == anchor && best != ol[0] {
        result.push_str(&format!(
            "\n\nWhitespace difference detected (→ = tab, · = space):\n  file has: {}\n  you sent: {}\nUse the exact whitespace shown in 'file has'.",
            visualize_ws(best),
            visualize_ws(ol[0])
        ));
    }
    result
}

/// `format_no_match_hint`.
pub fn format_no_match_hint(error: &str, match_count: usize, old: &str, content: &str) -> String {
    if match_count != 0 || error.is_empty() || !error.starts_with("Could not find") {
        return String::new();
    }
    let hint = find_closest_lines(old, content, 2, 3);
    if hint.is_empty() {
        String::new()
    } else {
        format!("\n\nDid you mean one of these sections?\n{hint}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fr(c: &str, o: &str, n: &str, all: bool) -> FuzzyResult {
        fuzzy_find_and_replace(c, o, n, all, None)
    }

    #[test]
    fn exact_and_ambiguous() {
        let (out, n, s, e) = fr("a = 1\nb = 2\n", "b = 2", "b = 3", false);
        assert_eq!(
            (out.as_str(), n, s.as_deref(), e),
            ("a = 1\nb = 3\n", 1, Some("exact"), None)
        );
        let (_, n, _, e) = fr("x\nx\n", "x", "y", false);
        assert_eq!(n, 0);
        assert!(e.unwrap().starts_with("Found 2 matches for old_string."));
        let (out, n, _, _) = fr("x\nx\n", "x", "y", true);
        assert_eq!((out.as_str(), n), ("y\ny\n", 2));
    }

    #[test]
    fn line_trimmed_reindents() {
        let content = "def f():\n    if x:\n        return 1\n";
        let (out, _, s, e) = fr(content, "if x:\n    return 1", "if x:\n    return 2", false);
        assert_eq!(e, None);
        assert_eq!(s.as_deref(), Some("line_trimmed"));
        assert_eq!(out, "def f():\n    if x:\n        return 2\n");
    }

    #[test]
    fn unicode_normalized_keeps_typography() {
        let content = "say “hello” — now\n";
        let (out, _, s, e) = fr(
            content,
            "say \"hello\" -- now",
            "say \"hello\" -- later",
            false,
        );
        assert_eq!((s.as_deref(), e), (Some("unicode_normalized"), None));
        assert_eq!(out, "say “hello” — later\n");
    }

    #[test]
    fn identical_and_empty_errors() {
        assert_eq!(
            fr("a", "a", "a", false).3.as_deref(),
            Some(IDENTICAL_STRINGS_ERROR)
        );
        assert!(
            fr("a", "", "b", false)
                .3
                .unwrap()
                .starts_with("old_string is empty")
        );
        assert!(
            fr("a", "  ", "b", false)
                .3
                .unwrap()
                .starts_with("old_string is only whitespace")
        );
    }

    #[test]
    fn gutter_paste_is_stripped() {
        let mut notes = vec![];
        let (out, _, _, e) = fuzzy_find_and_replace(
            "alpha\nbeta\n",
            "1|alpha\n2|beta",
            "alpha\ngamma",
            false,
            Some(&mut notes),
        );
        assert_eq!(e, None);
        assert_eq!(out, "alpha\ngamma\n");
        assert_eq!(notes, vec![GUTTER_STRIPPED_NOTE.to_owned()]);
    }

    #[test]
    fn whitespace_collapsed_spans_hard_wraps() {
        let content = "The quick brown\nfox jumps.\n";
        let (out, _, s, e) = fr(content, "quick brown fox", "slow red fox", false);
        assert_eq!(e, None);
        assert_eq!(s.as_deref(), Some("whitespace_collapsed"));
        assert_eq!(out, "The slow red fox jumps.\n");
    }

    #[test]
    fn boundary_note_text() {
        assert_eq!(boundary_note([Some("exact")], "old_string's", ""), None);
        let n = boundary_note(
            [Some("context_aware"), Some("context_aware")],
            "the hunk's",
            " in a.py",
        )
        .unwrap();
        assert!(n.starts_with("Non-exact match (strategy: context_aware) in a.py. The edit span"));
    }

    #[test]
    fn no_match_hint_shows_whitespace() {
        let h = format_no_match_hint("Could not find a match", 0, "\tfoo()", "    foo()\nbar\n");
        assert!(h.contains("Did you mean one of these sections?"));
        assert!(h.contains("file has: ····foo()"));
    }
}
