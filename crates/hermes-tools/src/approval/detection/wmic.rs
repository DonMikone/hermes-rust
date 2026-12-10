//! `wmic ... shadowcopy ... delete` matcher (`approval/detection/wmic.py`).

use super::patterns::{deobfuscate, iter_shell_command_word_spans, shell_command_segment};
use super::pystr::last_path_part;
use crate::approval::pyre::{I, Re};
use std::sync::LazyLock;

static DELETE_IN_SEGMENT_RE: LazyLock<Re> =
    LazyLock::new(|| Re::table("wmic._WMIC_DELETE_IN_SEGMENT_RE"));
static CARRIER_SWITCHES_RE: LazyLock<Re> = LazyLock::new(|| Re::table("wmic._CARRIER_SWITCHES_RE"));
static START_TITLE_RE: LazyLock<Re> = LazyLock::new(|| Re::table("wmic._START_TITLE_RE"));
static SSH_HOST_RE: LazyLock<Re> = LazyLock::new(|| Re::new(r"^[^\s;&|]+", 0));
static COMMAND_FLAG_RE: LazyLock<Re> = LazyLock::new(|| Re::new(r"^-(?:Command|c)\b\s*", I));

const CARRIERS: [&str; 9] = [
    "cmd",
    "pwsh",
    "powershell",
    "start",
    "call",
    "doas",
    "wsl",
    "xargs",
    "ssh",
];
const MAX_DEPTH: usize = 3;

pub struct WmicShadowDelete;

impl WmicShadowDelete {
    pub fn search(text: &str, depth: usize) -> Option<(usize, usize)> {
        if !text.to_lowercase().contains("wmic") {
            return None;
        }
        for (_, end, word) in iter_shell_command_word_spans(text) {
            let lower = deobfuscate(last_path_part(&word))
                .trim_matches(['"', '\''])
                .to_lowercase();
            let name = lower.strip_suffix(".exe").unwrap_or(&lower);
            if name == "wmic" {
                let seg = format!(" {}", shell_command_segment(text, end));
                if let Some(m) = DELETE_IN_SEGMENT_RE.search(&seg) {
                    return Some((m.start(), m.end()));
                }
            } else if CARRIERS.contains(&name) && depth < MAX_DEPTH {
                for script in carrier_script(name, &shell_command_segment(text, end)) {
                    if let Some(m) = Self::search(&script, depth + 1) {
                        return Some(m);
                    }
                }
            }
        }
        None
    }
}

fn carrier_script(name: &str, rest: &str) -> Vec<String> {
    let mut rest = CARRIER_SWITCHES_RE.replace_first(rest, "");
    if name == "start" {
        rest = CARRIER_SWITCHES_RE.replace_first(&START_TITLE_RE.replace_first(&rest, ""), "");
    }
    let mut rest = super::pystr::lstrip(&rest).to_string();
    if name == "ssh" {
        rest = SSH_HOST_RE.replace_first(&rest, "");
        rest = super::pystr::lstrip(&CARRIER_SWITCHES_RE.replace_first(&rest, "")).to_string();
    }
    let rest = COMMAND_FLAG_RE.replace_first(&rest, "");
    let rest = super::pystr::rstrip(&rest).replace("\\\"", "\"");
    let first = rest.chars().next();
    if !matches!(first, Some('\'') | Some('"')) {
        return vec![rest];
    }
    let q = first.unwrap_or('"');
    let inner = if rest.chars().count() > 1 && rest.ends_with(q) {
        rest[1..rest.len() - 1].to_string()
    } else {
        rest[1..].to_string()
    };
    vec![rest, inner]
}
