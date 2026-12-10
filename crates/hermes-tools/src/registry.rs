//! Tool registry (`tools/registry.py`, `tools/schemas.py`, `tools/calls.py`,
//! `tools/arg_validation.py`, `tools/arg_coercion.py`): the static built-in table, runtime
//! (MCP/plugin) entries, schema building with per-session rewrites, argument coercion and
//! validation, and dispatch with legacy aliases.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::pyjson;
use crate::spec::{DynamicTool, ToolCtx, ToolSpec};

/// Cap on a tool error body (`_MAX_TOOL_ERROR_CHARS`).
pub const MAX_TOOL_ERROR_CHARS: usize = 2048;
const TOOL_ERROR_TRUNCATION_MARKER: &str = "… [truncated]";
/// `_CHECK_FN_TTL_SECONDS`.
pub const CHECK_FN_TTL: Duration = Duration::from_secs(30);

/// Legacy tool-name aliases accepted at dispatch (`_LEGACY_TOOL_ALIASES`, minus GUI tools).
pub const LEGACY_TOOL_ALIASES: [(&str, &str); 3] = [
    ("todo", "todo_list"),
    ("cronjob", "cronjob_manage"),
    ("process", "process_manage"),
];

/// Tools that do not reset the consecutive-read counter (`_READ_SEARCH_TOOLS`).
const READ_SEARCH_TOOLS: [&str; 2] = ["read_file", "search_files"];

/// Upstream schemas and schema-rewrite constants (`tools/fixtures/dump_tool_schemas.py`).
static UPSTREAM: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("schemas.json")).expect("schemas.json"));

/// Upstream schema (`{name, description, parameters}`) of a built-in tool.
pub fn upstream_schema(name: &str) -> Value {
    UPSTREAM["schemas"][name].clone()
}

/// A schema-rewrite constant from `schemas.json` (`consts.<key>`).
pub fn upstream_const(key: &str) -> &'static Value {
    &UPSTREAM["consts"][key]
}

/// A string constant from `schemas.json`.
pub fn upstream_str(key: &str) -> &'static str {
    upstream_const(key).as_str().unwrap_or_default()
}

pub(crate) fn bound_error_text(text: &str) -> String {
    if text.chars().count() <= MAX_TOOL_ERROR_CHARS {
        return text.to_owned();
    }
    let mut s: String = text.chars().take(MAX_TOOL_ERROR_CHARS).collect();
    s.push_str(TOOL_ERROR_TRUNCATION_MARKER);
    s
}

/// `tool_error(message)`: `{"error": "<bounded message>"}`.
pub fn tool_error(message: &str) -> String {
    tool_error_with(message, Map::new())
}

/// `tool_error(message, **extra)`.
pub fn tool_error_with(message: &str, extra: Map<String, Value>) -> String {
    let mut m = Map::new();
    m.insert("error".into(), bound_error_text(message).into());
    m.extend(extra);
    pyjson::to_string(&Value::Object(m))
}

/// `_bound_json_error_result`: trim an oversized `error` field at the dispatch boundary.
pub fn bound_json_error_result(result: String) -> String {
    if result.chars().count() <= MAX_TOOL_ERROR_CHARS || !result.contains("\"error\"") {
        return result;
    }
    let Ok(Value::Object(mut payload)) = serde_json::from_str::<Value>(&result) else {
        return result;
    };
    match payload.get("error") {
        Some(Value::String(e)) if e.chars().count() > MAX_TOOL_ERROR_CHARS => {
            let bounded = bound_error_text(e);
            payload.insert("error".into(), bounded.into());
            pyjson::to_string(&Value::Object(payload))
        }
        _ => result,
    }
}

/// `results._sanitize_tool_error`.
pub fn sanitize_tool_error(msg: &str) -> String {
    static RES: LazyLock<[regex::Regex; 4]> = LazyLock::new(|| {
        [
            regex::Regex::new(r"(?i)</?(?:tool_call|function_call|result|response|output|input|system|assistant|user)>").unwrap(),
            regex::Regex::new(r"(?m)^\s*```(?:json|xml|html|markdown)?\s*").unwrap(),
            regex::Regex::new(r"(?m)\s*```\s*$").unwrap(),
            regex::Regex::new(r"(?s)<!\[CDATA\[.*?\]\]>").unwrap(),
        ]
    });
    if msg.is_empty() {
        return "[TOOL_ERROR] ".into();
    }
    let mut s = msg.to_owned();
    for re in RES.iter() {
        s = re.replace_all(&s, "").into_owned();
    }
    if s.chars().count() > MAX_TOOL_ERROR_CHARS {
        s = s.chars().take(MAX_TOOL_ERROR_CHARS - 3).collect::<String>() + "...";
    }
    format!("[TOOL_ERROR] {s}")
}

fn always(_: &ToolCtx) -> bool {
    true
}

macro_rules! spec {
    ($name:literal, $ts:literal, $handler:path) => {
        spec!($name, $ts, $handler, always)
    };
    ($name:literal, $ts:literal, $handler:path, $check:path) => {
        ToolSpec {
            name: $name,
            toolset: $ts,
            schema: |_| upstream_schema($name),
            check: $check,
            handler: $handler,
            max_result_size_chars: None,
            compat_args: &[],
            self_checked_args: &[],
        }
    };
}

/// Built-in tools in upstream registration order (`_TOOL_MODULES`).
static BUILTINS: LazyLock<Vec<ToolSpec>> = LazyLock::new(|| {
    vec![
        ToolSpec {
            max_result_size_chars: None,
            ..spec!(
                "clarify",
                "clarify",
                crate::clarify::handle,
                crate::clarify::check
            )
        },
        ToolSpec {
            schema: crate::cronjob::schema,
            ..spec!(
                "cronjob_manage",
                "cronjob",
                crate::cronjob::handle,
                crate::cronjob::check
            )
        },
        ToolSpec {
            schema: crate::delegate::schema,
            compat_args: &[
                "goal",
                "context",
                "images",
                "max_iterations",
                "output_schema",
                "role",
            ],
            ..spec!(
                "delegate_task",
                "delegation",
                crate::delegate::handle,
                crate::delegate::check
            )
        },
        ToolSpec {
            max_result_size_chars: Some(f64::INFINITY),
            ..spec!(
                "read_file",
                "file",
                crate::files::handle_read_file,
                crate::files::check
            )
        },
        ToolSpec {
            max_result_size_chars: Some(100_000.0),
            compat_args: &["cross_profile"],
            self_checked_args: &["path", "content"],
            ..spec!(
                "write_file",
                "file",
                crate::files::handle_write_file,
                crate::files::check
            )
        },
        ToolSpec {
            schema: crate::files::patch_schema,
            max_result_size_chars: Some(100_000.0),
            compat_args: &["mode", "patch", "cross_profile"],
            ..spec!(
                "patch",
                "file",
                crate::files::handle_patch,
                crate::files::check
            )
        },
        ToolSpec {
            schema: crate::files::search_files_schema,
            max_result_size_chars: Some(100_000.0),
            self_checked_args: &["pattern"],
            ..spec!(
                "search_files",
                "file",
                crate::files::handle_search_files,
                crate::files::check
            )
        },
        ToolSpec {
            schema: crate::memory_tool::schema,
            ..spec!(
                "memory",
                "memory",
                crate::memory_tool::handle,
                crate::memory_tool::check
            )
        },
        spec!(
            "process_manage",
            "terminal",
            crate::terminal::process_tool::handle
        ),
        spec!(
            "session_search",
            "session_search",
            crate::session_search::handle,
            crate::session_search::check
        ),
        crate::skills::TOOLS[0],
        crate::skills::TOOLS[1],
        crate::skills::TOOLS[2],
        ToolSpec {
            max_result_size_chars: Some(100_000.0),
            compat_args: &["code", "notify_on_complete", "watch_patterns"],
            ..spec!(
                "terminal",
                "terminal",
                crate::terminal::handle,
                crate::terminal::check
            )
        },
        spec!("todo_list", "todo", crate::todo::handle),
        ToolSpec {
            max_result_size_chars: Some(100_000.0),
            ..spec!(
                "web_search",
                "web",
                crate::web::handle_search,
                crate::web::check
            )
        },
        ToolSpec {
            max_result_size_chars: Some(100_000.0),
            ..spec!(
                "web_extract",
                "web",
                crate::web::handle_extract,
                crate::web::check
            )
        },
    ]
});

/// The built-in table.
pub fn builtins() -> &'static [ToolSpec] {
    &BUILTINS
}

/// Checks that read only config/local state and must not be cached (`@no_cache_check_fn`).
const NO_CACHE_CHECKS: [&str; 2] = ["memory", "session_search"];

/// One entry, built-in or dynamic.
pub enum Entry<'a> {
    Builtin(&'static ToolSpec),
    Dynamic(&'a DynamicTool),
}

/// Registry: built-ins plus runtime (MCP/plugin) tools and toolset aliases.
#[derive(Default)]
pub struct Registry {
    dynamic: RwLock<Vec<DynamicTool>>,
    /// alias → toolset (`mcp-<server>` under its bare server name).
    aliases: RwLock<HashMap<String, String>>,
    checks: Mutex<HashMap<(&'static str, PathBuf), (Instant, bool)>>,
    generation: std::sync::atomic::AtomicU64,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bumped on every register/deregister (callers memoizing definitions key on it).
    pub fn generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Register (or replace, same toolset) a runtime tool. Cross-toolset shadowing of an
    /// existing tool is rejected like upstream (`register` without `override`).
    pub fn register_dynamic(&self, tool: DynamicTool) -> Result<(), String> {
        if let Some(b) = builtins().iter().find(|b| b.name == tool.name)
            && b.toolset != tool.toolset
        {
            return Err(format!(
                "Tool registration REJECTED: '{}' (toolset '{}') would shadow existing tool from toolset '{}'.",
                tool.name, tool.toolset, b.toolset
            ));
        }
        let mut dynamic = self.dynamic.write().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = dynamic.iter_mut().find(|t| t.name == tool.name) {
            if slot.toolset != tool.toolset {
                return Err(format!(
                    "Tool registration REJECTED: '{}' (toolset '{}') would shadow existing tool from toolset '{}'.",
                    tool.name, tool.toolset, slot.toolset
                ));
            }
            *slot = tool;
        } else {
            dynamic.push(tool);
        }
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Remove a runtime tool; drops aliases of a toolset left empty.
    pub fn deregister(&self, name: &str) {
        let mut dynamic = self.dynamic.write().unwrap_or_else(|e| e.into_inner());
        let Some(pos) = dynamic.iter().position(|t| t.name == name) else {
            return;
        };
        let ts = dynamic.remove(pos).toolset;
        if !dynamic.iter().any(|t| t.toolset == ts) {
            self.aliases
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|_, v| *v != ts);
        }
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Register `alias` → `toolset` (an MCP server name → `mcp-<server>`).
    pub fn register_toolset_alias(&self, alias: &str, toolset: &str) {
        self.aliases
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(alias.into(), toolset.into());
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn toolset_aliases(&self) -> HashMap<String, String> {
        self.aliases
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Tool names registered under `toolset` (built-in and dynamic).
    pub fn tool_names_for_toolset(&self, toolset: &str) -> Vec<String> {
        let mut names: Vec<String> = builtins()
            .iter()
            .filter(|b| b.toolset == toolset)
            .map(|b| b.name.to_owned())
            .collect();
        names.extend(
            self.dynamic
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|t| t.toolset == toolset)
                .map(|t| t.name.clone()),
        );
        names
    }

    /// Toolset names that only exist through runtime registrations.
    pub fn registered_toolset_names(&self) -> BTreeSet<String> {
        let mut s: BTreeSet<String> = builtins().iter().map(|b| b.toolset.to_owned()).collect();
        s.extend(
            self.dynamic
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|t| t.toolset.clone()),
        );
        s
    }

    pub fn dynamic_tool(&self, name: &str) -> Option<DynamicTool> {
        self.dynamic
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|t| t.name == name)
            .cloned()
    }

    pub fn builtin(name: &str) -> Option<&'static ToolSpec> {
        builtins().iter().find(|b| b.name == name)
    }

    /// All registered tool names, sorted.
    pub fn all_tool_names(&self) -> Vec<String> {
        let mut v: Vec<String> = builtins().iter().map(|b| b.name.to_owned()).collect();
        v.extend(
            self.dynamic
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|t| t.name.clone()),
        );
        v.sort();
        v.dedup();
        v
    }

    /// Toolset of `name`.
    pub fn toolset_for_tool(&self, name: &str) -> Option<String> {
        Self::builtin(name)
            .map(|b| b.toolset.to_owned())
            .or_else(|| self.dynamic_tool(name).map(|t| t.toolset))
    }

    /// Per-tool spill threshold.
    pub fn max_result_size(&self, name: &str, default: f64) -> f64 {
        Self::builtin(name)
            .and_then(|b| b.max_result_size_chars)
            .or_else(|| {
                self.dynamic_tool(name)
                    .and_then(|t| t.max_result_size_chars)
            })
            .unwrap_or(default)
    }

    fn check(&self, spec: &'static ToolSpec, ctx: &ToolCtx) -> bool {
        if NO_CACHE_CHECKS.contains(&spec.name) {
            return (spec.check)(ctx);
        }
        let key = (spec.name, ctx.home.clone());
        let now = Instant::now();
        if let Some(&(at, ok)) = self
            .checks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            && now.duration_since(at) < CHECK_FN_TTL
        {
            return ok;
        }
        // ponytail: plain 30 s TTL; upstream's 60 s failure-grace (serve last-good on a flake) is
        // omitted — add it if a flapping docker probe ever drops the terminal toolset.
        let ok = (spec.check)(ctx);
        self.checks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, (now, ok));
        ok
    }

    /// Drop cached check verdicts (`invalidate_check_fn_cache`).
    pub fn invalidate_check_cache(&self) {
        self.checks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// `registry.get_definitions`: OpenAI-format definitions for `names` whose check passes,
    /// sorted by name.
    pub fn get_definitions(&self, ctx: &ToolCtx, names: &BTreeSet<String>) -> Vec<Value> {
        let dynamic = self.dynamic.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for name in names {
            if let Some(spec) = Self::builtin(name) {
                if self.check(spec, ctx) {
                    let mut schema = (spec.schema)(ctx);
                    if let Value::Object(m) = &mut schema {
                        m.insert("name".into(), spec.name.into());
                    }
                    out.push(json!({"type": "function", "function": schema}));
                }
            } else if let Some(t) = dynamic.iter().find(|t| &t.name == name) {
                let mut schema = t.schema.clone();
                if let Value::Object(m) = &mut schema {
                    m.insert("name".into(), t.name.clone().into());
                }
                out.push(json!({"type": "function", "function": schema}));
            }
        }
        out
    }

    /// `tools/schemas.get_tool_definitions`: selection → checks → per-session rewrites.
    pub fn tool_definitions(
        &self,
        ctx: &ToolCtx,
        enabled: Option<&[String]>,
        disabled: Option<&[String]>,
        quiet: bool,
    ) -> Vec<Value> {
        let names = crate::toolsets::select_tool_names(self, enabled, disabled, quiet);
        apply_dynamic_schemas(self.get_definitions(ctx, &names))
    }

    /// `handle_function_call` + `registry.dispatch`: coerce, alias, validate, run, bound.
    pub async fn dispatch(&self, ctx: ToolCtx, name: &str, args: Value) -> String {
        let name = LEGACY_TOOL_ALIASES
            .iter()
            .find(|(a, _)| *a == name)
            .map_or(name, |(_, n)| *n);
        if !READ_SEARCH_TOOLS.contains(&name) {
            ctx.state.read_tracker.notify_other_tool_call(&ctx.task_id);
        }
        let (schema, compat, self_checked, builtin) = match Self::builtin(name) {
            Some(spec) => (
                (spec.schema)(&ctx),
                spec.compat_args,
                spec.self_checked_args,
                Some(spec),
            ),
            None => match self.dynamic_tool(name) {
                Some(t) => (t.schema.clone(), &[][..], &[][..], None),
                None => return tool_error(&format!("Unknown tool: {name}")),
            },
        };
        let args = match args {
            Value::Object(m) => Value::Object(coerce_tool_args(&schema, m)),
            _ => Value::Object(Map::new()),
        };
        let params = &schema["parameters"];
        let (refusal, unknown, valid) =
            check_tool_args(name, params, builtin.is_some(), compat, self_checked, &args);
        if let Some(r) = refusal {
            return r;
        }
        let res = match builtin {
            Some(spec) => (spec.handler)(ctx, args).await,
            None => match self.dynamic_tool(name) {
                Some(t) => (t.call)(ctx, args).await,
                None => return tool_error(&format!("Unknown tool: {name}")),
            },
        };
        match res {
            Ok(s) => flag_unknown_args(bound_json_error_result(s), name, &unknown, &valid),
            Err(e) => {
                tracing::error!("Tool {name} dispatch error: {}", bound_error_text(&e));
                tool_error(&sanitize_tool_error(&format!("Tool execution failed: {e}")))
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Per-session schema rewrites (`_DYNAMIC_SCHEMA_REWRITERS` for in-scope tools)

const TERMINAL_FILE_TOOL_NAMES: [&str; 4] = ["read_file", "search_files", "patch", "write_file"];

/// `_apply_dynamic_schemas`: terminal file-tools hint, delegate_task restriction line.
pub fn apply_dynamic_schemas(mut defs: Vec<Value>) -> Vec<Value> {
    let available: BTreeSet<String> = defs
        .iter()
        .filter_map(|d| d["function"]["name"].as_str().map(str::to_owned))
        .collect();
    for d in &mut defs {
        let name = d["function"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let Some(desc) = d["function"]["description"].as_str() else {
            continue;
        };
        let new = match name.as_str() {
            "terminal"
                if TERMINAL_FILE_TOOL_NAMES
                    .iter()
                    .all(|t| available.contains(*t)) =>
            {
                // TERMINAL_EXECUTE_CODE_HINT only with execute_code, which is out of scope.
                Some(format!(
                    "{desc}{}.",
                    upstream_str("terminal_file_tools_hint")
                ))
            }
            "delegate_task" => rewrite_delegate_description(desc, &available),
            _ => None,
        };
        if let Some(n) = new {
            d["function"]["description"] = n.into();
        }
    }
    defs
}

fn rewrite_delegate_description(desc: &str, available: &BTreeSet<String>) -> Option<String> {
    let present: Vec<&str> = ["clarify", "memory", "cronjob_manage"]
        .into_iter()
        .filter(|t| available.contains(*t))
        .collect();
    if present.len() == 3 {
        return None;
    }
    let (full, self_named) = [
        ("delegate_task, clarify, memory, or cronjob", true),
        ("clarify, memory, or cronjob", false),
    ]
    .into_iter()
    .find(|(f, _)| desc.contains(f))?;
    if !present.is_empty() {
        let mut names: Vec<&str> = if self_named {
            vec!["delegate_task"]
        } else {
            vec![]
        };
        names.extend(present);
        let replacement = if names.len() <= 2 {
            names.join(" or ")
        } else {
            format!(
                "{}, or {}",
                names[..names.len() - 1].join(", "),
                names[names.len() - 1]
            )
        };
        Some(desc.replace(full, &replacement))
    } else {
        let marker = format!("- Children cannot call {full}");
        let start = desc.find(&marker)?;
        let end = desc[start..].find('\n').map(|i| start + i + 1)?;
        Some(format!("{}{}", &desc[..start], &desc[end..]))
    }
}

// ---------------------------------------------------------------------------------------------
// Argument validation (`tools/arg_validation.py`)

const OPEN_ROOT_KEYWORDS: [&str; 5] = ["anyOf", "oneOf", "allOf", "$ref", "patternProperties"];

/// `check_tool_args` → (refusal, unknown, valid).
fn check_tool_args(
    name: &str,
    params: &Value,
    builtin: bool,
    compat: &[&str],
    self_checked: &[&str],
    args: &Value,
) -> (Option<String>, Vec<String>, String) {
    let Some(args) = args.as_object() else {
        return (None, vec![], String::new());
    };
    let props = params.get("properties").and_then(Value::as_object);
    let open = OPEN_ROOT_KEYWORDS.iter().any(|k| params.get(*k).is_some());
    if !builtin {
        // Third-party schema that closes the object: undeclared names are refused.
        let empty = Map::new();
        let props = match params.get("properties") {
            None => Some(&empty),
            Some(Value::Object(p)) => Some(p),
            Some(_) => None,
        };
        let Some(props) = props else {
            return (None, vec![], String::new());
        };
        if params.get("additionalProperties") != Some(&Value::Bool(false)) || open {
            return (None, vec![], String::new());
        }
        let unknown: Vec<&String> = args.keys().filter(|k| !props.contains_key(*k)).collect();
        if unknown.is_empty() {
            return (None, vec![], String::new());
        }
        let valid = if props.is_empty() {
            "none".to_owned()
        } else {
            props.keys().cloned().collect::<Vec<_>>().join(", ")
        };
        let unwrap = if unknown.iter().any(|k| *k == "arguments") {
            " Do not wrap the arguments in an \"arguments\" field (that shape is only for tool_call); pass each one at the top level."
        } else {
            ""
        };
        let names: Vec<&str> = unknown.iter().map(|s| s.as_str()).collect();
        return (
            Some(tool_error(&format!(
                "{}: not a parameter of {name}. The tool was NOT invoked. Valid parameters: {valid}.{unwrap}",
                names.join(", ")
            ))),
            vec![],
            String::new(),
        );
    }
    let Some(props) = props.filter(|p| !p.is_empty()) else {
        return (None, vec![], String::new());
    };
    if pyjson::truthy(params.get("additionalProperties")) || open {
        return (None, vec![], String::new());
    }
    let unknown: Vec<String> = args
        .keys()
        .filter(|k| !props.contains_key(*k) && !compat.contains(&k.as_str()))
        .cloned()
        .collect();
    let missing: Vec<&str> = if args.keys().any(|k| compat.contains(&k.as_str())) {
        vec![]
    } else {
        params
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|k| !args.contains_key(*k) && !self_checked.contains(k))
            .collect()
    };
    let valid = props.keys().cloned().collect::<Vec<_>>().join(", ");
    if !missing.is_empty() {
        let with_choices = |k: &str| match props
            .get(k)
            .and_then(|s| s.get("enum"))
            .and_then(Value::as_array)
        {
            Some(choices) if !choices.is_empty() => {
                format!(
                    "{k} (one of: {})",
                    choices
                        .iter()
                        .map(pyjson::py_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
            _ => k.to_owned(),
        };
        let msg = format!(
            "{name} is missing required argument(s): {}. The tool was NOT invoked. Valid parameters: {valid}.",
            missing
                .iter()
                .map(|k| with_choices(k))
                .collect::<Vec<_>>()
                .join(", ")
        );
        return (Some(tool_error(&msg)), vec![], valid);
    }
    (None, unknown, valid)
}

/// `flag_unknown_args`: name undeclared arguments in a JSON-object result's `_warning`.
fn flag_unknown_args(result: String, name: &str, unknown: &[String], valid: &str) -> String {
    if unknown.is_empty() {
        return result;
    }
    let Ok(Value::Object(mut payload)) = serde_json::from_str::<Value>(&result) else {
        return result;
    };
    let warning = format!(
        "{}: not a parameter of {name} and was probably ignored. Valid parameters: {valid}.",
        unknown.join(", ")
    );
    let new = match payload.get("_warning") {
        Some(prev) if pyjson::truthy(Some(prev)) => match prev.as_str() {
            Some(p) if !p.contains(&warning) => format!("{p}\n{warning}"),
            _ => return result,
        },
        _ => warning,
    };
    payload.insert("_warning".into(), new.into());
    pyjson::to_string(&Value::Object(payload))
}

// ---------------------------------------------------------------------------------------------
// Argument coercion (`tools/arg_coercion.py`)

fn resolve_ref<'a>(schema: &'a Value, root: &'a Value) -> &'a Value {
    // `resolve_local_schema_ref`: follow `#/...` refs inside the parameters object.
    let mut cur = schema;
    for _ in 0..16 {
        let Some(r) = cur.get("$ref").and_then(Value::as_str) else {
            break;
        };
        let Some(path) = r.strip_prefix("#/") else {
            break;
        };
        match path.split('/').try_fold(root, |v, k| v.get(k)) {
            Some(next) if next.is_object() => cur = next,
            _ => break,
        }
    }
    cur
}

/// Schema `type` (str or list) or the desugared union branch types.
fn expected_type(prop: &Value, root: &Value) -> Option<Value> {
    if let Some(t) = prop.get("type").filter(|t| pyjson::truthy(Some(t))) {
        return Some(t.clone());
    }
    for key in ["anyOf", "oneOf"] {
        let Some(branches) = prop
            .get(key)
            .and_then(Value::as_array)
            .filter(|b| !b.is_empty())
        else {
            continue;
        };
        let mut types: Vec<String> = Vec::new();
        for b in branches {
            let t = resolve_ref(b, root).get("type").and_then(Value::as_str);
            match t {
                Some(t) if t != "string" => {
                    if !types.iter().any(|x| x == t) {
                        types.push(t.to_owned());
                    }
                }
                _ => return None,
            }
        }
        return Some(if types.len() == 1 {
            types.remove(0).into()
        } else {
            types.into()
        });
    }
    None
}

fn allows_null(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(t)) if t == "null" => return true,
        Some(Value::Array(a)) if a.iter().any(|t| t == "null") => return true,
        _ => {}
    }
    if schema.get("nullable") == Some(&Value::Bool(true)) {
        return true;
    }
    ["anyOf", "oneOf"].iter().any(|k| {
        schema
            .get(*k)
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|b| b.get("type") == Some(&json!("null"))))
    })
}

fn accepts_kind(schema: &Value, kind: &str, root: &Value, depth: u32) -> bool {
    if depth > 32 || !schema.is_object() {
        return false;
    }
    let schema = resolve_ref(schema, root);
    match schema.get("type") {
        Some(Value::String(t)) if t == kind => return true,
        Some(Value::Array(a)) if a.iter().any(|t| t == kind) => return true,
        _ => {}
    }
    ["anyOf", "oneOf", "allOf"].iter().any(|k| {
        schema
            .get(*k)
            .and_then(Value::as_array)
            .is_some_and(|b| b.iter().any(|b| accepts_kind(b, kind, root, depth + 1)))
    })
}

fn normalize_json_strings(value: Value, schema: &Value, root: &Value) -> Value {
    if !schema.is_object() {
        return value;
    }
    let schema = resolve_ref(schema, root);
    let value = match value {
        Value::String(s) => {
            let t = s.trim();
            let arr = accepts_kind(schema, "array", root, 0);
            let obj = accepts_kind(schema, "object", root, 0);
            if !((arr && t.starts_with('[')) || (obj && t.starts_with('{'))) {
                return Value::String(s);
            }
            match serde_json::from_str::<Value>(t) {
                Ok(p @ Value::Array(_)) if arr => p,
                Ok(p @ Value::Object(_)) if obj => p,
                _ => return Value::String(s),
            }
        }
        v => v,
    };
    match value {
        Value::Array(items) => match schema.get("items").filter(|i| i.is_object()) {
            Some(item_schema) => Value::Array(
                items
                    .into_iter()
                    .map(|i| normalize_json_strings(i, item_schema, root))
                    .collect(),
            ),
            None => Value::Array(items),
        },
        Value::Object(mut m) => {
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (k, ps) in props {
                    if ps.is_object()
                        && let Some(v) = m.remove(k)
                    {
                        m.insert(k.clone(), normalize_json_strings(v, ps, root));
                    }
                }
            }
            Value::Object(m)
        }
        v => v,
    }
}

fn coerce_number(v: &str, integer_only: bool) -> Option<Value> {
    let t = v.trim();
    let clean: String = t.replace('_', "");
    if let Ok(i) = clean.parse::<i64>() {
        return Some(i.into());
    }
    let f: f64 = match clean.to_ascii_lowercase().as_str() {
        "inf" | "+inf" | "-inf" | "infinity" | "+infinity" | "-infinity" | "nan" | "+nan"
        | "-nan" => return None,
        s => s.parse().ok()?,
    };
    if !f.is_finite() {
        return None;
    }
    if f == f.trunc() && f.abs() < 9.007_199_254_740_992e15 {
        return Some((f as i64).into());
    }
    if integer_only {
        None
    } else {
        serde_json::Number::from_f64(f).map(Value::Number)
    }
}

fn coerce_scalar(v: &str, ty: &str, schema: &Value) -> Option<Value> {
    if allows_null(schema) && v.trim().eq_ignore_ascii_case("null") {
        return Some(Value::Null);
    }
    match ty {
        "integer" => coerce_number(v, true),
        "number" => coerce_number(v, false),
        "boolean" => match v.trim().to_lowercase().as_str() {
            "true" => Some(true.into()),
            "false" => Some(false.into()),
            _ => None,
        },
        "array" => match serde_json::from_str::<Value>(v) {
            Ok(p @ Value::Array(_)) => Some(p),
            _ => None,
        },
        "object" => match serde_json::from_str::<Value>(v) {
            Ok(p @ Value::Object(_)) => Some(p),
            _ => None,
        },
        "null" if v.trim().eq_ignore_ascii_case("null") => Some(Value::Null),
        _ => None,
    }
}

fn coerce_value(v: &str, expected: &Value, schema: &Value) -> Option<Value> {
    if allows_null(schema) && v.trim().eq_ignore_ascii_case("null") {
        return Some(Value::Null);
    }
    match expected {
        Value::Array(types) => types
            .iter()
            .filter_map(Value::as_str)
            .find_map(|t| coerce_scalar(v, t, schema)),
        Value::String(t) => coerce_scalar(v, t, schema),
        _ => None,
    }
}

/// `coerce_tool_args`: repair string-typed values against the tool's schema.
pub fn coerce_tool_args(schema: &Value, mut args: Map<String, Value>) -> Map<String, Value> {
    let params = &schema["parameters"];
    let Some(props) = params
        .get("properties")
        .and_then(Value::as_object)
        .filter(|p| !p.is_empty())
    else {
        return args;
    };
    let keys: Vec<String> = args.keys().cloned().collect();
    for key in keys {
        let Some(prop) = props.get(&key).filter(|p| pyjson::truthy(Some(p))) else {
            continue;
        };
        let prop = resolve_ref(prop, params);
        let expected = expected_type(prop, params);
        let value = args.remove(&key).unwrap_or(Value::Null);
        let is_array = expected.as_ref().and_then(Value::as_str) == Some("array");
        let new = match value {
            Value::Null => Value::Null,
            Value::String(s) if is_array => {
                match coerce_value(&s, expected.as_ref().unwrap_or(&Value::Null), prop) {
                    Some(c) => c,
                    None => Value::Array(vec![Value::String(s)]),
                }
            }
            Value::Array(_) | Value::Object(_)
                if (is_array && value.is_array())
                    || (expected.as_ref().and_then(Value::as_str) == Some("object")
                        && value.is_object()) =>
            {
                normalize_json_strings(value, prop, params)
            }
            v @ (Value::Bool(_) | Value::Number(_) | Value::Object(_)) if is_array => {
                Value::Array(vec![v])
            }
            Value::String(s) => {
                if expected.is_none() && !allows_null(prop) {
                    Value::String(s)
                } else {
                    match coerce_value(&s, expected.as_ref().unwrap_or(&Value::Null), prop) {
                        Some(c @ (Value::Array(_) | Value::Object(_))) => {
                            normalize_json_strings(c, prop, params)
                        }
                        Some(c) => c,
                        None => Value::String(s),
                    }
                }
            }
            v => v,
        };
        args.insert(key, new);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coerce_matches_upstream_rules() {
        let schema = json!({"parameters": {"type": "object", "properties": {
            "n": {"type": "integer"}, "b": {"type": "boolean"}, "a": {"type": "array", "items": {"type": "string"}},
            "u": {"anyOf": [{"type": "boolean"}, {"type": "array"}]}, "f": {"type": "number"}}}});
        let args = json!({"n": "42", "b": "TRUE", "a": "x", "u": "true", "f": "1.5", "z": "keep"});
        let out = coerce_tool_args(&schema, args.as_object().unwrap().clone());
        assert_eq!(
            Value::Object(out),
            json!({"n": 42, "b": true, "a": ["x"], "u": true, "f": 1.5, "z": "keep"})
        );
        let out = coerce_tool_args(
            &schema,
            json!({"n": "4.5", "a": "[\"p\", \"q\"]"})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert_eq!(Value::Object(out), json!({"n": "4.5", "a": ["p", "q"]}));
    }

    #[test]
    fn tool_error_is_bounded() {
        let long = "x".repeat(3000);
        let e: Value = serde_json::from_str(&tool_error(&long)).unwrap();
        assert_eq!(
            e["error"].as_str().unwrap().chars().count(),
            2048 + "… [truncated]".chars().count()
        );
        assert_eq!(tool_error("bad"), "{\"error\": \"bad\"}");
    }

    #[test]
    fn delegate_rewrite_trims_restriction_line() {
        let desc = "a\n- Children cannot call delegate_task, clarify, memory, or cronjob.\nb";
        let avail: BTreeSet<String> = ["memory".to_owned()].into();
        assert_eq!(
            rewrite_delegate_description(desc, &avail).unwrap(),
            "a\n- Children cannot call delegate_task or memory.\nb"
        );
        assert_eq!(
            rewrite_delegate_description(desc, &BTreeSet::new()).unwrap(),
            "a\nb"
        );
    }
}
