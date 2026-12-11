//! Skin engine (upstream `hermes_cli/skin_engine.py`): built-in skins, user skins from
//! `<home>/skins/<name>.yaml`, `display.skin`, and the palette every surface paints with.
//!
//! The built-in table is `skins.json`, dumped from upstream @ pin with
//! `python -c "import json; from hermes_cli.skin_engine import _BUILTIN_SKINS as s; print(json.dumps(s, ensure_ascii=False))"`.

use serde_json::{Map, Value};
use std::path::Path;
use std::sync::LazyLock;

const DEFAULT_TOOL_PREFIX: &str = "┊";

static BUILTINS: LazyLock<Map<String, Value>> =
    LazyLock::new(|| serde_json::from_str(include_str!("skins.json")).expect("skins.json"));

/// A resolved skin (`SkinConfig`).
#[derive(Debug, Clone, PartialEq)]
pub struct Skin {
    pub name: String,
    pub description: String,
    /// Default colors merged under this skin's `colors`.
    pub colors: Map<String, Value>,
    pub light_colors: Map<String, Value>,
    pub dark_colors: Map<String, Value>,
    pub spinner: Map<String, Value>,
    pub branding: Map<String, Value>,
    pub tool_prefix: String,
    pub tool_emojis: Map<String, Value>,
    pub banner_logo: String,
    pub banner_hero: String,
}

/// One `list_skins` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkinInfo {
    pub name: String,
    pub description: String,
    /// `builtin` | `user`.
    pub source: &'static str,
}

fn str_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => hermes_core::yaml11::py_str(other),
    }
}

/// `_load_skin_from_yaml`: a mapping with a `name` key, else `None`.
fn load_yaml(path: &Path) -> Option<Map<String, Value>> {
    let raw = std::fs::read_to_string(path).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    match hermes_core::yaml11::parse(raw).ok()? {
        Value::Object(m) if m.contains_key("name") => Some(m),
        _ => None,
    }
}

impl Skin {
    /// A built-in skin by name.
    pub fn builtin(name: &str) -> Option<Skin> {
        BUILTINS
            .get(name)
            .and_then(Value::as_object)
            .map(Self::build)
    }

    /// `load_skin`: user file first, then built-in, then `default`.
    pub fn load(home: &Path, name: &str) -> Skin {
        let user = home.join("skins").join(format!("{name}.yaml"));
        let data = user.is_file().then(|| load_yaml(&user)).flatten();
        if data.is_none() && !BUILTINS.contains_key(name) {
            tracing::warn!("Skin '{name}' not found, using default");
        }
        match data {
            Some(d) => Self::build(&d),
            None => {
                Self::builtin(name).unwrap_or_else(|| Self::builtin("default").expect("default"))
            }
        }
    }

    /// `_build_skin_config`.
    fn build(data: &Map<String, Value>) -> Skin {
        let default = BUILTINS["default"].as_object().expect("default skin");
        let name = data.get("name").map_or_else(|| "unknown".into(), str_of);
        let section = |key: &str| -> Map<String, Value> {
            match data.get(key) {
                Some(Value::Object(m)) => m.clone(),
                Some(Value::Null) | None => Map::new(),
                Some(_) => {
                    tracing::warn!(
                        "Skin '{name}' has invalid '{key}' section type; ignoring section"
                    );
                    Map::new()
                }
            }
        };
        let merged = |key: &str| -> Map<String, Value> {
            let mut m = default
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            m.extend(section(key));
            m
        };
        let text = |key: &str| data.get(key).map(str_of).unwrap_or_default();
        Skin {
            description: text("description"),
            colors: merged("colors"),
            light_colors: section("light_colors"),
            dark_colors: section("dark_colors"),
            spinner: merged("spinner"),
            branding: merged("branding"),
            tool_prefix: data
                .get("tool_prefix")
                .or_else(|| default.get("tool_prefix"))
                .map_or_else(|| DEFAULT_TOOL_PREFIX.into(), str_of),
            tool_emojis: section("tool_emojis"),
            banner_logo: text("banner_logo"),
            banner_hero: text("banner_hero"),
            name,
        }
    }

    /// `get_color`.
    pub fn color(&self, key: &str, fallback: &str) -> String {
        self.colors
            .get(key)
            .map_or_else(|| fallback.to_string(), str_of)
    }

    /// `get_branding`.
    pub fn branding(&self, key: &str, fallback: &str) -> String {
        self.branding
            .get(key)
            .map_or_else(|| fallback.to_string(), str_of)
    }

    /// `get_active_prompt_symbol`: the bare token plus one trailing space.
    pub fn prompt_symbol(&self) -> String {
        let raw = self.branding("prompt_symbol", "❯");
        let s = raw.trim();
        format!("{} ", if s.is_empty() { "❯" } else { s })
    }

    /// `get_active_help_header(t("cli.help.header"))`.
    pub fn help_header(&self) -> String {
        self.branding("help_header", &crate::text::t("cli.help.header", &[]))
    }

    /// `get_active_goodbye(t("cli.session.goodbye"))`.
    pub fn goodbye(&self) -> String {
        self.branding("goodbye", &crate::text::t("cli.session.goodbye", &[]))
    }

    /// ui-tui `skinIsLight`: the skin's authored `background`, else the host terminal.
    pub fn is_light(&self) -> bool {
        luminance(&self.color("background", "")).map_or_else(
            || detect_light_mode(|k| std::env::var(k).ok()),
            |l| l >= LUMA_LIGHT,
        )
    }

    /// ui-tui `themeForSkin`: overlay `light_colors` or `dark_colors` (by polarity) on `colors`.
    pub fn for_terminal(mut self) -> Skin {
        let paired = if self.is_light() {
            std::mem::take(&mut self.light_colors)
        } else {
            std::mem::take(&mut self.dark_colors)
        };
        self.colors.extend(paired);
        self
    }

    /// `get_spinner_wings`: `(left, right)` pairs.
    pub fn spinner_wings(&self) -> Vec<(String, String)> {
        self.spinner
            .get("wings")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| match p.as_array()?.as_slice() {
                [l, r] => Some((str_of(l), str_of(r))),
                _ => None,
            })
            .collect()
    }

    /// Per-tool emoji override.
    pub fn tool_emoji(&self, tool: &str) -> Option<String> {
        self.tool_emojis.get(tool).map(str_of)
    }
}

/// `configured_skin_name`: normalized `display.skin` (`default` when missing or malformed).
pub fn configured_name(config: &Value) -> String {
    config
        .get("display")
        .and_then(|d| d.get("skin"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string()
}

/// `list_skins`: built-ins in table order, then user skins (sorted by file name) that do not
/// shadow an earlier name.
pub fn list(home: &Path) -> Vec<SkinInfo> {
    let mut out: Vec<SkinInfo> = BUILTINS
        .iter()
        .map(|(name, d)| SkinInfo {
            name: name.clone(),
            description: d.get("description").map(str_of).unwrap_or_default(),
            source: "builtin",
        })
        .collect();
    let mut files: Vec<_> = std::fs::read_dir(home.join("skins"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    files.sort();
    for f in files {
        let Some(d) = load_yaml(&f) else { continue };
        let name = d.get("name").map(str_of).unwrap_or_default();
        if out.iter().any(|s| s.name == name) {
            continue;
        }
        out.push(SkinInfo {
            name,
            description: d.get("description").map(str_of).unwrap_or_default(),
            source: "user",
        });
    }
    out
}

const LUMA_LIGHT: f64 = 0.6;

/// ui-tui `backgroundLuminance`: Rec. 709 luma of a 3- or 6-digit hex (optional `#`).
fn luminance(raw: &str) -> Option<f64> {
    let v = raw.trim().to_ascii_lowercase();
    let h = v.strip_prefix('#').unwrap_or(&v);
    if !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let ch = |s: &str| u8::from_str_radix(s, 16).ok().map(f64::from);
    let (r, g, b) = match h.len() {
        6 => (ch(&h[0..2])?, ch(&h[2..4])?, ch(&h[4..6])?),
        3 => {
            let d = |i: usize| ch(&h[i..=i].repeat(2));
            (d(0)?, d(1)?, d(2)?)
        }
        _ => return None,
    };
    Some((0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0)
}

/// ui-tui `detectLightMode`: `HERMES_TUI_LIGHT` > `HERMES_TUI_THEME` > `HERMES_TUI_BACKGROUND` >
/// `COLORFGBG` > `TERM_PROGRAM` light-default list; undecided → dark.
// ponytail: no OSC-11 terminal query; set HERMES_TUI_BACKGROUND (or COLORFGBG) to force it.
pub fn detect_light_mode(env: impl Fn(&str) -> Option<String>) -> bool {
    let var = |k: &str| env(k).unwrap_or_default().trim().to_string();
    match var("HERMES_TUI_LIGHT").to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => return true,
        "0" | "false" | "no" | "off" => return false,
        _ => {}
    }
    match var("HERMES_TUI_THEME").to_lowercase().as_str() {
        "light" => return true,
        "dark" => return false,
        _ => {}
    }
    if let Some(l) = luminance(&var("HERMES_TUI_BACKGROUND")) {
        return l >= LUMA_LIGHT;
    }
    let fgbg = var("COLORFGBG");
    let last = fgbg.rsplit(';').next().unwrap_or("");
    if !last.is_empty()
        && last.bytes().all(|b| b.is_ascii_digit())
        && let Ok(bg) = last.parse::<u64>()
    {
        if bg == 7 || bg == 15 {
            return true;
        }
        if bg < 16 {
            return false;
        }
    }
    var("TERM_PROGRAM") == "Apple_Terminal"
}

/// `#rrggbb` → RGB.
pub fn parse_hex(s: &str) -> Option<(u8, u8, u8)> {
    let h = s.trim().strip_prefix('#')?;
    if h.len() != 6 || !h.is_ascii() {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some(((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_skin_merges_over_default_colors_and_branding() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("skins")).unwrap();
        std::fs::write(
            home.join("skins/neon.yaml"),
            "name: neon\ndescription: test\ncolors:\n  banner_title: '#00FF00'\nbranding:\n  prompt_symbol: ' λ '\ntool_prefix: '>'\nlight_colors: 3\n",
        )
        .unwrap();
        let s = Skin::load(home, "neon");
        assert_eq!(s.name, "neon");
        assert_eq!(s.color("banner_title", ""), "#00FF00");
        // Unset keys inherit the default skin.
        assert_eq!(s.color("banner_border", ""), "#CD7F32");
        assert_eq!(s.prompt_symbol(), "λ ");
        assert_eq!(s.goodbye(), "Goodbye! ☤");
        assert_eq!(s.tool_prefix, ">");
        assert!(s.light_colors.is_empty(), "invalid section ignored");
        let t = crate::tui::theme::Theme::new(s);
        assert_eq!(t.title, ratatui::style::Color::Rgb(0x00, 0xFF, 0x00));
        assert_eq!(
            t.label,
            ratatui::style::Color::Rgb(0xDA, 0xA5, 0x20),
            "ui_label comes from merged default colors"
        );
        let names: Vec<_> = list(home).into_iter().map(|i| (i.name, i.source)).collect();
        assert_eq!(names.first().unwrap().0, "default");
        assert_eq!(names.last().unwrap(), &("neon".to_string(), "user"));
    }

    #[test]
    fn missing_or_nameless_skin_falls_back_to_builtin_then_default() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("skins")).unwrap();
        std::fs::write(home.join("skins/ares.yaml"), "colors: {}\n").unwrap();
        assert_eq!(Skin::load(home, "ares").tool_prefix, "╎");
        assert_eq!(Skin::load(home, "nope").name, "default");
        assert_eq!(
            Skin::load(home, "ares").spinner_wings()[0],
            ("⟪⚔".into(), "⚔⟫".into())
        );
    }

    #[test]
    fn polarity_follows_env_signals_and_overlays_paired_colors() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(detect_light_mode(env(&[
            ("HERMES_TUI_LIGHT", "yes"),
            ("HERMES_TUI_THEME", "dark")
        ])));
        assert!(!detect_light_mode(env(&[
            ("HERMES_TUI_THEME", "dark"),
            ("COLORFGBG", "0;15")
        ])));
        assert!(detect_light_mode(env(&[("HERMES_TUI_BACKGROUND", "#fff")])));
        assert!(!detect_light_mode(env(&[(
            "HERMES_TUI_BACKGROUND",
            "1a1a2e"
        )])));
        assert!(detect_light_mode(env(&[("COLORFGBG", "0;7")])));
        // A dark COLORFGBG slot is authoritative over the TERM_PROGRAM list.
        assert!(!detect_light_mode(env(&[
            ("COLORFGBG", "15;0"),
            ("TERM_PROGRAM", "Apple_Terminal")
        ])));
        assert!(detect_light_mode(env(&[
            ("COLORFGBG", "15;"),
            ("TERM_PROGRAM", "Apple_Terminal")
        ])));
        assert!(!detect_light_mode(env(&[])));
        // An authored background decides polarity regardless of the host.
        let mut s = Skin::builtin("default").unwrap();
        s.colors.insert("background".into(), "#FAFAFA".into());
        s.light_colors
            .insert("status_bar_bg".into(), "#EEEEEE".into());
        s.dark_colors
            .insert("status_bar_bg".into(), "#000000".into());
        assert!(s.is_light());
        assert_eq!(s.for_terminal().color("status_bar_bg", ""), "#EEEEEE");
    }
    #[test]
    fn branding_falls_back_to_i18n_strings() {
        let mut s = Skin::builtin("default").unwrap();
        s.branding.clear();
        assert_eq!(s.goodbye(), crate::text::t("cli.session.goodbye", &[]));
        assert_eq!(s.help_header(), "(^_^)? Available Commands");
        assert_eq!(
            crate::text::t("cli.commands.skin.current", &[("name", "mono")]),
            "Current skin: mono"
        );
    }

    #[test]
    fn configured_name_normalizes() {
        use serde_json::json;
        assert_eq!(
            configured_name(&json!({"display": {"skin": " mono "}})),
            "mono"
        );
        assert_eq!(
            configured_name(&json!({"display": {"skin": ""}})),
            "default"
        );
        assert_eq!(configured_name(&json!({"display": "x"})), "default");
    }
}
