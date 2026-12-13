//! `hermes-rs tools [--summary] list|enable|disable` (upstream `tools_config_mcp.py`).

use crate::cli::{ToolsArgs, ToolsCmd};
use hermes_tools::Registry;
use hermes_tools::toolsets::{self, CONFIGURABLE_TOOLSETS, PLATFORMS};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

fn enabled_for(home: &Path, config: &hermes_core::Config, platform: &str) -> BTreeSet<String> {
    toolsets::get_platform_tools(&Registry::new(), &config.tree, home, platform, false)
}

/// `_print_tools_list` (plain text).
pub(crate) fn list_text(home: &Path, config: &hermes_core::Config, platform: &str) -> String {
    let enabled = enabled_for(home, config, platform);
    let mut o = vec![format!("Built-in toolsets ({platform}):")];
    for (key, label, _) in CONFIGURABLE_TOOLSETS
        .iter()
        .filter(|(k, _, _)| toolsets::toolset_allowed_for_platform(k, platform))
    {
        let status = if enabled.contains(*key) {
            "✓ enabled"
        } else {
            "✗ disabled"
        };
        o.push(format!("  {status}  {key}  {label}"));
    }
    if let Some(servers) = config
        .get("mcp_servers")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    {
        o.push(String::new());
        o.push("MCP servers:".into());
        for (name, cfg) in servers {
            let tools = &cfg["tools"];
            let line = match (
                tools.get("include").and_then(Value::as_array),
                tools.get("exclude").and_then(Value::as_array),
            ) {
                (Some(inc), _) => {
                    let v: Vec<String> = inc.iter().map(hermes_core::pyjson::py_str).collect();
                    format!(
                        "{name}  [include only: {}]",
                        if v.is_empty() {
                            "(none)".into()
                        } else {
                            v.join(", ")
                        }
                    )
                }
                (None, Some(exc)) if !exc.is_empty() => {
                    let v: Vec<String> = exc.iter().map(hermes_core::pyjson::py_str).collect();
                    format!("{name}  [excluded: {}]", v.join(", "))
                }
                _ => format!("{name}  all tools enabled"),
            };
            o.push(format!("  {line}"));
        }
    }
    o.join("\n")
}

/// `--summary` / `/tools`: enabled toolsets per platform.
pub(crate) fn summary_text(home: &Path, only: &str) -> String {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    if !only.is_empty() {
        return list_text(home, &config, only);
    }
    let mut o = Vec::new();
    for (key, label, _) in PLATFORMS {
        let en = enabled_for(home, &config, key);
        let names: Vec<&str> = CONFIGURABLE_TOOLSETS
            .iter()
            .map(|(k, _, _)| *k)
            .filter(|k| en.contains(*k))
            .collect();
        o.push(format!(
            "{label}: {}",
            if names.is_empty() {
                "(none)".into()
            } else {
                names.join(", ")
            }
        ));
    }
    o.join("\n")
}

fn change(home: &Path, platform: &str, names: &[String], disable: bool) -> i32 {
    let config = hermes_core::Config::load(home).unwrap_or_default();
    if !PLATFORMS.iter().any(|(k, _, _)| *k == platform) {
        let mut v: Vec<&str> = PLATFORMS.iter().map(|(k, _, _)| *k).collect();
        v.sort_unstable();
        eprintln!("✗ Unknown platform '{platform}'. Valid: {}", v.join(", "));
        return 1;
    }
    let configurable: BTreeSet<&str> = CONFIGURABLE_TOOLSETS.iter().map(|(k, _, _)| *k).collect();
    let mut rejected = BTreeSet::new();
    let (mcp, sets): (Vec<&String>, Vec<&String>) = names.iter().partition(|n| n.contains(':'));
    for t in &sets {
        if !configurable.contains(t.as_str()) {
            eprintln!("✗ Unknown toolset '{t}'");
            rejected.insert(t.to_string());
        } else if !toolsets::toolset_allowed_for_platform(t, platform) {
            eprintln!("✗ Toolset '{t}' is not available on platform '{platform}'");
            rejected.insert(t.to_string());
        }
    }
    let sets: Vec<&String> = sets
        .into_iter()
        .filter(|t| !rejected.contains(t.as_str()))
        .collect();
    if !sets.is_empty() {
        let mut enabled = enabled_for(home, &config, platform);
        for t in &sets {
            if disable {
                enabled.remove(t.as_str());
            } else {
                enabled.insert(t.to_string());
            }
        }
        // Keep entries that are neither configurable nor platform defaults (MCP server names).
        let defaults: BTreeSet<&str> = PLATFORMS.iter().map(|(_, _, d)| *d).collect();
        let existing = toolsets::parse_config_string_list(
            config
                .get(&format!("platform_toolsets.{platform}"))
                .unwrap_or(&Value::Null),
        );
        let mut out: BTreeSet<String> = enabled
            .into_iter()
            .filter(|k| {
                configurable.contains(k.as_str())
                    && toolsets::toolset_allowed_for_platform(k, platform)
            })
            .collect();
        out.extend(existing.into_iter().filter(|e| {
            !configurable.contains(e.as_str()) && !defaults.contains(e.as_str()) && e != "no_mcp"
        }));
        let writes = [
            (format!("platform_toolsets.{platform}"), json!(out)),
            (
                format!("known_builtin_toolsets.{platform}"),
                json!(configurable),
            ),
        ];
        for (k, v) in writes {
            if let Err(e) = hermes_core::config::write_config_key(home, &k, Some(v)) {
                eprintln!("Error: {e}");
                return 1;
            }
        }
    }
    let servers = config
        .get("mcp_servers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut failed = BTreeSet::new();
    for t in &mcp {
        let (server, tool) = t.split_once(':').unwrap_or((t, ""));
        let Some(cfg) = servers.get(server) else {
            failed.insert(server.to_string());
            eprintln!("✗ MCP server '{server}' not found in config");
            continue;
        };
        let mut exclude: Vec<String> = cfg["tools"]["exclude"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if disable {
            if !exclude.iter().any(|e| e == tool) {
                exclude.push(tool.to_string());
            }
        } else {
            exclude.retain(|e| e != tool);
        }
        if let Err(e) = hermes_core::config::write_config_key(
            home,
            &format!("mcp_servers.{server}.tools.exclude"),
            Some(json!(exclude)),
        ) {
            eprintln!("Error: {e}");
            return 1;
        }
    }
    let ok: Vec<&str> = names
        .iter()
        .filter(|t| {
            !rejected.contains(t.as_str())
                && !t.split_once(':').is_some_and(|(s, _)| failed.contains(s))
        })
        .map(String::as_str)
        .collect();
    if !ok.is_empty() {
        println!(
            "✓ {}: {}",
            if disable { "Disabled" } else { "Enabled" },
            ok.join(", ")
        );
    }
    0
}

/// Entry.
pub(crate) fn run(home: &Path, a: ToolsArgs) -> i32 {
    match a.command {
        None => {
            println!("{}", summary_text(home, if a.summary { "" } else { "cli" }));
            0
        }
        Some(ToolsCmd::List { platform }) => {
            let config = hermes_core::Config::load(home).unwrap_or_default();
            println!("{}", list_text(home, &config, &platform));
            0
        }
        Some(ToolsCmd::Disable { names, platform }) => change(home, &platform, &names, true),
        Some(ToolsCmd::Enable { names, platform }) => change(home, &platform, &names, false),
    }
}
