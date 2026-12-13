//! One markdown renderer for the REPL (ANSI) and the TUI (ratatui): pulldown-cmark events become
//! wrapped lines of styled spans; each surface maps [`Style`] to its own colours.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

/// A run of text with one style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) text: String,
    pub(crate) style: Style,
}

/// One rendered line.
pub(crate) type Line = Vec<Span>;

/// Semantic role of a span; surfaces colour it from their skin.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    #[default]
    Text,
    Heading(u8),
    InlineCode,
    CodeBlock,
    Link,
    Quote,
    ListMarker,
    Rule,
    TableBorder,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Style {
    pub(crate) kind: Kind,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
    pub(crate) strike: bool,
    pub(crate) dim: bool,
}

#[derive(Default)]
struct Renderer {
    width: usize,
    lines: Vec<Line>,
    cur: Line,
    cur_len: usize,
    prefix: Vec<Span>,
    bold: u32,
    italic: u32,
    strike: u32,
    heading: Option<u8>,
    link: u32,
    quote: u32,
    lists: Vec<Option<u64>>,
    code_block: bool,
    table_row: Vec<String>,
    table: Vec<Vec<String>>,
    cell: Option<String>,
}

fn width_of(s: &str) -> usize {
    // ponytail: char count, not East-Asian display width; upgrade with unicode-width if CJK wraps badly.
    s.chars().count()
}

impl Renderer {
    fn style(&self) -> Style {
        let kind = if let Some(h) = self.heading {
            Kind::Heading(h)
        } else if self.link > 0 {
            Kind::Link
        } else if self.quote > 0 {
            Kind::Quote
        } else {
            Kind::Text
        };
        Style {
            kind,
            bold: self.bold > 0 || self.heading.is_some(),
            italic: self.italic > 0 || self.quote > 0,
            underline: self.link > 0,
            strike: self.strike > 0,
            dim: false,
        }
    }

    fn push_span(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        if self.cur.is_empty() {
            let prefix = self.prefix.clone();
            self.cur_len = prefix.iter().map(|s| width_of(&s.text)).sum();
            self.cur = prefix;
        }
        self.cur_len += width_of(text);
        match self.cur.last_mut() {
            Some(last) if last.style == style => last.text.push_str(text),
            _ => self.cur.push(Span {
                text: text.to_string(),
                style,
            }),
        }
    }

    /// Word-wrapped text.
    fn text(&mut self, text: &str, style: Style) {
        for (i, word) in text.split(' ').enumerate() {
            let sep = if i > 0 { " " } else { "" };
            let need = width_of(sep) + width_of(word);
            if self.width > 0
                && !self.cur.is_empty()
                && self.cur_len + need > self.width
                && self.cur_len > self.prefix_len()
            {
                self.newline();
                self.push_span(word, style);
            } else {
                self.push_span(sep, style);
                self.push_span(word, style);
            }
        }
    }

    fn prefix_len(&self) -> usize {
        self.prefix.iter().map(|s| width_of(&s.text)).sum()
    }

    fn newline(&mut self) {
        let line = std::mem::take(&mut self.cur);
        self.lines.push(line);
        self.cur_len = 0;
    }

    fn end_block(&mut self) {
        if !self.cur.is_empty() {
            self.newline();
        }
    }

    fn blank(&mut self) {
        self.end_block();
        if self.lines.last().is_some_and(|l| !l.is_empty()) {
            self.lines.push(Vec::new());
        }
    }

    fn flush_table(&mut self) {
        let rows = std::mem::take(&mut self.table);
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut widths = vec![0; cols];
        for r in &rows {
            for (i, c) in r.iter().enumerate() {
                widths[i] = widths[i].max(width_of(c));
            }
        }
        let border = Style {
            kind: Kind::TableBorder,
            dim: true,
            ..Default::default()
        };
        for (ri, r) in rows.iter().enumerate() {
            let mut line: Line = Vec::new();
            for (i, w) in widths.iter().enumerate() {
                line.push(Span {
                    text: if i == 0 { "│ " } else { " │ " }.into(),
                    style: border,
                });
                let c = r.get(i).map(String::as_str).unwrap_or("");
                line.push(Span {
                    text: format!("{c}{}", " ".repeat(w - width_of(c))),
                    style: Style {
                        bold: ri == 0,
                        ..Default::default()
                    },
                });
            }
            line.push(Span {
                text: " │".into(),
                style: border,
            });
            self.lines.push(line);
            if ri == 0 {
                let sep: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                self.lines.push(vec![Span {
                    text: format!("├─{}─┤", sep.join("─┼─")),
                    style: border,
                }]);
            }
        }
    }
}

/// Render `md` into lines wrapped at `width` columns (0 = no wrapping).
pub(crate) fn render(md: &str, width: usize) -> Vec<Line> {
    let mut r = Renderer {
        width,
        ..Default::default()
    };
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for ev in Parser::new_ext(md, opts) {
        match ev {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {}
                Tag::Heading { level, .. } => {
                    r.blank();
                    r.heading = Some(level as u8);
                }
                Tag::BlockQuote(_) => {
                    r.end_block();
                    r.quote += 1;
                    r.prefix.push(Span {
                        text: "│ ".into(),
                        style: Style {
                            kind: Kind::Quote,
                            dim: true,
                            ..Default::default()
                        },
                    });
                }
                Tag::CodeBlock(kind) => {
                    r.blank();
                    r.code_block = true;
                    if let CodeBlockKind::Fenced(lang) = kind
                        && !lang.is_empty()
                    {
                        let st = Style {
                            kind: Kind::CodeBlock,
                            dim: true,
                            ..Default::default()
                        };
                        r.push_span(&lang, st);
                        r.newline();
                    }
                }
                Tag::List(start) => {
                    r.end_block();
                    r.lists.push(start);
                }
                Tag::Item => {
                    r.end_block();
                    let depth = r.lists.len().saturating_sub(1);
                    let marker = match r.lists.last_mut() {
                        Some(Some(n)) => {
                            let m = format!("{n}. ");
                            *n += 1;
                            m
                        }
                        _ => "• ".to_string(),
                    };
                    let indent = "  ".repeat(depth);
                    let st = Style {
                        kind: Kind::ListMarker,
                        ..Default::default()
                    };
                    r.push_span(&format!("{indent}{marker}"), st);
                    r.prefix.push(Span {
                        text: " ".repeat(width_of(&indent) + width_of(&marker)),
                        style: Style::default(),
                    });
                }
                Tag::Emphasis => r.italic += 1,
                Tag::Strong => r.bold += 1,
                Tag::Strikethrough => r.strike += 1,
                Tag::Link { .. } => r.link += 1,
                Tag::Table(_) => r.blank(),
                Tag::TableHead | Tag::TableRow => r.table_row.clear(),
                Tag::TableCell => r.cell = Some(String::new()),
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => r.blank(),
                TagEnd::Heading(_) => {
                    r.heading = None;
                    r.blank();
                }
                TagEnd::BlockQuote(_) => {
                    r.end_block();
                    r.quote -= 1;
                    r.prefix.pop();
                    r.blank();
                }
                TagEnd::CodeBlock => {
                    r.code_block = false;
                    r.blank();
                }
                TagEnd::List(_) => {
                    r.lists.pop();
                    if r.lists.is_empty() {
                        r.blank();
                    }
                }
                TagEnd::Item => {
                    r.end_block();
                    r.prefix.pop();
                }
                TagEnd::Emphasis => r.italic -= 1,
                TagEnd::Strong => r.bold -= 1,
                TagEnd::Strikethrough => r.strike -= 1,
                TagEnd::Link => r.link -= 1,
                TagEnd::TableCell => {
                    let c = r.cell.take().unwrap_or_default();
                    r.table_row.push(c);
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    let row = std::mem::take(&mut r.table_row);
                    r.table.push(row);
                }
                TagEnd::Table => {
                    r.flush_table();
                    r.blank();
                }
                _ => {}
            },
            Event::Text(t) => {
                if let Some(c) = r.cell.as_mut() {
                    c.push_str(&t);
                } else if r.code_block {
                    let st = Style {
                        kind: Kind::CodeBlock,
                        ..Default::default()
                    };
                    let mut parts = t.split('\n').peekable();
                    while let Some(part) = parts.next() {
                        if parts.peek().is_none() && part.is_empty() {
                            break;
                        }
                        r.push_span(part, st);
                        if part.is_empty() && r.cur.is_empty() {
                            r.lines.push(Vec::new());
                        } else {
                            r.newline();
                        }
                    }
                } else {
                    let st = r.style();
                    r.text(&t, st);
                }
            }
            Event::Code(t) => {
                if let Some(c) = r.cell.as_mut() {
                    c.push_str(&t);
                } else {
                    let st = Style {
                        kind: Kind::InlineCode,
                        ..r.style()
                    };
                    r.text(&t, st);
                }
            }
            Event::SoftBreak => {
                if let Some(c) = r.cell.as_mut() {
                    c.push(' ');
                } else {
                    let st = r.style();
                    r.text(" ", st);
                }
            }
            Event::HardBreak => r.newline(),
            Event::Rule => {
                r.end_block();
                let n = if width > 0 { width.min(40) } else { 40 };
                let st = Style {
                    kind: Kind::Rule,
                    dim: true,
                    ..Default::default()
                };
                r.push_span(&"─".repeat(n), st);
                r.newline();
            }
            Event::TaskListMarker(done) => {
                let st = Style {
                    kind: Kind::ListMarker,
                    ..Default::default()
                };
                r.push_span(if done { "[x] " } else { "[ ] " }, st);
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                let st = r.style();
                r.text(h.trim_end_matches('\n'), st);
            }
            _ => {}
        }
    }
    r.end_block();
    while r.lines.last().is_some_and(Vec::is_empty) {
        r.lines.pop();
    }
    r.lines
}

/// SGR codes of a style for a 16-colour terminal.
fn sgr(st: &Style) -> String {
    let mut codes: Vec<&str> = Vec::new();
    if st.bold {
        codes.push("1");
    }
    if st.dim {
        codes.push("2");
    }
    if st.italic {
        codes.push("3");
    }
    if st.underline {
        codes.push("4");
    }
    if st.strike {
        codes.push("9");
    }
    codes.push(match st.kind {
        Kind::Heading(_) => "33",
        Kind::InlineCode | Kind::CodeBlock => "36",
        Kind::Link => "34",
        Kind::ListMarker => "33",
        _ => "",
    });
    codes.retain(|c| !c.is_empty());
    codes.join(";")
}

/// Lines as ANSI text (REPL). `color: false` yields plain text.
pub(crate) fn to_ansi(lines: &[Line], color: bool) -> String {
    let mut out = String::new();
    for line in lines {
        for span in line {
            let code = if color {
                sgr(&span.style)
            } else {
                String::new()
            };
            if code.is_empty() {
                out.push_str(&span.text);
            } else {
                out.push_str(&format!("\x1b[{code}m{}\x1b[0m", span.text));
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_lists_code_and_wrap() {
        let md = "# Title\n\nSome **bold** text that wraps here.\n\n- one\n- two\n\n```rust\nfn x() {}\n```\n";
        let lines = render(md, 20);
        let plain = to_ansi(&lines, false);
        assert_eq!(
            plain,
            "Title\n\nSome bold text that\nwraps here.\n\n• one\n• two\n\nrust\nfn x() {}\n"
        );
        assert_eq!(lines[0][0].style.kind, Kind::Heading(1));
        let bold = lines[2].iter().find(|s| s.text == "bold").unwrap();
        assert!(bold.style.bold);
        assert_eq!(lines.last().unwrap()[0].style.kind, Kind::CodeBlock);
    }

    #[test]
    fn ordered_list_continuation_indent_and_table() {
        let lines = render(
            "1. alpha beta gamma\n2. b\n\n| a | bb |\n|---|---|\n| 1 | 2 |\n",
            12,
        );
        let plain = to_ansi(&lines, false);
        assert!(
            plain.starts_with("1. alpha\n   beta\n   gamma\n2. b\n"),
            "{plain}"
        );
        assert!(plain.contains("│ a │ bb │"), "{plain}");
        assert!(plain.contains("│ 1 │ 2  │"), "{plain}");
    }

    #[test]
    fn ansi_has_codes_only_when_coloured() {
        let lines = render("`x`", 0);
        assert_eq!(to_ansi(&lines, true), "\x1b[36mx\x1b[0m\n");
        assert_eq!(to_ansi(&lines, false), "x\n");
    }
}
