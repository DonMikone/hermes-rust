//! CLI slash dispatch (upstream `cli.py::process_command` order): resolve + retired notice,
//! handler, then the unregistered fallthrough (quick commands → skill commands → unique-prefix
//! expansion → unknown). Output is plain text; the surface decides how to show it.

use super::{
    cli_command_names, expand_prefix, not_available, resolve, retired_notice, unknown_command_lines,
};
use crate::chat::Chat;
use crate::text::t;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// What a slash command needs from its surface.
pub(crate) struct SlashCtx<'a> {
    pub(crate) home: &'a Path,
    pub(crate) config: &'a hermes_core::Config,
    pub(crate) chat: &'a mut Chat,
    /// A turn is running (busy policy applies).
    pub(crate) busy: bool,
    /// Images queued for the next submitted prompt (`/image`, `/paste`).
    pub(crate) pending_images: &'a mut Vec<PathBuf>,
    /// Last `/resume` listing (bare numbers pick from it).
    pub(crate) resume_list: &'a mut Vec<String>,
}

/// Follow-up the surface performs after the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Quit,
    NewSession(Option<String>),
    Resume(String),
    Submit {
        text: String,
        images: Vec<PathBuf>,
    },
    /// Clear the screen and start a new session (`/clear`).
    Clear,
    /// Repaint only (`/redraw`).
    Redraw,
    Interrupt,
    Steer(String),
}

/// Result of [`execute`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub(crate) output: String,
    pub(crate) action: Option<Action>,
}

impl Outcome {
    fn text(s: impl Into<String>) -> Self {
        Outcome {
            output: s.into(),
            action: None,
        }
    }
    fn act(a: Action) -> Self {
        Outcome {
            output: String::new(),
            action: Some(a),
        }
    }
    fn with_prefix(mut self, p: &str) -> Self {
        if !self.output.starts_with("Error") {
            self.output = p.to_string();
        }
        self
    }
}

/// Skill names usable as `/<name>` (loadable skills of this profile).
pub(crate) fn skill_commands(home: &Path) -> Vec<String> {
    hermes_tools::skills::catalog::find_all_skills(&crate::cmd::skills::env(home), true)
        .into_iter()
        .filter_map(|s| s["name"].as_str().map(str::to_string))
        .collect()
}

fn set_config(home: &Path, key: &str, value: Value) -> Result<(), String> {
    hermes_core::config::write_config_key(home, key, Some(value)).map_err(|e| e.to_string())
}

fn on_off(arg: &str, current: bool) -> Option<bool> {
    match arg {
        "" | "toggle" => Some(!current),
        "on" | "true" | "yes" | "1" => Some(true),
        "off" | "false" | "no" | "0" => Some(false),
        _ => None,
    }
}

async fn revision(chat: &Chat) -> i64 {
    chat.client
        .rpc(
            "prompt.resume_queue",
            json!({"session_id": chat.session_id}),
        )
        .await
        .ok()
        .and_then(|h| h["revision"].as_i64())
        .unwrap_or(0)
}

async fn mutate(chat: &Chat, op: &str, payload: Value) -> Result<Value, String> {
    let rev = revision(chat).await;
    chat.client
        .rpc(
            "session.mutate",
            json!({"session_id": chat.session_id, "request_id": uuid::Uuid::new_v4().to_string(),
                "expected_revision": rev, "operation": op, "payload": payload}),
        )
        .await
        .map_err(|e| e.to_string())
}

fn message_text(m: &hermes_state::Record) -> String {
    match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `fire_pre_command_hook` kwargs: canonical name, the alias typed, raw args.
fn pre_command_kwargs(
    command: &str,
    alias_used: &str,
    args_raw: &str,
    session_key: &str,
) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("surface".into(), "cli".into());
    m.insert("command".into(), command.into());
    m.insert("alias_used".into(), alias_used.into());
    m.insert("args_raw".into(), args_raw.into());
    m.insert(
        "session_key".into(),
        if session_key.is_empty() {
            Value::Null
        } else {
            Value::from(session_key)
        },
    );
    m.insert("platform".into(), "cli".into());
    m
}

/// Observer-only `pre_command` before a recognized command's handler (return values ignored,
/// hook failures never reach the user). Hooks register once per process from the profile.
async fn fire_pre_command(ctx: &SlashCtx<'_>, command: &str, alias_used: &str, args: &str) {
    static HOOKS: std::sync::OnceLock<hermes_agent::hooks::Hooks> = std::sync::OnceLock::new();
    let hooks = HOOKS.get_or_init(|| {
        hermes_agent::hooks::Hooks::from_config(
            ctx.config,
            ctx.home,
            hermes_agent::hooks::HooksOptions {
                accept_hooks: false,
                interactive: false,
                safe_worker: hermes_tools::approval::context::env_enabled("HERMES_SAFE_MODE"),
            },
        )
    });
    let kwargs = pre_command_kwargs(command, alias_used, args, &ctx.chat.session_id);
    let _ = hooks.fire("pre_command", kwargs).await;
}

/// Run one slash command line.
pub(crate) async fn execute(ctx: &mut SlashCtx<'_>, line: &str) -> Outcome {
    execute_inner(ctx, line, 0).await
}

fn execute_inner<'a, 'b>(
    ctx: &'a mut SlashCtx<'b>,
    line: &'a str,
    depth: u8,
) -> futures::future::BoxFuture<'a, Outcome> {
    Box::pin(async move {
        let original = line.trim();
        let lower = original.to_lowercase();
        let base = lower
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_start_matches('/')
            .to_string();
        let args = original
            .split_once(char::is_whitespace)
            .map(|(_, a)| a.trim())
            .unwrap_or("")
            .to_string();
        let Some(def) = resolve(&base) else {
            if let Some(n) = retired_notice(&base) {
                return Outcome::text(n);
            }
            return unregistered(ctx, original, &lower, &args, depth).await;
        };
        if def.gateway_only {
            return Outcome::text(t(
                "cli.command.messaging_only",
                &[("command", &format!("/{base}"))],
            ));
        }
        if let Some(n) = not_available(def.name) {
            return Outcome::text(n);
        }
        if ctx.busy && def.busy == super::Busy::Reject && !matches!(def.name, "help" | "quit") {
            return Outcome::text(format!(
                "⏳ Agent is running — /{} can't run mid-turn. Use /stop first, or wait for it to finish.",
                def.name
            ));
        }
        fire_pre_command(ctx, def.name, &base, &args).await;
        run(ctx, def.name, &args).await
    })
}

async fn unregistered(
    ctx: &mut SlashCtx<'_>,
    original: &str,
    lower: &str,
    args: &str,
    depth: u8,
) -> Outcome {
    let typed = lower.split_whitespace().next().unwrap_or(lower);
    let bare = typed.trim_start_matches('/');
    // quick_commands (config.yaml): alias re-dispatches, exec runs a shell snippet (30 s).
    if let Some(q) = ctx
        .config
        .get("quick_commands")
        .and_then(|v| v.get(bare))
        .cloned()
    {
        return match q["type"].as_str() {
            Some("alias") => {
                let target = q["target"].as_str().unwrap_or("").trim().to_string();
                if target.is_empty() || depth > 4 {
                    return Outcome::text(t("cli.quick.no_target", &[("command", typed)]));
                }
                let target = if target.starts_with('/') {
                    target
                } else {
                    format!("/{target}")
                };
                execute_inner(ctx, format!("{target} {args}").trim(), depth + 1).await
            }
            Some("exec") => {
                let cmd = q["command"].as_str().unwrap_or("").to_string();
                if cmd.is_empty() {
                    return Outcome::text(t("cli.quick.no_command", &[("command", typed)]));
                }
                Outcome::text(run_quick_exec(&cmd).await)
            }
            _ => Outcome::text(t("cli.quick.unsupported_type", &[("command", typed)])),
        };
    }
    // Owner-known bundle commands (`/<bundle-slug> [text]`); 4018 = no such bundle.
    match dispatch_rpc(ctx.chat, bare, args).await {
        Ok(d) => return directive(&d, ctx.pending_images),
        Err(hermes_gateway::client::ClientError::Rpc {
            code: Some(4018), ..
        }) => {}
        Err(e) => return Outcome::text(e.to_string()),
    }
    let skills = skill_commands(ctx.home);
    if skills.iter().any(|s| s == bare) {
        let text = format!("/{bare} {args}").trim_end().to_string();
        return Outcome {
            output: t("cli.skills.loading_skill", &[("name", bare)]),
            action: Some(Action::Submit {
                text,
                images: std::mem::take(ctx.pending_images),
            }),
        };
    }
    let mut known = cli_command_names();
    known.extend(skills.iter().map(|s| format!("/{s}")));
    let matches = expand_prefix(typed, &known);
    if matches.len() == 1 && matches[0] != typed && depth < 4 {
        let rest = &original[typed.len().min(original.len())..];
        return execute_inner(ctx, &format!("{}{rest}", matches[0]), depth + 1).await;
    }
    if matches.len() > 1 {
        return Outcome::text(format!(
            "{}\n{}",
            t("cli.command.ambiguous", &[("command", lower)]),
            t(
                "cli.command.did_you_mean_many",
                &[("candidates", &matches.join(", "))]
            )
        ));
    }
    let (lead, pointer) = unknown_command_lines(lower, &known);
    Outcome::text(format!("{lead}\n{pointer}"))
}

async fn run_quick_exec(cmd: &str) -> String {
    let shell = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let fut = tokio::process::Command::new(shell.0)
        .args([shell.1, cmd])
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(30), fut).await {
        Err(_) => t("cli.quick.timed_out", &[]),
        Ok(Err(e)) => t("cli.quick.error", &[("error", &e.to_string())]),
        Ok(Ok(o)) => {
            let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let out = if out.is_empty() {
                String::from_utf8_lossy(&o.stderr).trim().to_string()
            } else {
                out
            };
            if out.is_empty() {
                t("cli.quick.no_output", &[])
            } else {
                hermes_tools::redact::redact_sensitive_text(&out, Default::default())
            }
        }
    }
}

async fn run(ctx: &mut SlashCtx<'_>, name: &str, args: &str) -> Outcome {
    let home = ctx.home;
    match name {
        "help" => Outcome::text(format!(
            "{}\n{}",
            help_header(ctx),
            super::help_text((!args.is_empty()).then_some(args))
        )),
        "quit" => {
            if args.split_whitespace().any(|a| a == "--delete") {
                let _ = mutate(ctx.chat, "delete", json!({})).await;
            }
            Outcome::act(Action::Quit)
        }
        "new" => Outcome::act(Action::NewSession(
            (!args.is_empty()).then(|| args.to_string()),
        )),
        "clear" => Outcome::act(Action::Clear),
        "redraw" => Outcome::act(Action::Redraw),
        "stop" => Outcome::act(Action::Interrupt),
        "steer" => {
            if args.is_empty() {
                Outcome::text("Usage: /steer <prompt>")
            } else {
                Outcome::act(Action::Steer(args.to_string()))
            }
        }
        "queue" => {
            if args.is_empty() || matches!(args, "list") {
                Outcome::text("Queue is empty.")
            } else {
                let text = args.strip_prefix("add ").unwrap_or(args).to_string();
                let r = ctx
                    .chat
                    .client
                    .rpc(
                        "prompt.submit",
                        json!({"session_id": ctx.chat.session_id, "text": text, "queued": true,
                            "submission_id": uuid::Uuid::new_v4().to_string()}),
                    )
                    .await;
                match r {
                    Ok(_) => Outcome::text(format!("Queued: {text}")),
                    Err(e) => Outcome::text(format!("Error: {e}")),
                }
            }
        }
        "history" => {
            let msgs = crate::db::conversation(home, &ctx.chat.session_id);
            if msgs.is_empty() {
                return Outcome::text("No conversation history yet.");
            }
            let mut out = Vec::new();
            for m in msgs {
                let role = m.get("role").and_then(Value::as_str).unwrap_or("");
                if role == "user" || role == "assistant" {
                    let text = message_text(&m);
                    if !text.is_empty() {
                        out.push(format!("[{role}] {text}"));
                    }
                }
            }
            Outcome::text(out.join("\n\n"))
        }
        "save" => save(ctx, args),
        "retry" => {
            let msgs = crate::db::conversation(home, &ctx.chat.session_id);
            let Some(last) = msgs
                .iter()
                .rev()
                .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            else {
                return Outcome::text("No previous message to retry.");
            };
            let text = message_text(last);
            if let Err(e) = mutate(ctx.chat, "rewind", json!({"turns": 1})).await {
                return Outcome::text(format!("Error: {e}"));
            }
            Outcome {
                output: format!("Retrying: {text}"),
                action: Some(Action::Submit {
                    text,
                    images: Vec::new(),
                }),
            }
        }
        "undo" | "rewind" => {
            let n: u64 = args
                .split_whitespace()
                .next()
                .and_then(|a| a.parse().ok())
                .unwrap_or(1);
            match mutate(ctx.chat, "rewind", json!({"turns": n})).await {
                Ok(r) => Outcome::text(format!(
                    "Rewound {} message(s).",
                    r["rewound"].as_u64().unwrap_or(0)
                )),
                Err(e) => Outcome::text(format!("Error: {e}")),
            }
        }
        "title" => {
            if args.is_empty() {
                let title = crate::db::open_ro(home)
                    .and_then(|s| s.get_session_title(&ctx.chat.session_id).ok().flatten());
                return Outcome::text(match title {
                    Some(t) => format!("Title: {t}"),
                    None => "No title set. Usage: /title <name>".into(),
                });
            }
            match mutate(ctx.chat, "title", json!({"title": args})).await {
                Ok(_) => Outcome::text(format!("Session title set: {args}")),
                Err(e) => Outcome::text(format!("Error: {e}")),
            }
        }
        "status" => {
            let info = ctx
                .chat
                .client
                .rpc("session.info", json!({"session_id": ctx.chat.session_id}))
                .await
                .unwrap_or(Value::Null);
            let s = |k: &str| info[k].as_str().unwrap_or("—").to_string();
            Outcome::text(format!(
                "Session: {}\nTitle: {}\nModel: {}\nProvider: {}\nWorking directory: {}\nRunning: {}\nProfile: {}",
                ctx.chat.session_id,
                s("title"),
                s("model"),
                s("provider"),
                s("cwd"),
                info["running"].as_bool().unwrap_or(false),
                s("profile_name"),
            ))
        }
        "context" => {
            let row = crate::db::open_ro(home)
                .and_then(|s| s.get_session(&ctx.chat.session_id).ok().flatten());
            let n = |k: &str| {
                row.as_ref()
                    .and_then(|r| r.get(k))
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
            };
            Outcome::text(format!(
                "Messages: {}\nInput tokens: {}\nOutput tokens: {}\nCache read tokens: {}\nTool calls: {}",
                n("message_count"),
                n("input_tokens"),
                n("output_tokens"),
                n("cache_read_tokens"),
                n("tool_call_count"),
            ))
        }
        "whoami" | "profile" => {
            let profile = hermes_gateway::service::profile_name_from_home(
                home,
                &hermes_core::home::Resolver::process().default_root(),
            )
            .unwrap_or_else(|| "default".into());
            Outcome::text(format!(
                "Profile: {profile}\nHome: {}\nSession: {}",
                home.display(),
                ctx.chat.session_id
            ))
        }
        "resume" => resume(ctx, args),
        "config" => Outcome::text(crate::cmd::config::show_text(home)),
        "model" => model(ctx, args).await,
        "personality" => {
            if args.is_empty() {
                let cur = ctx.config.get_str("display.personality").unwrap_or("");
                let names: Vec<String> = ctx
                    .config
                    .get("personalities")
                    .and_then(Value::as_object)
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                return Outcome::text(format!(
                    "Personality: {}\nAvailable: {}",
                    if cur.is_empty() { "(none)" } else { cur },
                    if names.is_empty() {
                        "(none configured under personalities:)".into()
                    } else {
                        names.join(", ")
                    }
                ));
            }
            let v = if matches!(args, "none" | "off" | "clear") {
                ""
            } else {
                args
            };
            config_reply(home, "display.personality", json!(v), "Personality")
        }
        "yolo" => {
            let cur = ctx.config.get_str("approvals.mode") == Some("off");
            let on = !cur;
            config_reply(
                home,
                "approvals.mode",
                json!(if on { "off" } else { "smart" }),
                "YOLO mode",
            )
            .with_prefix(if on {
                "⚡ YOLO mode ON — dangerous commands run without approval."
            } else {
                "YOLO mode OFF."
            })
        }
        "approvals" => match args {
            "manual" | "smart" | "off" | "deny" => {
                config_reply(home, "approvals.mode", json!(args), "Approval mode")
            }
            "" => Outcome::text(format!(
                "Approval mode: {}",
                ctx.config.get_str("approvals.mode").unwrap_or("smart")
            )),
            _ => Outcome::text("Usage: /approvals manual|smart|off|deny"),
        },
        "reasoning" => {
            let mut parts = args.split_whitespace().filter(|a| *a != "--global");
            match parts.next() {
                None => Outcome::text(format!(
                    "Reasoning effort: {}\nShow reasoning: {}",
                    ctx.config
                        .get_str("agent.reasoning_effort")
                        .filter(|s| !s.is_empty())
                        .unwrap_or("default"),
                    ctx.config
                        .get_bool("display.show_reasoning")
                        .unwrap_or(true)
                )),
                Some("show") => config_reply(
                    home,
                    "display.show_reasoning",
                    json!(true),
                    "Show reasoning",
                ),
                Some("hide") => config_reply(
                    home,
                    "display.show_reasoning",
                    json!(false),
                    "Show reasoning",
                ),
                Some("full") => config_reply(
                    home,
                    "display.reasoning_full",
                    json!(true),
                    "Full reasoning",
                ),
                Some(
                    level @ ("none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                    | "ultra"),
                ) => config_reply(
                    home,
                    "agent.reasoning_effort",
                    json!(level),
                    "Reasoning effort",
                ),
                Some(other) => Outcome::text(format!("Unknown reasoning level: {other}")),
            }
        }
        "fast" => match args.split_whitespace().next().unwrap_or("status") {
            "status" => Outcome::text(format!(
                "Fast mode: {}",
                ctx.config
                    .get_str("agent.service_tier")
                    .filter(|s| !s.is_empty())
                    .unwrap_or("normal")
            )),
            m @ ("normal" | "fast" | "auto" | "cold") => config_reply(
                home,
                "agent.service_tier",
                json!(if m == "normal" { "" } else { m }),
                "Fast mode",
            ),
            _ => Outcome::text("Usage: /fast normal|fast|auto|cold|status"),
        },
        "verbose" => {
            let cycle = ["off", "new", "all", "verbose"];
            let cur = ctx.config.get_str("display.tool_progress").unwrap_or("all");
            let next = if args.is_empty() {
                cycle[(cycle.iter().position(|c| *c == cur).unwrap_or(2) + 1) % cycle.len()]
            } else if cycle.contains(&args) {
                args
            } else {
                return Outcome::text("Usage: /verbose [off|new|all|verbose]");
            };
            config_reply(home, "display.tool_progress", json!(next), "Tool progress")
        }
        "busy" => match args {
            "" | "status" => Outcome::text(format!(
                "Busy input mode: {}",
                ctx.config
                    .get_str("display.busy_input_mode")
                    .unwrap_or("interrupt")
            )),
            "queue" | "steer" | "interrupt" => config_reply(
                home,
                "display.busy_input_mode",
                json!(args),
                "Busy input mode",
            ),
            _ => Outcome::text("Usage: /busy queue|steer|interrupt|status"),
        },
        "timestamps" => toggle(ctx, "display.timestamps", false, args, "Timestamps"),
        "footer" => toggle(ctx, "display.show_cost", false, args, "Footer cost"),
        "statusbar" => match args.split_whitespace().next() {
            Some("battery") => toggle(ctx, "display.battery", false, "", "Battery"),
            Some("indicator") => {
                let style = args.split_whitespace().nth(1).unwrap_or("kaomoji");
                config_reply(
                    home,
                    "display.tui_status_indicator",
                    json!(style),
                    "Status indicator",
                )
            }
            _ => {
                Outcome::text("Usage: /statusbar battery | indicator <kaomoji|emoji|unicode|ascii>")
            }
        },
        "skin" => skin(ctx, args),
        "tools" | "toolsets" => Outcome::text(crate::cmd::tools::summary_text(home, "cli")),
        "skills" => {
            let names = skill_commands(home);
            Outcome::text(if names.is_empty() {
                "No skills installed.".into()
            } else {
                format!(
                    "Installed skills ({}):\n  {}",
                    names.len(),
                    names.join("\n  ")
                )
            })
        }
        "mcp" => Outcome::text(crate::cmd::mcp::list_text(ctx.config)),
        "memory" => Outcome::text(crate::cmd::memory::status_text(home, ctx.config)),
        "reload" => {
            // ponytail: the owner rebuilds agents per session; a reload re-reads config on the next turn.
            Outcome::text("Reloaded: changes apply from the next turn.")
        }
        "usage" | "insights" => {
            let days = args
                .split_whitespace()
                .next()
                .and_then(|d| d.parse().ok())
                .unwrap_or(30);
            Outcome::text(crate::cmd::insights::report(home, days, None))
        }
        "version" => Outcome::text(crate::version::long()),
        "cron" => Outcome::text(crate::cmd::cron::list_text(home, false)),
        "pause" => Outcome::text(hermes_core::estop::pause_command(
            home,
            crate::text::lang(),
            args,
        )),
        "platforms" => Outcome::text(crate::cmd::gateway::platforms_text(home)),
        "image" => {
            if args.is_empty() {
                return Outcome::text("Usage: /image <path>");
            }
            let p = crate::images::resolve_path(args);
            match crate::images::image_part(&p) {
                Ok(_) => {
                    ctx.pending_images.push(p.clone());
                    Outcome::text(format!(
                        "📎 Attached {} ({} image(s) queued for your next message)",
                        p.display(),
                        ctx.pending_images.len()
                    ))
                }
                Err(e) => Outcome::text(e),
            }
        }
        "paste" => match crate::images::paste_clipboard_image(home) {
            Some(p) => {
                ctx.pending_images.push(p.clone());
                Outcome::text(format!("📎 Pasted clipboard image → {}", p.display()))
            }
            None => Outcome::text("No image found in the clipboard."),
        },
        "copy" => {
            let msgs = crate::db::conversation(home, &ctx.chat.session_id);
            let n: usize = args.parse().unwrap_or(1).max(1);
            let assistant: Vec<String> = msgs
                .iter()
                .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                .map(message_text)
                .filter(|t| !t.is_empty())
                .collect();
            let Some(text) = assistant.iter().rev().nth(n - 1) else {
                return Outcome::text("Nothing to copy.");
            };
            match copy_to_clipboard(text) {
                Ok(()) => Outcome::text("Copied to clipboard."),
                Err(e) => Outcome::text(format!("Copy failed: {e}")),
            }
        }
        "prompt" => match crate::editor::compose(args) {
            Ok(text) if !text.trim().is_empty() => Outcome::act(Action::Submit {
                text,
                images: std::mem::take(ctx.pending_images),
            }),
            Ok(_) => Outcome::text("Empty prompt; nothing sent."),
            Err(e) => Outcome::text(format!("Editor failed: {e}")),
        },
        "debug" => Outcome::text(format!(
            "{}\nHome: {}\nConfig: {}\nLogs: {}",
            crate::version::long(),
            home.display(),
            hermes_core::config::config_path(home).display(),
            home.join("logs").display()
        )),
        "plan" | "learn" | "init" | "compress" | "refine" | "bg" | "agents" | "goal" | "loop" => {
            owner_dispatch(ctx, name, args).await
        }
        "diff" if args.split_whitespace().next() == Some("session") => {
            match ctx
                .chat
                .client
                .rpc(
                    "rollback.session_diff",
                    json!({"session_id": ctx.chat.session_id}),
                )
                .await
            {
                Ok(r) if r["enabled"] == false => Outcome::text(
                    "Checkpoints are disabled (enable with --checkpoints or checkpoints.enabled).",
                ),
                Ok(r) if r["empty"] == true => Outcome::text("No changes in this session."),
                Ok(r) => {
                    Outcome::text(r["error"].as_str().map(str::to_string).unwrap_or_else(|| {
                        format!(
                            "{}\n{}",
                            r["stat"].as_str().unwrap_or(""),
                            r["diff"].as_str().unwrap_or("")
                        )
                        .trim()
                        .to_string()
                    }))
                }
                Err(e) => Outcome::text(e.to_string()),
            }
        }
        "diff" => Outcome::text(git_diff(args)),
        "rollback" => rollback(ctx, args).await,
        "branch" => {
            let mut p = json!({"session_id": ctx.chat.session_id});
            if !args.is_empty() {
                p["name"] = json!(args);
            }
            match ctx.chat.client.rpc("session.branch", p).await {
                Ok(r) => Outcome {
                    output: format!(
                        "⑂ Branched to {} ({} messages){}",
                        r["session_id"].as_str().unwrap_or("?"),
                        r["message_count"],
                        r["title"]
                            .as_str()
                            .map(|t| format!(" — {t}"))
                            .unwrap_or_default()
                    ),
                    action: r["session_id"]
                        .as_str()
                        .map(|id| Action::Resume(id.to_string())),
                },
                Err(e) => Outcome::text(e.to_string()),
            }
        }
        "btw" => match ctx
            .chat
            .client
            .rpc(
                "prompt.btw",
                json!({"session_id": ctx.chat.session_id, "text": args}),
            )
            .await
        {
            Ok(_) => Outcome::text(format!("💬 Asked on the side: {args}")),
            Err(e) => Outcome::text(e.to_string()),
        },
        "review" | "bundles" | "autoprune" => {
            let command = format!("/{name} {args}");
            match ctx
                .chat
                .client
                .rpc(
                    "slash.exec",
                    json!({"session_id": ctx.chat.session_id, "command": command.trim_end()}),
                )
                .await
            {
                Ok(d) => directive(&d, ctx.pending_images),
                Err(e) => Outcome::text(e.to_string()),
            }
        }
        other => Outcome::text(format!(
            "/{other} is not available in hermes-rs yet (no owner support for it in this build)."
        )),
    }
}

/// Owner-run commands (`command.dispatch`): `send` directives become the next prompt, `exec`
/// directives print their output.
async fn owner_dispatch(ctx: &mut SlashCtx<'_>, name: &str, args: &str) -> Outcome {
    match dispatch_rpc(ctx.chat, name, args).await {
        Ok(d) => directive(&d, ctx.pending_images),
        Err(e) => Outcome::text(e.to_string()),
    }
}

async fn dispatch_rpc(
    chat: &Chat,
    name: &str,
    args: &str,
) -> Result<Value, hermes_gateway::client::ClientError> {
    let mut p = json!({"name": name, "session_id": chat.session_id});
    if !args.is_empty() {
        p["arg"] = json!(args);
    }
    chat.client.rpc("command.dispatch", p).await
}

/// `/rollback [list] | diff <N|hash> | <N|hash> [file] [--all]` (owner checkpoints).
async fn rollback(ctx: &mut SlashCtx<'_>, args: &str) -> Outcome {
    let sid = ctx.chat.session_id.clone();
    let mut it = args.split_whitespace();
    let first = it.next();
    let call = |m: &'static str, p: Value| ctx.chat.client.rpc(m, p);
    let r = match first {
        None | Some("list") => call("rollback.list", json!({"session_id": sid})).await.map(|r| {
            if r["enabled"] == false {
                return "Checkpoints are disabled (enable with --checkpoints or checkpoints.enabled).".to_string();
            }
            let cps = r["checkpoints"].as_array().cloned().unwrap_or_default();
            if cps.is_empty() {
                return "No checkpoints yet.".to_string();
            }
            let mut out = vec!["Checkpoints:".to_string()];
            for (i, c) in cps.iter().enumerate() {
                let h = c["hash"].as_str().unwrap_or("");
                out.push(format!(
                    "  {:>2}. {}  {}  {}",
                    i + 1,
                    &h[..h.len().min(8)],
                    c["timestamp"].as_str().map(str::to_string).unwrap_or_else(|| c["timestamp"].to_string()),
                    c["message"].as_str().unwrap_or("")
                ));
            }
            out.push("Restore with /rollback <N> [file] — diff with /rollback diff <N>".into());
            out.join("\n")
        }),
        Some("diff") => call("rollback.diff", json!({"session_id": sid, "hash": it.next().unwrap_or("")}))
            .await
            .map(|r| format!("{}\n{}", r["stat"].as_str().unwrap_or(""), r["diff"].as_str().unwrap_or("")).trim().to_string()),
        Some(hash) => {
            let rest: Vec<&str> = it.collect();
            let all = rest.contains(&"--all");
            let mut p = json!({"session_id": sid, "hash": hash, "all": all});
            if let Some(f) = rest.iter().find(|a| **a != "--all") {
                p["file_path"] = json!(f);
            }
            call("rollback.restore", p).await.map(|r| {
                if r["success"] == true {
                    format!(
                        "⏪ Restored {} to {}{}",
                        r["file"].as_str().or(r["directory"].as_str()).unwrap_or("workspace"),
                        r["restored_to"].as_str().unwrap_or(hash),
                        r["reason"].as_str().map(|x| format!(" ({x})")).unwrap_or_default()
                    )
                } else {
                    format!("Rollback failed: {}", r["error"].as_str().or(r["reason"].as_str()).unwrap_or("unknown error"))
                }
            })
        }
    };
    Outcome::text(r.unwrap_or_else(|e| e.to_string()))
}

/// Map a `command.dispatch` directive.
pub(crate) fn directive(d: &Value, pending_images: &mut Vec<PathBuf>) -> Outcome {
    match d["type"].as_str() {
        Some("send") => Outcome {
            output: [d["notice"].as_str(), d["display"].as_str()]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
            action: Some(Action::Submit {
                text: d["message"].as_str().unwrap_or("").to_string(),
                images: std::mem::take(pending_images),
            }),
        },
        _ => Outcome::text(d["output"].as_str().unwrap_or("").to_string()),
    }
}

/// `/diff [staged|all] [--stat] [path...]`: a git read in the client's cwd (`/diff session`
/// needs the owner's checkpoint manager, which hermes-rs does not have).
fn git_diff(args: &str) -> String {
    let mut git = vec!["diff".to_string()];
    let mut paths = Vec::new();
    for a in args.split_whitespace() {
        match a {
            "staged" => git.push("--staged".into()),
            "all" => git.push("HEAD".into()),
            "--stat" => git.push("--stat".into()),
            "session" => {
                return "/diff session is not available in hermes-rs (no checkpoint manager)."
                    .into();
            }
            p => paths.push(p.to_string()),
        }
    }
    if !paths.is_empty() {
        git.push("--".into());
        git.extend(paths);
    }
    match std::process::Command::new("git").args(&git).output() {
        Ok(o) if o.status.success() => {
            let out = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
            if out.is_empty() {
                "No changes.".into()
            } else {
                out
            }
        }
        Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
        Err(e) => format!("git failed: {e}"),
    }
}

/// The `/help` banner: the skin's `help_header` (else `cli.help.header`), centred in 55 columns.
fn help_header(ctx: &SlashCtx<'_>) -> String {
    let default = t("cli.help.header", &[]);
    let h = crate::skin::Skin::load(ctx.home, &crate::skin::configured_name(&ctx.config.tree))
        .help_header();
    let h = h.trim();
    let h: String = if h.is_empty() { &default } else { h }
        .chars()
        .take(55)
        .collect();
    let rule = format!("+{}+", "-".repeat(55));
    format!("\n{rule}\n|{h:^55}|\n{rule}")
}

/// `_handle_skin_command`: list skins (current marked ●), or switch to a known one and save it.
fn skin(ctx: &SlashCtx<'_>, args: &str) -> Outcome {
    let skins = crate::skin::list(ctx.home);
    let new = args.to_lowercase();
    if new.is_empty() {
        let current = crate::skin::configured_name(&ctx.config.tree);
        let mut o = vec![
            String::new(),
            format!(
                "  {}",
                t("cli.commands.skin.current", &[("name", &current)])
            ),
            format!("  {}", t("cli.commands.skin.available_header", &[])),
        ];
        for s in &skins {
            let marker = if s.name == current { " ●" } else { "  " };
            let source = if s.source == "user" { " (user)" } else { "" };
            o.push(format!(
                "   {marker} {}{source} — {}",
                s.name, s.description
            ));
        }
        o.push(String::new());
        o.push(format!("  {}", t("cli.commands.skin.usage", &[])));
        let dir = crate::dhh(ctx.home);
        o.push(format!(
            "  {}\n",
            t("cli.commands.skin.custom_hint", &[("dir", &dir)])
        ));
        return Outcome::text(o.join("\n"));
    }
    if !skins.iter().any(|s| s.name == new) {
        let mut names: Vec<&str> = skins.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        return Outcome::text(format!(
            "  {}\n  {}",
            t("cli.commands.skin.unknown", &[("name", &new)]),
            t(
                "cli.commands.skin.available",
                &[("names", &names.join(", "))]
            )
        ));
    }
    let saved = if set_config(ctx.home, "display.skin", json!(new)).is_ok() {
        t("cli.commands.skin.saved_suffix", &[])
    } else {
        String::new()
    };
    Outcome::text(format!(
        "  {}\n  {}",
        t(
            "cli.commands.skin.set_to",
            &[("name", &new), ("saved", &saved)]
        ),
        t("cli.commands.skin.banner_note", &[])
    ))
}

fn config_reply(home: &Path, key: &str, value: Value, label: &str) -> Outcome {
    match set_config(home, key, value.clone()) {
        Ok(()) => Outcome::text(format!(
            "{label}: {} (saved to config.yaml)",
            hermes_core::pyjson::py_str(&value)
        )),
        Err(e) => Outcome::text(format!("Error: {e}")),
    }
}

fn toggle(ctx: &SlashCtx<'_>, key: &str, default: bool, args: &str, label: &str) -> Outcome {
    let cur = ctx.config.get_bool(key).unwrap_or(default);
    match on_off(args, cur) {
        Some(v) => config_reply(ctx.home, key, json!(v), label),
        None => Outcome::text(format!("Usage: /{} [on|off]", label.to_lowercase())),
    }
}

fn copy_to_clipboard(text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let (prog, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("pbcopy", &[])
    } else if cfg!(windows) {
        ("clip", &[])
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        ("wl-copy", &[])
    } else {
        ("xclip", &["-selection", "clipboard"])
    };
    let mut child = std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("no stdin"))?
        .write_all(text.as_bytes())?;
    child.wait()?;
    Ok(())
}

fn save(ctx: &SlashCtx<'_>, args: &str) -> Outcome {
    let mut parts = args.split_whitespace();
    let fmt = parts.next().unwrap_or("json");
    if !matches!(fmt, "json" | "md" | "html") {
        return Outcome::text("Usage: /save <json|md|html> [filename] [redact]");
    }
    let rest: Vec<&str> = parts.collect();
    let redact = rest.contains(&"redact");
    let file = rest
        .iter()
        .find(|p| **p != "redact")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(format!(
                "hermes_conversation_{}.{fmt}",
                chrono::Local::now().format("%Y%m%d_%H%M%S")
            ))
        });
    let msgs = crate::db::conversation(ctx.home, &ctx.chat.session_id);
    let clean = |s: String| if redact { crate::redact_force(&s) } else { s };
    let body = match fmt {
        "json" => {
            let v = json!({"session_id": ctx.chat.session_id, "messages": msgs});
            clean(serde_json::to_string_pretty(&v).unwrap_or_default())
        }
        "md" => {
            let mut s = format!("# Conversation {}\n\n", ctx.chat.session_id);
            for m in &msgs {
                let role = m.get("role").and_then(Value::as_str).unwrap_or("");
                s.push_str(&format!("## {role}\n\n{}\n\n", clean(message_text(m))));
            }
            s
        }
        _ => {
            let esc = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            };
            let mut s = format!(
                "<!doctype html><meta charset=\"utf-8\"><title>{}</title><body>",
                ctx.chat.session_id
            );
            for m in &msgs {
                let role = m.get("role").and_then(Value::as_str).unwrap_or("");
                s.push_str(&format!(
                    "<h3>{role}</h3><pre>{}</pre>",
                    esc(&clean(message_text(m)))
                ));
            }
            s.push_str("</body>");
            s
        }
    };
    match std::fs::write(&file, body) {
        Ok(()) => Outcome::text(format!("Saved conversation to {}", file.display())),
        Err(e) => Outcome::text(format!("Error: {e}")),
    }
}

fn resume(ctx: &mut SlashCtx<'_>, args: &str) -> Outcome {
    let store = crate::db::open_ro(ctx.home);
    if let Ok(n) = args.parse::<usize>()
        && n >= 1
        && n <= ctx.resume_list.len()
    {
        return Outcome::act(Action::Resume(ctx.resume_list[n - 1].clone()));
    }
    if args.is_empty() || args == "all" || args.starts_with("search ") {
        let Some(store) = store else {
            return Outcome::text("No sessions yet.");
        };
        let mut o = hermes_state::ListOptions {
            limit: if args == "all" { 100 } else { 10 },
            ..Default::default()
        };
        if args != "all" {
            o.sources = vec!["cli".into()];
        }
        if let Some(q) = args.strip_prefix("search ") {
            o.id_query = Some(q.to_string());
        }
        let rows = store.list_sessions_rich(&o).unwrap_or_default();
        ctx.resume_list.clear();
        let mut out = vec!["Recent sessions:".to_string()];
        for (i, r) in rows.iter().enumerate() {
            let id = r.get("id").and_then(Value::as_str).unwrap_or("");
            let title = r
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| r.get("preview").and_then(Value::as_str))
                .unwrap_or("");
            ctx.resume_list.push(id.to_string());
            out.push(format!("  {:>2}. {id}  {title}", i + 1));
        }
        out.push("Type /resume <number|id|title> to switch.".into());
        return Outcome::text(out.join("\n"));
    }
    Outcome::act(Action::Resume(args.to_string()))
}

async fn model(ctx: &mut SlashCtx<'_>, args: &str) -> Outcome {
    let mut name: Option<&str> = None;
    let mut provider: Option<&str> = None;
    let mut global = false;
    let mut it = args.split_whitespace();
    while let Some(a) = it.next() {
        match a {
            "--provider" => provider = it.next(),
            "--global" => global = true,
            "--session" => global = false,
            "--refresh" | "--reasoning" => {}
            other if name.is_none() => name = Some(other),
            _ => {}
        }
    }
    let Some(name) = name else {
        let info = ctx
            .chat
            .client
            .rpc("session.info", json!({"session_id": ctx.chat.session_id}))
            .await
            .unwrap_or(Value::Null);
        let cfg_model = ctx
            .config
            .get_str("model.default")
            .or_else(|| ctx.config.get_str("model"))
            .unwrap_or("");
        return Outcome::text(format!(
            "Model: {}\nProvider: {}\nUsage: /model <name> [--provider <p>] [--global]",
            info["model"].as_str().unwrap_or(cfg_model),
            info["provider"]
                .as_str()
                .or_else(|| ctx.config.get_str("model.provider"))
                .unwrap_or("auto")
        ));
    };
    if name == "reset" {
        return match mutate(ctx.chat, "model", json!({"model": null})).await {
            Ok(_) => Outcome::text("Model override cleared for this session."),
            Err(e) => Outcome::text(format!("Error: {e}")),
        };
    }
    let mut payload = json!({"model": name});
    if let Some(p) = provider {
        payload["provider"] = json!(p);
    }
    if let Err(e) = mutate(ctx.chat, "model", payload).await {
        return Outcome::text(format!("Error: {e}"));
    }
    if global {
        if let Err(e) = set_config(ctx.home, "model.default", json!(name)) {
            return Outcome::text(format!("Error: {e}"));
        }
        if let Some(p) = provider
            && let Err(e) = set_config(ctx.home, "model.provider", json!(p))
        {
            return Outcome::text(format!("Error: {e}"));
        }
    }
    Outcome::text(format!(
        "Model switched to {name}{}{}",
        provider.map(|p| format!(" ({p})")).unwrap_or_default(),
        if global {
            " and saved to config.yaml"
        } else {
            " for this session"
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `test_pre_command_hook.py`: canonical name for an alias, raw args passed through.
    #[test]
    fn pre_command_payload_names_canonical_command_and_alias() {
        let def = resolve("q").expect("alias");
        let k = pre_command_kwargs(def.name, "q", "  raw  args", "s1");
        assert_eq!(
            Value::Object(k),
            serde_json::json!({"surface": "cli", "command": def.name, "alias_used": "q",
                "args_raw": "  raw  args", "session_key": "s1", "platform": "cli"})
        );
        assert_ne!(def.name, "q");
        assert!(pre_command_kwargs("help", "help", "", "")["session_key"].is_null());
    }

    #[test]
    fn send_directive_becomes_the_next_prompt() {
        let mut imgs = vec![PathBuf::from("a.png")];
        let o = directive(&json!({"type": "send", "message": "Plan this"}), &mut imgs);
        assert_eq!(
            o.action,
            Some(Action::Submit {
                text: "Plan this".into(),
                images: vec![PathBuf::from("a.png")]
            })
        );
        assert!(imgs.is_empty());
        let o = directive(
            &json!({"type": "send", "message": "go", "notice": "🎯 Goal set", "display": "goal: x"}),
            &mut imgs,
        );
        assert_eq!(o.output, "🎯 Goal set\ngoal: x");
        let o = directive(&json!({"type": "exec", "output": "Compressed."}), &mut imgs);
        assert_eq!((o.output.as_str(), o.action), ("Compressed.", None));
    }
}
