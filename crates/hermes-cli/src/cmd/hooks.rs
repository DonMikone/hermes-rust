//! `hermes-rs hooks list|test|revoke|doctor` (upstream `hermes_cli/hooks.py`).

use crate::cli::{HooksArgs, HooksCmd};
use hermes_agent::hooks::{self, ShellHookSpec, SpawnResult};
use serde_json::{Map, Value};
use std::path::Path;

/// `_DEFAULT_PAYLOADS` (synthetic kwargs per event, runtime shape).
const DEFAULT_PAYLOADS: &str = r#"{
 "pre_tool_call": {"tool_name": "terminal", "args": {"command": "echo hello"}, "session_id": "test-session", "task_id": "test-task", "tool_call_id": "test-call"},
 "on_tool_start": {"tool_name": "terminal", "args": {"command": "echo hello"}, "session_id": "test-session", "task_id": "test-task", "tool_call_id": "test-call"},
 "post_tool_call": {"tool_name": "terminal", "args": {"command": "echo hello"}, "session_id": "test-session", "task_id": "test-task", "tool_call_id": "test-call", "result": "{\"output\": \"hello\"}", "duration_ms": 42},
 "pre_llm_call": {"session_id": "test-session", "user_message": "What is the weather?", "conversation_history": [], "is_first_turn": true, "model": "gpt-4", "platform": "cli"},
 "post_llm_call": {"session_id": "test-session", "model": "gpt-4", "platform": "cli"},
 "pre_verify": {"session_id": "test-session", "platform": "cli", "model": "gpt-4", "coding": true, "attempt": 0, "final_response": "All done — the change is applied.", "changed_paths": ["src/app.tsx"]},
 "on_session_start": {"session_id": "test-session"},
 "on_session_open": {"session_id": "test-session", "platform": "cli", "reason": "create"},
 "on_session_end": {"session_id": "test-session", "task_id": "test-task", "turn_id": "test-turn", "completed": true, "failed": false, "interrupted": false, "turn_exit_reason": "text_response(stop)", "model": "gpt-4", "platform": "cli"},
 "on_session_finalize": {"session_id": "test-session"},
 "on_session_reset": {"session_id": "test-session"},
 "on_session_delete": {"session_id": "test-session", "reason": "delete", "profile": "default"},
 "pre_api_request": {"session_id": "test-session", "task_id": "test-task", "platform": "cli", "model": "claude-sonnet-4-6", "provider": "anthropic", "base_url": "https://api.anthropic.com", "api_mode": "anthropic_messages", "api_call_count": 1, "message_count": 4, "tool_count": 12, "approx_input_tokens": 2048, "request_char_count": 8192, "max_tokens": 4096},
 "post_api_request": {"session_id": "test-session", "task_id": "test-task", "platform": "cli", "model": "claude-sonnet-4-6", "provider": "anthropic", "base_url": "https://api.anthropic.com", "api_mode": "anthropic_messages", "api_call_count": 1, "api_duration": 1.234, "started_at": 1756000000.0, "ended_at": 1756000001.234, "first_chunk_at": 1756000000.512, "finish_reason": "stop", "message_count": 4, "response_model": "claude-sonnet-4-6", "usage": {"input_tokens": 2048, "output_tokens": 512}, "context_length": 200000, "assistant_content_chars": 1200, "assistant_tool_call_count": 0, "moa_references": null},
 "pre_auxiliary_call": {"aux_task": "title_generation", "session_id": "test-session", "task_id": "test-task", "turn_id": "test-turn", "api_request_id": "aux-0123abcd", "platform": "cli", "model": "claude-haiku-4-5", "provider": "anthropic", "base_url": "https://api.anthropic.com", "api_mode": "anthropic_messages", "api_call_count": 1, "retry_count": 0, "streaming": false, "message_count": 2, "tool_count": 0, "approx_input_tokens": 256, "request_char_count": 1024, "max_tokens": 64},
 "post_auxiliary_call": {"aux_task": "title_generation", "session_id": "test-session", "task_id": "test-task", "turn_id": "test-turn", "api_request_id": "aux-0123abcd", "platform": "cli", "model": "claude-haiku-4-5", "provider": "anthropic", "base_url": "https://api.anthropic.com", "api_mode": "anthropic_messages", "api_call_count": 1, "retry_count": 0, "streaming": false, "api_duration": 0.42, "started_at": 1756000000.0, "ended_at": 1756000000.42, "finish_reason": "stop", "response_model": "claude-haiku-4-5", "usage": {"input_tokens": 256, "output_tokens": 12}, "assistant_content_chars": 40, "assistant_tool_call_count": 0, "error": null, "error_type": null},
 "post_curator_run": {"run_dir": "/home/user/.hermes/logs/curator/20260101-000000", "run_json_path": "/home/user/.hermes/logs/curator/20260101-000000/run.json", "report_md_path": "/home/user/.hermes/logs/curator/20260101-000000/REPORT.md", "dry_run": false},
 "subagent_stop": {"parent_session_id": "parent-sess", "child_role": null, "child_summary": "Synthetic summary for hooks test", "child_status": "completed", "tool_call_history": [{"tool_name": "write_file", "tool_input": {"argument_keys": ["content", "path"], "targets": {"path": "notes/report.txt"}}, "input_bytes": 128, "output_bytes": 32, "status": "ok"}], "duration_ms": 1234}
}"#;

fn default_payload(event: &str, fallback: Value) -> Map<String, Value> {
    let all: Value = serde_json::from_str(DEFAULT_PAYLOADS).expect("static payloads");
    all.get(event)
        .cloned()
        .unwrap_or(fallback)
        .as_object()
        .cloned()
        .unwrap_or_default()
}

fn matcher_part(m: &Option<String>) -> String {
    m.as_ref()
        .map(|m| format!(" matcher='{m}'"))
        .unwrap_or_default()
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n - 3).collect::<String>())
    }
}

fn mtime_drift(spec: &ShellHookSpec, entry: &Value) -> (Option<bool>, String, String) {
    let now = hooks::script_mtime_iso(&spec.command).unwrap_or_default();
    let at = entry["script_mtime_at_approval"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if now.is_empty() || at.is_empty() {
        return (None, at, now);
    }
    let drift = if now > at {
        Some(true)
    } else if now == at {
        Some(false)
    } else {
        None
    };
    (drift, at, now)
}

async fn run_once(
    home: &Path,
    spec: &ShellHookSpec,
    kwargs: &Map<String, Value>,
) -> (SpawnResult, Option<Value>) {
    let profile =
        hermes_gateway::status::profile_label_for_home(home).unwrap_or_else(|| "default".into());
    let cwd = std::env::current_dir()
        .unwrap_or_default()
        .display()
        .to_string();
    let stdin = hooks::serialize_payload(&spec.event, kwargs, &profile, &cwd);
    let r = hooks::spawn(spec, &stdin, home, false).await;
    let parsed = hooks::evaluate_result(spec, &r);
    (r, parsed)
}

fn print_run_result(r: &SpawnResult, parsed: &Option<Value>) {
    if let Some(e) = &r.error {
        println!("      ✗ error: {e}");
    } else if r.timed_out {
        println!("      ✗ timed out after {}s", r.elapsed_seconds);
    } else {
        println!(
            "      exit={}  elapsed={}s",
            r.returncode.map_or("None".into(), |c| c.to_string()),
            r.elapsed_seconds
        );
        for (name, text) in [("stdout", &r.stdout), ("stderr", &r.stderr)] {
            let t = text.trim();
            if !t.is_empty() {
                println!("      {name}: {}", truncate(t, 400));
            }
        }
    }
    match parsed {
        Some(p) if !p.is_null() => {
            println!(
                "      parsed (Hermes wire shape): {}",
                hermes_core::pyjson::dumps(p, hermes_core::pyjson::Style::UNICODE)
            )
        }
        _ => println!("      parsed: <none — hook contributed nothing to the dispatcher>"),
    }
}

fn list(home: &Path, cfg: &hermes_core::Config) {
    let specs = hooks::iter_configured_hooks(cfg);
    let outbound = hooks::iter_configured_targets(&cfg.tree);
    if specs.is_empty() && outbound.is_empty() {
        println!("No shell hooks or outbound webhooks configured in ~/.hermes/config.yaml.");
        println!("See `hermes-rs hooks --help` or");
        println!("    apps/docs/content/en/user-guide/features/hooks.md");
        println!("for the config schema and worked examples.");
        return;
    }
    if specs.is_empty() {
        println!("No shell hooks configured in ~/.hermes/config.yaml.");
    } else {
        let approved = hooks::allowlisted_pairs(home);
        let mut events: Vec<&str> = specs.iter().map(|s| s.event.as_str()).collect();
        events.sort_unstable();
        events.dedup();
        println!("Configured shell hooks ({} total):\n", specs.len());
        for ev in events {
            println!("  [{ev}]");
            for spec in specs.iter().filter(|s| s.event == ev) {
                let ok = approved.contains(&(spec.event.clone(), spec.command.clone()));
                let status = if ok {
                    "✓ allowed"
                } else {
                    "✗ not allowlisted"
                };
                println!(
                    "    - {}{} (timeout={}s, {status})",
                    spec.command,
                    matcher_part(&spec.matcher.matcher),
                    spec.timeout
                );
                if ok
                    && let Some(entry) =
                        hooks::allowlist_entry_for(home, &spec.event, &spec.command)
                    && let Some(at) = entry["approved_at"].as_str()
                {
                    println!("      approved_at: {at}");
                    let (drift, was, now) = mtime_drift(spec, &entry);
                    if drift == Some(true) {
                        println!(
                            "      ⚠ script modified since approval (was {was}, now {now}) — run `hermes-rs hooks doctor` to re-validate"
                        );
                    }
                }
            }
            println!();
        }
    }
    if !outbound.is_empty() {
        println!("Configured outbound webhooks ({} total):\n", outbound.len());
        for t in &outbound {
            let signed = if t.secret.is_some() {
                "signed"
            } else {
                "UNSIGNED"
            };
            println!("  - {}", t.label());
            println!("      url:     {}", t.url);
            println!(
                "      events:  {}{} (timeout={}s, {signed})",
                t.events.join(", "),
                matcher_part(&t.matcher.matcher),
                t.timeout
            );
        }
        println!();
    }
}

async fn test(
    home: &Path,
    cfg: &hermes_core::Config,
    event: &str,
    for_tool: Option<&str>,
    payload_file: Option<&str>,
) {
    if !hooks::VALID_HOOKS.contains(&event) {
        println!("Unknown event: '{event}'");
        println!("Valid events: {}", hooks::VALID_HOOKS.join(", "));
        return;
    }
    let mut payload = default_payload(event, serde_json::json!({"session_id": "test-session"}));
    if let Some(t) = for_tool {
        payload.insert("tool_name".into(), Value::String(t.into()));
    }
    if let Some(f) = payload_file {
        match std::fs::read_to_string(f)
            .map_err(|e| e.to_string())
            .and_then(|s| {
                serde_json::from_str::<Value>(s.trim_start_matches('\u{feff}'))
                    .map_err(|e| e.to_string())
            }) {
            Ok(Value::Object(m)) => payload.extend(m),
            Ok(_) => println!("Warning: {f} is not a JSON object; ignoring"),
            Err(e) => {
                println!("Error reading payload file: {e}");
                return;
            }
        }
    }
    let specs: Vec<ShellHookSpec> = hooks::iter_configured_hooks(cfg)
        .into_iter()
        .filter(|s| s.event == event)
        .filter(|s| {
            for_tool.is_none()
                || !hooks::TOOL_EVENTS.contains(&s.event.as_str())
                || s.matcher.matches_tool(for_tool)
        })
        .collect();
    if specs.is_empty() {
        println!("No shell hooks configured for event: {event}");
        if let Some(t) = for_tool {
            println!("(with matcher filter --for-tool={t})");
        }
        return;
    }
    println!("Firing {} hook(s) for event '{event}':\n", specs.len());
    for spec in &specs {
        println!("  → {}", spec.command);
        let (r, parsed) = run_once(home, spec, &payload).await;
        print_run_result(&r, &parsed);
        println!();
    }
}

async fn doctor(home: &Path, cfg: &hermes_core::Config) {
    let specs = hooks::iter_configured_hooks(cfg);
    if specs.is_empty() {
        println!("No shell hooks configured — nothing to check.");
        return;
    }
    println!("Checking {} configured shell hook(s)...\n", specs.len());
    let mut problems = 0;
    for spec in &specs {
        println!("  [{}] {}", spec.event, spec.command);
        let exec = hooks::script_is_executable(&spec.command);
        if exec {
            println!("      ✓ script exists and is executable");
        } else {
            problems += 1;
            println!(
                "      ✗ script missing or not executable (chmod +x the file, or fix the path)"
            );
        }
        let entry = hooks::allowlist_entry_for(home, &spec.event, &spec.command);
        match &entry {
            Some(e) => println!(
                "      ✓ allowlisted (approved {})",
                e["approved_at"].as_str().unwrap_or("?")
            ),
            None => {
                problems += 1;
                println!(
                    "      ✗ not allowlisted — hook will NOT fire at runtime (run with --accept-hooks once, or confirm at the TTY prompt)"
                );
            }
        }
        if let Some(e) = &entry
            && e.get("script_mtime_at_approval")
                .is_some_and(|v| !v.is_null())
        {
            let (drift, was, now) = mtime_drift(spec, e);
            if drift == Some(true) {
                problems += 1;
                println!(
                    "      ⚠ script modified since approval (was {was}, now {now}) — review changes, then `hermes-rs hooks revoke` + re-approve to refresh"
                );
            } else if drift == Some(false) {
                println!("      ✓ script unchanged since approval");
            }
        }
        if entry.is_none() {
            println!(
                "      ℹ skipped JSON smoke test — not allowlisted yet. Approve the hook first (via TTY prompt or --accept-hooks), then re-run `hermes-rs hooks doctor`."
            );
        } else if exec {
            let payload = default_payload(&spec.event, serde_json::json!({"extra": {}}));
            let (r, _) = run_once(home, spec, &payload).await;
            let rc = r.returncode.map_or("None".into(), |c| c.to_string());
            if r.timed_out {
                problems += 1;
                println!(
                    "      ✗ timed out after {}s on synthetic payload (timeout={}s)",
                    r.elapsed_seconds, spec.timeout
                );
            } else if let Some(err) = &r.error {
                problems += 1;
                println!("      ✗ execution error: {err}");
            } else {
                let out = r.stdout.trim();
                if out.is_empty() {
                    println!(
                        "      ✓ ran clean with empty stdout (exit={rc}, {}s) — hook is observer-only",
                        r.elapsed_seconds
                    );
                } else if serde_json::from_str::<Value>(out).is_ok() {
                    println!(
                        "      ✓ produced valid JSON on synthetic payload (exit={rc}, {}s)",
                        r.elapsed_seconds
                    );
                } else {
                    problems += 1;
                    println!(
                        "      ✗ stdout was not valid JSON (exit={rc}, {}s): {}",
                        r.elapsed_seconds,
                        truncate(out, 120)
                    );
                }
            }
        }
        println!();
    }
    if problems > 0 {
        println!("{problems} issue(s) found.  Fix before relying on these hooks.");
    } else {
        println!("All shell hooks look healthy.");
    }
}

/// Entry.
pub(crate) fn run(home: &Path, a: HooksArgs) -> i32 {
    let Some(cmd) = a.command else {
        println!("Usage: hermes-rs hooks {{list|test|revoke|doctor}}");
        println!("Run 'hermes-rs hooks --help' for details.");
        return 0;
    };
    let cfg = hermes_core::Config::load(home).unwrap_or_default();
    match cmd {
        HooksCmd::List => list(home, &cfg),
        HooksCmd::Test {
            event,
            for_tool,
            payload_file,
        } => crate::block_on_value(test(
            home,
            &cfg,
            &event,
            for_tool.as_deref(),
            payload_file.as_deref(),
        )),
        HooksCmd::Revoke { command } => match hooks::revoke(home, &command) {
            Ok(0) => println!("No allowlist entry found for command: {command}"),
            Ok(n) => {
                println!("Removed {n} allowlist entry/entries for: {command}");
                println!(
                    "Note: a running gateway stops running it within about 30 seconds (unless --accept-hooks / HERMES_ACCEPT_HOOKS / hooks_auto_accept approves every hook there); other running processes keep it until they restart."
                );
            }
            Err(e) => {
                eprintln!("Error: {e}");
                return 1;
            }
        },
        HooksCmd::Doctor => crate::block_on_value(doctor(home, &cfg)),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_payloads_cover_tool_events() {
        for ev in hooks::TOOL_EVENTS {
            assert_eq!(default_payload(ev, Value::Null)["tool_name"], "terminal");
        }
        assert_eq!(
            default_payload("nope", serde_json::json!({"session_id": "test-session"}))["session_id"],
            "test-session"
        );
    }
}
