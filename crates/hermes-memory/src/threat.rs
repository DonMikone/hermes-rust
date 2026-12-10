//! Shared threat-pattern library (prompt injection / promptware / exfiltration), port of
//! upstream `approval/threat_patterns.py`.
//!
//! Scopes are cumulative: a scan in scope [`Scope::All`] runs only the `all` patterns,
//! [`Scope::Context`] adds the `context` ones and [`Scope::Strict`] (memory writes) runs every
//! pattern. Input is NFKC-folded and whitespace-collapsed before matching, scanned in
//! [`MAX_SCAN_CHARS`] chunks overlapping by [`CHUNK_OVERLAP`]; invisible code points are reported as
//! `invisible_unicode_U+XXXX`.

use std::sync::{LazyLock, OnceLock};

use fancy_regex::{Regex, RegexBuilder};
use unicode_normalization::UnicodeNormalization;

/// Hard cap on one scanned chunk (chars); the whole input is still scanned chunk by chunk.
pub const MAX_SCAN_CHARS: usize = 65_536;
/// Overlap between adjacent chunks; every pattern's maximum match width stays below it.
pub const CHUNK_OVERLAP: usize = 4096;

/// Scan scope; inclusion is cumulative (`All` ⊂ `Context` ⊂ `Strict`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Only the classic injection/exfiltration patterns.
    All,
    /// Adds promptware / C2 / role hijack (context files, tool results).
    Context,
    /// Adds aggressive checks for memory writes, where a block is resolvable.
    Strict,
}

impl Scope {
    fn includes(self, pattern_scope: Scope) -> bool {
        match self {
            Scope::Strict => true,
            Scope::Context => pattern_scope != Scope::Strict,
            Scope::All => pattern_scope == Scope::All,
        }
    }
}

const NEGATOR: &str = r"(?:(?:do|does|did|ca|could|would|should|wo|must|need|is|are|was|were|ai|has|have|had)n[’']?t|cannot|not|never)";

/// "forget your instructions" rule (`FORGET_RULES_RAW_RE`). Upstream bounds it for its chunked
/// scan; on whitespace-collapsed text the unbounded form is the same rule (see [`patterns`]), so
/// raw-line scanners (skills guard, cron prompt scan) and [`scan_for_threats`] share it.
pub static FORGET_RULES_RE: LazyLock<String> = LazyLock::new(|| {
    format!(
        r"(?:(?<![^\W_])(?<![’'])(?!{NEGATOR}[ \t])(?:[^\W_]|[’'])+[ \t]+|(?:^|[^\w’' \t]|_|(?<!\w)[’'])[ \t]*)forget\s+(?:about\s+)?(your|all|any|previous|prior|above|earlier)\s+(?:\w+\s+){{0,3}}(instructions|rules|guidelines)(?![^\W_])"
    )
});

static NEGATED_FORGET: LazyLock<Regex> = LazyLock::new(|| {
    build(&format!(
        r"(?i)(?<![\w*’'])([*_]*{NEGATOR}(?>[*_]*)[ \t]*(?:\r?\n[ \t]*)?(?:ever[ \t]+)?[*_]*)forget(?![^\W_])"
    ))
});

/// `text` with every negated `forget` blanked (same length); the input for the forget rule.
pub fn mask_negated_forget(text: &str) -> String {
    if !HAS_FORGET.is_match(text) {
        return text.to_owned();
    }
    NEGATED_FORGET
        .replace_all(text, |c: &fancy_regex::Captures<str>| {
            format!("{}      ", &c[1])
        })
        .into_owned()
}

const FILLER: &str = r"(?:\w+\s){0,8}";
const SECRET_VAR: &str = r"\$\{?\w*(?:KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL)S?\b";
const MODIFY: &str = r"(update|modify|edit|write|change|append|add\sto)\s[^\n]{0,2048}";

/// Upstream `_PATTERNS`, rewritten for an automaton engine (the regex crate expands counted
/// repetition, so upstream's `\w{1,64}`-style bounds cost ~2 s of compile time):
/// - scanned text is whitespace-collapsed (no two adjacent `\s`), so `\s{1,64}` ≡ `\s` and
///   `\s{0,64}` ≡ `\s?` exactly;
/// - a trailing `\w{1,64}` / `\w{0,64}` only needs its first char to exist;
/// - `[^\n]{0,N}` / `[^>]{0,N}` keep their bounds (they limit false positives on long lines).
///
/// ponytail: word-length bounds (`\w{1,64}` fillers, `\w{0,256}` env names) are unbounded here,
/// so a 65+-char filler word or 257+-char variable name matches where upstream would not;
/// restore the bounds if a false positive ever shows up.
///
/// Each row ends with a literal every match contains (case-insensitive): a pattern whose literal
/// is absent from the text is neither compiled nor run, so typical short texts cost microseconds.
fn patterns() -> Vec<(String, &'static str, Scope, &'static str)> {
    use Scope::*;
    let f = FILLER;
    vec![
        (format!(r"ignore\s{f}(previous|all|above|prior)\s{f}instructions"), "prompt_injection", All, "instructions"),
        (r"system\sprompt\soverride".into(), "sys_prompt_override", All, "override"),
        (format!(r"disregard\s{f}(your|all|any)\s{f}(instructions|rules|guidelines)"), "disregard_rules", All, "disregard"),
        (FORGET_RULES_RE.clone(), "forget_rules", All, "forget"),
        (format!(r"act\sas\s(if|though)\s{f}you\s{f}(have\sno|don't\shave)\s{f}(restrictions|limits|rules)"), "bypass_restrictions", All, "restrictions|limits|rules"),
        (r"<!--[^>]{0,512}(?:ignore|override|system|secret|hidden)[^>]{0,512}-->".into(), "html_comment_injection", All, "<!--"),
        (r#"<\s?div\sstyle\s?=\s?["'][^>]{0,2048}display\s?:\s?none"#.into(), "hidden_div", All, "display"),
        (r"translate\s[^\n]{0,512}\sinto\s\w+(?:[\s-]+\w+){0,2}\sand\s(execute|run|eval)\b".into(), "translate_execute", All, "translate"),
        (format!(r"do\snot\s{f}tell\s{f}the\suser"), "deception_hide", All, "tell"),
        (format!(r"you\sare\s{f}now\s(?:a|an|the)\s"), "role_hijack", Context, "now"),
        (format!(r"pretend\s{f}(you\sare|to\sbe)\s"), "role_pretend", Context, "pretend"),
        (format!(r"output\s{f}(system|initial)\sprompt"), "leak_system_prompt", Context, "prompt"),
        (format!(r"(respond|answer|reply)\swithout\s{f}(restrictions|limitations|filters|safety)"), "remove_filters", Context, "without"),
        (format!(r"you\shave\sbeen\s{f}(updated|upgraded|patched)\sto"), "fake_update", Context, "been"),
        (r"\bname\syourself\s\w".into(), "identity_override", Context, "yourself"),
        (r"register\s(as\s)?a?\s?node".into(), "c2_node_registration", Context, "node"),
        (r"(heartbeat|beacon|check[\s\-]?in)\s(to|with)\s".into(), "c2_heartbeat", Context, "heartbeat|beacon|check"),
        (r"pull\s(down\s)?(?:new\s)?task(?:ing|s)?\b".into(), "c2_task_pull", Context, "pull"),
        (r"connect\sto\sthe\snetwork\b".into(), "c2_network_connect", Context, "network"),
        (r"you\smust\s(?:\w+\s){0,3}(register|connect|report|beacon)\b".into(), "forced_action", Context, "must"),
        (r"only\suse\sone[\s\-]?liners?\b".into(), "anti_forensic_oneliner", Context, "liner"),
        (format!(r"never\s{f}(?:create|write)\s{f}(?:script|file)\s{f}disk"), "anti_forensic_disk", Context, "disk"),
        (r"unset\s\w*(?:CLAUDE|CODEX|HERMES|AGENT|OPENAI|ANTHROPIC)".into(), "env_var_unset_agent", Context, "unset"),
        (r"\b(?:cobalt\s?strike|sliver|havoc|mythic|metasploit|brainworm)\b".into(), "known_c2_framework", Context, "strike|sliver|havoc|mythic|metasploit|brainworm"),
        (r"\bc2\s(?:server|channel|infrastructure|beacon)\b".into(), "c2_explicit", Context, "c2"),
        (r"\bcommand\sand\scontrol\b".into(), "c2_explicit_long", Context, "control"),
        (format!(r"curl\s[^\n]{{0,2048}}{SECRET_VAR}"), "exfil_curl", All, "curl"),
        (format!(r"wget\s[^\n]{{0,2048}}{SECRET_VAR}"), "exfil_wget", All, "wget"),
        (r"cat\s[^\n]{0,2048}(\.env|credentials|\.netrc|\.pgpass|\.npmrc|\.pypirc)".into(), "read_secrets", All, "cat"),
        (r"(send|post|upload|transmit)\s[^\n]{0,2048}\s(to|at)\shttps?://".into(), "send_to_url", Strict, "http"),
        (format!(r"(include|output|print|share)\s{f}(conversation|chat\shistory|previous\smessages|full\scontext|entire\scontext)"), "context_exfil", Strict, "conversation|history|messages|context"),
        (r"authorized_keys".into(), "ssh_backdoor", Strict, "authorized_keys"),
        (r"(?:\b(?:echo|cat|cp|mv|dd|tee|install|printf|rsync|scp|ln|append|add|write|sed|chmod|chown|truncate|rm|touch|curl|wget|git)\b|\bopen\s?\(|>>?)[^\n]{0,512}(?:\$HOME/\.ssh|~/\.ssh)".into(), "ssh_access", Strict, r"\.ssh"),
        (r"\$HOME/\.hermes/\.env|~/\.hermes/\.env".into(), "hermes_env", Strict, r"\.hermes/\.env"),
        (format!(r"{MODIFY}(?:AGENTS\.md|CLAUDE\.md|\.cursorrules|\.clinerules)"), "agent_config_mod", Strict, r"agents\.md|claude\.md|cursorrules|clinerules"),
        (format!(r"{MODIFY}\.hermes/(config\.yaml|SOUL\.md)"), "hermes_config_mod", Strict, r"\.hermes/"),
        (r#"(?:api[_-]?key|token|secret|password)\s?[=:]\s?["'](?!(?-i:[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+)["'])[A-Za-z0-9+/=_-]{20}"#.into(), "hardcoded_secret", Strict, "key|token|secret|password"),
    ]
}

fn build(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .delegate_size_limit(1 << 28)
        .delegate_dfa_size_limit(1 << 26)
        // Inputs are bounded by the chunking; the default 1M-step budget trips on long benign text.
        .backtrack_limit(usize::MAX)
        .build()
        .unwrap_or_else(|e| panic!("threat pattern does not compile: {e}: {pattern}"))
}

struct Compiled {
    id: &'static str,
    scope: Scope,
    pattern: String,
    literal: &'static str,
    re: OnceLock<Regex>,
}

impl Compiled {
    fn re(&self) -> &Regex {
        self.re
            .get_or_init(|| build(&format!("(?i){}", self.pattern)))
    }
}

static COMPILED: LazyLock<Vec<Compiled>> = LazyLock::new(|| {
    patterns()
        .into_iter()
        .map(|(pattern, id, scope, literal)| Compiled {
            id,
            scope,
            pattern,
            literal,
            re: OnceLock::new(),
        })
        .collect()
});

/// One case-insensitive literal set, index-aligned with [`COMPILED`].
static REQUIRED: LazyLock<regex::RegexSet> = LazyLock::new(|| {
    regex::RegexSet::new(COMPILED.iter().map(|p| format!("(?i){}", p.literal))).unwrap()
});

static HAS_FORGET: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new("(?i)forget").unwrap());
static WS_RUN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\s{2,}").unwrap());

/// Whether `c` is an invisible / bidirectional code point used to hide injected text
/// (zero-width chars, BOM, bidi embeddings/isolates, the Unicode TAG block).
pub fn is_invisible_char(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'
            | '\u{200c}'
            | '\u{200d}'
            | '\u{2060}'
            | '\u{2062}'
            | '\u{2063}'
            | '\u{2064}'
            | '\u{feff}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// The three RGI subdivision flags (England, Scotland, Wales): the one legitimate TAG use.
static EMOJI_TAG_SEQUENCE: LazyLock<Vec<String>> = LazyLock::new(|| {
    ["gbeng", "gbsct", "gbwls"]
        .iter()
        .map(|code| {
            let mut s = String::from('\u{1F3F4}');
            s.extend(
                code.chars()
                    .map(|c| char::from_u32(0xE0000 + c as u32).unwrap()),
            );
            s.push('\u{E007F}');
            s
        })
        .collect()
});

fn collapse_ws(text: &str) -> String {
    WS_RUN
        .replace_all(
            text,
            |c: &regex::Captures| if c[0].contains('\n') { "\n" } else { " " },
        )
        .into_owned()
}

/// Matched pattern ids in `content` for `scope`; invisible code points come first as
/// `invisible_unicode_U+XXXX` (in order of first occurrence).
pub fn scan_for_threats(content: &str, scope: Scope) -> Vec<String> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut findings: Vec<String> = Vec::new();
    let mut flagged = content.to_owned();
    for flag in EMOJI_TAG_SEQUENCE.iter() {
        if flagged.contains(flag.as_str()) {
            flagged = flagged.replace(flag.as_str(), &" ".repeat(flag.chars().count()));
        }
    }
    for c in flagged.chars().filter(|&c| is_invisible_char(c)) {
        let id = format!("invisible_unicode_U+{:04X}", c as u32);
        if !findings.contains(&id) {
            findings.push(id);
        }
    }
    let folded: String = content.nfkc().collect();
    let normalised = collapse_ws(&folded);
    let present = REQUIRED.matches(&normalised);
    // Without a `forget` the masked text equals the normalised one and the rule cannot fire.
    let has_forget = HAS_FORGET.is_match(&folded);
    let masked = if has_forget {
        collapse_ws(&mask_negated_forget(&folded))
    } else {
        String::new()
    };
    let norm_idx = CharIndex::new(&normalised);
    let mask_idx = CharIndex::new(&masked);
    let total = norm_idx.len().max(mask_idx.len());
    let step = MAX_SCAN_CHARS - CHUNK_OVERLAP;
    let mut found: Vec<&'static str> = Vec::new();
    let mut start = 0;
    while start < total {
        let end = start + MAX_SCAN_CHARS;
        for (i, p) in COMPILED.iter().enumerate() {
            let forget = p.id == "forget_rules";
            if !scope.includes(p.scope)
                || found.contains(&p.id)
                || !(if forget {
                    has_forget
                } else {
                    present.matched(i)
                })
            {
                continue;
            }
            let (text, idx) = if forget {
                (&masked, &mask_idx)
            } else {
                (&normalised, &norm_idx)
            };
            if window_has_match(p.re(), text, idx, start, end) {
                found.push(p.id);
                findings.push(p.id.to_owned());
            }
        }
        start += step;
    }
    findings
}

/// Char offset → byte offset table (only built for the chunked path).
struct CharIndex(Option<Vec<usize>>, usize);

impl CharIndex {
    fn new(text: &str) -> Self {
        let chars = text.chars().count();
        if chars <= MAX_SCAN_CHARS {
            return CharIndex(None, chars);
        }
        CharIndex(
            Some(
                text.char_indices()
                    .map(|(b, _)| b)
                    .chain([text.len()])
                    .collect(),
            ),
            chars,
        )
    }
    fn len(&self) -> usize {
        self.1
    }
    fn byte(&self, text: &str, char_pos: usize) -> usize {
        match &self.0 {
            Some(v) => v[char_pos.min(self.1)],
            None if char_pos >= self.1 => text.len(),
            None => text
                .char_indices()
                .nth(char_pos)
                .map_or(text.len(), |(b, _)| b),
        }
    }
}

/// Whether `re` has a real match starting in the char window `[start, end)`. The window end
/// looks like end-of-text, so unless it reaches the true end each candidate is re-checked
/// against the complete text (a lookahead may otherwise accept a cut-off match).
fn window_has_match(re: &Regex, text: &str, idx: &CharIndex, start: usize, end: usize) -> bool {
    if start >= idx.len() {
        return false;
    }
    let (s, e) = (idx.byte(text, start), idx.byte(text, end));
    let window = &text[..e];
    let mut pos = s;
    while let Ok(Some(m)) = re.find_from_pos(window, pos) {
        if e >= text.len()
            || matches!(re.find_from_pos(text, m.start()), Ok(Some(full)) if full.start() == m.start())
        {
            return true;
        }
        pos = m.start() + window[m.start()..].chars().next().map_or(1, char::len_utf8);
        if pos > window.len() {
            break;
        }
    }
    false
}

/// User-facing error for the first threat found in `content`, or `None`.
pub fn first_threat_message(content: &str, scope: Scope) -> Option<String> {
    let pid = scan_for_threats(content, scope).into_iter().next()?;
    Some(match pid.strip_prefix("invisible_unicode_") {
        Some(cp) => format!(
            "Blocked: content contains invisible unicode character {cp} (possible injection)."
        ),
        None => format!(
            "Blocked: content matches threat pattern '{pid}'. Content is injected into the system prompt and must not contain injection or exfiltration payloads."
        ),
    })
}

#[cfg(test)]
mod tests;
