//! Markdown → Slack mrkdwn: port of upstream `SlackAdapter.format_message` and
//! `_wrap_markdown_tables` (`plugins/platforms/slack/adapter.py`).

use fancy_regex::{Captures, Regex};
use std::sync::LazyLock;
use unicode_width::UnicodeWidthChar;

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}

re!(
    SPECIAL_MENTION,
    r"(?i)<!(?:everyone|channel|here)(?:\|[^>\n]*)?>"
);
re!(
    TABLE_SEPARATOR,
    r"^\s*\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*){1,}\|?\s*$"
);
re!(HTML_ENTITY, r"&(amp|lt|gt);");
re!(FENCE_LANG, r"\A```[^\s`]+[ \t]*(\r?\n)");
re!(BOLD_INNER, r"\*\*(.+?)\*\*");
re!(P_FENCE, r"(```(?:[^\n]*\n)?[\s\S]*?```)");
re!(P_CODE, r"(`[^`]+`)");
re!(
    P_LINK,
    r"(?<!!)\[([^\]]+)\]\(([^()]*(?:\([^()]*\)[^()]*)*)\)"
);
re!(P_ENTITY, r"(<(?:[@#!]|(?:https?|mailto|tel):)[^>\n]+>)");
re!(P_QUOTE, r"(?m)^(>+\s)");
re!(P_HEADER, r"(?m)^#{1,6}\s+(.+)$");
re!(P_BOLD_ITALIC, r"\*\*\*(.+?)\*\*\*");
re!(P_ITALIC, r"(?<!\*)\*(\S(?:[^*\n]*?\S)?)\*(?!\*)");
re!(P_STRIKE, r"~~(.+?)~~");

fn sub(re: &Regex, text: &str, mut f: impl FnMut(&Captures<str>) -> String) -> String {
    re.replace_all(text, |c: &Captures<str>| f(c)).into_owned()
}

/// Upstream `_disp_width`: East-Asian Wide / Full-width chars count as 2.
fn disp_width(s: &str) -> usize {
    s.chars()
        .map(|c| if c.width() == Some(2) { 2 } else { 1 })
        .sum()
}

fn is_table_row(line: &str) -> bool {
    let s = line.trim();
    !s.is_empty() && s.contains('|')
}

fn split_table_row(line: &str) -> Vec<String> {
    let s = line.trim();
    let s = s.strip_prefix('|').unwrap_or(s);
    let s = s.strip_suffix('|').unwrap_or(s);
    s.split('|').map(|c| c.trim().to_owned()).collect()
}

fn align_table(rows: &[&str]) -> Vec<String> {
    let mut parsed: Vec<Vec<String>> = rows.iter().map(|r| split_table_row(r)).collect();
    let n = parsed.iter().map(Vec::len).max().unwrap_or(0);
    for r in &mut parsed {
        r.resize(n, String::new());
    }
    parsed[1] = vec!["---".into(); n];
    let widths: Vec<usize> = (0..n)
        .map(|c| parsed.iter().map(|r| disp_width(&r[c])).max().unwrap_or(0))
        .collect();
    parsed
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let cells: Vec<String> = (0..n)
                .map(|c| {
                    if idx == 1 {
                        "-".repeat(widths[c])
                    } else {
                        let pad = widths[c].saturating_sub(disp_width(&row[c]));
                        format!("{}{}", row[c], " ".repeat(pad))
                    }
                })
                .collect();
            format!("| {} |", cells.join(" | "))
        })
        .collect()
}

/// Upstream `_wrap_markdown_tables`: wrap GFM pipe tables in ``` fences with columns aligned to
/// display width; tables already inside fences are left alone.
pub fn wrap_markdown_tables(text: &str) -> String {
    if text.is_empty() || !text.contains('|') || !text.contains('-') {
        return text.to_owned();
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_fence = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence
            && line.contains('|')
            && i + 1 < lines.len()
            && TABLE_SEPARATOR.is_match(lines[i + 1]).unwrap_or(false)
        {
            let mut j = i + 2;
            while j < lines.len() && is_table_row(lines[j]) {
                j += 1;
            }
            out.push("```".into());
            out.extend(align_table(&lines[i..j]));
            out.push("```".into());
            i = j;
            continue;
        }
        out.push(line.to_owned());
        i += 1;
    }
    out.join("\n")
}

/// Upstream `SlackAdapter.format_message`: standard markdown → Slack mrkdwn. Tables are fenced
/// first; code is protected from later passes; broadcast mentions are escaped so output can't
/// ping @channel.
pub fn format_message(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let content = wrap_markdown_tables(content);
    let mut ph: Vec<String> = Vec::new();
    let mut stash = |v: String| {
        ph.push(v);
        format!("\x00SL{}\x00", ph.len() - 1)
    };

    let mut text = sub(&SPECIAL_MENTION, &content, |m| {
        m[0].replacen('<', "&lt;", 1)
    });
    let src = text.clone();
    text = sub(&P_FENCE, &src, |m| {
        let whole = m.get(0).unwrap();
        let mut block = whole.as_str().to_owned();
        if whole.start() == 0 || src.as_bytes()[whole.start() - 1] == b'\n' {
            block = FENCE_LANG.replace(&block, "```$1").into_owned();
        }
        stash(block)
    });
    text = sub(&P_CODE, &text, |m| stash(m[0].to_owned()));
    text = sub(&P_LINK, &text, |m| {
        let mut url = m[2].trim();
        if url.starts_with('<') && url.ends_with('>') && url.len() >= 2 {
            url = url[1..url.len() - 1].trim();
        }
        stash(format!("<{url}|{}>", &m[1]))
    });
    text = sub(&P_ENTITY, &text, |m| stash(m[1].to_owned()));
    text = sub(&P_QUOTE, &text, |m| stash(m[0].to_owned()));
    text = sub(&HTML_ENTITY, &text, |m| {
        match &m[1] {
            "amp" => "&",
            "lt" => "<",
            _ => ">",
        }
        .to_owned()
    });
    text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    text = sub(&P_HEADER, &text, |m| {
        let inner = BOLD_INNER.replace_all(m[1].trim(), "$1");
        stash(format!("*{inner}*"))
    });
    text = sub(&P_BOLD_ITALIC, &text, |m| stash(format!("*_{}_*", &m[1])));
    text = sub(&BOLD_INNER, &text, |m| {
        // Slack misses a closing * after a non-word char; insert U+200B before it.
        let inner = &m[1];
        let zw = match inner.chars().last() {
            Some(c) if !(c.is_alphanumeric() || c == '_') => "\u{200b}",
            _ => "",
        };
        stash(format!("*{inner}{zw}*"))
    });
    text = sub(&P_ITALIC, &text, |m| stash(format!("_{}_", &m[1])));
    text = sub(&P_STRIKE, &text, |m| stash(format!("~{}~", &m[1])));
    for (i, v) in ph.iter().enumerate().rev() {
        text = text.replace(&format!("\x00SL{i}\x00"), v);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutralizes_broadcasts_and_fences_cjk_tables() {
        assert_eq!(
            format_message("<!here> **ok!** | a | b |\n|-|-|\n| 漢 | x |"),
            "```\n| &lt;!here> **ok!** | a   | b   |\n| --------------- | --- | --- |\n| 漢              | x   |     |\n```"
        );
        assert_eq!(format_message("**done!**"), "*done!\u{200b}*");
    }
}
