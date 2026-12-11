//! Rendering: transcript, tool panels, prompts, completion popup, session switcher, status bar.

use super::keys::Input;
use super::state::{App, Approval, Clarify, Entry, Prompt, Sessions, Tool, ToolState};
use super::theme::Theme;
use crate::markdown;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};

const BRAILLE: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Reasoning rows shown when `display.reasoning_full` is off.
const REASONING_TAIL: usize = 6;
/// `CMD_PREVIEW_LINES`.
const CMD_PREVIEW_LINES: usize = 10;
const MAX_INPUT_LINES: usize = 8;
const MAX_COMPLETIONS: usize = 8;

/// Draw one frame. `tick` animates spinners.
pub fn draw(f: &mut Frame, app: &App, input: &Input, theme: &Theme, tick: usize) {
    let area = f.area();
    let width = area.width.max(1);
    let bottom: Vec<Line<'static>> = match app.prompts.first() {
        Some(Prompt::Approval(a)) => approval_lines(a, theme, width),
        Some(Prompt::Clarify(c)) => clarify_lines(c, app, theme),
        None => Vec::new(),
    };
    let input_rows = if bottom.is_empty() {
        1 + input
            .composer
            .text
            .split('\n')
            .count()
            .clamp(1, MAX_INPUT_LINES) as u16
    } else {
        let h = Paragraph::new(bottom.clone())
            .wrap(Wrap { trim: false })
            .line_count(width.saturating_sub(4)) as u16
            + 2;
        h.min(area.height / 2).max(3)
    };
    let todos = todo_lines(app, theme);
    let dock = dock_lines(app, theme, tick);
    let [transcript, dock_area, todo_area, input_area, status_area] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(dock.len() as u16),
        Constraint::Length(todos.len() as u16),
        Constraint::Length(input_rows),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_transcript(f, app, theme, transcript, tick);
    f.render_widget(Paragraph::new(dock), dock_area);
    f.render_widget(Paragraph::new(todos), todo_area);
    if bottom.is_empty() {
        draw_composer(f, input, theme, input_area);
        draw_completions(f, input, theme, transcript, input_area);
    } else {
        let block = Block::bordered()
            .border_type(BorderType::Double)
            .border_style(Style::from(match app.prompts.first() {
                Some(Prompt::Approval(_)) => theme.warn,
                _ => theme.input_rule,
            }));
        f.render_widget(
            Paragraph::new(bottom)
                .block(block)
                .wrap(Wrap { trim: false }),
            input_area,
        );
    }
    f.render_widget(
        Paragraph::new(status_line(app, theme, width, tick)),
        status_area,
    );
    if let Some(s) = &app.sessions {
        draw_sessions(f, s, theme, area);
    }
}

fn spinner(theme: &Theme, tick: usize) -> String {
    let faces = theme
        .skin
        .spinner
        .get("thinking_faces")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty());
    match faces {
        Some(a) => a[(tick / 4) % a.len()].as_str().unwrap_or("").to_string(),
        None => BRAILLE[tick % BRAILLE.len()].to_string(),
    }
}

/// Lines of one transcript entry.
pub fn entry_lines(
    e: &Entry,
    app: &App,
    theme: &Theme,
    width: u16,
    tick: usize,
) -> Vec<Line<'static>> {
    let w = width as usize;
    match e {
        Entry::User(text) => {
            let sym = theme.prompt_symbol.clone();
            let pad = " ".repeat(sym.chars().count());
            text.split('\n')
                .enumerate()
                .map(|(i, l)| {
                    let head = if i == 0 { sym.clone() } else { pad.clone() };
                    Line::from(vec![
                        Span::styled(head, Style::from(theme.label).add_modifier(Modifier::BOLD)),
                        Span::styled(l.to_string(), Style::default().add_modifier(Modifier::BOLD)),
                    ])
                })
                .collect()
        }
        Entry::Assistant { text, streaming } => {
            let mut out: Vec<Line<'static>> = markdown::render(text, w)
                .into_iter()
                .map(|l| {
                    Line::from(
                        l.into_iter()
                            .map(|s| Span::styled(s.text, theme.markdown(s.style)))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            if *streaming {
                let cursor = Span::styled("▍", theme.response_border);
                match out.last_mut() {
                    Some(l) => l.spans.push(cursor),
                    None => out.push(Line::from(cursor)),
                }
            }
            out
        }
        Entry::Reasoning { text, streaming } => {
            if !app.show_reasoning {
                return Vec::new();
            }
            let st = Style::from(theme.dim).add_modifier(Modifier::ITALIC);
            let lines: Vec<&str> = text.trim_end().split('\n').collect();
            let skip = if app.reasoning_full {
                0
            } else {
                lines.len().saturating_sub(REASONING_TAIL)
            };
            let head = if *streaming {
                "thinking…"
            } else {
                "thinking"
            };
            let mut out = vec![Line::from(Span::styled(format!("💭 {head}"), st))];
            if skip > 0 {
                out.push(Line::from(Span::styled(
                    format!("│ … {skip} more lines"),
                    st,
                )));
            }
            out.extend(
                lines[skip..]
                    .iter()
                    .map(|l| Line::from(Span::styled(format!("│ {l}"), st))),
            );
            out
        }
        Entry::Tool(t) => tool_lines(t, theme, tick),
        Entry::System(text) => text
            .split('\n')
            .map(|l| Line::from(Span::styled(l.to_string(), theme.dim)))
            .collect(),
        Entry::Error(text) => text
            .split('\n')
            .enumerate()
            .map(|(i, l)| {
                let head = if i == 0 { "✗ " } else { "  " };
                Line::from(Span::styled(format!("{head}{l}"), theme.error))
            })
            .collect(),
    }
}

/// A tool panel: `┊ ✓ name preview  1.2s`, then progress or summary.
pub fn tool_lines(t: &Tool, theme: &Theme, tick: usize) -> Vec<Line<'static>> {
    let prefix = theme.skin.tool_prefix.clone();
    let (glyph, gstyle) = match t.state {
        ToolState::Running => (BRAILLE[tick % BRAILLE.len()].to_string(), theme.accent),
        ToolState::Done => ("✓".to_string(), theme.ok),
        ToolState::Failed => ("✗".to_string(), theme.error),
    };
    let mut head = vec![
        Span::styled(format!("{prefix} "), theme.dim),
        Span::styled(glyph, gstyle),
        Span::raw(" "),
    ];
    if let Some(e) = theme.skin.tool_emoji(&t.name) {
        head.push(Span::raw(format!("{e} ")));
    }
    head.push(Span::styled(
        t.name.clone(),
        Style::from(theme.label).add_modifier(Modifier::BOLD),
    ));
    if !t.preview.is_empty() {
        head.push(Span::styled(format!(" {}", t.preview), theme.dim));
    }
    if let Some(d) = t.duration_s {
        head.push(Span::styled(format!("  {d:.1}s"), theme.dim));
    }
    let mut out = vec![Line::from(head)];
    let detail = match t.state {
        ToolState::Running => t.progress.as_deref(),
        _ => t.summary.as_deref(),
    };
    if let Some(d) = detail.filter(|d| !d.is_empty()) {
        out.extend(d.lines().map(|l| {
            Line::from(vec![
                Span::styled(format!("{prefix}   "), theme.dim),
                Span::styled(l.to_string(), theme.dim),
            ])
        }));
    }
    out
}

fn draw_transcript(f: &mut Frame, app: &App, theme: &Theme, area: Rect, tick: usize) {
    let (w, h) = (area.width.max(1), area.height as usize);
    let need = h + app.scroll;
    // Walk back from the newest entry only as far as the viewport needs.
    let mut chunks: Vec<Vec<Line<'static>>> = Vec::new();
    let mut total = 0usize;
    let mut exhausted = true;
    let mut prev_tool = false;
    for (i, e) in app.entries.iter().enumerate().rev() {
        if total >= need {
            exhausted = false;
            break;
        }
        let mut lines = entry_lines(e, app, theme, w, tick);
        if lines.is_empty() {
            continue;
        }
        let is_tool = matches!(e, Entry::Tool(_));
        // Blank line between entries; consecutive tool panels stay compact.
        if !(is_tool && prev_tool) && i + 1 < app.entries.len() {
            lines.push(Line::default());
        }
        prev_tool = is_tool;
        total += Paragraph::new(lines.clone())
            .wrap(Wrap { trim: false })
            .line_count(w);
        chunks.push(lines);
    }
    app.max_scroll.set(if exhausted {
        total.saturating_sub(h)
    } else {
        app.scroll + h
    });
    let scroll = app.scroll.min(app.max_scroll.get());
    let top = total.saturating_sub(h + scroll);
    let lines: Vec<Line<'static>> = chunks.into_iter().rev().flatten().collect();
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((top.min(u16::MAX as usize) as u16, 0)),
        area,
    );
}

fn draw_composer(f: &mut Frame, input: &Input, theme: &Theme, area: Rect) {
    let [rule, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    f.render_widget(
        Paragraph::new(Span::styled(
            "─".repeat(rule.width as usize),
            theme.input_rule,
        )),
        rule,
    );
    let sym = theme.prompt_symbol.clone();
    let pad = " ".repeat(sym.chars().count());
    let (row, col) = input.composer.cursor_pos();
    let first = row.saturating_sub(body.height as usize - 1);
    let lines: Vec<Line> = input
        .composer
        .text
        .split('\n')
        .enumerate()
        .skip(first)
        .map(|(i, l)| {
            let head = if i == 0 { sym.clone() } else { pad.clone() };
            Line::from(vec![
                Span::styled(head, Style::from(theme.prompt).add_modifier(Modifier::BOLD)),
                Span::raw(l.to_string()),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), body);
    let line = input.composer.text.split('\n').nth(row).unwrap_or("");
    let before: String = line.chars().take(col).collect();
    let x = body.x + (Span::raw(pad).width() + Span::raw(before).width()) as u16;
    let y = body.y + (row - first) as u16;
    f.set_cursor_position((x.min(body.right().saturating_sub(1)), y));
}

fn draw_completions(f: &mut Frame, input: &Input, theme: &Theme, above: Rect, input_area: Rect) {
    if input.completions.is_empty() {
        return;
    }
    let n = input.completions.len();
    let rows = n.min(MAX_COMPLETIONS);
    let start = input.comp_idx.saturating_sub(rows - 1);
    let name_w = input
        .completions
        .iter()
        .map(|c| Span::raw(c.display.as_str()).width())
        .max()
        .unwrap_or(0);
    let width = (input_area.width as usize).min(name_w + 2 + 60) as u16;
    let h = (rows as u16).min(above.height);
    let area = Rect::new(input_area.x, input_area.y.saturating_sub(h), width, h);
    let lines: Vec<Line> = input
        .completions
        .iter()
        .enumerate()
        .skip(start)
        .take(rows)
        .map(|(i, c)| {
            let cur = i == input.comp_idx;
            let (bg, meta_bg) = if cur {
                (theme.menu_current_bg, theme.menu_meta_current_bg)
            } else {
                (theme.menu_bg, theme.menu_meta_bg)
            };
            let name_fg = if cur { theme.title } else { theme.text };
            let meta_fg = if cur { theme.label } else { theme.dim };
            let pad = name_w.saturating_sub(Span::raw(c.display.as_str()).width());
            Line::from(vec![
                Span::styled(
                    format!(" {}{} ", c.display, " ".repeat(pad)),
                    Style::default().bg(bg).fg(name_fg),
                ),
                Span::styled(
                    format!("{} ", c.meta),
                    Style::default().bg(meta_bg).fg(meta_fg),
                ),
            ])
        })
        .collect();
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme.menu_bg)),
        area,
    );
}

/// Wrap by characters (approval command preview).
fn wrap_chars(s: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars
        .chunks(width.max(1))
        .map(|c| c.iter().collect())
        .collect()
}

/// Approval panel body (`ApprovalPrompt`).
pub fn approval_lines(a: &Approval, theme: &Theme, width: u16) -> Vec<Line<'static>> {
    let inner = (width as usize).saturating_sub(8).max(20);
    let raw: Vec<String> = a
        .command
        .split('\n')
        .flat_map(|l| wrap_chars(l, inner))
        .collect();
    let pages = raw.len().div_ceil(CMD_PREVIEW_LINES).max(1);
    let start = (a.page % pages) * CMD_PREVIEW_LINES;
    let end = (start + CMD_PREVIEW_LINES).min(raw.len());
    let mut title = "⚠ approval required".to_string();
    if !a.description.is_empty() {
        title.push_str(&format!(" · {}", a.description));
    }
    let mut out = vec![Line::from(Span::styled(
        title,
        Style::from(theme.warn).add_modifier(Modifier::BOLD),
    ))];
    out.extend(raw[start..end].iter().map(|l| {
        Line::from(Span::styled(
            format!(" {}", if l.is_empty() { " " } else { l }),
            theme.text,
        ))
    }));
    if pages > 1 {
        let (end_mark, action) = if end < raw.len() {
            ("", "see the rest before choosing")
        } else {
            (" (end)", "go back to the top")
        };
        out.push(Line::from(Span::styled(
            format!(
                " lines {}–{end} of {}{end_mark} · press v to {action}",
                start + 1,
                raw.len()
            ),
            theme.warn,
        )));
    }
    out.push(Line::default());
    for (i, o) in a.rows.iter().enumerate() {
        let sel = i == a.selected;
        let label = match *o {
            "once" => "Allow once",
            "session" => "Allow this session",
            "always" => "Always allow",
            "deny" => "Deny",
            _ => "No, and tell Hermes what to do instead",
        };
        out.push(Line::from(Span::styled(
            format!("{}{}. {label}", if sel { "▸ " } else { "  " }, i + 1),
            chip(theme, sel),
        )));
    }
    if let Some(buf) = &a.telling {
        out.push(Line::from(vec![
            Span::styled("  > ", theme.label),
            Span::styled(buf.clone(), theme.text),
        ]));
    }
    let hint = if a.telling.is_some() {
        "type what Hermes should do instead · Enter deny and send · Esc back".to_string()
    } else {
        format!(
            "↑/↓ select · Enter confirm · 1-{} quick pick · Esc/Ctrl+C deny",
            a.rows.len()
        )
    };
    out.push(Line::from(Span::styled(hint, theme.dim)));
    out
}

fn chip(theme: &Theme, selected: bool) -> Style {
    if selected {
        Style::from(theme.title).add_modifier(Modifier::BOLD)
    } else {
        theme.dim.into()
    }
}

/// Clarify panel body (`ClarifyPrompt`; one question per pending prompt).
pub fn clarify_lines(q: &Clarify, app: &App, theme: &Theme) -> Vec<Line<'static>> {
    let total = app
        .prompts
        .iter()
        .filter(|p| matches!(p, Prompt::Clarify(_)))
        .count();
    let count = if total == 1 {
        "1 question".to_string()
    } else {
        format!("{total} questions")
    };
    let mut out = vec![
        Line::from(vec![
            Span::styled(
                "ask",
                Style::from(theme.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {count}"),
                Style::from(theme.text).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            format!("▸ {}", q.question),
            Style::from(theme.text).add_modifier(Modifier::BOLD),
        )),
    ];
    if q.typing.is_some() || q.choices.is_empty() {
        out.push(Line::from(vec![
            Span::styled("  > ", theme.label),
            Span::styled(q.typing.clone().unwrap_or_default(), theme.text),
        ]));
    } else {
        let other = "Other (type your answer)".to_string();
        for (i, c) in q.choices.iter().chain(std::iter::once(&other)).enumerate() {
            let sel = i == q.selected;
            let mark = if q.multi && i < q.choices.len() {
                if q.picked.contains(c) { "[x] " } else { "[ ] " }
            } else {
                ""
            };
            out.push(Line::from(Span::styled(
                format!("  {}{mark}{}. {c}", if sel { "▸ " } else { "  " }, i + 1),
                chip(theme, sel),
            )));
        }
    }
    let enter = if total == 1 {
        "confirm and continue"
    } else {
        "lock answer"
    };
    let hint = if q.typing.is_some() {
        format!("Enter {enter} · Esc back")
    } else {
        let base = format!(
            "↑/↓ select · Enter {enter} · Tab/Shift+Tab switch question · Esc/Ctrl+C cancel"
        );
        if q.multi {
            format!("Space toggle · {base}")
        } else {
            base
        }
    };
    out.push(Line::from(Span::styled(
        format!("0/{total} answered · {hint}"),
        theme.dim,
    )));
    out
}

fn todo_lines(app: &App, theme: &Theme) -> Vec<Line<'static>> {
    fn status(t: &serde_json::Value) -> &str {
        t["status"].as_str().unwrap_or("pending")
    }
    if app.todos.iter().all(|t| status(t) == "completed") {
        return Vec::new();
    }
    app.todos
        .iter()
        .take(6)
        .map(|t| {
            let (mark, st) = match status(t) {
                "completed" => ("☑", theme.ok),
                "in_progress" => ("◐", theme.accent),
                "cancelled" => ("☒", theme.dim),
                _ => ("☐", theme.dim),
            };
            Line::from(vec![
                Span::styled(format!(" {mark} "), st),
                Span::raw(t["content"].as_str().unwrap_or("").to_string()),
            ])
        })
        .collect()
}

fn dock_lines(app: &App, theme: &Theme, tick: usize) -> Vec<Line<'static>> {
    if !app.show_dock {
        return Vec::new();
    }
    let active: Vec<_> = app.active_subagents().take(4).collect();
    if active.is_empty() {
        return Vec::new();
    }
    let mut out = vec![Line::from(Span::styled(
        format!("agents ({})", app.active_subagents().count()),
        Style::from(theme.label).add_modifier(Modifier::BOLD),
    ))];
    out.extend(active.into_iter().map(|a| {
        Line::from(vec![
            Span::styled(format!(" {} ", BRAILLE[tick % BRAILLE.len()]), theme.accent),
            Span::raw(a.goal.clone()),
            Span::styled(
                if a.last.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", a.last.lines().next().unwrap_or(""))
                },
                theme.dim,
            ),
        ])
    }));
    out
}

/// Compact token count (`compactNumber`: `950`, `12.3k`, `1.2M`).
pub fn compact_number(n: u64) -> String {
    // ponytail: Intl compact notation approximated (one decimal, k/M/B); locale digits out.
    let f = |v: f64, s: &str| {
        let t = format!("{v:.1}");
        format!("{}{s}", t.strip_suffix(".0").unwrap_or(&t))
    };
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => f(n as f64 / 1e3, "k"),
        1_000_000..=999_999_999 => f(n as f64 / 1e6, "M"),
        _ => f(n as f64 / 1e9, "B"),
    }
}

/// Status rule: `─ status │ model │ ctx bar pct │ $cost        title`.
pub fn status_line(app: &App, theme: &Theme, width: u16, tick: usize) -> Line<'static> {
    let bg = Style::default().bg(theme.status_bg);
    let sep = || Span::styled(" │ ", bg.fg(theme.status_dim));
    let mut spans = vec![Span::styled("─ ", bg.fg(theme.status_dim))];
    if app.running {
        let verb = if app.status.is_empty() {
            "running…".to_string()
        } else {
            app.status.clone()
        };
        spans.push(Span::styled(
            format!("{} {verb}", spinner(theme, tick)),
            bg.fg(theme.status_strong),
        ));
    } else {
        spans.push(Span::styled("ready", bg.fg(theme.status_text)));
    }
    if !app.model.is_empty() {
        spans.push(sep());
        spans.push(Span::styled(
            app.model.clone(),
            bg.fg(theme.status_strong).add_modifier(Modifier::BOLD),
        ));
    }
    let u = &app.usage;
    let pct = u.context_percent();
    let compact = width < 72;
    let ctx = if u.context_max > 0 {
        if compact {
            format!("{} tok", compact_number(u.context_used))
        } else {
            format!(
                "{}/{}",
                compact_number(u.context_used),
                compact_number(u.context_max)
            )
        }
    } else if u.total > 0 {
        format!("{} tok", compact_number(u.total))
    } else {
        String::new()
    };
    if !ctx.is_empty() {
        spans.push(sep());
        spans.push(Span::styled(ctx, bg.fg(theme.status_text)));
    }
    if let (Some(p), false) = (pct, compact) {
        let filled = ((p as f64 / 100.0) * 10.0).round() as usize;
        spans.push(Span::styled(
            format!(" {}{} {p}%", "█".repeat(filled), "░".repeat(10 - filled)),
            bg.fg(theme.ctx_color(pct)),
        ));
    }
    if u.compressions > 0 {
        spans.push(sep());
        spans.push(Span::styled(
            format!("⇣{}", u.compressions),
            bg.fg(theme.status_dim),
        ));
    }
    if let Some(c) = u.cost_usd.filter(|c| *c > 0.0) {
        spans.push(sep());
        spans.push(Span::styled(format!("${c:.4}"), bg.fg(theme.status_dim)));
    }
    let used: usize = spans.iter().map(Span::width).sum();
    let title = if app.title.is_empty() {
        String::new()
    } else {
        format!(" {} ", app.title)
    };
    let tw = Span::raw(title.as_str()).width();
    let fill = (width as usize).saturating_sub(used + tw);
    if fill > 0 && !title.is_empty() {
        spans.push(Span::styled(" ".repeat(fill), bg));
        spans.push(Span::styled(
            title,
            Style::default()
                .bg(theme.status_strong)
                .fg(theme.status_bg)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        spans.push(Span::styled(
            " ".repeat((width as usize).saturating_sub(used)),
            bg,
        ));
    }
    Line::from(spans)
}

fn draw_sessions(f: &mut Frame, s: &Sessions, theme: &Theme, area: Rect) {
    let w = area.width.saturating_sub(4).min(100);
    let h = area.height.saturating_sub(4).min(24);
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let rows = s.visible();
    let list_h = (h as usize).saturating_sub(4);
    let start = s.selected.saturating_sub(list_h.saturating_sub(1));
    let mut lines = vec![Line::from(vec![
        Span::styled("filter: ", theme.label),
        Span::raw(s.query.clone()),
    ])];
    if rows.is_empty() {
        lines.push(Line::from(Span::styled("no sessions", theme.dim)));
    }
    for (i, r) in rows.iter().enumerate().skip(start).take(list_h) {
        let sel = i == s.selected;
        let name = if r.title.is_empty() {
            r.id.clone()
        } else {
            r.title.clone()
        };
        let mut spans = vec![
            Span::styled(
                format!(
                    "{}{}{name}",
                    if sel { "▸ " } else { "  " },
                    if r.running { "● " } else { "" }
                ),
                chip(theme, sel),
            ),
            Span::styled(
                format!("  · {} msgs · {}", r.message_count, r.source),
                theme.dim,
            ),
        ];
        if !r.preview.is_empty() {
            spans.push(Span::styled(
                format!(" · {}", r.preview.lines().next().unwrap_or("")),
                Style::from(theme.dim).add_modifier(Modifier::ITALIC),
            ));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(Span::styled(
        "↑/↓ select · Enter resume · type to filter · Esc close",
        theme.dim,
    )));
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(Span::styled(" sessions ", theme.title))
                .border_style(theme.input_rule),
        ),
        rect,
    );
}
