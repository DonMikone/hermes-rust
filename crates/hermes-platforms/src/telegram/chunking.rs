//! Long-message splitting that keeps MarkdownV2 inline entities intact across chunks
//! (`telegram_chunking.py`).

use hermes_gateway::platform::truncate_message;
use regex::Regex;
use std::sync::LazyLock;

static INDICATOR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" \((\d+)/(\d+)\)$").unwrap());
static CHUNK_INDICATOR_ON_FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^``` (?P<indicator>(?:\\)?\(\d+/\d+(?:\\)?\))$").unwrap());
static MDV2_LINK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[(?:\\.|`(?:\\.|[^`\\])*`|[^\]\\`])*\]\((?:\\.|[^)\\])*\)").unwrap()
});
static QUOTE_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\*\*)?>+").unwrap());
const MDV2_MARKS: [&str; 5] = ["||", "__", "*", "_", "~"];
static RAW_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"```[\s\S]*?(?:```|$)|`[^`\n]*`").unwrap());
static RAW_MARK_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\*+|~~|\|\||\n").unwrap());
static MDV2_SPECIAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[_*\[\]()~`>#+\-=|{}.!\\]").unwrap());
/// Room for the closers a carried entity adds plus a moved trailing backslash.
pub const ENTITY_CARRY_RESERVE: usize = 20;

/// Move a `(N/M)` chunk marker appended to a synthesized closing fence onto its own line.
pub fn separate_chunk_indicator_from_fence(text: &str) -> String {
    CHUNK_INDICATOR_ON_FENCE_RE
        .replace_all(text, "```\n$indicator")
        .into_owned()
}

fn code_span_end(b: &[u8], i: usize) -> Option<usize> {
    let mut end = i + 1;
    while end < b.len() && b[end] != b'`' {
        end += if b[end] == b'\\' { 2 } else { 1 };
    }
    (end < b.len()).then_some(end + 1)
}

fn mdv2_skip(text: &str, i: usize) -> usize {
    let b = text.as_bytes();
    if b[i] == b'\\' {
        return (i + 1 + text[i + 1..].chars().next().map_or(0, char::len_utf8)).min(text.len());
    }
    if text[i..].starts_with("```") {
        return text[i + 3..]
            .find("```")
            .map_or(text.len(), |e| i + 3 + e + 3);
    }
    if b[i] == b'`' {
        return code_span_end(b, i).unwrap_or(text.len()).min(text.len());
    }
    if b[i] == b'[' {
        return MDV2_LINK_RE.find(&text[i..]).map_or(i, |m| i + m.end());
    }
    i
}

/// Inline-style delimiters still open at the end of MarkdownV2 `text`, outermost first.
pub fn open_mdv2_entities(text: &str) -> Vec<&'static str> {
    let b = text.as_bytes();
    let n = b.len();
    let (mut i, mut stack, mut expandable) = (0, Vec::<&'static str>::new(), false);
    while i < n {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let skipped = mdv2_skip(text, i);
        if skipped != i {
            i = skipped;
            continue;
        }
        if i == 0 || b[i - 1] == b'\n' {
            if let Some(q) = QUOTE_MARKER_RE.find(&text[i..]) {
                expandable = expandable || b[i] == b'*';
                i += q.end();
                continue;
            }
        }
        if expandable
            && text[i..].starts_with("||")
            && matches!(b.get(i + 2), None | Some(b'\n'))
            && stack.last() != Some(&"||")
        {
            expandable = false;
            i += 2;
            continue;
        }
        let Some(mark) = MDV2_MARKS.iter().find(|mk| text[i..].starts_with(**mk)) else {
            i += 1;
            continue;
        };
        if stack.last() == Some(mark) {
            stack.pop();
        } else {
            stack.push(mark);
        }
        i += mark.len();
    }
    stack
}

/// Close each chunk's still-open entities before its `(N/M)` marker and reopen them at the start
/// of the next chunk.
fn carry(
    chunks: &[String],
    marks_at: impl Fn(usize, &str) -> Vec<String>,
    escaped: bool,
    raw: bool,
) -> Vec<String> {
    let mut out = Vec::with_capacity(chunks.len());
    let (mut reopen, mut carry_text) = (String::new(), String::new());
    for (index, chunk) in chunks.iter().enumerate() {
        let m = INDICATOR_RE.captures(chunk);
        let core = match &m {
            Some(c) => &chunk[..c.get(0).unwrap().start()],
            None => chunk.as_str(),
        };
        let mut body = format!("{reopen}{carry_text}{core}");
        reopen.clear();
        carry_text.clear();
        let last = index == chunks.len() - 1;
        let trailing = body.len() - body.trim_end_matches('\\').len();
        if trailing % 2 == 1 && !last && !raw {
            body.pop();
            carry_text.push('\\');
        }
        if !last {
            let marks = marks_at(index, &body);
            reopen = marks.concat();
            for mk in marks.iter().rev() {
                body.push_str(mk);
            }
        }
        if let Some(c) = m {
            if escaped {
                body.push_str(&format!(" \\({}/{}\\)", &c[1], &c[2]));
            } else {
                body.push_str(&format!(" ({}/{})", &c[1], &c[2]));
            }
        }
        out.push(body);
    }
    out
}

fn escape_indicator(chunk: &str) -> String {
    INDICATOR_RE.replace(chunk, r" \($1/$2\)").into_owned()
}

/// `TelegramAdapter.send`'s split of already-formatted MarkdownV2 (`split_formatted_mdv2`).
pub fn split_formatted_mdv2(
    formatted: &str,
    max_length: usize,
    len_fn: fn(&str) -> usize,
) -> Vec<String> {
    let chunks = truncate_message(formatted, max_length, Some(len_fn));
    if chunks.len() <= 1 {
        return chunks;
    }
    let open_at = |_i: usize, body: &str| {
        open_mdv2_entities(body)
            .into_iter()
            .map(String::from)
            .collect()
    };
    let mut carried = carry(&chunks, open_at, true, false);
    if carried
        .iter()
        .zip(&chunks)
        .any(|(c, r)| c.chars().count() != escape_indicator(r).chars().count())
    {
        let recut = truncate_message(
            formatted,
            max_length.saturating_sub(ENTITY_CARRY_RESERVE),
            Some(len_fn),
        );
        carried = carry(&recut, open_at, true, false);
    }
    carried
        .iter()
        .map(|c| separate_chunk_indicator_from_fence(c))
        .collect()
}

/// `(mark, opens, closes)` for each raw-markdown emphasis delimiter outside code, plus line breaks.
fn raw_emphasis_tokens(text: &str) -> Vec<(String, bool, bool)> {
    let masked = RAW_CODE_RE.replace_all(text, |c: &regex::Captures<'_>| {
        c[0].chars()
            .map(|ch| if ch == '\n' { '\n' } else { ' ' })
            .collect::<String>()
    });
    let mut out = Vec::new();
    for m in RAW_MARK_RE.find_iter(&masked) {
        let mut mark = m.as_str();
        if mark == "\n" {
            out.push((
                if masked[m.end()..].starts_with('\n') {
                    "\n\n"
                } else {
                    "\n"
                }
                .to_string(),
                false,
                false,
            ));
            continue;
        }
        let mut start = m.start();
        let slashes = masked[..start]
            .bytes()
            .rev()
            .take_while(|&b| b == b'\\')
            .count();
        if slashes % 2 == 1 {
            if mark.len() == 1 || !mark.starts_with('*') {
                continue;
            }
            start += 1;
            mark = &mark[1..];
        }
        if mark == "~~" || mark == "||" {
            out.push((mark.to_string(), true, true));
            continue;
        }
        let before = masked[..start].chars().next_back();
        let after = masked[m.end()..].chars().next();
        out.push((
            mark.to_string(),
            after.is_some_and(|c| !crate::format::py_isspace(c)),
            before.is_some_and(|c| !crate::format::py_isspace(c)),
        ));
    }
    out
}

/// The whitespace `truncate_message` dropped at each cut between `pieces`.
fn cut_whitespace(content: &str, pieces: &[String]) -> Vec<String> {
    let mut gaps = Vec::new();
    let mut pos = 0;
    for piece in &pieces[..pieces.len().saturating_sub(1)] {
        let head = if piece.starts_with("```") {
            piece.split_once('\n').map_or(piece.as_str(), |x| x.1)
        } else {
            piece
        };
        let mut cands: Vec<&str> = vec![piece, head];
        for p in [piece.as_str(), head] {
            if let Some(t) = p.strip_suffix("\n```") {
                cands.push(t);
            }
        }
        let Some(core) = cands.into_iter().find(|c| content[pos..].starts_with(c)) else {
            gaps.push("\n".to_string());
            continue;
        };
        let end = pos + core.len();
        pos = end;
        while let Some(c) = content[pos..]
            .chars()
            .next()
            .filter(|c| crate::format::py_isspace(*c))
        {
            pos += c.len_utf8();
        }
        gaps.push(content[end..pos].to_string());
    }
    gaps
}

/// For each cut: the raw emphasis marks open there that the rest of the reply really closes.
fn raw_carry_plan(pieces: &[String], gaps: &[String]) -> Vec<Vec<String>> {
    enum Op {
        Cut,
        Pop,
        Open(String, usize),
    }
    let mut ops: Vec<Op> = Vec::new();
    let mut stack: Vec<(String, usize, usize, usize)> = Vec::new();
    let mut closed = std::collections::HashSet::new();
    let (mut line, mut para) = (0usize, 0usize);
    for (index, piece) in pieces.iter().enumerate() {
        let mut tokens = raw_emphasis_tokens(piece);
        if index < pieces.len() - 1 {
            let gap = &gaps[index];
            if gap.contains('\n') {
                tokens.push((
                    if gap.contains("\n\n") { "\n\n" } else { "\n" }.to_string(),
                    false,
                    false,
                ));
            }
            tokens.push((String::new(), false, false));
        }
        for (mark, opens, closes) in tokens {
            if mark == "\n" || mark == "\n\n" {
                line += 1;
                para += usize::from(mark == "\n\n");
                continue;
            }
            if mark.is_empty() {
                ops.push(Op::Cut);
                continue;
            }
            while let Some(top) = stack.last() {
                let stale = if top.0 == "**" {
                    top.3 != para
                } else {
                    top.2 != line
                };
                if !stale {
                    break;
                }
                stack.pop();
            }
            let mut left: &str = &mark;
            if closes {
                while !left.is_empty() {
                    let Some(top) = stack.last() else { break };
                    let tl = top.0.len();
                    if !(top.0 == left || (tl <= left.len() && top.0 == left[..tl])) {
                        break;
                    }
                    closed.insert(top.1);
                    left = &left[tl..];
                    let id = stack.pop().unwrap().1;
                    let _ = id;
                    ops.push(Op::Pop);
                }
            }
            if left == mark && opens {
                let parts: Vec<String> = if !left.starts_with('*') {
                    vec![left.to_string()]
                } else {
                    let mut v = vec!["**".to_string(); left.len() / 2];
                    if left.len() % 2 == 1 {
                        v.push("*".to_string());
                    }
                    v
                };
                for part in parts {
                    let id = ops.len();
                    stack.push((part.clone(), id, line, para));
                    ops.push(Op::Open(part, id));
                }
            }
        }
    }
    let mut plan = Vec::new();
    let mut open_marks: Vec<String> = Vec::new();
    for op in ops {
        match op {
            Op::Cut => plan.push(open_marks.clone()),
            Op::Pop => {
                open_marks.pop();
            }
            Op::Open(m, id) => {
                if closed.contains(&id) {
                    open_marks.push(m);
                }
            }
        }
    }
    plan
}

/// `(raw_chunks, chunks)` for raw markdown formatted one chunk at a time (overflow edits).
pub fn split_raw_carrying_emphasis(
    content: &str,
    max_length: usize,
    len_fn: fn(&str) -> usize,
    formatted_len: Option<&dyn Fn(&str) -> usize>,
) -> (Vec<String>, Vec<String>) {
    let carry_raw = |chunks: &[String]| -> Vec<String> {
        if chunks.len() <= 1 {
            return chunks.to_vec();
        }
        let pieces: Vec<String> = chunks
            .iter()
            .map(|c| INDICATOR_RE.replace(c, "").into_owned())
            .collect();
        let plan = raw_carry_plan(&pieces, &cut_whitespace(content, &pieces));
        carry(chunks, |i, _| plan[i].clone(), false, true)
    };
    let worst_formatted = |chunks: &[String]| -> usize {
        let Some(f) = formatted_len else { return 0 };
        chunks
            .iter()
            .filter(|c| len_fn(c) + MDV2_SPECIAL_RE.find_iter(c).count() > max_length)
            .map(|c| f(c))
            .max()
            .unwrap_or(0)
    };
    let mut raw = truncate_message(content, max_length, Some(len_fn));
    let mut carried = carry_raw(&raw);
    let mut budget = if carried != raw {
        max_length.saturating_sub(ENTITY_CARRY_RESERVE)
    } else {
        max_length
    };
    for _ in 0..16 {
        if budget != max_length {
            raw = truncate_message(content, budget, Some(len_fn));
            carried = carry_raw(&raw);
        }
        let formatted = worst_formatted(&carried);
        if formatted <= max_length {
            break;
        }
        budget = 1.max(
            (budget - 1)
                .min(budget * (max_length.saturating_sub(ENTITY_CARRY_RESERVE)) / formatted),
        );
    }
    (raw, carried)
}
