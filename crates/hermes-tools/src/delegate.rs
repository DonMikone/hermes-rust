//! `delegate_task` tool spec (`tools/delegate_task_tool.py`): the per-session schema (limits,
//! delivery variant, restriction line) and the model-facing call shaping. The work runs in
//! hermes-agent through `ToolCtx::delegate`.

use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::registry::{tool_error, upstream_schema, upstream_str};
use crate::spec::{ToolCtx, ToolResult};

const DEFAULT_MAX_CONCURRENT_CHILDREN: i64 = 10;
const MAX_DEPTH: i64 = 1;
const LIVE_CONTROL_PARAMS: [&str; 3] = ["action", "subagent_id", "message"];
const MODEL_HIDDEN_TASK_FIELDS: [&str; 2] = ["acp_command", "acp_args"];

pub fn check(_: &ToolCtx) -> bool {
    true
}

fn knob_int(ctx: &ToolCtx, key: &str, default: i64, floor: i64) -> i64 {
    let v = match ctx.config.get(&format!("delegation.{key}")) {
        None | Some(Value::Null) => return default,
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse().ok(),
        Some(Value::Bool(b)) => Some(*b as i64),
        _ => None,
    };
    v.map_or(default, |v| v.max(floor))
}

/// `_get_max_concurrent_children`.
pub fn max_concurrent_children(ctx: &ToolCtx) -> i64 {
    knob_int(
        ctx,
        "max_concurrent_children",
        DEFAULT_MAX_CONCURRENT_CHILDREN,
        1,
    )
}

/// `_get_max_spawn_depth`.
pub fn max_spawn_depth(ctx: &ToolCtx) -> i64 {
    knob_int(ctx, "max_spawn_depth", MAX_DEPTH, 1)
}

/// `_get_orchestrator_enabled`.
pub fn orchestrator_enabled(ctx: &ToolCtx) -> bool {
    match ctx.config.get("delegation.orchestrator_enabled") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(
            s.trim().to_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        _ => true,
    }
}

/// `_get_independent_completions`.
pub fn independent_completions(ctx: &ToolCtx) -> bool {
    match ctx.config.get("delegation.independent_completions") {
        Some(Value::String(s)) => matches!(
            s.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        v => v.is_some_and(hermes_core::config::truthy),
    }
}

/// Sessions whose children are joined inside the call (one-shot `-q`, cron): the
/// `oneshot_delegate_function` variant.
// ponytail: the gateway `delegation.gateway_mode: inline` variant is decided by the gateway
// turn; it can set `unattended` or post-process the definition the same way.
fn joins_in_call(ctx: &ToolCtx) -> bool {
    ctx.unattended.is_some()
}

/// `_build_top_level_description`.
fn description(ctx: &ToolCtx, independent: bool) -> String {
    let restrictions = if max_spawn_depth(ctx) >= 2 && orchestrator_enabled(ctx) {
        format!(
            "- Children cannot call clarify, memory, or cronjob.\n- Children can themselves delegate while depth remains (max_spawn_depth={}); the runtime derives this from depth automatically.\n",
            max_spawn_depth(ctx)
        )
    } else {
        "- Children cannot call delegate_task, clarify, memory, or cronjob.\n".to_owned()
    };
    let delivery = upstream_str(if independent {
        "delegate_delivery_independent"
    } else {
        "delegate_delivery_joined"
    });
    let head = upstream_str("delegate_description_head").replace("{delivery}", delivery);
    format!(
        "{head}{restrictions}{}",
        upstream_str("delegate_description_tail")
    )
}

/// Schema with `_build_dynamic_schema_overrides` (and the one-shot variant when children join).
pub fn schema(ctx: &ToolCtx) -> Value {
    let independent = independent_completions(ctx);
    let mut s = upstream_schema("delegate_task");
    let mut desc = description(ctx, independent);
    if let Some(tasks) = s.pointer_mut("/parameters/properties/tasks") {
        tasks["maxItems"] = max_concurrent_children(ctx).into();
        if independent {
            tasks["items"]["required"] = json!(["goal", "group"]);
        } else if let Some(p) = tasks["items"]["properties"].as_object_mut() {
            p.shift_remove("group");
        }
    }
    if joins_in_call(ctx) {
        for key in ["delegate_delivery_independent", "delegate_delivery_joined"] {
            let full = upstream_str("delegate_description_delivery")
                .replace("{delivery}", upstream_str(key));
            desc = desc.replace(&full, upstream_str("delegate_oneshot_delivery"));
        }
        if let Some(props) = s
            .pointer_mut("/parameters/properties")
            .and_then(Value::as_object_mut)
        {
            for k in LIVE_CONTROL_PARAMS {
                props.shift_remove(k);
            }
            if let Some(items) = props.get_mut("tasks").and_then(|t| t.get_mut("items")) {
                if let Some(p) = items["properties"].as_object_mut() {
                    p.shift_remove("group");
                }
                if let Some(r) = items["required"].as_array_mut() {
                    r.retain(|x| x != "group");
                }
            }
        }
    }
    s["description"] = desc.into();
    s
}

/// Model-facing dispatch: hidden task fields stripped, `background` decided by depth
/// (`_model_background_value`), then the agent's delegate executor.
pub fn handle(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    Box::pin(async move {
        let Some(hook) = ctx.delegate.clone() else {
            return Ok(tool_error("delegate_task is not available in this context"));
        };
        let mut a = args.as_object().cloned().unwrap_or_default();
        if let Some(Value::Array(tasks)) = a.get_mut("tasks") {
            for t in tasks.iter_mut().filter_map(Value::as_object_mut) {
                for k in MODEL_HIDDEN_TASK_FIELDS {
                    t.shift_remove(k);
                }
            }
        }
        a.insert("background".into(), (ctx.delegate_depth == 0).into());
        hook(ctx, Value::Object(a)).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn ctx(tree: Value) -> ToolCtx {
        let mut cfg = hermes_core::Config::default();
        cfg.tree = tree;
        ToolCtx::new(Arc::new(cfg), "/tmp".into(), "/tmp".into())
    }

    #[test]
    fn limits_and_delivery_variants() {
        let s = schema(&ctx(json!({})));
        assert_eq!(s["parameters"]["properties"]["tasks"]["maxItems"], 10);
        assert!(
            s["parameters"]["properties"]["tasks"]["items"]["properties"]
                .get("group")
                .is_none()
        );
        let d = s["description"].as_str().unwrap();
        assert!(d.contains(" (one message per call)"));
        assert!(d.contains("- Children cannot call delegate_task, clarify, memory, or cronjob.\n"));
        let s = schema(&ctx(
            json!({"delegation": {"max_concurrent_children": "0", "independent_completions": true, "max_spawn_depth": 3}}),
        ));
        assert_eq!(s["parameters"]["properties"]["tasks"]["maxItems"], 1);
        assert_eq!(
            s["parameters"]["properties"]["tasks"]["items"]["required"],
            json!(["goal", "group"])
        );
        assert!(
            s["description"]
                .as_str()
                .unwrap()
                .contains("(max_spawn_depth=3)")
        );
        let mut c = ctx(json!({}));
        c.unattended = Some("single_query");
        let s = schema(&c);
        assert!(
            s["description"].as_str().unwrap().contains(
                "Parallel children are joined and their results return in this tool call."
            )
        );
        assert!(s["parameters"]["properties"].get("action").is_none());
    }
}
