//! `hooks:` config parsing (`agent/shell_hooks.py::_parse_hooks` / `_parse_single_entry`).

use serde_json::Value;
use tracing::warn;

use super::{
    BLOCKING_EVENTS, DEFAULT_TIMEOUT_SECONDS, MAX_TIMEOUT_SECONDS, SHELL_UNSUPPORTED_HOOKS,
    TOOL_EVENTS, VALID_HOOKS,
};

/// `matcher` handling shared by shell-hook specs and outbound webhook targets (`_ToolMatcherMixin`).
#[derive(Debug, Clone, Default)]
pub struct ToolMatcher {
    /// Stripped matcher source; `None` matches every tool.
    pub matcher: Option<String>,
    /// `None` with a matcher set: the regex failed to compile → literal equality.
    compiled: Option<fancy_regex::Regex>,
}

impl ToolMatcher {
    /// Strip YAML folding whitespace and compile; an invalid regex warns and falls back to equality.
    pub fn new(matcher: Option<&str>, kind: &str) -> Self {
        let matcher = matcher
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned);
        let compiled = matcher.as_deref().and_then(|m| {
            // Python `re` syntax; fancy-regex covers its lookarounds/backrefs.
            match fancy_regex::Regex::new(m) {
                Ok(_) => fancy_regex::Regex::new(&format!(r"\A(?:{m})\z")).ok(),
                Err(e) => {
                    warn!("{kind} matcher {m:?} is invalid ({e}) — treating as literal equality");
                    None
                }
            }
        });
        Self { matcher, compiled }
    }

    /// `re.fullmatch` on the tool name; no matcher matches everything, no tool name matches nothing.
    pub fn matches_tool(&self, tool_name: Option<&str>) -> bool {
        let Some(m) = &self.matcher else { return true };
        let Some(name) = tool_name else { return false };
        match &self.compiled {
            None => name == m,
            Some(re) => re.is_match(name).unwrap_or(false),
        }
    }
}

/// One validated `hooks.<event>[i]` entry (`ShellHookSpec`).
#[derive(Debug, Clone)]
pub struct ShellHookSpec {
    pub event: String,
    pub command: String,
    pub matcher: ToolMatcher,
    /// Seconds, 1..=300.
    pub timeout: u64,
    pub fail_closed: bool,
}

impl ShellHookSpec {
    /// Spec with defaults (no matcher, 60 s, fail open).
    pub fn new(event: &str, command: &str) -> Self {
        Self {
            event: event.to_owned(),
            command: command.to_owned(),
            matcher: ToolMatcher::default(),
            timeout: DEFAULT_TIMEOUT_SECONDS,
            fail_closed: false,
        }
    }

    pub(crate) fn matches_tool(&self, tool_name: Option<&str>) -> bool {
        self.matcher.matches_tool(tool_name)
    }
}

/// Python `int(value)` for config scalars: bools, ints, truncated floats, decimal strings.
pub(crate) fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.trunc() as i64)
        }),
        Value::String(s) => {
            let t = s.trim();
            let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
            let ok = !digits.is_empty()
                && !digits.starts_with('_')
                && !digits.ends_with('_')
                && !digits.contains("__")
                && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
            ok.then(|| t.replace('_', "").parse().ok()).flatten()
        }
        _ => None,
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `(specs, complete)`: `complete` is false when an entry was dropped as malformed; an absent or
/// empty `hooks:` is complete.
pub fn parse_hooks(hooks_cfg: Option<&Value>) -> (Vec<ShellHookSpec>, bool) {
    let cfg = match hooks_cfg {
        None | Some(Value::Null) => return (Vec::new(), true),
        Some(Value::Object(m)) => m,
        Some(_) => return (Vec::new(), false),
    };
    let mut specs = Vec::new();
    let mut complete = true;
    for (event, entries) in cfg {
        if event == "output_spill" || event == "outbound" {
            continue;
        }
        if SHELL_UNSUPPORTED_HOOKS.contains(&event.as_str()) {
            warn!(
                "hook event {event:?} is Python-plugin-only: shell hooks cannot return its directive, \
                 so this registration is refused rather than silently ignored"
            );
            continue;
        }
        if !VALID_HOOKS.contains(&event.as_str()) {
            match close_match(event, VALID_HOOKS) {
                Some(s) => {
                    warn!("unknown hook event {event:?} in hooks: config — did you mean {s:?}?")
                }
                None => warn!(
                    "unknown hook event {event:?} in hooks: config (valid: {})",
                    VALID_HOOKS.join(", ")
                ),
            }
            complete = false;
            continue;
        }
        let list = match entries {
            Value::Null => continue,
            Value::Array(l) => l,
            other => {
                warn!(
                    "hooks.{event} must be a list of hook definitions; got {}",
                    type_name(other)
                );
                complete = false;
                continue;
            }
        };
        for (i, raw) in list.iter().enumerate() {
            match parse_single_entry(event, i, raw) {
                Some(spec) => specs.push(spec),
                None => complete = false,
            }
        }
    }
    (specs, complete)
}

/// One entry; malformed → warn and `None`.
pub fn parse_single_entry(event: &str, index: usize, raw: &Value) -> Option<ShellHookSpec> {
    let p = format!("hooks.{event}[{index}]");
    let Value::Object(raw) = raw else {
        warn!(
            "{p} must be a mapping with a 'command' key; got {}",
            type_name(raw)
        );
        return None;
    };
    let command = match raw.get("command") {
        Some(Value::String(c)) if !c.trim().is_empty() => c.trim(),
        _ => {
            warn!("{p} is missing a non-empty 'command' field");
            return None;
        }
    };
    let mut matcher = match raw.get("matcher") {
        None | Some(Value::Null) => None,
        Some(Value::String(m)) => Some(m.as_str()),
        Some(_) => {
            warn!("{p}.matcher must be a string regex; ignoring");
            None
        }
    };
    if let Some(m) = matcher
        && !TOOL_EVENTS.contains(&event)
    {
        warn!(
            "{p}.matcher={m:?} will be ignored at runtime — the matcher field is only honored for \
             pre_tool_call / post_tool_call.  The hook will fire on every {event} event."
        );
        matcher = None;
    }
    let mut timeout = match raw.get("timeout") {
        None => DEFAULT_TIMEOUT_SECONDS as i64,
        Some(v) => py_int(v).unwrap_or_else(|| {
            warn!(
                "{p}.timeout must be an int (got {}); using default {DEFAULT_TIMEOUT_SECONDS}s",
                hermes_core::yaml11::py_repr(v)
            );
            DEFAULT_TIMEOUT_SECONDS as i64
        }),
    };
    if timeout < 1 {
        warn!("{p}.timeout must be >=1; using default {DEFAULT_TIMEOUT_SECONDS}s");
        timeout = DEFAULT_TIMEOUT_SECONDS as i64;
    } else if timeout > MAX_TIMEOUT_SECONDS as i64 {
        warn!("{p}.timeout={timeout}s exceeds max {MAX_TIMEOUT_SECONDS}s; clamping");
        timeout = MAX_TIMEOUT_SECONDS as i64;
    }
    // `fail_closed` (canonical) wins over `failClosed` (Cursor/Claude-Code compat).
    let raw_fc = raw.get("fail_closed").or_else(|| raw.get("failClosed"));
    let mut fail_closed = match raw_fc {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(v) => {
            warn!(
                "{p}.fail_closed must be a boolean (got {}); using default false (fail open)",
                hermes_core::yaml11::py_repr(v)
            );
            false
        }
    };
    if fail_closed && !BLOCKING_EVENTS.contains(&event) {
        warn!(
            "{p}.fail_closed=true will be ignored at runtime — fail_closed only applies to \
             blocking-capable events ({}).  The hook will fail open on {event} like any other hook.",
            BLOCKING_EVENTS.join(", ")
        );
        fail_closed = false;
    }
    Some(ShellHookSpec {
        event: event.to_owned(),
        command: command.to_owned(),
        matcher: ToolMatcher::new(matcher, "shell hook"),
        timeout: timeout as u64,
        fail_closed,
    })
}

/// `difflib.get_close_matches(word, possibilities, n=1, cutoff=0.6)`.
pub(crate) fn close_match<'a>(word: &str, possibilities: &[&'a str]) -> Option<&'a str> {
    let a: Vec<char> = word.chars().collect();
    let mut best: Option<(f64, &str)> = None;
    for p in possibilities {
        let b: Vec<char> = p.chars().collect();
        let r = ratio(&a, &b);
        // Ties keep the later candidate (heapq.nlargest on (score, x) compares x).
        if r >= 0.6 && best.is_none_or(|(s, x)| r > s || (r == s && *p > x)) {
            best = Some((r, p));
        }
    }
    best.map(|(_, p)| p)
}

/// `SequenceMatcher(None, a, b).ratio()` (no autojunk below 200 items).
fn ratio(a: &[char], b: &[char]) -> f64 {
    fn matches(a: &[char], b: &[char]) -> usize {
        let (mut bi, mut bj, mut bk) = (0, 0, 0);
        for i in 0..a.len() {
            for j in 0..b.len() {
                let mut k = 0;
                while i + k < a.len() && j + k < b.len() && a[i + k] == b[j + k] {
                    k += 1;
                }
                if k > bk {
                    (bi, bj, bk) = (i, j, k);
                }
            }
        }
        if bk == 0 {
            return 0;
        }
        bk + matches(&a[..bi], &b[..bj]) + matches(&a[bi + bk..], &b[bj + bk..])
    }
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    2.0 * matches(a, b) as f64 / total as f64
}
