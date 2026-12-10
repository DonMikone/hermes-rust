//! The approval gate: dangerous-command and write approval (`approval/`, `tools/approval*.py`).
//!
//! - [`detection`]: dangerous-command classification (hardline, dangerous, sudo stdin, remote VCS).
//! - [`gate`]: the command/action gate flow, session/permanent grants, denial breaker.
//! - [`floors`]: unconditional blocks (hardline, `sudo -S`, `approvals.deny`) and the allowlist match.
//! - [`smart`]: the auxiliary-LLM guardian verdict.
//! - [`yolo`]: session `/yolo` toggle, restore and carry.
//! - [`write_approval`]: memory/skill write gate and the `pending/` store.
//!
//! A human is asked through `ToolCtx::approval_prompt` with an [`ApprovalRequest`] payload; the
//! answer is a [`Choice`] word (`once`, `session`, `always`, `deny`, `deny:<reason>`) or one of
//! `timeout`, `cancelled[:<cause>]`, `notify_failed`.

pub mod context;
pub mod detection;
pub mod floors;
pub mod gate;
pub mod provenance;
pub mod pyre;
pub mod smart;
pub mod write_approval;
pub mod yolo;

use crate::ToolCtx;
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::{Map, Value};

pub use gate::{GateArgs, clear_session, unattended_clause};

/// What a prompt surface shows the human (CLI panel, gateway approval card, `approval.request`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub command: String,
    pub description: String,
    pub pattern_key: String,
    pub pattern_keys: Vec<String>,
    /// Offer `always` (false for one-shot findings, smart-deny overrides, osascript).
    pub allow_permanent: bool,
    /// Offer `session`.
    pub allow_session: bool,
    /// Owner override of a guardian DENY: only once/deny.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub smart_denied: bool,
    /// `cli` | `gateway`.
    pub surface: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl ApprovalRequest {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// A human's approval answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Once,
    Session,
    Always,
    Deny,
}

impl Choice {
    /// `canonical_approval_choice`: case/space-insensitive; `approve`/`approved`/`allow` mean once.
    /// Anything else is no decision.
    pub fn parse(raw: &str) -> Option<Choice> {
        match raw.trim().to_lowercase().as_str() {
            "once" | "approve" | "approved" | "allow" => Some(Choice::Once),
            "session" => Some(Choice::Session),
            "always" => Some(Choice::Always),
            "deny" => Some(Choice::Deny),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Choice::Once => "once",
            Choice::Session => "session",
            Choice::Always => "always",
            Choice::Deny => "deny",
        }
    }
}

/// Terminal gate (`approval.gate.check_all_command_guards`): floors, bypass, allowlist,
/// unattended modes, session grants, smart guardian, human prompt.
pub fn check_all_command_guards(
    ctx: &ToolCtx,
    command: &str,
    env_type: &str,
    has_host_access: bool,
) -> BoxFuture<'static, Map<String, Value>> {
    let (ctx, command, env_type) = (ctx.clone(), command.to_string(), env_type.to_string());
    Box::pin(async move {
        gate::check_all_command_guards(&ctx, &command, &env_type, has_host_access).await
    })
}

/// `terminal(force=true)` (`check_preconfirmed_command_guards`): floors and the unread-scan refusal.
pub fn check_preconfirmed_command_guards(
    ctx: &ToolCtx,
    command: &str,
    env_type: &str,
    has_host_access: bool,
) -> BoxFuture<'static, Map<String, Value>> {
    let r = gate::check_preconfirmed_command_guards(ctx, command, env_type, has_host_access);
    Box::pin(async move { r })
}

/// Shared human-approval gate for a flagged action; `req` uses upstream's kwarg names.
pub fn run_approval_gate(ctx: &ToolCtx, req: Value) -> BoxFuture<'static, Map<String, Value>> {
    let ctx = ctx.clone();
    Box::pin(async move { gate::run_approval_gate(&ctx, GateArgs::from_value(&req)).await })
}

/// Plugin `pre_tool_call` escalation (`request_tool_approval`); empty `rule_key` derives one.
pub fn request_tool_approval(
    ctx: &ToolCtx,
    tool_name: &str,
    reason: &str,
    rule_key: &str,
) -> BoxFuture<'static, Map<String, Value>> {
    let (ctx, tool, reason, key) = (
        ctx.clone(),
        tool_name.to_string(),
        reason.to_string(),
        rule_key.to_string(),
    );
    Box::pin(async move { gate::request_tool_approval(&ctx, &tool, &reason, &key).await })
}
