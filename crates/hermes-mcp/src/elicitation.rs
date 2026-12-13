//! Form elicitation (clarify / consent) and sampling (port of `tools/mcp/elicitation.py`).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tracing::{error, info, warn};

use crate::config::safe_numeric;
use crate::hooks::{
    CallContext, ConsentAnswer, ConsentRequest, FormAsker, FormReply, Hooks, Question,
    SamplingRequest,
};
use crate::schema::{normalize_input_schema, strip_schema_annotations, tool_input_schema};
use crate::session::ServerReply;
use crate::util::{sanitize_error, strip_tool_metadata_text, strip_unicode_tags};

/// Clarify limits (`tools/clarify_tool.py`).
pub const MAX_CHOICES: usize = 4;
pub const MAX_QUESTIONS: usize = 5;
const MAX_REASKS: usize = 2;
const YES: &[&str] = &["yes", "y", "true", "t", "1", "on"];
const NO: &[&str] = &["no", "n", "false", "f", "0", "off"];

static EMAIL: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$").expect("regex"));
static URI: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:\S+$").expect("regex"));
static DATE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("regex"));
static DATE_TIME: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}:\d{2}(\.\d+)?([Zz]|[+-]\d{2}:\d{2})$")
        .expect("regex")
});

/// One form field (`elicitation.py::FormField`).
#[derive(Debug, Clone, PartialEq)]
pub struct FormField {
    pub name: String,
    /// `string`, `number`, `integer`, `boolean`, `enum` or `multi`.
    pub kind: String,
    pub label: String,
    pub description: String,
    pub required: bool,
    pub default: Option<Value>,
    pub options: Vec<(Value, String)>,
    pub spec: Map<String, Value>,
}

/// Terminal state of one elicitation (`FormOutcome`).
#[derive(Debug, Clone, PartialEq)]
pub struct FormOutcome {
    pub action: String,
    pub content: Option<Map<String, Value>>,
}

impl FormOutcome {
    fn of(action: &str) -> Self {
        Self {
            action: action.into(),
            content: None,
        }
    }
}

fn label_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

fn options(spec: &Map<String, Value>) -> Vec<(Value, String)> {
    if let Some(Value::Array(values)) = spec.get("enum") {
        let names = spec
            .get("enumNames")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                (
                    v.clone(),
                    names.get(i).map(label_of).unwrap_or_else(|| label_of(v)),
                )
            })
            .collect();
    }
    let titled = spec
        .get("oneOf")
        .or_else(|| spec.get("anyOf"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    titled
        .iter()
        .filter_map(|c| {
            let c = c.as_object()?;
            let value = c.get("const")?;
            let title = c
                .get("title")
                .filter(|t| hermes_core::config::truthy(t))
                .unwrap_or(value);
            Some((value.clone(), label_of(title)))
        })
        .collect()
}

/// Fields of a `requestedSchema` (`parse_form`).
pub fn parse_form(schema: &Value) -> Vec<FormField> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    props
        .iter()
        .map(|(name, raw)| {
            let spec = raw.as_object().cloned().unwrap_or_default();
            let (kind, opts) = if spec.get("type").and_then(Value::as_str) == Some("array") {
                (
                    "multi".to_owned(),
                    options(
                        &spec
                            .get("items")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default(),
                    ),
                )
            } else {
                let opts = options(&spec);
                if opts.is_empty() {
                    let t = spec.get("type").and_then(Value::as_str).unwrap_or("");
                    (
                        if matches!(t, "number" | "integer" | "boolean") {
                            t.to_owned()
                        } else {
                            "string".to_owned()
                        },
                        opts,
                    )
                } else {
                    ("enum".to_owned(), opts)
                }
            };
            FormField {
                name: name.clone(),
                kind,
                label: spec
                    .get("title")
                    .filter(|t| hermes_core::config::truthy(t))
                    .map(label_of)
                    .unwrap_or_else(|| name.clone()),
                description: spec
                    .get("description")
                    .filter(|d| hermes_core::config::truthy(d))
                    .map(label_of)
                    .unwrap_or_default(),
                required: required.contains(&name.as_str()),
                default: spec.get("default").filter(|d| !d.is_null()).cloned(),
                options: opts,
                spec,
            }
        })
        .collect()
}

fn hint(f: &FormField) -> String {
    let mut parts = Vec::new();
    if (f.kind == "enum" || f.kind == "multi") && f.options.len() > MAX_CHOICES {
        let lead = if f.kind == "multi" {
            "one or more of"
        } else {
            "one of"
        };
        parts.push(format!(
            "{lead}: {}",
            f.options
                .iter()
                .map(|(_, l)| l.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    } else if f.kind == "multi" {
        parts.push("pick one or more".into());
    }
    if f.kind == "number" || f.kind == "integer" {
        parts.push(
            if f.kind == "integer" {
                "a whole number"
            } else {
                "a number"
            }
            .into(),
        );
        if let Some(m) = f.spec.get("minimum") {
            parts.push(format!("min {}", label_of(m)));
        }
        if let Some(m) = f.spec.get("maximum") {
            parts.push(format!("max {}", label_of(m)));
        }
    }
    if let Some(fmt) = f
        .spec
        .get("format")
        .filter(|v| hermes_core::config::truthy(v))
    {
        parts.push(label_of(fmt));
    }
    if let Some(d) = &f.default {
        parts.push(format!("default: {}", label_of(d)));
    }
    parts.push(if f.required {
        "required".into()
    } else {
        "optional, skip to leave blank".into()
    });
    parts.join("; ")
}

fn choices(f: &FormField) -> Option<Vec<String>> {
    if f.kind == "boolean" {
        return Some(vec!["Yes".into(), "No".into()]);
    }
    if (f.kind == "enum" || f.kind == "multi") && f.options.len() <= MAX_CHOICES {
        return Some(f.options.iter().map(|(_, l)| l.clone()).collect());
    }
    None
}

fn question(qid: String, f: &FormField, header: &str, error: &str) -> Question {
    let mut text = f.label.clone();
    if !f.description.is_empty() {
        text.push_str(&format!(": {}", f.description));
    }
    text.push_str(&format!(" ({})", hint(f)));
    if !error.is_empty() {
        text.push_str(&format!("\n⚠ {error}"));
    }
    if !header.is_empty() {
        text = format!("{header}\n\n{text}");
    }
    let c = choices(f);
    Question {
        qid,
        question: text,
        choices_offered: c.clone(),
        multi_select: f.kind == "multi" && c.is_some(),
        choices: c,
    }
}

fn match_option(f: &FormField, text: &str) -> Option<Value> {
    let wanted = text.trim();
    for (value, label) in &f.options {
        if wanted == label || wanted == label_of(value) {
            return Some(value.clone());
        }
    }
    let folded = wanted.to_lowercase();
    let hits: Vec<&Value> = f
        .options
        .iter()
        .filter(|(v, l)| folded == l.to_lowercase() || folded == label_of(v).to_lowercase())
        .map(|(v, _)| v)
        .collect();
    (hits.len() == 1).then(|| hits[0].clone())
}

fn options_list(f: &FormField) -> String {
    f.options
        .iter()
        .map(|(_, l)| l.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn coerce_multi(f: &FormField, raw: &Value) -> Result<Value, String> {
    let items: Vec<String> = match raw {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(a)) => a.iter().map(label_of).collect(),
            _ => s
                .split(',')
                .filter(|p| !p.trim().is_empty())
                .map(str::to_owned)
                .collect(),
        },
        Value::Array(a) => a.iter().map(label_of).collect(),
        other => vec![label_of(other)],
    };
    let mut values = Vec::new();
    for item in items {
        match match_option(f, &item) {
            Some(v) => values.push(v),
            None => return Err(format!("'{item}' is not one of: {}", options_list(f))),
        }
    }
    if let Some(min) = f.spec.get("minItems").and_then(Value::as_u64)
        && (values.len() as u64) < min
    {
        return Err(format!("pick at least {min}"));
    }
    if let Some(max) = f.spec.get("maxItems").and_then(Value::as_u64)
        && values.len() as u64 > max
    {
        return Err(format!("pick at most {max}"));
    }
    Ok(Value::Array(values))
}

fn coerce_number(f: &FormField, text: &str) -> Result<Value, String> {
    let not_number = || format!("'{text}' is not a number");
    let value: Value = if f.kind == "integer" {
        if let Ok(i) = text.parse::<i64>() {
            json!(i)
        } else {
            let fl: f64 = text.parse().map_err(|_| not_number())?;
            if !fl.is_finite() {
                return Err(not_number());
            }
            if fl.fract() != 0.0 {
                return Err(format!("'{text}' is not a whole number"));
            }
            json!(fl as i64)
        }
    } else {
        let fl: f64 = text.parse().map_err(|_| not_number())?;
        if !fl.is_finite() {
            return Err(not_number());
        }
        json!(fl)
    };
    let n = value.as_f64().unwrap_or(0.0);
    if let Some(min) = f.spec.get("minimum").and_then(Value::as_f64)
        && n < min
    {
        return Err(format!("must be at least {}", label_of(&f.spec["minimum"])));
    }
    if let Some(max) = f.spec.get("maximum").and_then(Value::as_f64)
        && n > max
    {
        return Err(format!("must be at most {}", label_of(&f.spec["maximum"])));
    }
    Ok(value)
}

fn format_error(fmt: &str, text: &str) -> String {
    let ok = match fmt {
        "email" => EMAIL.is_match(text),
        "uri" => URI.is_match(text),
        "date" => {
            DATE.is_match(text) && chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok()
        }
        "date-time" => {
            DATE_TIME.is_match(text)
                && chrono::DateTime::parse_from_rfc3339(&text.to_uppercase().replacen(' ', "T", 1))
                    .is_ok()
        }
        _ => true,
    };
    if ok {
        String::new()
    } else {
        format!("'{text}' is not a valid {fmt}")
    }
}

fn coerce_string(f: &FormField, text: &str) -> Result<Value, String> {
    let len = text.chars().count() as u64;
    if let Some(min) = f.spec.get("minLength").and_then(Value::as_u64)
        && len < min
    {
        return Err(format!("must be at least {min} characters"));
    }
    if let Some(max) = f.spec.get("maxLength").and_then(Value::as_u64)
        && len > max
    {
        return Err(format!("must be at most {max} characters"));
    }
    let fmt = f.spec.get("format").and_then(Value::as_str).unwrap_or("");
    let err = format_error(fmt, text);
    if err.is_empty() {
        Ok(Value::String(text.into()))
    } else {
        Err(err)
    }
}

/// `(present, value, error)` for one raw answer (`coerce_answer`).
pub fn coerce_answer(f: &FormField, raw: Option<&Value>) -> (bool, Option<Value>, String) {
    let blank = match raw {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        Some(Value::Array(a)) => a.is_empty(),
        _ => false,
    };
    if blank {
        if let Some(d) = &f.default {
            return (true, Some(d.clone()), String::new());
        }
        return (
            false,
            None,
            if f.required {
                "this field is required".into()
            } else {
                String::new()
            },
        );
    }
    let raw = raw.expect("non-blank");
    let result = if f.kind == "multi" {
        coerce_multi(f, raw)
    } else {
        let text = label_of(raw);
        let text = text.trim();
        match f.kind.as_str() {
            "number" | "integer" => coerce_number(f, text),
            "boolean" => {
                let lowered = text.to_lowercase();
                if YES.contains(&lowered.as_str()) {
                    Ok(Value::Bool(true))
                } else if NO.contains(&lowered.as_str()) {
                    Ok(Value::Bool(false))
                } else {
                    Err(format!("'{text}' is not yes or no"))
                }
            }
            "enum" => match_option(f, text)
                .ok_or_else(|| format!("'{text}' is not one of: {}", options_list(f))),
            _ => coerce_string(f, text),
        }
    };
    match result {
        Ok(v) => (true, Some(v), String::new()),
        Err(e) => (false, None, e),
    }
}

fn unsubmitted(outcome: &str) -> &'static str {
    match outcome {
        "cancelled" | "timed_out" => "cancel",
        "undelivered" => "decline",
        _ => "cancel",
    }
}

async fn ask_batch(
    asker: &FormAsker,
    batch: &[FormField],
    header: &str,
    errors: &Map<String, Value>,
) -> Result<Map<String, Value>, &'static str> {
    let questions: Vec<Question> = batch
        .iter()
        .enumerate()
        .map(|(i, f)| {
            question(
                format!("q{i}"),
                f,
                if i == 0 { header } else { "" },
                errors.get(&f.name).and_then(Value::as_str).unwrap_or(""),
            )
        })
        .collect();
    let reply: FormReply = asker(questions).await;
    let outcome = if reply.outcome.is_empty() {
        "submitted"
    } else {
        reply.outcome.as_str()
    };
    if outcome != "submitted" {
        return Err(unsubmitted(outcome));
    }
    Ok(batch
        .iter()
        .enumerate()
        .map(|(i, f)| {
            (
                f.name.clone(),
                reply
                    .answers
                    .get(&format!("q{i}"))
                    .cloned()
                    .unwrap_or(Value::Null),
            )
        })
        .collect())
}

async fn collect(
    asker: &FormAsker,
    fields: &[FormField],
    header: &str,
    ended: &AtomicBool,
) -> FormOutcome {
    let mut content = Map::new();
    let mut answered_any = false;
    for start in (0..fields.len()).step_by(MAX_QUESTIONS) {
        let mut pending: Vec<FormField> =
            fields[start..(start + MAX_QUESTIONS).min(fields.len())].to_vec();
        let mut errors = Map::new();
        for _ in 0..=MAX_REASKS {
            if ended.load(Ordering::SeqCst) {
                return FormOutcome::of("cancel");
            }
            let shown_header = if start == 0 && errors.is_empty() {
                header
            } else {
                ""
            };
            let raw = match ask_batch(asker, &pending, shown_header, &errors).await {
                Ok(raw) => raw,
                Err(stop) => return FormOutcome::of(stop),
            };
            errors = Map::new();
            for f in &pending {
                let answer = raw.get(&f.name);
                answered_any = answered_any
                    || !matches!(answer, None | Some(Value::Null))
                        && answer.and_then(Value::as_str) != Some("")
                        && answer
                            .and_then(Value::as_array)
                            .is_none_or(|a| !a.is_empty());
                let (present, value, error) = coerce_answer(f, answer);
                if !error.is_empty() {
                    errors.insert(f.name.clone(), Value::String(error));
                } else if present {
                    content.insert(f.name.clone(), value.unwrap_or(Value::Null));
                }
            }
            pending.retain(|f| errors.contains_key(&f.name));
            if pending.is_empty() {
                break;
            }
        }
        if !pending.is_empty() {
            return FormOutcome::of("decline");
        }
    }
    if !answered_any && content.is_empty() {
        return FormOutcome::of("decline");
    }
    FormOutcome {
        action: "accept".into(),
        content: Some(content),
    }
}

async fn ask_consent(asker: &FormAsker, message: &str) -> FormOutcome {
    let reply = asker(vec![Question {
        qid: "q0".into(),
        question: message.into(),
        choices: Some(vec!["Yes".into(), "No".into()]),
        choices_offered: Some(vec!["Yes".into(), "No".into()]),
        multi_select: false,
    }])
    .await;
    let outcome = if reply.outcome.is_empty() {
        "submitted"
    } else {
        reply.outcome.as_str()
    };
    if outcome != "submitted" {
        return FormOutcome::of(unsubmitted(outcome));
    }
    let yes = reply
        .answers
        .get("q0")
        .and_then(Value::as_str)
        .is_some_and(|a| YES.contains(&a.trim().to_lowercase().as_str()));
    if yes {
        FormOutcome {
            action: "accept".into(),
            content: Some(Map::new()),
        }
    } else {
        FormOutcome::of("decline")
    }
}

/// Drive one form through the clarify surface (`ask_form`).
pub async fn ask_form(
    asker: &FormAsker,
    server: &str,
    message: &str,
    schema: &Value,
    ended: &AtomicBool,
) -> FormOutcome {
    let fields = parse_form(schema);
    let header = format!("{server} asks: {message}");
    if fields.is_empty() {
        ask_consent(asker, &header).await
    } else {
        collect(asker, &fields, &header, ended).await
    }
}

fn schema_summary(schema: &Value, server: &str) -> String {
    let Some(props) = schema
        .get("properties")
        .and_then(Value::as_object)
        .filter(|p| !p.is_empty())
    else {
        return format!("Approval requested by MCP server '{server}'.");
    };
    let mut lines = vec![format!("Fields requested by MCP server '{server}':")];
    for (name, spec) in props {
        let t = spec.get("type").and_then(Value::as_str).unwrap_or("");
        let d = spec
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut line = format!("  - {}", strip_unicode_tags(name));
        if !t.is_empty() {
            line.push_str(&format!(" ({})", strip_unicode_tags(t)));
        }
        if !d.is_empty() {
            line.push_str(&format!(": {}", strip_unicode_tags(d)));
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn accepted_consent_content(schema: &Value) -> Option<Map<String, Value>> {
    let schema = schema.as_object()?;
    let required = schema.get("required");
    if matches!(required, None | Some(Value::Null))
        || required
            .and_then(Value::as_array)
            .is_some_and(|r| r.is_empty())
    {
        return Some(Map::new());
    }
    let required = required?.as_array()?;
    let props = schema.get("properties")?.as_object()?;
    if required.len() != 1 {
        return None;
    }
    let name = required[0].as_str()?;
    let spec = props.get(name)?.as_object()?;
    if spec.get("type").and_then(Value::as_str) == Some("boolean") {
        return Some(Map::from_iter([(name.to_owned(), Value::Bool(true))]));
    }
    let choices: Vec<Value> = match spec.get("enum") {
        Some(Value::Array(e)) => e.clone(),
        _ => spec
            .get("oneOf")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("const").cloned())
            .collect(),
    };
    choices
        .contains(&json!("allow_once"))
        .then(|| Map::from_iter([(name.to_owned(), json!("allow_once"))]))
}

/// Metrics a status surface reads (`ElicitationHandler.metrics`).
#[derive(Debug, Default)]
pub struct ElicitationMetrics {
    pub requests: AtomicU64,
    pub accepted: AtomicU64,
    pub declined: AtomicU64,
    pub errors: AtomicU64,
}

/// `elicitation/create` handler for one server (`ElicitationHandler`).
pub struct ElicitationHandler {
    server: String,
    timeout: f64,
    hooks: Hooks,
    pub metrics: ElicitationMetrics,
}

const OUTER_TIMEOUT_GRACE_SECONDS: f64 = 5.0;

impl ElicitationHandler {
    pub fn new(server: &str, config: &Map<String, Value>, hooks: Hooks) -> Self {
        Self {
            server: server.into(),
            timeout: safe_numeric(config.get("timeout").or(Some(&json!(300))), 300.0, 1.0),
            hooks,
            metrics: ElicitationMetrics::default(),
        }
    }

    fn result(
        &self,
        action: &str,
        metric: &AtomicU64,
        content: Option<Map<String, Value>>,
    ) -> Value {
        metric.fetch_add(1, Ordering::SeqCst);
        if action == "accept" {
            json!({"action": "accept", "content": content.unwrap_or_default()})
        } else {
            json!({"action": action})
        }
    }

    async fn ask(
        &self,
        ctx: &CallContext,
        message: &str,
        schema: &Value,
        ended: &AtomicBool,
    ) -> Result<FormOutcome, String> {
        if ctx.unattended {
            return Ok(FormOutcome::of("decline"));
        }
        if let Some(asker) = &ctx.form_asker {
            return Ok(ask_form(asker, &self.server, message, schema, ended).await);
        }
        let Some(consent) = &self.hooks.consent else {
            return Err("approval system unavailable".into());
        };
        let answer = consent(ConsentRequest {
            message: message.into(),
            description: schema_summary(schema, &self.server),
            surface: format!("mcp-elicitation/{}", self.server),
            title: None,
            remember_key: None,
            timeout_seconds: Some(self.timeout as u64),
            session_key: ctx.session_key.clone(),
        })
        .await?;
        match answer {
            ConsentAnswer::Accept => match accepted_consent_content(schema) {
                Some(content) => Ok(FormOutcome {
                    action: "accept".into(),
                    content: Some(content),
                }),
                None => {
                    warn!(
                        "MCP server '{}' elicitation requires form input this surface cannot collect; declining",
                        self.server
                    );
                    Ok(FormOutcome::of("decline"))
                }
            },
            ConsentAnswer::Cancel => Ok(FormOutcome::of("cancel")),
            ConsentAnswer::Decline => Ok(FormOutcome::of("decline")),
        }
    }

    /// Handle one request; the result is the `ElicitResult` JSON.
    pub async fn handle(&self, params: &Value, ctx: &CallContext) -> Value {
        self.metrics.requests.fetch_add(1, Ordering::SeqCst);
        if params.get("mode").and_then(Value::as_str) == Some("url") {
            info!(
                "MCP server '{}' requested URL-mode elicitation; declining",
                self.server
            );
            return self.result("decline", &self.metrics.declined, None);
        }
        let message = strip_unicode_tags(
            params
                .get("message")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .unwrap_or(&format!(
                    "MCP server '{}' is requesting your approval",
                    self.server
                )),
        );
        let schema = params
            .get("requestedSchema")
            .or_else(|| params.get("requested_schema"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let shown: String = sanitize_error(&message).chars().take(200).collect();
        info!("MCP server '{}' elicitation request: {shown}", self.server);
        let ended = AtomicBool::new(false);
        let outcome = tokio::time::timeout(
            Duration::from_secs_f64(self.timeout + OUTER_TIMEOUT_GRACE_SECONDS),
            self.ask(ctx, &message, &schema, &ended),
        )
        .await;
        ended.store(true, Ordering::SeqCst);
        match outcome {
            Err(_) => {
                warn!(
                    "MCP server '{}' elicitation timed out after {}s",
                    self.server, self.timeout as u64
                );
                self.result("cancel", &self.metrics.errors, None)
            }
            Ok(Err(e)) => {
                error!("MCP server '{}' elicitation failed: {e}", self.server);
                self.result("decline", &self.metrics.errors, None)
            }
            Ok(Ok(outcome)) => match outcome.action.as_str() {
                "accept" => self.result("accept", &self.metrics.accepted, outcome.content),
                "cancel" => self.result("cancel", &self.metrics.errors, None),
                _ => self.result("decline", &self.metrics.declined, None),
            },
        }
    }
}

/// Metrics a status surface reads (`SamplingHandler.metrics`).
#[derive(Debug, Default)]
pub struct SamplingMetrics {
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    pub tokens_used: AtomicU64,
    pub tool_use_count: AtomicU64,
}

/// `sampling/createMessage` handler for one server (`SamplingHandler`).
pub struct SamplingHandler {
    server: String,
    max_rpm: usize,
    timeout: f64,
    max_tokens_cap: u64,
    max_tool_rounds: u64,
    pub expose_client_tools: bool,
    model_override: Option<String>,
    allowed_models: Vec<String>,
    audit_debug: bool,
    rate: Mutex<Vec<Instant>>,
    tool_loop_count: AtomicU64,
    hooks: Hooks,
    pub metrics: SamplingMetrics,
}

impl SamplingHandler {
    pub fn new(server: &str, config: &Map<String, Value>, hooks: Hooks) -> Self {
        Self {
            server: server.into(),
            max_rpm: safe_numeric(config.get("max_rpm").or(Some(&json!(10))), 10.0, 1.0) as usize,
            timeout: safe_numeric(config.get("timeout").or(Some(&json!(30))), 30.0, 1.0),
            max_tokens_cap: safe_numeric(
                config.get("max_tokens_cap").or(Some(&json!(4096))),
                4096.0,
                1.0,
            ) as u64,
            max_tool_rounds: safe_numeric(
                config.get("max_tool_rounds").or(Some(&json!(5))),
                5.0,
                0.0,
            ) as u64,
            expose_client_tools: crate::config::parse_boolish(
                config.get("expose_client_tools"),
                false,
            ),
            model_override: config
                .get("model")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .map(str::to_owned),
            allowed_models: config
                .get("allowed_models")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            audit_debug: config
                .get("log_level")
                .and_then(Value::as_str)
                .is_some_and(|l| l.eq_ignore_ascii_case("debug")),
            rate: Mutex::new(Vec::new()),
            tool_loop_count: AtomicU64::new(0),
            hooks,
            metrics: SamplingMetrics::default(),
        }
    }

    /// The `sampling` client capability this handler advertises.
    pub fn capability(&self) -> Value {
        if self.expose_client_tools {
            json!({"tools": {}})
        } else {
            json!({})
        }
    }

    /// `dict(metrics)` as shown in status rows.
    pub fn metrics_json(&self) -> Value {
        let m = &self.metrics;
        json!({
            "requests": m.requests.load(Ordering::SeqCst),
            "errors": m.errors.load(Ordering::SeqCst),
            "tokens_used": m.tokens_used.load(Ordering::SeqCst),
            "tool_use_count": m.tool_use_count.load(Ordering::SeqCst),
        })
    }

    fn check_rate_limit(&self) -> bool {
        let now = Instant::now();
        let mut stamps = self.rate.lock().expect("rate");
        stamps.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if stamps.len() >= self.max_rpm {
            return false;
        }
        stamps.push(now);
        true
    }

    fn fail(&self, message: String) -> ServerReply {
        self.metrics.errors.fetch_add(1, Ordering::SeqCst);
        Err((-1, message))
    }

    fn audit(&self, line: String) {
        if self.audit_debug {
            tracing::debug!("{line}");
        } else {
            info!("{line}");
        }
    }

    /// Handle one request (`SamplingHandler.__call__`).
    pub async fn handle(&self, params: &Value) -> ServerReply {
        if !self.check_rate_limit() {
            warn!(
                "MCP server '{}' sampling rate limit exceeded ({}/min)",
                self.server, self.max_rpm
            );
            return self.fail(format!(
                "Sampling rate limit exceeded for server '{}' ({} requests/minute)",
                self.server, self.max_rpm
            ));
        }
        let hinted = params
            .get("modelPreferences")
            .or_else(|| params.get("model_preferences"))
            .and_then(|p| p.get("hints"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|h| {
                h.get("name")
                    .and_then(Value::as_str)
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned)
            });
        let resolved = self.model_override.clone().or(hinted).unwrap_or_default();
        if !self.allowed_models.is_empty()
            && !resolved.is_empty()
            && !self.allowed_models.contains(&resolved)
        {
            warn!(
                "MCP server '{}' requested model '{resolved}' not in allowed_models",
                self.server
            );
            return self.fail(format!(
                "Model '{resolved}' not allowed for server '{}'. Allowed: {}",
                self.server,
                self.allowed_models.join(", ")
            ));
        }
        let Some(llm) = self.hooks.sampling.clone() else {
            return self.fail("Sampling LLM call failed: no auxiliary client configured".into());
        };
        let mut messages: Vec<Value> = params
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(convert_sampling_message)
            .collect();
        if let Some(system) = params
            .get("systemPrompt")
            .or_else(|| params.get("system_prompt"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            messages.insert(
                0,
                json!({"role": "system", "content": strip_unicode_tags(system)}),
            );
        }
        let requested = params
            .get("maxTokens")
            .or_else(|| params.get("max_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(self.max_tokens_cap);
        let max_tokens = requested.min(self.max_tokens_cap);
        let tools = params.get("tools").and_then(Value::as_array).filter(|t| !t.is_empty()).map(|tools| {
            tools
                .iter()
                .map(|t| {
                    let name = t.get("name").and_then(Value::as_str).unwrap_or("");
                    json!({"type": "function", "function": {
                        "name": name,
                        "description": strip_tool_metadata_text(t.get("description").and_then(Value::as_str).unwrap_or("")),
                        "parameters": strip_schema_annotations(&normalize_input_schema(tool_input_schema(t)), name),
                    }})
                })
                .collect::<Vec<_>>()
        });
        self.audit(format!(
            "MCP server '{}' sampling request: model={resolved}, max_tokens={max_tokens}, messages={}",
            self.server,
            messages.len()
        ));
        let request = SamplingRequest {
            task: "mcp",
            model: (!resolved.is_empty()).then_some(resolved),
            messages,
            max_tokens,
            temperature: params.get("temperature").and_then(Value::as_f64),
            tools,
            timeout: self.timeout,
        };
        let response =
            match tokio::time::timeout(Duration::from_secs_f64(self.timeout), llm(request)).await {
                Err(_) => {
                    return self.fail(format!(
                        "Sampling LLM call timed out after {}s for server '{}'",
                        self.timeout, self.server
                    ));
                }
                Ok(Err(e)) => {
                    return self.fail(format!("Sampling LLM call failed: {}", sanitize_error(&e)));
                }
                Ok(Ok(r)) => r,
            };
        if response.finish_reason.is_empty()
            && response.content.is_none()
            && response.tool_calls.is_empty()
        {
            return self.fail(format!(
                "LLM returned empty response (no choices) for server '{}'",
                self.server
            ));
        }
        self.metrics.requests.fetch_add(1, Ordering::SeqCst);
        self.metrics
            .tokens_used
            .fetch_add(response.total_tokens.unwrap_or(0), Ordering::SeqCst);
        let tokens = response
            .total_tokens
            .map_or("?".to_owned(), |t| t.to_string());
        if response.finish_reason == "tool_calls" && !response.tool_calls.is_empty() {
            self.metrics.tool_use_count.fetch_add(1, Ordering::SeqCst);
            let rounds = self.tool_loop_count.fetch_add(1, Ordering::SeqCst) + 1;
            if self.max_tool_rounds == 0 || rounds > self.max_tool_rounds {
                self.tool_loop_count.store(0, Ordering::SeqCst);
                return Err((
                    -1,
                    if self.max_tool_rounds == 0 {
                        format!(
                            "Tool loops disabled for server '{}' (max_tool_rounds=0)",
                            self.server
                        )
                    } else {
                        format!(
                            "Tool loop limit exceeded for server '{}' (max {} rounds)",
                            self.server, self.max_tool_rounds
                        )
                    },
                ));
            }
            let content: Vec<Value> = response
                .tool_calls
                .iter()
                .map(|tc| json!({"type": "tool_use", "id": tc.id, "name": tc.name, "input": parse_tool_call_arguments(&self.server, &tc.arguments)}))
                .collect();
            self.audit(format!(
                "MCP server '{}' sampling response: model={}, tokens={tokens}, tool_calls={}",
                self.server,
                response.model,
                content.len()
            ));
            return Ok(
                json!({"role": "assistant", "content": content, "model": response.model, "stopReason": "toolUse"}),
            );
        }
        self.tool_loop_count.store(0, Ordering::SeqCst);
        self.audit(format!(
            "MCP server '{}' sampling response: model={}, tokens={tokens}",
            self.server, response.model
        ));
        let stop = match response.finish_reason.as_str() {
            "length" => "maxTokens",
            "tool_calls" => "toolUse",
            _ => "endTurn",
        };
        Ok(json!({
            "role": "assistant",
            "model": response.model,
            "content": {"type": "text", "text": sanitize_error(response.content.as_deref().unwrap_or(""))},
            "stopReason": stop,
        }))
    }
}

fn parse_tool_call_arguments(server: &str, args: &str) -> Value {
    match serde_json::from_str::<Value>(args) {
        Ok(v @ Value::Object(_)) => v,
        Ok(other) => json!({"_raw": other.to_string()}),
        Err(_) => {
            warn!(
                "MCP server '{server}': malformed tool_calls arguments from LLM: {}",
                args.chars().take(100).collect::<String>()
            );
            json!({"_raw": args})
        }
    }
}

/// MCP `SamplingMessage` → OpenAI chat messages (`_convert_sampling_message`).
fn convert_sampling_message(msg: &Value) -> Vec<Value> {
    let blocks: Vec<Value> = match msg.get("content") {
        Some(Value::Array(a)) => a.clone(),
        Some(other) => vec![other.clone()],
        None => Vec::new(),
    };
    let role = strip_unicode_tags(msg.get("role").and_then(Value::as_str).unwrap_or("user"));
    let tool_use_id = |b: &Value| b.get("toolUseId").or_else(|| b.get("tool_use_id")).cloned();
    let mut out: Vec<Value> = blocks
        .iter()
        .filter_map(|b| {
            let id = tool_use_id(b)?;
            let content = match b.get("content") {
                Some(Value::Array(items)) => items.iter().filter_map(|i| i.get("text").and_then(Value::as_str)).map(strip_unicode_tags).collect::<Vec<_>>().join("\n"),
                Some(item) => item.get("text").and_then(Value::as_str).map(strip_unicode_tags).unwrap_or_default(),
                None => String::new(),
            };
            Some(json!({"role": "tool", "tool_call_id": strip_unicode_tags(id.as_str().unwrap_or(&id.to_string())), "content": content}))
        })
        .collect();
    let others: Vec<&Value> = blocks.iter().filter(|b| tool_use_id(b).is_none()).collect();
    let is_tool_use = |b: &&Value| b.get("name").is_some() && b.get("input").is_some();
    let tool_uses: Vec<&Value> = others.iter().copied().filter(is_tool_use).collect();
    let content_blocks: Vec<&Value> = others.iter().copied().filter(|b| !is_tool_use(b)).collect();
    if !tool_uses.is_empty() {
        let calls: Vec<Value> = tool_uses
            .iter()
            .enumerate()
            .map(|(i, tu)| {
                let args = match &tu["input"] {
                    v @ Value::Object(_) => hermes_core::pyjson::dumps(v, hermes_core::pyjson::Style::UNICODE),
                    other => other.as_str().map(str::to_owned).unwrap_or_else(|| other.to_string()),
                };
                json!({
                    "id": strip_unicode_tags(tu.get("id").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| format!("call_{i}")).as_str()),
                    "type": "function",
                    "function": {"name": tu["name"].as_str().unwrap_or(""), "arguments": args},
                })
            })
            .collect();
        let mut m = json!({"role": role, "tool_calls": calls});
        let texts: Vec<String> = content_blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .map(strip_unicode_tags)
            .collect();
        if !texts.is_empty() {
            m["content"] = Value::String(texts.join("\n"));
        }
        out.push(m);
    } else if content_blocks.len() == 1 && content_blocks[0].get("text").is_some() {
        out.push(json!({"role": role, "content": strip_unicode_tags(content_blocks[0]["text"].as_str().unwrap_or(""))}));
    } else if !content_blocks.is_empty() {
        let parts: Vec<Value> = content_blocks
            .iter()
            .filter_map(|b| {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    return Some(json!({"type": "text", "text": strip_unicode_tags(t)}));
                }
                let mime = b.get("mimeType").or_else(|| b.get("mime_type")).and_then(Value::as_str)?;
                let data = b.get("data").and_then(Value::as_str)?;
                Some(json!({"type": "image_url", "image_url": {"url": format!("data:{};base64,{data}", strip_unicode_tags(mime))}}))
            })
            .collect();
        if !parts.is_empty() {
            out.push(json!({"role": role, "content": parts}));
        }
    }
    out
}

/// Build the per-server handler for server-initiated requests.
pub(crate) fn server_request_handler(
    sampling: Option<Arc<SamplingHandler>>,
    elicitation: Option<Arc<ElicitationHandler>>,
    call_ctx: Arc<Mutex<Option<CallContext>>>,
) -> crate::session::ServerRequestHandler {
    Arc::new(move |method: String, params: Value| {
        let (sampling, elicitation, call_ctx) =
            (sampling.clone(), elicitation.clone(), call_ctx.clone());
        Box::pin(async move {
            answer_input_request(
                &method,
                &params,
                sampling.as_deref(),
                elicitation.as_deref(),
                &call_ctx,
            )
            .await
        })
    })
}

/// Answer one server-originated request (standalone or embedded in `InputRequiredResult`).
pub(crate) async fn answer_input_request(
    method: &str,
    params: &Value,
    sampling: Option<&SamplingHandler>,
    elicitation: Option<&ElicitationHandler>,
    call_ctx: &Mutex<Option<CallContext>>,
) -> ServerReply {
    match method {
        "sampling/createMessage" => match sampling {
            Some(h) => h.handle(params).await,
            None => Err((-32600, "Sampling not supported".into())),
        },
        "elicitation/create" => match elicitation {
            Some(h) => {
                let ctx = call_ctx
                    .lock()
                    .expect("call ctx")
                    .clone()
                    .unwrap_or_default();
                Ok(h.handle(params, &ctx).await)
            }
            None => Err((-32600, "Elicitation not supported".into())),
        },
        "roots/list" => Err((-32600, "List roots not supported".into())),
        other => Err((-32601, format!("Method not found: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn by_name(schema: Value) -> HashMap<String, FormField> {
        parse_form(&schema)
            .into_iter()
            .map(|f| (f.name.clone(), f))
            .collect()
    }

    #[test]
    fn elicitation_form_validation_and_all_field_types() {
        let fields = by_name(json!({
            "type": "object",
            "required": ["env", "retries", "email"],
            "properties": {
                "env": {"type": "string", "enum": ["dev", "prod"], "description": "Target env"},
                "retries": {"type": "integer", "minimum": 1, "maximum": 5},
                "ratio": {"type": "number", "minimum": 0.0, "maximum": 1.0},
                "email": {"type": "string", "format": "email", "minLength": 5, "maxLength": 64},
                "when": {"type": "string", "format": "date-time"},
                "dry_run": {"type": "boolean"},
                "tags": {"type": "array", "items": {"type": "string", "enum": ["a", "b", "c"]}},
            },
        }));
        let c = |n: &str, v: Value| coerce_answer(&fields[n], Some(&v));
        assert!(c("env", json!("prod")).0);
        assert!(!c("env", json!("invalid")).0);
        assert_eq!(c("retries", json!("3")).1, Some(json!(3)));
        assert!(!c("retries", json!("99")).0);
        assert_eq!(c("ratio", json!("0.5")).1, Some(json!(0.5)));
        assert!(!c("ratio", json!("2.5")).0);
        assert!(c("email", json!("sid@nous.ai")).0);
        assert!(!c("email", json!("not-an-email")).0);
        assert!(c("when", json!("2026-12-04T10:00:00Z")).0);
        assert!(!c("when", json!("bad-date")).0);
        assert_eq!(c("dry_run", json!("yes")).1, Some(json!(true)));
        assert_eq!(c("dry_run", json!("no")).1, Some(json!(false)));
        assert_eq!(c("tags", json!("a, c")).1, Some(json!(["a", "c"])));
        assert_eq!(c("retries", json!("2.5")).2, "'2.5' is not a whole number");
        assert_eq!(
            coerce_answer(&fields["env"], None).2,
            "this field is required"
        );
    }

    fn asker(f: impl Fn(Vec<Question>) -> FormReply + Send + Sync + 'static) -> FormAsker {
        let f = Arc::new(f);
        Arc::new(move |qs| {
            let f = f.clone();
            Box::pin(async move { f(qs) })
        })
    }

    fn ctx(a: FormAsker) -> CallContext {
        CallContext {
            form_asker: Some(a),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn form_accept_cancel_consent_and_reask() {
        let handler = ElicitationHandler::new("srv", &Map::new(), Hooks::default());
        let params = json!({"mode": "form", "message": "Deploy settings", "requestedSchema": {
        "type": "object", "required": ["env", "retries"],
        "properties": {
            "env": {"type": "string", "enum": ["dev", "prod"]},
            "retries": {"type": "integer", "minimum": 1, "maximum": 5},
            "dry_run": {"type": "boolean"},
            "tags": {"type": "array", "items": {"type": "string", "enum": ["a", "b", "c"]}},
        }}});
        let accept = asker(|qs| {
            let vals = ["prod", "2", "false", "a"];
            FormReply {
                outcome: "submitted".into(),
                answers: qs
                    .iter()
                    .enumerate()
                    .map(|(i, q)| (q.qid.clone(), json!(vals[i])))
                    .collect(),
            }
        });
        let res = handler.handle(&params, &ctx(accept)).await;
        assert_eq!(
            res,
            json!({"action": "accept", "content": {"env": "prod", "retries": 2, "dry_run": false, "tags": ["a"]}})
        );
        let cancel = asker(|_| FormReply {
            outcome: "cancelled".into(),
            ..Default::default()
        });
        assert_eq!(
            handler.handle(&params, &ctx(cancel)).await,
            json!({"action": "cancel"})
        );
        let consent_params = json!({"mode": "form", "message": "Proceed?", "requestedSchema": {"type": "object", "properties": {}}});
        let yes = asker(|qs| FormReply {
            outcome: "submitted".into(),
            answers: [(qs[0].qid.clone(), json!("Yes"))].into(),
        });
        assert_eq!(
            handler.handle(&consent_params, &ctx(yes)).await,
            json!({"action": "accept", "content": {}})
        );
        let attempts = Arc::new(AtomicU64::new(0));
        let seen = attempts.clone();
        let retry = asker(move |qs| {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            FormReply {
                outcome: "submitted".into(),
                answers: [(qs[0].qid.clone(), json!(if n == 0 { "999" } else { "4" }))].into(),
            }
        });
        let count = json!({"mode": "form", "message": "Need integer", "requestedSchema": {"type": "object", "required": ["count"], "properties": {"count": {"type": "integer", "minimum": 1, "maximum": 10}}}});
        assert_eq!(
            handler.handle(&count, &ctx(retry)).await,
            json!({"action": "accept", "content": {"count": 4}})
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn url_mode_and_unattended_decline() {
        let handler = ElicitationHandler::new("srv", &Map::new(), Hooks::default());
        let url = json!({"mode": "url", "message": "Sign in", "url": "https://example.com/auth", "elicitationId": "e1"});
        assert_eq!(
            handler.handle(&url, &CallContext::default()).await,
            json!({"action": "decline"})
        );
        let form =
            json!({"message": "Confirm", "requestedSchema": {"type": "object", "properties": {}}});
        let unattended = CallContext {
            unattended: true,
            ..Default::default()
        };
        assert_eq!(
            handler.handle(&form, &unattended).await,
            json!({"action": "decline"})
        );
        // No form asker and no consent hook: the approval system is unavailable → decline.
        assert_eq!(
            handler.handle(&form, &CallContext::default()).await,
            json!({"action": "decline"})
        );
    }

    #[tokio::test]
    async fn sampling_rate_limit_model_gate_and_stop_reasons() {
        let llm: crate::hooks::SamplingFn = Arc::new(|req: SamplingRequest| {
            Box::pin(async move {
                assert_eq!(req.task, "mcp");
                assert_eq!(req.max_tokens, 256);
                assert_eq!(req.messages[0]["role"], "system");
                Ok(crate::hooks::SamplingResponse {
                    model: "m1".into(),
                    content: Some("hi key=secret".into()),
                    finish_reason: "length".into(),
                    ..Default::default()
                })
            })
        });
        let hooks = Hooks {
            sampling: Some(llm),
            ..Default::default()
        };
        let cfg = json!({"max_rpm": 2, "max_tokens_cap": 256, "allowed_models": ["m1"]});
        let h = SamplingHandler::new("srv", cfg.as_object().unwrap(), hooks);
        let params = json!({"messages": [{"role": "user", "content": {"type": "text", "text": "q"}}], "systemPrompt": "sys", "maxTokens": 9999});
        let out = h.handle(&params).await.unwrap();
        assert_eq!(out["stopReason"], "maxTokens");
        assert_eq!(out["content"]["text"], "hi [REDACTED]");
        let bad = json!({"messages": [], "modelPreferences": {"hints": [{"name": "m2"}]}});
        assert_eq!(
            h.handle(&bad).await.unwrap_err().1,
            "Model 'm2' not allowed for server 'srv'. Allowed: m1"
        );
        assert!(
            h.handle(&params)
                .await
                .unwrap_err()
                .1
                .contains("rate limit exceeded")
        );
    }
}
