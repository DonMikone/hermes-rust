//! MCP wiring: register a manager's tools into the tool registry, and the sampling hook that
//! answers `sampling/createMessage` through the auxiliary client (task `mcp`).

use crate::runtime::Secrets;
use hermes_core::Config;
use hermes_mcp::{
    CallContext, McpManager, SamplingFn, SamplingRequest, SamplingResponse, SamplingToolCall,
};
use hermes_tools::{DynamicTool, Registry};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

/// Register every MCP tool as a dynamic tool (`mcp-<server>` toolset, server alias).
pub fn register_tools(registry: &Registry, mcp: &Arc<McpManager>) {
    for t in mcp.tools() {
        let name = t.name.clone();
        let m = mcp.clone();
        let call: hermes_tools::spec::JsonHook = Arc::new(move |ctx, args| {
            let (m, name) = (m.clone(), name.clone());
            Box::pin(async move {
                let cc = CallContext {
                    session_key: ctx.session_id.clone(),
                    unattended: ctx.unattended.is_some(),
                    session: m.wants_session(&name).then(|| conversation(&ctx)),
                    ..Default::default()
                };
                // `Err` already is the JSON `{"error": …}` body the model should see.
                Ok(m.call(&name, args, &cc).await.unwrap_or_else(|e| e))
            })
        });
        let tool = DynamicTool {
            name: t.name.clone(),
            toolset: t.toolset.clone(),
            schema: t.schema.clone(),
            call,
            max_result_size_chars: None,
        };
        if let Err(e) = registry.register_dynamic(tool) {
            tracing::warn!("{e}");
            continue;
        }
        registry.register_toolset_alias(&t.server, &t.toolset);
    }
}

/// What a server with `session_meta: true` learns about the conversation of a call: the stored
/// session, where it came from and, for messaging, its routing key and the message being answered.
fn conversation(ctx: &hermes_tools::ToolCtx) -> Value {
    let row = ctx
        .store
        .as_ref()
        .and_then(|s| s.get_session(&ctx.session_id).ok().flatten());
    let col = |k: &str| row.as_ref().and_then(|r| r.get(k)).cloned();
    json!({
        "id": ctx.session_id,
        "source": col("source").unwrap_or_else(|| ctx.platform.clone().into()),
        "key": col("session_key").unwrap_or_default(),
        "message": ctx.message_id,
    })
}

/// `sampling/createMessage` through `auxiliary.mcp` routing (the server's model hint wins).
pub fn sampling_hook(config: Arc<Config>, home: PathBuf) -> SamplingFn {
    let secrets = Secrets::load(&home);
    let home = home.display().to_string();
    Arc::new(move |r: SamplingRequest| {
        let (config, secrets, home) = (config.clone(), secrets.clone(), home.clone());
        Box::pin(async move {
            let o = hermes_llm::auxiliary::Overrides {
                model: r.model.clone(),
                ..Default::default()
            };
            let req = hermes_llm::auxiliary::AuxRequest {
                messages: r
                    .messages
                    .into_iter()
                    .filter_map(|m| serde_json::from_value(m).ok())
                    .collect(),
                tools: r.tools.unwrap_or_default(),
                temperature: r.temperature,
                max_tokens: Some(r.max_tokens),
                timeout: Some(r.timeout),
                ..Default::default()
            };
            let resp = crate::runtime::aux_call(&config, &secrets, &home, r.task, &o, None, &req)
                .await
                .map_err(|e| e.to_string())?;
            let tool_calls = resp
                .message
                .tool_calls
                .iter()
                .flatten()
                .map(|tc| SamplingToolCall {
                    id: tc["id"].as_str().unwrap_or_default().to_string(),
                    name: tc["function"]["name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    arguments: match &tc["function"]["arguments"] {
                        Value::String(s) => s.clone(),
                        v => v.to_string(),
                    },
                })
                .collect();
            let content = resp.message.text();
            Ok(SamplingResponse {
                model: resp.model,
                content: (!content.is_empty()).then_some(content),
                tool_calls,
                finish_reason: resp.finish_reason.unwrap_or_else(|| "stop".into()),
                total_tokens: resp
                    .usage
                    .as_ref()
                    .and_then(|u| u.get("total_tokens"))
                    .and_then(Value::as_u64),
            })
        })
    })
}

/// The process-wide MCP manager of `home` (`discover_mcp_tools`: one connection set per
/// process), created on first use with the sampling hook installed and every configured
/// server discovered. `None` when config has no `mcp_servers`.
pub async fn shared(config: &Arc<Config>, home: &std::path::Path) -> Option<Arc<McpManager>> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static MANAGERS: Mutex<Option<HashMap<PathBuf, Arc<McpManager>>>> = Mutex::new(None);
    if config
        .get("mcp_servers")
        .and_then(Value::as_object)
        .is_none_or(|m| m.is_empty())
    {
        return None;
    }
    let (mgr, fresh) = {
        let mut g = MANAGERS.lock().unwrap_or_else(|e| e.into_inner());
        let map = g.get_or_insert_with(HashMap::new);
        match map.get(home) {
            Some(m) => (m.clone(), false),
            None => {
                let mut opts = hermes_mcp::McpOptions::new(home);
                opts.active_profile = crate::hooks::profile_name(home);
                opts.hooks.sampling = Some(sampling_hook(config.clone(), home.to_path_buf()));
                opts.builtin_toolset = Some(Arc::new(|name: &str| {
                    Registry::builtin(name).map(|s| s.toolset.to_string())
                }));
                let m = Arc::new(McpManager::new(opts));
                map.insert(home.to_path_buf(), m.clone());
                (m, true)
            }
        }
    };
    if fresh {
        mgr.discover(&config.tree).await;
    }
    Some(mgr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_conversation_names_the_message_being_answered() {
        let home = tempfile::tempdir().unwrap();
        let config = Arc::new(Config::load(home.path()).unwrap());
        let mut ctx = hermes_tools::ToolCtx::new(config, home.path().into(), home.path().into());
        ctx.session_id = "s1".into();
        assert_eq!(conversation(&ctx)["message"], Value::Null);
        ctx.message_id = Some("p7".into());
        let c = conversation(&ctx);
        assert_eq!((&c["id"], &c["message"]), (&json!("s1"), &json!("p7")));
    }
}
