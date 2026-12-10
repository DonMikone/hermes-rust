//! `memory` tool spec: schema, availability and dispatch onto the session's
//! `hermes_memory::Memory` (builtin, okf or sqlite backend).

use futures::future::BoxFuture;
use hermes_memory::{Backend, MemoryConfig};
use serde_json::Value;

use crate::registry::tool_error;
use crate::spec::{ToolCtx, ToolResult};

fn config(ctx: &ToolCtx) -> MemoryConfig {
    MemoryConfig::from_config(&ctx.config).unwrap_or_default()
}

/// Backend-specific schema; the live handle's when one is bound.
pub fn schema(ctx: &ToolCtx) -> Value {
    if let Some(m) = &ctx.memory {
        return m.lock().unwrap_or_else(|e| e.into_inner()).memory.schema();
    }
    let cfg = config(ctx);
    match cfg.backend {
        Backend::Builtin => {
            hermes_memory::tool::builtin_schema(cfg.memory_enabled, cfg.user_profile_enabled)
        }
        _ => hermes_memory::articles::schema(&cfg),
    }
}

/// `check_memory_requirements` (not cached: config-only).
pub fn check(ctx: &ToolCtx) -> bool {
    config(ctx).tool_available()
}

pub fn handle(ctx: ToolCtx, args: Value) -> BoxFuture<'static, ToolResult> {
    Box::pin(async move {
        let Some(m) = ctx.memory.clone() else {
            return Ok(tool_error(
                "Memory is not available. It may be disabled in config or this environment.",
            ));
        };
        tokio::task::spawn_blocking(move || {
            let mut h = m.lock().unwrap_or_else(|e| e.into_inner());
            let h = &mut *h;
            h.memory.handle(&args, h.gate.as_mut())
        })
        .await
        .map_err(|e| e.to_string())
    })
}
