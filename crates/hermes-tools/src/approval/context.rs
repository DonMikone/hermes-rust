//! Who is asking, from where, under which `approvals.*` policy (`approval/context.py`).

use crate::ToolCtx;
use hermes_core::config::{config_path, read_config_doc};
use serde_json::Value;
use std::sync::LazyLock;

use super::pyre::Re;

static DENY_KEY_RE: LazyLock<Re> = LazyLock::new(|| Re::table("context._DENY_KEY_RE"));

const UNATTENDED_APPROVAL_PLATFORMS: [&str; 3] = ["webhook", "msgraph_webhook", "api_server"];
pub(crate) const NOTIFIER_BLIND_APPROVAL_PLATFORMS: [&str; 2] = ["webhook", "msgraph_webhook"];
const LOCAL_PLATFORMS: [&str; 4] = ["", "cli", "tui", "local"];

/// `utils.is_truthy_value` for strings.
pub fn is_truthy(s: &str) -> bool {
    matches!(
        s.trim().to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub fn env_enabled(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| is_truthy(&v))
}

/// The approvals block of the effective config (`{}` when absent).
pub fn approvals(ctx: &ToolCtx) -> &Value {
    static EMPTY: Value = Value::Null;
    ctx.config.get("approvals").unwrap_or(&EMPTY)
}

fn approvals_key<'a>(ctx: &'a ToolCtx, key: &str) -> Option<&'a Value> {
    approvals(ctx).get(key)
}

/// The config file cannot vouch for `approvals.deny` (unparsable text that may declare rules).
pub fn deny_rules_unverifiable(ctx: &ToolCtx) -> bool {
    let path = config_path(&ctx.home);
    if read_config_doc(&path).is_ok() {
        return false;
    }
    match std::fs::read(&path) {
        Err(_) => true,
        Ok(bytes) => {
            let text =
                String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes))
                    .into_owned();
            text.contains('\0') || DENY_KEY_RE.is_match(&text)
        }
    }
}

/// `_normalize_approval_mode`: YAML `off` (false) is "off"; unknown values fall back to manual.
pub fn normalize_mode(v: Option<&Value>) -> &'static str {
    match v {
        Some(Value::Bool(false)) => "off",
        Some(Value::Bool(true)) => "manual",
        Some(Value::String(s)) => match s.trim().to_lowercase().as_str() {
            "manual" => "manual",
            "smart" => "smart",
            "off" => "off",
            other => {
                if !other.is_empty() {
                    tracing::warn!(
                        "Unknown approvals.mode {s:?} — defaulting to 'manual'. Valid values: manual, smart, off"
                    );
                }
                "manual"
            }
        },
        _ => "manual",
    }
}

/// `approvals.mode` (manual | smart | off).
pub fn approval_mode(ctx: &ToolCtx) -> &'static str {
    normalize_mode(Some(
        approvals_key(ctx, "mode").unwrap_or(&Value::String("manual".into())),
    ))
}

/// `approvals.timeout` (default 300).
pub fn approval_timeout(ctx: &ToolCtx) -> i64 {
    match approvals_key(ctx, "timeout") {
        None => 300,
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(300),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(300),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(_) => 300,
    }
}

/// `approvals.<key>` as approve | deny (default deny); `str()` of a YAML bool never reads approve.
fn binary_mode(ctx: &ToolCtx, key: &str) -> &'static str {
    let raw = match approvals_key(ctx, key) {
        None | Some(Value::Null) => "deny".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(v) => v.to_string(),
    };
    if matches!(
        raw.trim().to_lowercase().as_str(),
        "approve" | "off" | "allow" | "yes"
    ) {
        "approve"
    } else {
        "deny"
    }
}

pub fn cron_mode(ctx: &ToolCtx) -> &'static str {
    binary_mode(ctx, "cron_mode")
}
pub fn single_query_mode(ctx: &ToolCtx) -> &'static str {
    binary_mode(ctx, "single_query_mode")
}
pub fn unattended_mode(ctx: &ToolCtx) -> &'static str {
    binary_mode(ctx, "unattended_mode")
}

/// `approvals.denial_breaker_threshold` (default 3; <= 0 disables).
pub fn denial_breaker_threshold(ctx: &ToolCtx) -> i64 {
    match approvals_key(ctx, "denial_breaker_threshold") {
        None => 3,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(3),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(3),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(_) => 3,
    }
}

/// `approvals.smart_policy`, stripped.
pub fn smart_policy(ctx: &ToolCtx) -> String {
    approvals_key(ctx, "smart_policy")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// The session platform a gateway binds (`HERMES_SESSION_PLATFORM`); empty for local surfaces.
pub fn session_platform(ctx: &ToolCtx) -> &str {
    if LOCAL_PLATFORMS.contains(&ctx.platform.as_str()) || ctx.platform == "cron" {
        ""
    } else {
        &ctx.platform
    }
}

pub fn is_cron(ctx: &ToolCtx) -> bool {
    ctx.unattended == Some("cron") || ctx.platform == "cron" || env_enabled("HERMES_CRON_SESSION")
}

pub fn is_single_query(ctx: &ToolCtx) -> bool {
    ctx.unattended == Some("single_query") || env_enabled("HERMES_SINGLE_QUERY_SESSION")
}

pub fn is_unattended_platform(ctx: &ToolCtx) -> bool {
    UNATTENDED_APPROVAL_PLATFORMS.contains(&session_platform(ctx))
}

/// What started the running turn when Hermes started it by itself.
pub fn unattended_turn_starter(ctx: &ToolCtx) -> Option<&'static str> {
    match ctx.turn_origin.as_deref()? {
        "kanban_wake" => Some("a Kanban notification"),
        "process_notification" => Some("a background process notification"),
        "delegation_result" => Some("a background delegation's result"),
        _ => None,
    }
}

pub fn is_unattended_turn(ctx: &ToolCtx) -> bool {
    unattended_turn_starter(ctx).is_some()
}

/// A Hermes turn (not a person) started this single-query run.
pub fn is_hermes_launched_single_query(ctx: &ToolCtx) -> bool {
    ctx.hermes_launched
}

/// `_no_user_can_answer`.
pub fn no_user_can_answer(ctx: &ToolCtx) -> bool {
    is_single_query(ctx) || is_cron(ctx) || is_unattended_platform(ctx)
}

pub fn is_interactive_cli(ctx: &ToolCtx) -> bool {
    ctx.interactive
}

/// A gateway/API session that can answer an approval (never cron or an unattended platform).
pub fn is_gateway(ctx: &ToolCtx) -> bool {
    if is_cron(ctx) || is_unattended_platform(ctx) {
        return false;
    }
    ctx.gateway_session
        || env_enabled("HERMES_GATEWAY_SESSION")
        || !session_platform(ctx).is_empty()
}

/// The ONE human wording for an approval window: 300 → "5 minutes".
pub fn format_approval_window(ctx: &ToolCtx, seconds: i64) -> String {
    let s = seconds.max(0);
    let (count, unit) = if s != 0 && s % 3600 == 0 {
        (s / 3600, "hour")
    } else if s != 0 && s % 60 == 0 {
        (s / 60, "minute")
    } else {
        (s, "second")
    };
    let key = format!(
        "approval.window.{unit}_{}",
        if count == 1 { "one" } else { "other" }
    );
    t(ctx, &key, &[("count", &count.to_string())])
}

/// Localized string (`agent.i18n.t`).
pub fn t(ctx: &ToolCtx, key: &str, args: &[(&str, &str)]) -> String {
    let env_lang = std::env::var("HERMES_LANGUAGE").ok();
    let lang = hermes_core::i18n::resolve_language(
        &ctx.home,
        env_lang.as_deref(),
        ctx.config.get_str("display.language"),
    );
    hermes_core::i18n::t(&ctx.home, &lang, key, args)
}
