//! `hermes-rs mcp …` (upstream `hermes_cli/mcp_config.py`): `mcp_servers` config edits plus live
//! probes through hermes-mcp.

use crate::cli::{McpArgs, McpCmd};
use crate::redact_force as redact;
use hermes_mcp::{McpManager, McpOptions};
use serde_json::{Map, Value, json};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

fn servers(config: &hermes_core::Config) -> Map<String, Value> {
    config
        .get("mcp_servers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn transport(cfg: &Value) -> String {
    if let Some(u) = cfg.get("url") {
        redact(&hermes_core::config::py_display(u))
    } else if let Some(c) = cfg.get("command") {
        let mut t = redact(&hermes_core::config::py_display(c));
        if let Some(args) = cfg
            .get("args")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            let a: Vec<String> = args
                .iter()
                .take(2)
                .map(|a| redact(&hermes_core::config::py_display(a)))
                .collect();
            t = format!("{t} {}", a.join(" "));
        }
        t
    } else {
        "?".into()
    }
}

/// `cmd_mcp_list` table (plain text; also `/mcp`).
pub fn list_text(config: &hermes_core::Config) -> String {
    let servers = servers(config);
    if servers.is_empty() {
        return "\n  No MCP servers configured.\n\n  Add one with:\n    hermes-rs mcp add <name> --url <endpoint>\n    hermes-rs mcp add <name> --command <cmd> --args <args...>\n".into();
    }
    let mut o = vec![String::new(), "  MCP Servers:".into(), String::new()];
    o.push(format!(
        "  {:<16} {:<30} {:<12} {:<10}",
        "Name", "Transport", "Tools", "Status"
    ));
    o.push(format!(
        "  {} {} {} {}",
        "─".repeat(16),
        "─".repeat(30),
        "─".repeat(12),
        "─".repeat(10)
    ));
    for (name, cfg) in &servers {
        let mut t = transport(cfg);
        if t.chars().count() > 28 {
            t = format!("{}...", t.chars().take(25).collect::<String>());
        }
        let tools = &cfg["tools"];
        let tools_str = match (
            tools.get("include").and_then(Value::as_array),
            tools.get("exclude").and_then(Value::as_array),
        ) {
            (Some(i), _) => format!("{} selected", i.len()),
            (None, Some(e)) if !e.is_empty() => format!("-{} excluded", e.len()),
            _ => "all".into(),
        };
        let enabled = cfg
            .as_object()
            .is_some_and(hermes_mcp::config::server_enabled);
        let status = if enabled {
            "✓ enabled"
        } else {
            "✗ disabled"
        };
        o.push(format!("  {name:<16} {t:<30} {tools_str:<12} {status}"));
    }
    o.push(String::new());
    o.join("\n")
}

fn confirm(q: &str, default: bool) -> bool {
    if !std::io::stdin().is_terminal() {
        return default;
    }
    print!("  {q} [{}] ", if default { "Y/n" } else { "y/N" });
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().lock().read_line(&mut s);
    match s.trim().to_lowercase().as_str() {
        "" => default,
        "y" | "yes" => true,
        _ => false,
    }
}

fn save(home: &Path, name: &str, cfg: Value) -> bool {
    match hermes_core::config::write_config_key(home, &format!("mcp_servers.{name}"), Some(cfg)) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("  ✗ {e}");
            false
        }
    }
}

/// Connect `name` alone and list its tools.
async fn probe(home: &Path, name: &str, cfg: &Value) -> Result<Vec<Value>, String> {
    let mut entry = cfg.clone();
    entry["enabled"] = json!(true);
    let tree = json!({"mcp_servers": {name: entry}});
    let mgr = McpManager::new(McpOptions::new(home));
    let _ = mgr.discover(&tree).await;
    let out = mgr.live_server_tools(name).ok_or_else(|| {
        let tail = hermes_mcp::tail_server_stderr(home, name);
        format!(
            "could not connect{}",
            if tail.is_empty() {
                String::new()
            } else {
                format!(": {tail}")
            }
        )
    });
    mgr.shutdown(None).await;
    out
}

fn add(home: &Path, a: McpCmd) -> i32 {
    let McpCmd::Add {
        name,
        target,
        url,
        command,
        args,
        auth,
        preset,
        env,
    } = a
    else {
        unreachable!()
    };
    if preset.is_some() {
        eprintln!(
            "  ✗ MCP presets are not available in hermes-rs (preset catalog is out of scope); use --url or --command."
        );
        return 1;
    }
    let (mut url, mut command, mut cmd_args) = (url, command, args);
    if url.is_none() && command.is_none() && !target.is_empty() {
        if target[0].starts_with("http://") || target[0].starts_with("https://") {
            url = Some(target[0].clone());
        } else {
            command = Some(target[0].clone());
            cmd_args = target[1..].to_vec();
        }
    }
    if url.is_some() && !env.is_empty() {
        eprintln!("  ✗ --env is only supported for stdio MCP servers (--command or stdio presets)");
        return 1;
    }
    let mut cfg = Map::new();
    match (&url, &command) {
        (Some(u), _) => {
            cfg.insert("url".into(), json!(u));
            if let Some(a) = &auth {
                cfg.insert("auth".into(), json!(a));
            }
        }
        (None, Some(c)) => {
            cfg.insert("command".into(), json!(c));
            if !cmd_args.is_empty() {
                cfg.insert("args".into(), json!(cmd_args));
            }
            if !env.is_empty() {
                let mut m = Map::new();
                for kv in &env {
                    match kv.split_once('=') {
                        Some((k, v)) => {
                            m.insert(k.to_string(), json!(v));
                        }
                        None => {
                            eprintln!("  ✗ Invalid --env entry '{kv}' (expected KEY=VALUE)");
                            return 1;
                        }
                    }
                }
                cfg.insert("env".into(), Value::Object(m));
            }
        }
        (None, None) => {
            eprintln!("  ✗ Must specify --url <endpoint>, --command <cmd>, or --preset <name>");
            println!("  Examples:");
            println!("    hermes-rs mcp add ink --url \"https://mcp.ml.ink/mcp\"");
            println!(
                "    hermes-rs mcp add github --command npx --args @modelcontextprotocol/server-github"
            );
            return 1;
        }
    }
    let config = hermes_core::Config::load(home).unwrap_or_default();
    if servers(&config).contains_key(&name)
        && !confirm(
            &format!("Server '{name}' already exists. Overwrite?"),
            false,
        )
    {
        println!("  Cancelled.");
        return 0;
    }
    let problems = hermes_mcp::validate_mcp_server_entry(&name, &cfg);
    if !problems.is_empty() {
        for p in problems {
            eprintln!("  ✗ {p}");
        }
        return 1;
    }
    println!("\n  Connecting to '{name}'...");
    let cfg_v = Value::Object(cfg);
    match crate::block_on_value(probe(home, &name, &cfg_v)) {
        Err(e) => {
            eprintln!("  ✗ Failed to connect: {e}");
            println!(
                "  Check the server is running and the URL/command in its config, then run: hermes-rs mcp test {name}"
            );
            if confirm("Save config anyway (you can test later)?", false) {
                let mut c = cfg_v;
                c["enabled"] = json!(false);
                if save(home, &name, c) {
                    println!("  ✓ Saved '{name}' to config (disabled)");
                    println!("  Fix the issue, then: hermes-rs mcp test {name}");
                }
            }
            1
        }
        Ok(tools) => {
            let mut c = cfg_v;
            c["enabled"] = json!(true);
            if tools.is_empty() {
                println!("  ⚠ Server connected but reported no tools.");
                if !confirm("Save config anyway?", true) {
                    return 0;
                }
            }
            // ponytail: every discovered tool is enabled; narrow later with `hermes-rs tools disable server:tool`.
            if save(home, &name, c) {
                println!(
                    "\n  ✓ Saved '{name}' to config.yaml ({}/{} tools enabled)",
                    tools.len(),
                    tools.len()
                );
                println!("  Open sessions reconcile MCP server changes automatically.");
            }
            0
        }
    }
}

/// Entry.
pub fn run(home: &Path, a: McpArgs) -> i32 {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    let all = servers(&config);
    let missing = |name: &str| {
        eprintln!("  ✗ Server '{name}' not found in config.");
        3
    };
    match a.command.unwrap_or(McpCmd::List { json: false }) {
        cmd @ McpCmd::Add { .. } => add(home, cmd),
        McpCmd::Remove { name } => {
            if !all.contains_key(&name) {
                return missing(&name);
            }
            if !confirm(&format!("Remove server '{name}'?"), true) {
                println!("  Cancelled.");
                return 0;
            }
            if let Err(e) =
                hermes_core::config::write_config_key(home, &format!("mcp_servers.{name}"), None)
            {
                eprintln!("  ✗ {e}");
                return 1;
            }
            println!("  ✓ Removed '{name}' from config");
            hermes_mcp::remove_oauth_tokens(home, &name);
            0
        }
        McpCmd::List { json } => {
            if json {
                let rows: Vec<Value> = all
                    .iter()
                    .map(|(n, c)| {
                        json!({"name": n, "transport": if c.get("url").is_some() { "http" } else { "stdio" },
                            "target": redact(&hermes_core::config::py_display(c.get("url").or(c.get("command")).unwrap_or(&json!("")))),
                            "enabled": c.as_object().is_some_and(hermes_mcp::config::server_enabled)})
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rows).unwrap_or_default()
                );
            } else {
                println!("{}", list_text(&config));
            }
            0
        }
        McpCmd::Get {
            name,
            json,
            probe: live,
        } => {
            let Some(cfg) = all.get(&name) else {
                return missing(&name);
            };
            let masked = hermes_mcp::mask_secret_fields(cfg);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&masked).unwrap_or_default()
                );
            } else {
                println!("  {name}");
                println!("    Transport: {}", transport(cfg));
                println!(
                    "    Enabled:   {}",
                    cfg.as_object()
                        .is_some_and(hermes_mcp::config::server_enabled)
                );
            }
            if live {
                return test(home, &name, cfg);
            }
            0
        }
        McpCmd::Test { name } => match all.get(&name) {
            Some(cfg) => test(home, &name, cfg),
            None => missing(&name),
        },
        McpCmd::Login {
            name, all: every, ..
        } => {
            let names: Vec<String> = if every {
                all.iter()
                    .filter(|(_, c)| c["auth"] == "oauth")
                    .map(|(n, _)| n.clone())
                    .collect()
            } else {
                name.into_iter().collect()
            };
            if names.is_empty() {
                eprintln!("  ✗ Name a server, or pass --all.");
                return 2;
            }
            let mut code = 0;
            for n in names {
                let Some(cfg) = all.get(&n) else {
                    code = missing(&n);
                    continue;
                };
                hermes_mcp::remove_oauth_tokens(home, &n);
                println!("  Authenticating '{n}'...");
                code = code.max(test(home, &n, cfg));
            }
            code
        }
        McpCmd::Logout { name, all: every } => {
            let names: Vec<String> = if every {
                all.keys().cloned().collect()
            } else {
                name.into_iter().collect()
            };
            for n in &names {
                hermes_mcp::remove_oauth_tokens(home, n);
                println!("  ✓ Cleared stored tokens for '{n}'");
            }
            0
        }
        McpCmd::Enable { name } | McpCmd::Disable { name } if !all.contains_key(&name) => {
            missing(&name)
        }
        McpCmd::Enable { name } => toggle(home, &name, true),
        McpCmd::Disable { name } => toggle(home, &name, false),
    }
}

fn toggle(home: &Path, name: &str, on: bool) -> i32 {
    match hermes_core::config::write_config_key(
        home,
        &format!("mcp_servers.{name}.enabled"),
        Some(json!(on)),
    ) {
        Ok(()) => {
            println!("  ✓ {} '{name}'", if on { "Enabled" } else { "Disabled" });
            0
        }
        Err(e) => {
            eprintln!("  ✗ {e}");
            1
        }
    }
}

fn test(home: &Path, name: &str, cfg: &Value) -> i32 {
    println!("  Testing '{name}'...");
    match crate::block_on_value(probe(home, name, cfg)) {
        Ok(tools) => {
            println!("  ✓ Connected — {} tool(s):", tools.len());
            for t in tools {
                let n = t["name"].as_str().unwrap_or("?");
                let d = t["description"]
                    .as_str()
                    .unwrap_or("")
                    .lines()
                    .next()
                    .unwrap_or("");
                println!("    • {n}  {d}");
            }
            0
        }
        Err(e) => {
            eprintln!("  ✗ Connection failed: {e}");
            1
        }
    }
}
