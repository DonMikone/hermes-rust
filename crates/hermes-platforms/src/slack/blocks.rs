//! Slack Block Kit rendering: port of upstream `plugins/platforms/slack/block_kit.py` plus the
//! adapter's `_maybe_blocks` / `_markdown_block_payload` / `_feedback_block` selection.
//! All lengths are in chars (Python code points), like upstream.

use super::format::format_message;
use fancy_regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;

pub const MAX_BLOCKS: usize = 50;
pub const MAX_SECTION_TEXT: usize = 3000;
pub const MAX_HEADER_TEXT: usize = 150;
pub const MAX_TABLE_ROWS: usize = 100;
pub const MAX_TABLE_COLS: usize = 20;
pub const MAX_TABLE_CHARS: usize = 10000;
/// Upstream `SlackAdapter._MARKDOWN_BLOCK_MAX`.
pub const MARKDOWN_BLOCK_MAX: usize = 11_500;

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}

re!(HR, r"^\s{0,3}([-*_])(?:\s*\1){2,}\s*$");
re!(HEADER, r"^\s{0,3}(#{1,6})\s+(.+?)\s*#*\s*$");
re!(FENCE, r"^\s*(`{3,}|~{3,})(.*)$");
re!(ORDERED, r"^(\s*)(\d+)[.)]\s+(.*)$");
re!(BULLET, r"^(\s*)[-*+]\s+(.*)$");
re!(QUOTE, r"^\s{0,3}>\s?(.*)$");
re!(
    TABLE_SEP,
    r"^\s*\|?\s*:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)+\|?\s*$"
);
re!(INLINE_CODE, r"`([^`]+)`");
re!(
    LINK,
    r"(?<!!)\[([^\]]+)\]\(([^()\s]+(?:\([^()]*\)[^()\s]*)*)\)"
);
re!(
    SLACK_LINK,
    r"<([a-zA-Z][a-zA-Z0-9+.\-]*:[^>|]+)(?:\|([^>]+))?>"
);
re!(
    SLACK_MENTION,
    r"<(@[A-Z0-9]+|#[A-Z0-9]+|!subteam\^[A-Z0-9]+|!(?:here|channel|everyone))(?:\|[^>]*)?>"
);
re!(BOLD, r"(?:\*\*|__)(.+?)(?:\*\*|__)");
re!(
    ITALIC,
    r"(?<![\*_])(?:\*|_)(?![\*_\s])(.+?)(?<![\*_\s])(?:\*|_)(?![\*_])"
);
re!(STRIKE, r"~~(.+?)~~");
re!(HEADER_STRIP, r"[*_~`]");

type Style = Map<String, Value>;

fn m(re: &Regex, s: &str) -> bool {
    re.is_match(s).unwrap_or(false)
}

fn clen(s: &str) -> usize {
    s.chars().count()
}

fn take(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}

fn is_list_line(line: &str) -> bool {
    m(&BULLET, line) || m(&ORDERED, line)
}

fn indent_level(spaces: &str) -> i64 {
    let w: i64 = spaces.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum();
    (w / 2).min(5)
}

fn mention_element(body: &str) -> Option<Value> {
    if let Some(u) = body.strip_prefix('@') {
        Some(json!({"type": "user", "user_id": u}))
    } else if let Some(c) = body.strip_prefix('#') {
        Some(json!({"type": "channel", "channel_id": c}))
    } else if let Some(g) = body.strip_prefix("!subteam^") {
        Some(json!({"type": "usergroup", "usergroup_id": g}))
    } else {
        body.strip_prefix('!')
            .map(|r| json!({"type": "broadcast", "range": r}))
    }
}

struct Inline(Vec<Value>);

impl Inline {
    fn text(&mut self, s: &str, style: &Style) {
        if s.is_empty() {
            return;
        }
        let mut el = json!({"type": "text", "text": s});
        if !style.is_empty() {
            el["style"] = Value::Object(style.clone());
        }
        self.0.push(el);
    }

    fn link(&mut self, url: &str, text: &str, style: &Style) {
        let mut el = json!({"type": "link", "url": url, "text": text});
        if !style.is_empty() {
            el["style"] = Value::Object(style.clone());
        }
        self.0.push(el);
    }

    fn walk(&mut self, s: &str, style: &Style) {
        let mut pos = 0;
        for c in INLINE_CODE.captures_iter(s).flatten() {
            let w = c.get(0).unwrap();
            self.links(&s[pos..w.start()], style);
            let mut code = style.clone();
            code.insert("code".into(), true.into());
            self.text(&c[1], &code);
            pos = w.end();
        }
        self.links(&s[pos..], style);
    }

    fn links(&mut self, s: &str, style: &Style) {
        let mut pos = 0;
        for c in LINK.captures_iter(s).flatten() {
            let w = c.get(0).unwrap();
            self.slack_links(&s[pos..w.start()], style);
            self.link(&c[2], &c[1], style);
            pos = w.end();
        }
        self.slack_links(&s[pos..], style);
    }

    fn slack_links(&mut self, s: &str, style: &Style) {
        let s = SLACK_MENTION.replace_all(s, "<$1>").into_owned();
        let mut pos = 0;
        for c in SLACK_LINK.captures_iter(s.as_str()).flatten() {
            let w = c.get(0).unwrap();
            self.emphasis(&s[pos..w.start()], style);
            let url = &c[1];
            self.link(url, c.get(2).map_or(url, |l| l.as_str()), style);
            pos = w.end();
        }
        self.emphasis(&s[pos..], style);
    }

    fn emphasis(&mut self, s: &str, style: &Style) {
        if s.is_empty() {
            return;
        }
        for (rx, key) in [(&*BOLD, "bold"), (&*STRIKE, "strike"), (&*ITALIC, "italic")] {
            if let Ok(Some(c)) = rx.captures(s) {
                let w = c.get(0).unwrap();
                self.emphasis(&s[..w.start()], style);
                let mut inner = style.clone();
                inner.insert(key.into(), true.into());
                self.emphasis(&c[1], &inner);
                self.emphasis(&s[w.end()..], style);
                return;
            }
        }
        let mut pos = 0;
        for c in SLACK_MENTION.captures_iter(s).flatten() {
            let w = c.get(0).unwrap();
            self.text(&s[pos..w.start()], style);
            match mention_element(&c[1]) {
                Some(el) => self.0.push(el),
                None => self.text(w.as_str(), style),
            }
            pos = w.end();
        }
        self.text(&s[pos..], style);
    }
}

fn inline_elements(text: &str) -> Vec<Value> {
    let mut i = Inline(Vec::new());
    i.walk(text, &Style::new());
    if i.0.is_empty() {
        vec![json!({"type": "text", "text": text})]
    } else {
        i.0
    }
}

fn nonempty_elements(elements: Vec<Value>) -> Vec<Value> {
    let els: Vec<Value> = elements
        .into_iter()
        .filter(|e| !(e["type"] == "text" && e["text"].as_str().is_none_or(str::is_empty)))
        .collect();
    if els.is_empty() {
        vec![json!({"type": "text", "text": " "})]
    } else {
        els
    }
}

fn header_block(text: &str) -> Option<Value> {
    let clean = HEADER_STRIP.replace_all(text, "");
    let clean = clean.trim();
    if clean.is_empty() {
        return None;
    }
    let clean = if clen(clean) > MAX_HEADER_TEXT {
        format!("{}…", take(clean, MAX_HEADER_TEXT - 1))
    } else {
        clean.to_owned()
    };
    Some(json!({"type": "header", "text": {"type": "plain_text", "text": clean, "emoji": true}}))
}

fn rich_text_block(kind: &str, children: Vec<Value>) -> Value {
    json!({"type": "rich_text", "elements": [{"type": kind, "elements": nonempty_elements(children)}]})
}

fn preformatted_block(text: &str) -> Value {
    rich_text_block(
        "rich_text_preformatted",
        vec![json!({"type": "text", "text": text.trim_end_matches('\n')})],
    )
}

fn quote_block(lines: &[String]) -> Value {
    let mut children = Vec::new();
    for (i, ln) in lines.iter().enumerate() {
        if i > 0 {
            children.push(json!({"type": "text", "text": "\n"}));
        }
        children.extend(inline_elements(ln));
    }
    rich_text_block("rich_text_quote", children)
}

fn list_block(items: &[(i64, bool, String)]) -> Value {
    let mut elements: Vec<Value> = Vec::new();
    let mut cur_key: Option<(i64, bool)> = None;
    for (indent, ordered, text) in items {
        if cur_key != Some((*indent, *ordered)) {
            elements.push(json!({
                "type": "rich_text_list",
                "style": if *ordered { "ordered" } else { "bullet" },
                "indent": indent,
                "elements": [],
            }));
            cur_key = Some((*indent, *ordered));
        }
        let last = elements.last_mut().unwrap();
        last["elements"].as_array_mut().unwrap().push(json!({
            "type": "rich_text_section",
            "elements": nonempty_elements(inline_elements(text)),
        }));
    }
    json!({"type": "rich_text", "elements": elements})
}

fn parse_alignment(sep: &str) -> Vec<&'static str> {
    sep.trim()
        .trim_matches('|')
        .split('|')
        .map(|c| {
            let c = c.trim();
            match (c.starts_with(':'), c.ends_with(':')) {
                (true, true) => "center",
                (_, true) => "right",
                _ => "left",
            }
        })
        .collect()
}

fn split_row(row: &str) -> Vec<String> {
    let p = row.trim().trim_matches('|').replace("\\|", "\x00PIPE\x00");
    p.split('|')
        .map(|c| c.trim().replace("\x00PIPE\x00", "|"))
        .collect()
}

fn pad_rows(parsed: &mut [Vec<String>]) -> usize {
    let n = parsed.iter().map(Vec::len).max().unwrap_or(0);
    for r in parsed.iter_mut() {
        r.resize(n, String::new());
    }
    n
}

fn table_block(rows: &[&str], sep: &str) -> Option<Value> {
    let mut parsed: Vec<Vec<String>> = rows
        .iter()
        .filter(|r| !r.trim().is_empty())
        .map(|r| split_row(r))
        .collect();
    if parsed.is_empty() {
        return None;
    }
    let ncols = parsed.iter().map(Vec::len).max().unwrap();
    if parsed.len() > MAX_TABLE_ROWS || ncols > MAX_TABLE_COLS {
        return None;
    }
    pad_rows(&mut parsed);
    if parsed.iter().flatten().map(|c| clen(c)).sum::<usize>() > MAX_TABLE_CHARS {
        return None;
    }
    let aligns = parse_alignment(sep);
    let padded: Vec<&str> = (0..ncols)
        .map(|c| aligns.get(c).copied().unwrap_or("left"))
        .collect();
    let keep = padded
        .iter()
        .rposition(|a| *a != "left")
        .map_or(0, |i| i + 1);
    let rows: Vec<Vec<Value>> = parsed
        .iter()
        .map(|r| {
            r.iter()
                .map(|c| rich_text_block("rich_text_section", inline_elements(c)))
                .collect()
        })
        .collect();
    let mut block = json!({"type": "table", "rows": rows});
    if keep > 0 {
        block["column_settings"] = padded[..keep].iter().map(|a| json!({"align": a})).collect();
    }
    Some(block)
}

fn render_table(rows: &[&str]) -> String {
    let mut parsed: Vec<Vec<String>> = rows.iter().map(|r| split_row(r)).collect();
    let n = pad_rows(&mut parsed);
    let widths: Vec<usize> = (0..n)
        .map(|c| parsed.iter().map(|r| clen(&r[c])).max().unwrap_or(0))
        .collect();
    let mut out = Vec::new();
    for (ri, r) in parsed.iter().enumerate() {
        let line: Vec<String> = (0..n)
            .map(|c| format!("{}{}", r[c], " ".repeat(widths[c] - clen(&r[c]))))
            .collect();
        out.push(line.join(" | ").trim_end().to_owned());
        if ri == 0 {
            let u: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
            out.push(u.join("-+-"));
        }
    }
    out.join("\n")
}

/// Upstream `_split_text`: split into ≤ `limit`-char chunks on line, then hard, boundaries, with
/// ``` fences balanced across chunks.
fn split_text(text: &str, limit: usize) -> Vec<String> {
    if clen(text) <= limit {
        return vec![text.to_owned()];
    }
    let fenced = text.contains("```");
    let split_limit = if fenced {
        (limit.saturating_sub(8)).max(limit / 2).max(1)
    } else {
        limit
    };
    let mut out = Vec::new();
    let mut rem = text;
    while clen(rem) > split_limit {
        let head = take(rem, split_limit);
        let cut = match head.rfind('\n') {
            Some(c) if c > 0 => c,
            _ => head.len(),
        };
        out.push(rem[..cut].to_owned());
        rem = rem[cut..].trim_start_matches('\n');
    }
    if !rem.is_empty() {
        out.push(rem.to_owned());
    }
    if out.len() > 1 && fenced {
        let mut reopen = false;
        for chunk in &mut out {
            if reopen {
                chunk.insert_str(0, "```\n");
            }
            let odd = chunk.matches("```").count() % 2 == 1;
            if odd {
                chunk.push_str("\n```");
            }
            reopen = odd;
        }
    }
    out
}

/// Upstream `render_blocks(markdown, mrkdwn_fn=self.format_message)`: agent markdown → Block Kit
/// blocks; `None` when empty or over Slack's structural limits (caller sends plain text).
pub fn render_blocks(markdown: &str) -> Option<Vec<Value>> {
    if markdown.trim().is_empty() {
        return None;
    }
    let normalized = markdown.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let n = lines.len();
    let mut blocks: Vec<Value> = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    let flush = |para: &mut Vec<&str>, blocks: &mut Vec<Value>| {
        if para.is_empty() {
            return;
        }
        let joined = para.join("\n");
        para.clear();
        let text = joined.trim();
        if text.is_empty() {
            return;
        }
        for chunk in split_text(&format_message(text), MAX_SECTION_TEXT) {
            blocks.push(json!({"type": "section", "text": {"type": "mrkdwn", "text": chunk}}));
        }
    };
    let mut i = 0;
    while i < n {
        let line = lines[i];
        if line.trim().is_empty() {
            flush(&mut para, &mut blocks);
            i += 1;
            continue;
        }
        if let Ok(Some(f)) = FENCE.captures(line) {
            flush(&mut para, &mut blocks);
            let marker = f.get(1).unwrap().as_str();
            let mut body = Vec::new();
            i += 1;
            while i < n && !lines[i].trim_start().starts_with(marker) {
                body.push(lines[i]);
                i += 1;
            }
            i += 1;
            blocks.push(preformatted_block(&body.join("\n")));
            continue;
        }
        if m(&HR, line) {
            flush(&mut para, &mut blocks);
            blocks.push(json!({"type": "divider"}));
            i += 1;
            continue;
        }
        if let Ok(Some(h)) = HEADER.captures(line) {
            flush(&mut para, &mut blocks);
            blocks.extend(header_block(&h[2]));
            i += 1;
            continue;
        }
        if line.contains('|') && i + 1 < n && m(&TABLE_SEP, lines[i + 1]) {
            flush(&mut para, &mut blocks);
            let sep = lines[i + 1];
            let mut trows = vec![line];
            i += 2;
            while i < n && lines[i].contains('|') && !lines[i].trim().is_empty() {
                trows.push(lines[i]);
                i += 1;
            }
            blocks.push(
                table_block(&trows, sep)
                    .unwrap_or_else(|| preformatted_block(&render_table(&trows))),
            );
            continue;
        }
        if m(&QUOTE, line) {
            flush(&mut para, &mut blocks);
            let mut q = Vec::new();
            while i < n {
                match QUOTE.captures(lines[i]) {
                    Ok(Some(c)) => q.push(c[1].to_owned()),
                    _ => break,
                }
                i += 1;
            }
            blocks.push(quote_block(&q));
            continue;
        }
        if is_list_line(line) {
            flush(&mut para, &mut blocks);
            let mut items: Vec<(i64, bool, String)> = Vec::new();
            while i < n {
                let l = lines[i];
                if let Ok(Some(b)) = BULLET.captures(l) {
                    items.push((indent_level(&b[1]), false, b[2].to_owned()));
                    i += 1;
                } else if let Ok(Some(o)) = ORDERED.captures(l) {
                    items.push((indent_level(&o[1]), true, o[3].to_owned()));
                    i += 1;
                } else if !l.trim().is_empty() && l.starts_with([' ', '\t']) && !items.is_empty() {
                    let last = items.last_mut().unwrap();
                    last.2 = format!("{} {}", last.2, l.trim());
                    i += 1;
                } else if l.trim().is_empty() && !items.is_empty() {
                    // Blank between list items keeps one list (Slack restarts numbering otherwise).
                    let mut j = i + 1;
                    while j < n && lines[j].trim().is_empty() {
                        j += 1;
                    }
                    if j < n && is_list_line(lines[j]) {
                        i = j;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            blocks.push(list_block(&items));
            continue;
        }
        para.push(line);
        i += 1;
    }
    flush(&mut para, &mut blocks);
    (!blocks.is_empty() && blocks.len() <= MAX_BLOCKS).then_some(blocks)
}

fn text_of(v: &Value) -> &str {
    v["text"].as_str().unwrap_or("")
}

/// Upstream `_clamp_text_obj`; `None` when already within `limit`.
fn clamp_text_obj(obj: &Value, limit: usize) -> Option<Value> {
    let txt = text_of(obj);
    if clen(txt) <= limit {
        return None;
    }
    let mut c = obj.clone();
    c["text"] = format!("{}…", take(txt, limit - 1).trim_end()).into();
    Some(c)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => true,
    }
}

/// Upstream `sanitize_blocks`: clamp an outbound payload to Slack's hard limits (text caps, empty
/// blocks dropped, `column_settings` nulls fixed, 50-block cap). Empty result = send text only.
pub fn sanitize_blocks(blocks: Vec<Value>) -> Vec<Value> {
    let mut out = Vec::new();
    for mut block in blocks {
        let Some(btype) = block
            .get("type")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        match btype {
            "section" => {
                let has_body = truthy(&block["fields"]) || truthy(&block["accessory"]);
                let t = &block["text"];
                if t.is_object() {
                    if text_of(t).trim().is_empty() && !has_body {
                        continue;
                    }
                    if let Some(c) = clamp_text_obj(t, MAX_SECTION_TEXT) {
                        block["text"] = c;
                    }
                } else if !has_body {
                    continue;
                }
            }
            "header" => {
                let t = &block["text"];
                if !t.is_object() || text_of(t).trim().is_empty() {
                    continue;
                }
                if let Some(c) = clamp_text_obj(t, MAX_HEADER_TEXT) {
                    block["text"] = c;
                }
            }
            "context" => {
                let Some(els) = block["elements"].as_array_mut().filter(|e| !e.is_empty()) else {
                    continue;
                };
                for el in els {
                    if matches!(el["type"].as_str(), Some("mrkdwn" | "plain_text"))
                        && let Some(c) = clamp_text_obj(el, MAX_SECTION_TEXT)
                    {
                        *el = c;
                    }
                }
            }
            "rich_text" | "actions" | "context_actions" => {
                if !truthy(&block["elements"]) {
                    continue;
                }
            }
            "table" => {
                if !truthy(&block["rows"]) {
                    continue;
                }
                if let Some(s) = block["column_settings"].as_array()
                    && s.iter().any(|cs| !cs.is_object())
                {
                    let mut fixed: Vec<Value> = s
                        .iter()
                        .map(|cs| {
                            if cs.is_object() {
                                cs.clone()
                            } else {
                                json!({})
                            }
                        })
                        .collect();
                    while fixed.last().is_some_and(|f| !truthy(f)) {
                        fixed.pop();
                    }
                    let o = block.as_object_mut().unwrap();
                    if fixed.is_empty() {
                        o.remove("column_settings");
                    } else {
                        o.insert("column_settings".into(), fixed.into());
                    }
                }
            }
            _ => {}
        }
        out.push(block);
    }
    out.truncate(MAX_BLOCKS);
    out
}

/// Upstream `_markdown_block_payload`: one native `markdown` block, or empty when blank or over
/// [`MARKDOWN_BLOCK_MAX`] chars.
pub fn markdown_blocks(text: &str) -> Vec<Value> {
    if text.trim().is_empty() || clen(text) > MARKDOWN_BLOCK_MAX {
        return Vec::new();
    }
    vec![json!({"type": "markdown", "text": text})]
}

/// Upstream `_feedback_block`; labels are the `platform.slack.feedback.{good,good_a11y,bad,bad_a11y}`
/// locale strings (each capped at 75 chars).
pub fn feedback_block(good: &str, good_a11y: &str, bad: &str, bad_a11y: &str) -> Value {
    let button = |text: &str, a11y: &str, value: &str| {
        json!({
            "text": {"type": "plain_text", "text": take(text, 75)},
            "accessibility_label": take(a11y, 75),
            "value": value,
        })
    };
    json!({
        "type": "context_actions",
        "elements": [{
            "type": "feedback_buttons",
            "action_id": "hermes_feedback",
            "positive_button": button(good, good_a11y, "positive"),
            "negative_button": button(bad, bad_a11y, "negative"),
        }],
    })
}

/// Upstream `_maybe_blocks`: `markdown_blocks` (native block) over `rich_blocks` (local renderer),
/// with the feedback block appended when given and the budget allows. `None` = plain text only.
pub fn blocks_for(
    content: &str,
    markdown: bool,
    rich: bool,
    feedback: Option<Value>,
) -> Option<Vec<Value>> {
    let with_feedback = |mut blocks: Vec<Value>| {
        if let Some(f) = feedback.clone()
            && !blocks.is_empty()
            && blocks.len() < MAX_BLOCKS
        {
            blocks.push(f);
        }
        Some(sanitize_blocks(blocks)).filter(|b| !b.is_empty())
    };
    if markdown {
        let md = markdown_blocks(content);
        if !md.is_empty() {
            return with_feedback(md);
        }
    }
    if !rich {
        return None;
    }
    with_feedback(render_blocks(content)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_clamps_drops_and_fixes_tables() {
        let long = "x".repeat(3005);
        let out = sanitize_blocks(vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": long}}),
            json!({"type": "section", "text": {"type": "mrkdwn", "text": "  "}}),
            json!({"type": "rich_text", "elements": []}),
            json!({"type": "table", "rows": [[1]], "column_settings": [null, {"align": "right"}, null]}),
            json!({"no": "type"}),
        ]);
        assert_eq!(out.len(), 2);
        let t = out[0]["text"]["text"].as_str().unwrap();
        assert_eq!(t.chars().count(), 3000);
        assert!(t.ends_with('…'));
        assert_eq!(out[1]["column_settings"], json!([{}, {"align": "right"}]));
        assert_eq!(
            sanitize_blocks(vec![json!({"type": "divider"}); 60]).len(),
            50
        );
    }

    #[test]
    fn blocks_for_selection_order() {
        let fb = feedback_block("Good", "g", "Bad", "b");
        assert_eq!(blocks_for("hi", false, false, Some(fb.clone())), None);
        let md = blocks_for("hi", true, true, Some(fb.clone())).unwrap();
        assert_eq!(md[0]["type"], "markdown");
        assert_eq!(md[1]["type"], "context_actions");
        // Over the markdown cap falls through to the rich renderer.
        let big = "word ".repeat(2400);
        let rich = blocks_for(&big, true, true, None).unwrap();
        assert!(rich.iter().all(|b| b["type"] == "section"));
        assert_eq!(blocks_for(&big, true, false, None), None);
    }
}
