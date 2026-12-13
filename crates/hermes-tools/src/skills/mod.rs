//! Skills tools, guard scanner, ledger and linter (`tools/skills*.py`, `tools/skill_*.py`,
//! `agent/skill_utils.py`, the skills index of `agent/prompt_builder.py`).
//!
//! Public API for the agent crate:
//! - [`TOOLS`]: the `skills_list`, `skill_view`, `skill_manage` built-ins.
//! - [`build_skills_system_prompt`] + [`IndexOptions`]: the `## Skills` prompt block.
//! - [`reset_skill_view_dedup`]: call on context compression.
//! - [`apply_skill_pending`] / [`skill_pending_diff`]: `/skills approve|diff` replay of staged writes.

pub mod bundles;
pub mod catalog;
pub mod guard;
mod guard_patterns;
pub mod index;
pub mod ledger;
pub mod linter;
pub mod manage;
pub mod usage;
pub mod util;

use futures::FutureExt;
use serde_json::{Value, json};

use crate::registry::always as check;
use crate::spec::{ToolCtx, ToolResult, ToolSpec};
pub use catalog::reset_skill_view_dedup;
pub use index::{IndexOptions, build_skills_system_prompt};
pub use manage::{apply_skill_pending, skill_pending_diff};
pub use util::Env;

async fn blocking(ctx: ToolCtx, f: impl FnOnce(&Env) -> String + Send + 'static) -> ToolResult {
    let env = Env::from_ctx(&ctx);
    tokio::task::spawn_blocking(move || f(&env))
        .await
        .map_err(|e| e.to_string())
}

fn arg_str(args: &Value, k: &str) -> Option<String> {
    match args.get(k)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(hermes_core::pyjson::py_str(other)),
    }
}

fn list_schema(_: &ToolCtx) -> Value {
    json!({"name": "skills_list",
        "description": "List available skills (name + description). Use skill_view(name) to load full content.",
        "parameters": {"type": "object", "properties": {"category": {"type": "string",
            "description": "Optional category filter to narrow results"}}, "required": []}})
}

fn view_schema(_: &ToolCtx) -> Value {
    json!({"name": "skill_view",
        "description": "Load a skill's SKILL.md, or one of its linked references, templates or scripts. The first call returns SKILL.md plus a 'linked_files' dict; call again with file_path to read one.",
        "parameters": {"type": "object", "properties": {
            "name": {"type": "string", "description": "The skill name (use skills_list to see available skills). For plugin-provided skills, use the qualified form 'plugin:skill'."},
            "file_path": {"type": "string", "description": "OPTIONAL: Path to a linked file within the skill (e.g., 'references/api.md', 'templates/config.yaml', 'scripts/validate.py'). Omit to get the main SKILL.md content."}},
            "required": ["name"]}})
}

fn manage_schema(ctx: &ToolCtx) -> Value {
    manage::schema(&Env::from_ctx(ctx))
}

fn list_handler(ctx: ToolCtx, args: Value) -> futures::future::BoxFuture<'static, ToolResult> {
    blocking(ctx, move |env| {
        catalog::skills_list(env, arg_str(&args, "category").as_deref())
    })
    .boxed()
}

fn view_handler(ctx: ToolCtx, args: Value) -> futures::future::BoxFuture<'static, ToolResult> {
    blocking(ctx, move |env| {
        let name = arg_str(&args, "name").unwrap_or_default();
        catalog::skill_view_with_bump(env, &name, arg_str(&args, "file_path").as_deref())
    })
    .boxed()
}

fn manage_handler(ctx: ToolCtx, args: Value) -> futures::future::BoxFuture<'static, ToolResult> {
    blocking(ctx, move |env| {
        manage::skill_manage(env, &args, manage::Flags::default())
    })
    .boxed()
}

/// The skills toolset's built-ins.
pub static TOOLS: [ToolSpec; 3] = [
    ToolSpec {
        name: "skills_list",
        toolset: "skills",
        schema: list_schema,
        check,
        handler: list_handler,
        max_result_size_chars: None,
        compat_args: &[],
        self_checked_args: &[],
    },
    ToolSpec {
        name: "skill_view",
        toolset: "skills",
        schema: view_schema,
        check,
        handler: view_handler,
        max_result_size_chars: None,
        compat_args: &[],
        self_checked_args: &[],
    },
    ToolSpec {
        name: "skill_manage",
        toolset: "skills",
        schema: manage_schema,
        check,
        handler: manage_handler,
        max_result_size_chars: None,
        compat_args: &[
            "action",
            "name",
            "content",
            "category",
            "file_path",
            "file_content",
            "old_string",
            "new_string",
            "replace_all",
            "absorbed_into",
        ],
        self_checked_args: &[],
    },
];
