//! Markdown → Telegram MarkdownV2 (`telegram_markdown.py::to_markdown_v2`, the legacy non-rich
//! send path) and the plain-text fallback strip (`telegram_split.py::_strip_mdv2`).
//!
//! Positions are byte offsets; every delimiter the port inspects is ASCII, so byte arithmetic
//! matches Python's code-point arithmetic wherever it steps over a delimiter.

use super::latex::{map_outside_code, normalize_latex_macros};
use crate::format::{char_at, char_before, convert_table_to_bullets, py_isspace, py_strip};
use fancy_regex::Regex as FRegex;
use regex::Regex;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Stands in for the `**` of a line-start `**>` expandable-quote opener.
const EXPANDABLE_QUOTE: &str = "\x00EQ\x00";
const CLOSER_LOOKBACK: usize = 8;

fn is_mdv2_special(c: char) -> bool {
    matches!(
        c,
        '_' | '*'
            | '['
            | ']'
            | '('
            | ')'
            | '~'
            | '`'
            | '>'
            | '#'
            | '+'
            | '-'
            | '='
            | '|'
            | '{'
            | '}'
            | '.'
            | '!'
            | '\\'
    )
}

/// Backslash-escape every MarkdownV2 special character.
pub fn escape_mdv2(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    for c in text.chars() {
        if is_mdv2_special(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn line_begins_quote(text: &str, start: usize) -> bool {
    let rest = &text[start.min(text.len())..];
    rest.starts_with(EXPANDABLE_QUOTE) && rest[EXPANDABLE_QUOTE.len()..].starts_with('>')
        || rest.starts_with('>')
}

fn bordering_quote_newline(text: &str, pos: usize, line_start: usize) -> bool {
    line_begins_quote(text, line_start) || line_begins_quote(text, pos + 1)
}

struct SpanEdges {
    newlines: Vec<usize>,
    blank_starts: Vec<usize>,
    quote_edges: Vec<usize>,
}

impl SpanEdges {
    fn new(text: &str) -> Self {
        let newlines: Vec<usize> = text.match_indices('\n').map(|(i, _)| i).collect();
        let blank_starts = newlines
            .iter()
            .copied()
            .filter(|&p| text[p + 1..].starts_with('\n'))
            .collect();
        let mut quote_edges = Vec::new();
        let mut line_start = 0;
        for &pos in &newlines {
            if bordering_quote_newline(text, pos, line_start) {
                quote_edges.push(pos);
            }
            line_start = pos + 1;
        }
        SpanEdges {
            newlines,
            blank_starts,
            quote_edges,
        }
    }
    fn has_newline(&self, start: usize, end: usize) -> bool {
        let i = self.newlines.partition_point(|&p| p < start);
        i < self.newlines.len() && self.newlines[i] < end
    }
    fn has_blank_line(&self, start: usize, end: usize) -> bool {
        let i = self.blank_starts.partition_point(|&p| p < start);
        i < self.blank_starts.len() && self.blank_starts[i] + 2 <= end
    }
    fn crosses_quote_edge(&self, start: usize, end: usize) -> bool {
        let i = self.quote_edges.partition_point(|&p| p < start);
        i < self.quote_edges.len() && self.quote_edges[i] < end
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Bold,
    Italic,
}

impl Kind {
    fn mark(self) -> &'static str {
        match self {
            Kind::Bold => "*",
            Kind::Italic => "_",
        }
    }
    fn slot(self) -> usize {
        self as usize
    }
}

/// One `*` delimiter run (upstream's `["d", start, end, can_open, can_close, remaining, opens, closes]`).
#[derive(Clone, Debug, Default)]
struct Delim {
    start: usize,
    end: usize,
    can_open: bool,
    can_close: bool,
    remaining: usize,
    opens: Vec<Kind>,
    closes: Vec<Kind>,
}

impl Delim {
    fn len(&self) -> usize {
        self.end - self.start
    }
}

/// The delimiter token for the `*` run `text[start..end]`, or `None` for one escaped star.
fn star_token(text: &str, mut start: usize, end: usize) -> Option<Delim> {
    let slashes = text[..start]
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count();
    if slashes % 2 == 1 {
        start += 1;
        if start == end {
            return None;
        }
    }
    let before = char_before(text, start);
    let after = char_at(text, end);
    Some(Delim {
        start,
        end,
        can_open: after.is_some_and(|c| !py_isspace(c)),
        can_close: before.is_some_and(|c| !py_isspace(c)),
        remaining: end - start,
        ..Default::default()
    })
}

enum Undo {
    Remaining(usize, usize),
    Near2(usize, isize),
    Tail(Vec<usize>, Vec<isize>),
    Bottoms(HashMap<(usize, bool), usize>),
}

/// `*` pairing rules as incremental state (`_StarPairing`).
struct StarPairing {
    delims: Vec<Delim>,
    edges: SpanEdges,
    stack: Vec<usize>,
    near2: Vec<isize>,
    bottoms: HashMap<(usize, bool), usize>,
}

fn rule_of_three_refuses(opener: &Delim, closer: &Delim) -> bool {
    let (o, c) = (opener.len(), closer.len());
    (opener.can_close || closer.can_open) && (o + c) % 3 == 0 && (o % 3 != 0 || c % 3 != 0)
}

fn span_allows(edges: &SpanEdges, opener: &Delim, closer: &Delim) -> bool {
    if opener.remaining >= 2 && closer.remaining >= 2 {
        return !(edges.has_blank_line(opener.end, closer.start)
            || edges.crosses_quote_edge(opener.end, closer.start));
    }
    !edges.has_newline(opener.end, closer.start)
}

impl StarPairing {
    fn new(text: &str) -> Self {
        StarPairing {
            delims: Vec::new(),
            edges: SpanEdges::new(text),
            stack: Vec::new(),
            near2: Vec::new(),
            bottoms: HashMap::new(),
        }
    }

    /// Pair `delims[idx]` with open runs, then keep its unpaired remainder open.
    fn feed(&mut self, idx: usize) -> Vec<(Kind, usize)> {
        let mut tok = std::mem::take(&mut self.delims[idx]);
        let pairs = self.close(&mut tok, true, 0, None);
        let open = tok.remaining > 0 && tok.can_open;
        let two = tok.remaining >= 2;
        self.delims[idx] = tok;
        if open {
            self.stack.push(idx);
            let n = if two {
                self.stack.len() as isize - 1
            } else {
                self.near2.last().copied().unwrap_or(-1)
            };
            self.near2.push(n);
        }
        pairs
    }

    /// The pairs `tok` would close among the top openers, recording changes in `journal`.
    fn probe(&mut self, tok: &mut Delim, journal: &mut Vec<Undo>) -> Vec<(Kind, usize)> {
        journal.push(Undo::Bottoms(self.bottoms.clone()));
        let lowest = self.stack.len().saturating_sub(CLOSER_LOOKBACK);
        self.close(tok, false, lowest, Some(journal))
    }

    fn rollback(&mut self, journal: &mut Vec<Undo>) {
        while let Some(undo) = journal.pop() {
            match undo {
                Undo::Remaining(i, v) => self.delims[i].remaining = v,
                Undo::Near2(j, v) => self.near2[j] = v,
                Undo::Tail(s, n) => {
                    self.stack.extend(s);
                    self.near2.extend(n);
                }
                Undo::Bottoms(b) => self.bottoms = b,
            }
        }
    }

    fn cut(&mut self, keep: usize, journal: &mut Option<&mut Vec<Undo>>) {
        if keep < self.stack.len() {
            if let Some(j) = journal.as_deref_mut() {
                j.push(Undo::Tail(
                    self.stack[keep..].to_vec(),
                    self.near2[keep..].to_vec(),
                ));
            }
            self.stack.truncate(keep);
            self.near2.truncate(keep);
        }
    }

    fn close(
        &mut self,
        tok: &mut Delim,
        record: bool,
        lowest: usize,
        mut journal: Option<&mut Vec<Undo>>,
    ) -> Vec<(Kind, usize)> {
        let mut pairs = Vec::new();
        while tok.can_close && tok.remaining > 0 && self.stack.len() > lowest {
            let Some(depth) = self.pick_opener(tok, lowest) else {
                break;
            };
            self.cut(depth + 1, &mut journal);
            let at = *self.stack.last().unwrap();
            let use_ = if self.delims[at].remaining >= 2 && tok.remaining >= 2 {
                2
            } else {
                1
            };
            let kind = if use_ == 2 { Kind::Bold } else { Kind::Italic };
            pairs.push((kind, at));
            match journal.as_deref_mut() {
                None if record => {
                    self.delims[at].opens.push(kind);
                    tok.closes.push(kind);
                }
                None => {}
                Some(j) => j.push(Undo::Remaining(at, self.delims[at].remaining)),
            }
            self.delims[at].remaining -= use_;
            tok.remaining -= use_;
            if self.delims[at].remaining == 0 {
                let keep = self.stack.len() - 1;
                self.cut(keep, &mut journal);
            } else if self.delims[at].remaining < 2 {
                let last = self.near2.len() - 1;
                if let Some(j) = journal.as_deref_mut() {
                    j.push(Undo::Near2(last, self.near2[last]));
                }
                self.near2[last] = if self.near2.len() > 1 {
                    self.near2[last - 1]
                } else {
                    -1
                };
            }
        }
        pairs
    }

    fn pick_opener(&mut self, closer: &Delim, lowest: usize) -> Option<usize> {
        let key = (closer.len() % 3, closer.can_open);
        let floor = self.bottoms.get(&key).map_or(-1, |&v| v as isize);
        let mut nearest = None;
        let mut complete = lowest == 0;
        for depth in (lowest..self.stack.len()).rev() {
            if self.stack[depth] as isize <= floor {
                complete = true;
                break;
            }
            if !rule_of_three_refuses(&self.delims[self.stack[depth]], closer) {
                nearest = Some(depth);
                break;
            }
        }
        let Some(nearest) = nearest else {
            if complete {
                self.bottoms.insert(key, *self.stack.last().unwrap());
            }
            return None;
        };
        let mut candidates = vec![nearest];
        let n2 = self.near2[nearest];
        if closer.len() == 2
            && closer.remaining == 2
            && self.delims[self.stack[nearest]].remaining < 2
            && n2 >= 0
        {
            if (n2 as usize) < lowest {
                return None;
            }
            if !rule_of_three_refuses(&self.delims[self.stack[n2 as usize]], closer) {
                candidates.insert(0, n2 as usize);
            }
        }
        candidates
            .into_iter()
            .find(|&d| span_allows(&self.edges, &self.delims[self.stack[d]], closer))
    }
}

enum Tok {
    Text(String),
    Delim(usize),
}

static STAR_RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*+").unwrap());

fn pair_emphasis(text: &str) -> (Vec<Tok>, StarPairing) {
    let mut pairing = StarPairing::new(text);
    let mut tokens = Vec::new();
    let mut pos = 0;
    for m in STAR_RUN_RE.find_iter(text) {
        let Some(tok) = star_token(text, m.start(), m.end()) else {
            continue;
        };
        if tok.start > pos {
            tokens.push(Tok::Text(text[pos..tok.start].to_string()));
        }
        tokens.push(Tok::Delim(pairing.delims.len()));
        pairing.delims.push(tok);
        pos = m.end();
    }
    if pos < text.len() {
        tokens.push(Tok::Text(text[pos..].to_string()));
    }
    for i in 0..pairing.delims.len() {
        pairing.feed(i);
    }
    (tokens, pairing)
}

fn remove_first(v: &mut Vec<Kind>, k: Kind) {
    if let Some(i) = v.iter().position(|&x| x == k) {
        v.remove(i);
    }
}

fn emphasis_marks(tok: &Delim, depth: &[usize; 2]) -> (Vec<Kind>, Vec<Kind>) {
    let mut closes = tok.closes.clone();
    let mut opens: Vec<Kind> = tok.opens.iter().rev().copied().collect();
    for kind in [Kind::Bold, Kind::Italic] {
        if closes.last() == Some(&kind)
            && opens.first() == Some(&kind)
            && closes.iter().filter(|&&k| k == kind).count() == depth[kind.slot()]
        {
            remove_first(&mut closes, kind);
            remove_first(&mut opens, kind);
        }
    }
    (closes, opens)
}

fn resolve_emphasis(text: &str, stash: &mut Stash) -> String {
    let (tokens, pairing) = pair_emphasis(text);
    let mut depth = [0usize; 2];
    let mut parts = String::with_capacity(text.len());
    let mut group: Option<String> = None;
    let emit = |parts: &mut String, group: &mut Option<String>, v: &str| match group {
        None => parts.push_str(v),
        Some(g) => g.push_str(&escape_mdv2(v)),
    };
    for tok in &tokens {
        let d = match tok {
            Tok::Text(t) => {
                emit(&mut parts, &mut group, t);
                continue;
            }
            Tok::Delim(i) => &pairing.delims[*i],
        };
        let (closes, opens) = emphasis_marks(d, &depth);
        for kind in closes {
            depth[kind.slot()] -= 1;
            if depth[kind.slot()] == 0 {
                if let Some(g) = group.as_mut() {
                    g.push_str(kind.mark());
                }
            }
        }
        if depth == [0, 0] {
            if let Some(g) = group.take() {
                parts.push_str(&stash.put(g));
            }
        }
        emit(&mut parts, &mut group, &"*".repeat(d.remaining));
        for kind in opens {
            let g = group.get_or_insert_with(String::new);
            if depth[kind.slot()] == 0 {
                g.push_str(kind.mark());
            }
            depth[kind.slot()] += 1;
        }
    }
    parts
}

/// Placeholder store (`_ph`): values survive escaping behind `\x00PH<n>\x00` keys.
struct Stash {
    values: Vec<String>,
}

impl Stash {
    fn put(&mut self, value: String) -> String {
        let key = format!("\x00PH{}\x00", self.values.len());
        self.values.push(value);
        key
    }
}

static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new("\x00PH(\\d+)\x00").unwrap());

fn expand_placeholders(text: &str, expanded: &[String]) -> String {
    if !text.contains('\x00') {
        return text.to_string();
    }
    PLACEHOLDER_RE
        .replace_all(text, |c: &regex::Captures<'_>| {
            c[1].parse::<usize>()
                .ok()
                .and_then(|i| expanded.get(i))
                .cloned()
                .unwrap_or_else(|| c[0].to_string())
        })
        .into_owned()
}

static RENDERABLE_LINK_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[a-z][a-z0-9+.-]*:[^\s@]\S*|[a-z0-9-]+(?:\.[a-z0-9-]+)+(?:[/?#:]\S*)?)$")
        .unwrap()
});
static MD_LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[([^\]]+)\]\(([^()]*(?:\([^()]*\)[^()]*)*)\)").unwrap());

/// A link target Telegram can open: a scheme URL or a bare domain.
pub fn link_target_renders(target: &str) -> bool {
    RENDERABLE_LINK_TARGET_RE.is_match(py_strip(target))
}

/// A newline in `text[start..end]` borders a quote line.
fn crosses_quote_edge(text: &str, start: usize, end: usize) -> bool {
    let Some(first) = text[start..end].find('\n') else {
        return false;
    };
    let mut pos = start + first;
    let mut line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    loop {
        if bordering_quote_newline(text, pos, line_start) {
            return true;
        }
        line_start = pos + 1;
        match text[line_start..end.max(line_start)].find('\n') {
            Some(i) => pos = line_start + i,
            None => return false,
        }
    }
}

static FENCED_RE: LazyLock<FRegex> = LazyLock::new(|| {
    FRegex::new(r"(?m)^((?:(?!```)[^\n])*)(```[^`\n]*\n)([\s\S]*?)(^[ \t]*```)[ \t]*\r?$").unwrap()
});
static HEADER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#{1,6}\s+(.+)$").unwrap());
static HEADER_BOLD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*(.+?)\*\*").unwrap());
static EQ_OPENER_RE: LazyLock<FRegex> =
    LazyLock::new(|| FRegex::new(r"(?m)^\*\*(?=>{1,3} )").unwrap());
static STRIKE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~~(.+?)~~").unwrap());
static SPOILER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\|\|(.+?)\|\|").unwrap());
static QUOTE_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("(?m)^(?:\x00EQ\x00)?>{1,3} .+$(?:\n>{1,3} .+$)*").unwrap());
static CODE_SEG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"```[\s\S]*?```|`[^`\r\n]+`").unwrap());

/// Convert standard markdown to Telegram MarkdownV2 (`to_markdown_v2`).
pub fn to_markdown_v2(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let mut stash = Stash { values: Vec::new() };
    // 0) LaTeX macros in prose become Unicode; tables become row groups.
    let content = if content.contains('\\') {
        map_outside_code(content, normalize_latex_macros)
    } else {
        content.to_string()
    };
    let text = convert_table_to_bullets(&content);
    // 1) Fenced code blocks: `\` and `` ` `` escaped inside.
    let text = FENCED_RE
        .replace_all(text.as_str(), |c: &fancy_regex::Captures<'_, str>| {
            let body = c[3].replace('\\', "\\\\").replace('`', "\\`");
            format!(
                "{}{}",
                &c[1],
                stash.put(format!("{}{}{}", &c[2], body, &c[4]))
            )
        })
        .into_owned();
    // 2) Inline code.
    let text = stash_inline_code(&text, &mut stash);
    // 3) Links, then bare URLs.
    let text = MD_LINK_RE
        .replace_all(&text, |m: &regex::Captures<'_>| {
            let whole = m.get(0).unwrap();
            if crosses_quote_edge(&text, whole.start(), whole.end()) {
                return whole.as_str().to_string();
            }
            if !link_target_renders(&m[2]) {
                return stash.put(escape_mdv2(&m[1]));
            }
            let url = m[2].replace('\\', "\\\\").replace(')', "\\)");
            stash.put(format!("[{}]({url})", escape_mdv2(&m[1])))
        })
        .into_owned();
    let text = stash_bare_urls(&text, &mut stash);
    // 4) Headers → bold.
    let text = HEADER_RE
        .replace_all(&text, |m: &regex::Captures<'_>| {
            let inner = HEADER_BOLD_RE
                .replace_all(py_strip(&m[1]), "$1")
                .into_owned();
            stash.put(format!("*{}*", escape_mdv2(&inner)))
        })
        .into_owned();
    // 4b) Expandable-quote opener `**>` is quote syntax.
    let text = EQ_OPENER_RE
        .replace_all(&text, EXPANDABLE_QUOTE)
        .into_owned();
    // 5) Bold/italic together; 6) strike; 7) spoiler.
    let text = resolve_emphasis(&text, &mut stash);
    let text = STRIKE_RE
        .replace_all(&text, |m: &regex::Captures<'_>| {
            stash.put(format!("~{}~", escape_mdv2(&m[1])))
        })
        .into_owned();
    let text = SPOILER_RE
        .replace_all(&text, |m: &regex::Captures<'_>| {
            stash.put(format!("||{}||", escape_mdv2(&m[1])))
        })
        .into_owned();
    // 9) Blockquotes.
    let text = QUOTE_BLOCK_RE
        .replace_all(&text, |m: &regex::Captures<'_>| {
            let mut lines: Vec<(String, String)> = m[0]
                .split('\n')
                .map(|l| match l.split_once(' ') {
                    Some((p, c)) => (p.to_string(), c.to_string()),
                    None => (l.to_string(), String::new()),
                })
                .collect();
            let expandable = lines[0].0.starts_with(EXPANDABLE_QUOTE);
            lines[0].0 = lines[0].0.replace(EXPANDABLE_QUOTE, "**");
            let last = if expandable && lines.last().unwrap().1.ends_with("||") {
                lines.len() - 1
            } else {
                usize::MAX
            };
            lines
                .iter()
                .enumerate()
                .map(|(i, (p, c))| {
                    if i == last {
                        stash.put(format!("{p} {}||", escape_mdv2(&c[..c.len() - 2])))
                    } else {
                        stash.put(format!("{p} {}", escape_mdv2(c)))
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .into_owned();
    let text = text.replace(EXPANDABLE_QUOTE, "**");
    // 10) Escape the rest.
    let text = escape_mdv2(&text);
    // 11) Restore placeholders (a value only nests keys stashed before it).
    let mut expanded: Vec<String> = Vec::with_capacity(stash.values.len());
    for v in &stash.values {
        let e = expand_placeholders(v, &expanded);
        expanded.push(e);
    }
    let text = expand_placeholders(&text, &expanded);
    // 12) Safety net: bare ( ) { } outside code.
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for m in CODE_SEG_RE.find_iter(&text) {
        escape_bare_brackets(&text[pos..m.start()], &mut out);
        out.push_str(m.as_str());
        pos = m.end();
    }
    escape_bare_brackets(&text[pos..], &mut out);
    out
}

fn escape_bare_brackets(seg: &str, out: &mut String) {
    for (s, ch) in seg.char_indices() {
        if !matches!(ch, '(' | ')' | '{' | '}') {
            out.push(ch);
            continue;
        }
        let prev = char_before(seg, s);
        if prev == Some('\\') || (ch == '(' && prev == Some(']')) {
            out.push(ch);
            continue;
        }
        if ch == ')' && seg[..s].contains("](") {
            let mut depth = 0i32;
            let mut keep = false;
            let before = &seg[..s];
            for (j, c) in before.char_indices().rev().take(1999) {
                if c == '(' {
                    depth -= 1;
                    if depth < 0 {
                        keep = char_before(before, j) == Some(']');
                        break;
                    }
                } else if c == ')' {
                    depth += 1;
                }
            }
            if keep {
                out.push(ch);
                continue;
            }
        }
        out.push('\\');
        out.push(ch);
    }
}

static BACKTICKS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`+").unwrap());

/// Stash inline code spans (CommonMark same-width pairing on one line).
fn stash_inline_code(text: &str, stash: &mut Stash) -> String {
    let runs: Vec<(usize, usize)> = BACKTICKS_RE
        .find_iter(text)
        .map(|m| (m.start(), m.end()))
        .collect();
    if runs.is_empty() {
        return text.to_string();
    }
    let mut breaks: Vec<usize> = text.match_indices(['\r', '\n']).map(|(i, _)| i).collect();
    breaks.push(text.len());
    let mut next_same = vec![None; runs.len()];
    let mut last: HashMap<usize, usize> = HashMap::new();
    for k in (0..runs.len()).rev() {
        let width = runs[k].1 - runs[k].0;
        next_same[k] = last.get(&width).copied();
        last.insert(width, k);
    }
    let mut literal = std::collections::HashSet::new();
    let mut out = String::with_capacity(text.len());
    let (mut pos, mut i) = (0, 0);
    while i < runs.len() {
        let (o_start, o_end) = runs[i];
        let width = o_end - o_start;
        let mut close = next_same[i];
        if let Some(c) = close {
            if runs[c].0 > breaks[breaks.partition_point(|&b| b < o_end)] {
                close = None;
            }
        }
        let Some(c) = close.filter(|_| !literal.contains(&i)) else {
            i += 1;
            continue;
        };
        let content = &text[o_end..runs[c].0];
        if width > 2 || (width == 2 && content.contains('`')) {
            literal.insert(c);
            i += 1;
            continue;
        }
        out.push_str(&text[pos..o_start]);
        out.push_str(&stash.put(format!(
            "`{}`",
            content.replace('\\', "\\\\").replace('`', "\\`")
        )));
        pos = runs[c].1;
        i = c + 1;
    }
    out.push_str(&text[pos..]);
    out
}

// ---- bare URLs (`_stash_bare_urls`, `_UrlEmphasisScan`) ---------------------------------------

static BARE_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("(?i)\\b[a-z][a-z0-9+.-]*://[^\\s<>\x00]+").unwrap());
static URL_MARK_RUN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[*~|]+").unwrap());
static PROSE_MARK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n\n+|\n|\*+|~~|\|\|").unwrap());
const URL_TAIL_CHARS: &str = ".,;:!?'\"";
const URL_PROSE_AFTER: &str = ".,;:!?'\")]}";

/// Length of `url` without trailing prose punctuation; a `)` stays only while it closes a `(`.
fn url_end(url: &str) -> usize {
    let mut end = url.len();
    let mut unclosed = url.matches(')').count() as isize - url.matches('(').count() as isize;
    while let Some(ch) = url[..end].chars().next_back() {
        if ch == ')' && unclosed > 0 {
            unclosed -= 1;
        } else if ch == '(' {
            break;
        } else if !URL_TAIL_CHARS.contains(ch) {
            break;
        }
        end -= ch.len_utf8();
    }
    end
}

fn escaped(text: &str, pos: usize) -> bool {
    text[..pos]
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count()
        % 2
        == 1
}

fn prose_follows(url: &str, end: usize) -> bool {
    match char_at(url, end) {
        None => true,
        Some(c) => URL_PROSE_AFTER.contains(c) || !c.is_ascii(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Str(&'static str),
    Star(usize),
}

struct Opener {
    mark: Mark,
    alive: bool,
    close: Option<usize>,
    spent: bool,
}

struct UrlScan<'t> {
    text: &'t str,
    openers: Vec<Opener>,
    fallbacks: Vec<(bool, usize, usize)>,
    stack: Vec<usize>,
    by_mark: HashMap<&'static str, Vec<usize>>,
    stars: StarPairing,
    star_openers: HashMap<usize, usize>,
    ends: HashMap<usize, usize>,
}

impl<'t> UrlScan<'t> {
    fn new(text: &'t str) -> Self {
        UrlScan {
            text,
            openers: Vec::new(),
            fallbacks: Vec::new(),
            stack: Vec::new(),
            by_mark: HashMap::new(),
            stars: StarPairing::new(text),
            star_openers: HashMap::new(),
            ends: HashMap::new(),
        }
    }

    fn new_opener(&mut self, mark: Mark) -> usize {
        self.openers.push(Opener {
            mark,
            alive: true,
            close: None,
            spent: false,
        });
        self.openers.len() - 1
    }

    fn run(mut self, urls: &[(usize, usize)]) -> HashMap<usize, usize> {
        let mut pos = 0;
        for &(s, e) in urls {
            self.prose(pos, s);
            self.url(s, e);
            pos = e;
        }
        self.prose(pos, self.text.len());
        self.release_all();
        self.ends
    }

    fn prose(&mut self, start: usize, end: usize) {
        let text = self.text;
        for m in PROSE_MARK_RE.find_iter(&text[start..end]) {
            let (ms, me) = (m.start() + start, m.end() + start);
            let tok = m.as_str();
            if tok.starts_with('\n') {
                if tok.len() > 1 {
                    self.release_all();
                } else {
                    let list = self.single_line_openers();
                    self.release(&list);
                }
            } else if tok.starts_with('*') {
                self.star_run(ms, me);
            } else if !(ms > 0 && text.as_bytes()[ms - 1] == b'\\') {
                self.delimiter(if tok == "~~" { "~~" } else { "||" });
            }
        }
    }

    fn single_line_openers(&mut self) -> Vec<usize> {
        let mut out = self.by_mark.remove("~~").unwrap_or_default();
        out.extend(self.by_mark.remove("||").unwrap_or_default());
        for o in self.by_mark.remove("*").unwrap_or_default() {
            if let Mark::Star(t) = self.openers[o].mark {
                if self.stars.delims[t].remaining != 2 {
                    out.push(o);
                }
            }
        }
        out
    }

    fn star_run(&mut self, start: usize, end: usize) {
        let Some(tok) = star_token(self.text, start, end) else {
            return;
        };
        let idx = self.stars.delims.len();
        self.stars.delims.push(tok);
        for (_kind, at) in self.stars.feed(idx) {
            let opener = self.star_openers[&at];
            if !self.openers[opener].alive {
                continue;
            }
            self.unwind(opener);
            let left = self.stars.delims[at].remaining;
            if let Some(f) = self.openers[opener].close {
                if left == 0 || !self.openers[opener].spent {
                    self.fallbacks[f].0 = false;
                }
            }
            if left == 0 {
                self.openers[opener].alive = false;
                self.stack.pop();
            } else {
                self.file_star(opener);
            }
        }
        let tok = &self.stars.delims[idx];
        if tok.remaining > 0 && tok.can_open {
            let o = self.new_opener(Mark::Star(idx));
            self.star_openers.insert(idx, o);
            self.stack.push(o);
            self.file_star(o);
        }
    }

    fn file_star(&mut self, opener: usize) {
        let Mark::Star(t) = self.openers[opener].mark else {
            return;
        };
        let bucket = if self.stars.delims[t].remaining == 2 {
            "**"
        } else {
            "*"
        };
        self.by_mark.entry(bucket).or_default().push(opener);
    }

    fn unwind(&mut self, target: usize) {
        while let Some(&top) = self.stack.last() {
            if top == target {
                break;
            }
            self.stack.pop();
            self.release(&[top]);
        }
    }

    fn delimiter(&mut self, mark: &'static str) {
        let target = {
            let same = self.by_mark.entry(mark).or_default();
            while same.last().is_some_and(|&o| !self.openers[o].alive) {
                same.pop();
            }
            same.pop()
        };
        if let Some(target) = target {
            self.unwind(target);
            self.stack.pop();
            self.openers[target].alive = false;
            if let Some(f) = self.openers[target].close {
                self.fallbacks[f].0 = false;
            }
        } else {
            let o = self.new_opener(Mark::Str(mark));
            self.stack.push(o);
            self.by_mark.entry(mark).or_default().push(o);
        }
    }

    fn url(&mut self, m_start: usize, m_end: usize) {
        let text = self.text;
        let url = &text[m_start..m_end];
        for run in URL_MARK_RUN_RE.find_iter(url) {
            if !prose_follows(url, run.end()) {
                continue;
            }
            let start = run.start() + usize::from(escaped(url, run.start()));
            if start == run.end() {
                continue;
            }
            let openers = self.innermost(m_start + start, &url[start..run.end()]);
            if !openers.is_empty() {
                self.fallbacks
                    .push((true, m_start, m_start + url_end(&url[..start])));
                let f = self.fallbacks.len() - 1;
                for o in openers {
                    self.openers[o].close = Some(f);
                }
                return;
            }
        }
    }

    fn innermost(&mut self, at: usize, run: &str) -> Vec<usize> {
        while self.stack.last().is_some_and(|&o| !self.openers[o].alive) {
            self.stack.pop();
        }
        let live: Vec<usize> = self
            .stack
            .iter()
            .rev()
            .take(CLOSER_LOOKBACK)
            .copied()
            .filter(|&o| self.openers[o].alive)
            .collect();
        let mut journal = Vec::new();
        let result = self.innermost_inner(at, run, &live, &mut journal);
        self.stars.rollback(&mut journal);
        result
    }

    fn innermost_inner(
        &mut self,
        at: usize,
        run: &str,
        live: &[usize],
        journal: &mut Vec<Undo>,
    ) -> Vec<usize> {
        let rb = run.as_bytes();
        let mut taken: Vec<usize> = Vec::new();
        let (mut pos, mut reach) = (0, 0);
        while pos < rb.len() {
            let closed: Option<Vec<usize>>;
            if rb[pos] == b'*' {
                let stars = rb[pos..].iter().take_while(|&&b| b == b'*').count();
                let (c, spare) = self.star_closes(at + pos, at + pos + stars, journal);
                pos += stars;
                if spare && pos < rb.len() {
                    return Vec::new();
                }
                closed = c;
            } else {
                let nxt = live.get(reach).copied();
                closed = nxt.and_then(|o| match self.openers[o].mark {
                    Mark::Str(s) if run[pos..].starts_with(s) => Some(vec![o]),
                    _ => None,
                });
                pos += 2;
            }
            let Some(closed) = closed.filter(|c| !c.is_empty()) else {
                return Vec::new();
            };
            if closed.iter().any(|&o| {
                self.openers[o].close.is_some() || !live[reach.min(live.len())..].contains(&o)
            }) {
                return Vec::new();
            }
            if pos < rb.len()
                && closed.iter().any(|&o| matches!(self.openers[o].mark, Mark::Star(t) if self.stars.delims[t].remaining > 0))
            {
                return Vec::new();
            }
            reach = closed
                .iter()
                .map(|o| live.iter().position(|x| x == o).unwrap())
                .max()
                .unwrap()
                + 1;
            taken.extend(closed);
        }
        for &o in &taken {
            self.openers[o].spent = match self.openers[o].mark {
                Mark::Str(_) => true,
                Mark::Star(t) => self.stars.delims[t].remaining == 0,
            };
        }
        taken
    }

    fn star_closes(
        &mut self,
        start: usize,
        end: usize,
        journal: &mut Vec<Undo>,
    ) -> (Option<Vec<usize>>, bool) {
        let Some(mut tok) = star_token(self.text, start, end) else {
            return (None, false);
        };
        let pairs = self.stars.probe(&mut tok, journal);
        let mut out: Vec<usize> = Vec::new();
        for (_k, at) in pairs {
            let o = self.star_openers[&at];
            if !out.contains(&o) {
                out.push(o);
            }
        }
        ((!out.is_empty()).then_some(out), tok.remaining > 0)
    }

    fn release(&mut self, openers: &[usize]) {
        for &o in openers {
            let op = &mut self.openers[o];
            if op.alive {
                if let Some(f) = op.close {
                    let (active, s, e) = self.fallbacks[f];
                    if active {
                        self.ends.entry(s).or_insert(e);
                    }
                }
            }
            op.alive = false;
        }
    }

    fn release_all(&mut self) {
        let stack = std::mem::take(&mut self.stack);
        self.release(&stack);
        self.by_mark.clear();
    }
}

fn stash_bare_urls(text: &str, stash: &mut Stash) -> String {
    let urls: Vec<(usize, usize)> = BARE_URL_RE
        .find_iter(text)
        .map(|m| (m.start(), m.end()))
        .collect();
    if urls.is_empty() {
        return text.to_string();
    }
    let ends = UrlScan::new(text).run(&urls);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for &(s, e) in &urls {
        let stop = ends
            .get(&s)
            .copied()
            .unwrap_or_else(|| s + url_end(&text[s..e]));
        out.push_str(&text[pos..s]);
        out.push_str(&stash.put(escape_mdv2(&text[s..stop])));
        pos = stop;
    }
    out.push_str(&text[pos..]);
    out
}

// ---- plain-text fallback ---------------------------------------------------------------------

static UNESCAPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\([_*\[\]()~`>#\+\-=|{}.!\\])").unwrap());
static BOLD2_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*\*([^*]+)\*\*").unwrap());
static BOLD1_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*([^*]+)\*").unwrap());
static ITALIC_RE: LazyLock<FRegex> =
    LazyLock::new(|| FRegex::new(r"(?<!\w)_([^_]+)_(?!\w)").unwrap());
static STRIKE1_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"~([^~]+)~").unwrap());
static SPOILER1_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\|\|([^|]+)\|\|").unwrap());

/// Strip MarkdownV2 escapes and formatting markers for the plain-text fallback (`_strip_mdv2`).
pub fn strip_mdv2(text: &str) -> String {
    let s = UNESCAPE_RE.replace_all(text, "$1");
    let s = BOLD2_RE.replace_all(&s, "$1");
    let s = BOLD1_RE.replace_all(&s, "$1");
    let s = ITALIC_RE.replace_all(&s, "$1");
    let s = STRIKE1_RE.replace_all(&s, "$1");
    SPOILER1_RE.replace_all(&s, "$1").into_owned()
}
