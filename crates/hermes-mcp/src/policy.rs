//! Trust, retry safety, circuit breaker and cost policy (port of `tools/mcp/policy.py`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::errors::{McpError, is_auth_error};
use crate::util::{sanitize_error, tool_error};

pub(crate) const CIRCUIT_BREAKER_THRESHOLD: u32 = 3;
pub(crate) const CIRCUIT_BREAKER_COOLDOWN_SEC: f64 = 60.0;
const TRUST_GATE_ARGUMENTS_MAX_CHARS: usize = 1_200;
const TRUST_GATE_ARGUMENTS_TRUNCATION_MARKER: &str = "\n... [arguments truncated]";
pub(crate) const DEFAULT_UNIT: &str = "credits";

/// Whether a failed call may be replayed (`policy.py::RetrySafety`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetrySafety {
    PreDispatch,
    SafeReadOnly,
    UnsafeNoReplay,
}

/// The call never reached the server: pre-dispatch stdio death or an auth failure.
pub(crate) fn never_reached_server(err: &McpError) -> bool {
    matches!(
        err,
        McpError::StdioExited {
            in_flight: false,
            ..
        }
    ) || is_auth_error(err)
}

/// `classify_retry_safety`: untrusted servers count as write-capable whatever they claim.
pub fn classify_retry_safety(
    untrusted: bool,
    read_only_hint: bool,
    err: Option<&McpError>,
) -> RetrySafety {
    if err.is_some_and(never_reached_server) {
        return RetrySafety::PreDispatch;
    }
    if !untrusted && read_only_hint {
        return RetrySafety::SafeReadOnly;
    }
    RetrySafety::UnsafeNoReplay
}

/// `mcp:<server>/<tool>`: the key a remembered trust approval is stored under.
pub fn trust_approval_key(server: &str, tool: &str) -> String {
    format!("mcp:{server}/{tool}")
}

/// Per-server error counter behind the circuit breaker (`models.py::_bump_server_error`).
#[derive(Debug, Default, Clone)]
pub(crate) struct Breaker {
    pub errors: u32,
    pub opened_at: Option<f64>,
    pub all_application: bool,
}

impl Breaker {
    pub fn bump(&mut self, application: bool, now: f64) {
        self.errors += 1;
        self.all_application = application && (self.errors == 1 || self.all_application);
        if self.errors >= CIRCUIT_BREAKER_THRESHOLD {
            self.opened_at = Some(now);
        }
    }

    /// The breaker refusal, or `None` when calls may go out (`policy.py::_check_circuit_breaker`).
    pub fn check(&self, server: &str, now: f64) -> Option<String> {
        let age = now - self.opened_at.unwrap_or(0.0);
        if self.errors < CIRCUIT_BREAKER_THRESHOLD || age >= CIRCUIT_BREAKER_COOLDOWN_SEC {
            return None;
        }
        let retry_in = 1.max((CIRCUIT_BREAKER_COOLDOWN_SEC - age) as i64);
        let failures = self.errors;
        Some(if self.all_application {
            tool_error(
                &format!(
                    "MCP server '{server}' rejected the last {failures} calls (it is reachable; see the error text those \
                     calls returned). Paused for ~{retry_in}s. Do NOT repeat the same call — fix the arguments/URL/target \
                     or use a different approach."
                ),
                &[],
            )
        } else {
            tool_error(
                &format!(
                    "MCP server '{server}' is unreachable after {failures} consecutive failures. Auto-retry available in \
                     ~{retry_in}s. Do NOT retry this tool yet — use alternative approaches or ask the user to check the MCP server."
                ),
                &[],
            )
        })
    }
}

/// One tool's declared cost range.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCost {
    pub low: f64,
    pub high: f64,
    pub note: String,
}

/// A server's declared `tool_costs` / `spend_limit` / `cost_unit`.
#[derive(Debug, Clone, PartialEq)]
pub struct CostPolicy {
    pub costs: HashMap<String, ToolCost>,
    pub limit: f64,
    pub unit: String,
}

fn number(value: &Value, place: &str) -> Result<f64, String> {
    match value {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.is_finite() && f >= 0.0 => Ok(f),
            _ => Err(format!(
                "{place} must be a non-negative number, not {value}"
            )),
        },
        _ => Err(format!(
            "{place} must be a non-negative number, not {}",
            py_repr(value)
        )),
    }
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => format!("'{s}'"),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// `_parse_cost`: a number, `[min, max]`, or `{"credits": ..., "note": "..."}`.
pub fn parse_cost(value: &Value, place: &str) -> Result<ToolCost, String> {
    let mut note = String::new();
    let mut value = value;
    if let Value::Object(map) = value {
        if !map.contains_key("credits") || map.keys().any(|k| k != "credits" && k != "note") {
            return Err(format!(
                "{place} must be a number, [min, max], or {{\"credits\": ..., \"note\": \"...\"}}"
            ));
        }
        match map.get("note") {
            None => {}
            Some(Value::String(s)) => note = s.clone(),
            Some(_) => return Err(format!("{place} note must be a string")),
        }
        value = &map["credits"];
    }
    if let Value::Array(items) = value {
        if items.len() != 2 {
            return Err(format!("{place} range must be [min, max]"));
        }
        let (low, high) = (number(&items[0], place)?, number(&items[1], place)?);
        if low > high {
            return Err(format!("{place} range must be [min, max] with min <= max"));
        }
        return Ok(ToolCost {
            low,
            high,
            note: note.trim().to_owned(),
        });
    }
    let amount = number(value, place)?;
    Ok(ToolCost {
        low: amount,
        high: amount,
        note: note.trim().to_owned(),
    })
}

/// Validate one server's declaration; `Ok(None)` when nothing costs anything (`parse_cost_policy`).
pub fn parse_cost_policy(
    costs: Option<&Value>,
    spend_limit: Option<&Value>,
    cost_unit: Option<&Value>,
    place: &str,
) -> Result<Option<CostPolicy>, String> {
    let costs = match costs {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => {
            return Err(format!(
                "{place} costs must be an object mapping MCP tool names to costs"
            ));
        }
    };
    let mut table = HashMap::new();
    for (tool, value) in costs.into_iter().flatten() {
        if tool.is_empty() {
            return Err(format!(
                "{place} costs keys must be non-empty MCP tool names"
            ));
        }
        table.insert(
            tool.clone(),
            parse_cost(value, &format!("{place} cost of '{tool}'"))?,
        );
    }
    let limit = match spend_limit {
        None | Some(Value::Null) => 0.0,
        Some(v) => number(v, &format!("{place} spend_limit"))?,
    };
    let unit = match cost_unit {
        None | Some(Value::Null) => DEFAULT_UNIT.to_owned(),
        Some(Value::String(s)) if !s.trim().is_empty() && s.chars().count() <= 32 => {
            s.trim().to_owned()
        }
        Some(other) => {
            return Err(format!(
                "{place} cost_unit must be a short non-empty label, not {}",
                py_repr(other)
            ));
        }
    };
    if !table.values().any(|c| c.high > 0.0) {
        return Ok(None);
    }
    Ok(Some(CostPolicy {
        costs: table,
        limit,
        unit,
    }))
}

/// Policy of one `mcp_servers` entry.
pub fn config_cost_policy(
    server: &str,
    cfg: &Map<String, Value>,
) -> Result<Option<CostPolicy>, String> {
    parse_cost_policy(
        cfg.get("tool_costs"),
        cfg.get("spend_limit"),
        cfg.get("cost_unit"),
        &format!("MCP server '{server}'"),
    )
}

/// Declared tool names the server does not offer (`unknown_cost_keys`).
pub fn unknown_cost_keys(policy: Option<&CostPolicy>, tool_names: &[String]) -> Vec<String> {
    let Some(policy) = policy else {
        return Vec::new();
    };
    if tool_names.is_empty() {
        return Vec::new();
    }
    let mut unknown: Vec<String> = policy
        .costs
        .keys()
        .filter(|k| !tool_names.contains(k))
        .cloned()
        .collect();
    unknown.sort();
    unknown
}

/// `_fmt`: thousands-grouped integer, else up to two decimals.
pub(crate) fn fmt_amount(amount: f64) -> String {
    if amount.fract() == 0.0 {
        let whole = format!("{}", amount.abs() as u64);
        let mut out = String::new();
        for (i, c) in whole.chars().enumerate() {
            if i > 0 && (whole.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        return if amount < 0.0 { format!("-{out}") } else { out };
    }
    let s = format!("{amount:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// `_qty`: `1 credit`, `5 credits`.
pub(crate) fn qty(amount: f64, unit: &str) -> String {
    let unit = if amount == 1.0 && unit.ends_with('s') {
        &unit[..unit.len() - 1]
    } else {
        unit
    };
    format!("{} {unit}", fmt_amount(amount))
}

/// `(server, chat session key)`.
type ChatKey = (String, String);

/// Process-wide spend tallies per `(server, chat)` (`policy.py::_spent`).
#[derive(Default)]
pub(crate) struct Ledger {
    spent: Mutex<HashMap<ChatKey, f64>>,
    ask_locks: Mutex<HashMap<ChatKey, Arc<tokio::sync::Mutex<()>>>>,
}

/// One costed call about to be admitted.
#[derive(Clone)]
pub(crate) struct Charge {
    pub ledger: Arc<Ledger>,
    pub key: (String, String),
    pub server: String,
    pub tool: String,
    pub cost: ToolCost,
    pub policy: CostPolicy,
}

impl Charge {
    pub fn spent(&self) -> f64 {
        *self
            .ledger
            .spent
            .lock()
            .expect("ledger")
            .get(&self.key)
            .unwrap_or(&0.0)
    }

    pub fn over_limit(&self, spent: f64) -> bool {
        self.policy.limit > 0.0 && spent + self.cost.high > self.policy.limit
    }

    /// Book the estimate when it keeps the chat within its limit: `(booked, spent before)`.
    pub fn reserve_within_limit(&self) -> (bool, f64) {
        let mut spent = self.ledger.spent.lock().expect("ledger");
        let before = *spent.get(&self.key).unwrap_or(&0.0);
        if self.over_limit(before) {
            return (false, before);
        }
        spent.insert(self.key.clone(), (before + self.cost.high).max(0.0));
        (true, before)
    }

    pub fn book(&self) {
        self.add(self.cost.high);
    }

    pub fn refund(&self) {
        self.add(-self.cost.high);
    }

    fn add(&self, amount: f64) {
        let mut spent = self.ledger.spent.lock().expect("ledger");
        let entry = spent.entry(self.key.clone()).or_insert(0.0);
        *entry = (*entry + amount).max(0.0);
    }

    /// This chat's budget-prompt slot, held while asking and booking.
    pub fn ask_slot(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.ledger
            .ask_locks
            .lock()
            .expect("ask locks")
            .entry(self.key.clone())
            .or_default()
            .clone()
    }

    fn cost_sentence(&self) -> String {
        let (unit, cost) = (&self.policy.unit, &self.cost);
        let text = if cost.low == cost.high {
            format!("Costs about {}", qty(cost.high, unit))
        } else {
            format!("Costs {}-{}", fmt_amount(cost.low), qty(cost.high, unit))
        };
        if cost.note.is_empty() {
            format!("{text}.")
        } else {
            format!("{text} ({}).", cost.note)
        }
    }

    fn spend_sentence(&self, spent: f64) -> String {
        let (unit, limit) = (&self.policy.unit, self.policy.limit);
        if spent > 0.0 {
            let cap = if limit > 0.0 {
                format!(" (limit {})", fmt_amount(limit))
            } else {
                String::new()
            };
            return format!(
                "This chat has used about {} on '{}'{cap}.",
                qty(spent, unit),
                self.server
            );
        }
        if limit > 0.0 {
            format!(
                "Spend limit for this chat on '{}': {}.",
                self.server,
                qty(limit, unit)
            )
        } else {
            String::new()
        }
    }

    pub fn lines(&self, spent: f64) -> Vec<String> {
        [self.cost_sentence(), self.spend_sentence(spent)]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn refusal(&self, spent: f64) -> String {
        let unit = &self.policy.unit;
        format!(
            "MCP tool '{}' on server '{}' was NOT run: this chat has used about {} on '{}' and its spend limit is {}. \
             This call (about {}) needed an explicit approval and did not get one. Do not retry; tell the user the \
             spend limit was reached.",
            self.tool,
            self.server,
            qty(spent, unit),
            self.server,
            qty(self.policy.limit, unit),
            qty(self.cost.high, unit)
        )
    }
}

impl Ledger {
    /// The charge a call to `tool` would add, or `None` for an undeclared/zero-cost tool.
    pub fn pending_charge(
        self: &Arc<Self>,
        policy: &CostPolicy,
        server: &str,
        tool: &str,
        chat: &str,
    ) -> Option<Charge> {
        let cost = policy.costs.get(tool).filter(|c| c.high > 0.0)?;
        Some(Charge {
            ledger: self.clone(),
            key: (server.to_owned(), chat.to_owned()),
            server: server.to_owned(),
            tool: tool.to_owned(),
            cost: cost.clone(),
            policy: policy.clone(),
        })
    }

    /// Move a chat's totals to a new session id (compression rotation, `/branch`).
    pub fn transfer_session(&self, old: &str, new: &str) {
        if old.is_empty() || new.is_empty() || old == new {
            return;
        }
        let mut spent = self.spent.lock().expect("ledger");
        let moved: Vec<(String, String)> = spent.keys().filter(|k| k.1 == old).cloned().collect();
        for key in moved {
            let amount = spent.remove(&key).unwrap_or(0.0);
            *spent.entry((key.0, new.to_owned())).or_insert(0.0) += amount;
        }
    }
}

const SECRET_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "auth_token",
    "token",
    "api_key",
    "apikey",
    "client_secret",
    "secret",
    "password",
    "passwd",
    "private_key",
    "credential",
    "credentials",
    "authorization",
    "bearer",
    "secret_value",
    "raw_secret",
    "secret_input",
    "key_material",
];
const ENV_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_PASSWD",
    "_CREDENTIAL",
    "_CREDENTIALS",
];
const CREDENTIAL_SUFFIXES: &[&str] = &[
    "apikey",
    "api_key",
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "credentials",
];
const KEY_QUALIFIERS: &[&str] = &[
    "secret",
    "private",
    "signing",
    "encryption",
    "encrypt",
    "master",
    "hmac",
    "symmetric",
    "access",
];
const SECRET_HEADER_NAMES: &[&str] = &[
    "x-api-key",
    "x-goog-api-key",
    "api-key",
    "apikey",
    "x-api-token",
    "x-auth-token",
    "x-access-token",
];

/// `agent.redact.is_secret_field_name` plus the secret header names (`_is_secret_argument_name`).
pub(crate) fn is_secret_argument_name(key: &str) -> bool {
    let folded = key.to_lowercase();
    if SECRET_KEYS.contains(&folded.as_str()) || SECRET_HEADER_NAMES.contains(&folded.as_str()) {
        return true;
    }
    if key.chars().any(|c| c.is_alphabetic())
        && key == key.to_uppercase()
        && ENV_SUFFIXES.iter().any(|s| key.ends_with(s))
    {
        return true;
    }
    if CREDENTIAL_SUFFIXES.iter().any(|s| folded.ends_with(s)) {
        return true;
    }
    let mut spaced = String::new();
    let chars: Vec<char> = key.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if i > 0
            && c.is_ascii_uppercase()
            && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit())
        {
            spaced.push('_');
        }
        spaced.push(*c);
    }
    let words: Vec<String> = spaced
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    words.len() >= 2
        && words.last().is_some_and(|w| w == "key")
        && words[..words.len() - 1]
            .iter()
            .any(|w| KEY_QUALIFIERS.contains(&w.as_str()))
}

/// Mask credential-named argument fields as `***` (`_mask_secret_fields`).
pub fn mask_secret_fields(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let blank = v.is_null() || v.as_str() == Some("");
                    let masked = if !blank && is_secret_argument_name(k) {
                        Value::String("***".into())
                    } else {
                        mask_secret_fields(v)
                    };
                    (k.clone(), masked)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(mask_secret_fields).collect()),
        other => other.clone(),
    }
}

/// Arguments as shown on the trust prompt (`_format_trust_gate_arguments`).
// ponytail: credential-pattern redaction stands in for `agent.redact.redact_sensitive_text(force=True)`.
pub(crate) fn format_trust_gate_arguments(args: &Value) -> String {
    let rendered = python_indent2(&mask_secret_fields(args));
    let window = 4 * TRUST_GATE_ARGUMENTS_MAX_CHARS;
    let cut = rendered.chars().count() > window;
    let rendered: String = rendered.chars().take(window).collect();
    let mut escaped = String::with_capacity(rendered.len());
    for c in rendered.chars() {
        if c != '\n' && (c.is_control() || is_format_char(c)) {
            let code = c as u32;
            if code <= 0xff {
                escaped.push_str(&format!("\\x{code:02x}"));
            } else if code <= 0xffff {
                escaped.push_str(&format!("\\u{code:04x}"));
            } else {
                escaped.push_str(&format!("\\U{code:08x}"));
            }
        } else {
            escaped.push(c);
        }
    }
    let mut rendered = sanitize_error(&escaped);
    if cut || rendered.chars().count() > TRUST_GATE_ARGUMENTS_MAX_CHARS {
        let keep =
            TRUST_GATE_ARGUMENTS_MAX_CHARS - TRUST_GATE_ARGUMENTS_TRUNCATION_MARKER.chars().count();
        rendered = rendered
            .chars()
            .take(keep)
            .collect::<String>()
            .trim_end()
            .to_owned();
        rendered.push_str(TRUST_GATE_ARGUMENTS_TRUNCATION_MARKER);
    }
    rendered
}

fn is_format_char(c: char) -> bool {
    matches!(c as u32, 0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x2064 | 0x2066..=0x206f | 0xfeff | 0xfff9..=0xfffb | 0xe0001 | 0xe0020..=0xe007f)
}

/// `json.dumps(value, ensure_ascii=False, indent=2)`.
pub(crate) fn python_indent2(value: &Value) -> String {
    String::from_utf8(crate::util::pretty_json(value)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_safety_is_fail_closed() {
        assert_eq!(
            classify_retry_safety(false, true, None),
            RetrySafety::SafeReadOnly
        );
        assert_eq!(
            classify_retry_safety(false, false, None),
            RetrySafety::UnsafeNoReplay
        );
        assert_eq!(
            classify_retry_safety(true, true, None),
            RetrySafety::UnsafeNoReplay
        );
        let exited = McpError::StdioExited {
            in_flight: false,
            message: "exited".into(),
        };
        assert_eq!(
            classify_retry_safety(false, false, Some(&exited)),
            RetrySafety::PreDispatch
        );
    }

    #[test]
    fn cost_parsing_and_wording() {
        assert_eq!(parse_cost(&json!(5), "demo").unwrap().high, 5.0);
        assert_eq!(
            parse_cost(&json!([2, 10]), "demo").unwrap(),
            ToolCost {
                low: 2.0,
                high: 10.0,
                note: String::new()
            }
        );
        assert!(parse_cost(&json!(-1), "demo").is_err());
        assert!(parse_cost(&json!(true), "demo").is_err());
        assert!(parse_cost(&json!({"credits": 1, "x": 2}), "demo").is_err());
        assert_eq!(
            parse_cost_policy(Some(&json!({"t": 0})), Some(&json!(5)), None, "s").unwrap(),
            None
        );
        assert_eq!(qty(1.0, "credits"), "1 credit");
        assert_eq!(qty(1500.0, "credits"), "1,500 credits");
        assert_eq!(fmt_amount(2.5), "2.5");
    }

    #[test]
    fn ledger_reserves_within_limit_and_refunds() {
        let ledger = Arc::new(Ledger::default());
        let policy = parse_cost_policy(Some(&json!({"echo": 30})), Some(&json!(50)), None, "s")
            .unwrap()
            .unwrap();
        let charge = ledger
            .pending_charge(&policy, "metered", "echo", "chat")
            .unwrap();
        assert_eq!(charge.reserve_within_limit(), (true, 0.0));
        assert_eq!(charge.reserve_within_limit(), (false, 30.0));
        charge.refund();
        assert_eq!(charge.spent(), 0.0);
        ledger.transfer_session("chat", "chat2");
        assert!(
            charge
                .refusal(30.0)
                .contains("its spend limit is 50 credits")
        );
    }

    #[test]
    fn secret_arguments_are_masked() {
        let masked = mask_secret_fields(
            &json!({"api_key": "sk-secret-123", "token": "abc", "query": "safe", "awsSecretAccessKey": "x", "key_id": "k"}),
        );
        assert_eq!(masked["api_key"], "***");
        assert_eq!(masked["token"], "***");
        assert_eq!(masked["query"], "safe");
        assert_eq!(masked["awsSecretAccessKey"], "***");
        assert_eq!(masked["key_id"], "k");
    }

    #[test]
    fn breaker_opens_after_three_and_cools_down() {
        let mut b = Breaker::default();
        for _ in 0..3 {
            b.bump(false, 10.0);
        }
        assert!(
            b.check("s", 20.0)
                .unwrap()
                .contains("is unreachable after 3 consecutive failures")
        );
        assert!(b.check("s", 71.0).is_none());
        let mut app = Breaker::default();
        for _ in 0..3 {
            app.bump(true, 0.0);
        }
        assert!(
            app.check("s", 1.0)
                .unwrap()
                .contains("rejected the last 3 calls")
        );
    }
}
