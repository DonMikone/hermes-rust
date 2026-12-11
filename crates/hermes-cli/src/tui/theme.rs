//! Skin palette → ratatui styles.

use crate::markdown::{Kind, Style as MdStyle};
use crate::skin::{Skin, parse_hex};
use ratatui::style::{Color, Modifier, Style};

/// Resolved colors and glyphs of the active skin.
#[derive(Debug, Clone)]
pub struct Theme {
    pub skin: Skin,
    pub prompt: Color,
    pub input_rule: Color,
    pub title: Color,
    pub text: Color,
    pub dim: Color,
    pub label: Color,
    pub warn: Color,
    pub error: Color,
    pub ok: Color,
    pub accent: Color,
    pub status_bg: Color,
    pub status_text: Color,
    pub status_strong: Color,
    pub status_dim: Color,
    pub status_good: Color,
    pub status_warn: Color,
    pub status_bad: Color,
    pub status_critical: Color,
    pub menu_bg: Color,
    pub menu_current_bg: Color,
    pub menu_meta_bg: Color,
    pub menu_meta_current_bg: Color,
    pub response_border: Color,
    pub prompt_symbol: String,
}

/// `#rrggbb` → RGB; empty or invalid → the terminal default.
pub fn color(hex: &str) -> Color {
    parse_hex(hex).map_or(Color::Reset, |(r, g, b)| Color::Rgb(r, g, b))
}

impl Theme {
    /// `_STYLE_PALETTE` resolution (`get_prompt_toolkit_style_overrides`): a missing key falls
    /// back to an earlier resolved color or the upstream literal.
    pub fn new(skin: Skin) -> Theme {
        let c = |key: &str, fallback: Color| {
            if skin.colors.contains_key(key) {
                color(&skin.color(key, ""))
            } else {
                fallback
            }
        };
        let title = c("banner_title", color("#FFD700"));
        let text = c("banner_text", color("#FFF8DC"));
        let dim = c("banner_dim", color("#555555"));
        let warn = c("ui_warn", color("#FF8C00"));
        let error = c("ui_error", color("#FF6B6B"));
        let ok = c("ui_ok", color("#8FBC8F"));
        let accent = c("banner_accent", warn);
        let menu_bg = c("completion_menu_bg", color("#1a1a2e"));
        let menu_current_bg = c("completion_menu_current_bg", color("#333355"));
        Theme {
            prompt: c("prompt", Color::Reset),
            input_rule: c("input_rule", color("#CD7F32")),
            label: c("ui_label", title),
            status_bg: c("status_bar_bg", color("#1a1a2e")),
            status_text: c("status_bar_text", text),
            status_strong: c("status_bar_strong", title),
            status_dim: c("status_bar_dim", dim),
            status_good: c("status_bar_good", ok),
            status_warn: c("status_bar_warn", warn),
            status_bad: c("status_bar_bad", accent),
            status_critical: c("status_bar_critical", error),
            menu_meta_bg: c("completion_menu_meta_bg", menu_bg),
            menu_meta_current_bg: c("completion_menu_meta_current_bg", menu_current_bg),
            response_border: c("response_border", title),
            prompt_symbol: skin.prompt_symbol(),
            title,
            text,
            dim,
            warn,
            error,
            ok,
            accent,
            menu_bg,
            menu_current_bg,
            skin,
        }
    }

    /// Markdown span style. Body text keeps the terminal foreground (readable on any
    /// background), like upstream's `input-area`.
    pub fn markdown(&self, s: MdStyle) -> Style {
        let mut st = match s.kind {
            Kind::Text => Style::default(),
            Kind::Heading(_) => Style::default().fg(self.title).add_modifier(Modifier::BOLD),
            Kind::InlineCode | Kind::CodeBlock => Style::default().fg(self.accent),
            Kind::Link => Style::default()
                .fg(self.label)
                .add_modifier(Modifier::UNDERLINED),
            Kind::Quote => Style::default().fg(self.dim).add_modifier(Modifier::ITALIC),
            Kind::ListMarker => Style::default().fg(self.label),
            Kind::Rule | Kind::TableBorder => Style::default().fg(self.dim),
        };
        for (on, m) in [
            (s.bold, Modifier::BOLD),
            (s.italic, Modifier::ITALIC),
            (s.underline, Modifier::UNDERLINED),
            (s.strike, Modifier::CROSSED_OUT),
            (s.dim, Modifier::DIM),
        ] {
            if on {
                st = st.add_modifier(m);
            }
        }
        st
    }

    /// Context-bar color (`ctxBarColor`).
    pub fn ctx_color(&self, pct: Option<u64>) -> Color {
        match pct {
            None => self.status_dim,
            Some(p) if p >= 95 => self.status_critical,
            Some(p) if p > 80 => self.status_bad,
            Some(p) if p >= 50 => self.status_warn,
            Some(_) => self.status_good,
        }
    }
}
