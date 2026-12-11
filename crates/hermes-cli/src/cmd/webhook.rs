//! `hermes-rs webhook …` (upstream `hermes_cli/webhook.py`): dynamic routes in
//! `<home>/webhook_subscriptions.json` (mode 0600, flock `.webhook_subscriptions.lock`).

use crate::cli::{WebhookArgs, WebhookCmd, WebhookSubscribe};
use base64::Engine;
use hermes_core::fsutil;
use hermes_platforms::util::{hex, hmac_sha256};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

const FILE: &str = "webhook_subscriptions.json";

fn subs_path(home: &Path) -> PathBuf {
    home.join(FILE)
}

fn load(home: &Path) -> Map<String, Value> {
    std::fs::read(subs_path(home))
        .ok()
        .and_then(|b| {
            serde_json::from_str::<Value>(
                String::from_utf8_lossy(&b).trim_start_matches('\u{feff}'),
            )
            .ok()
        })
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Load → mutate → atomic save under the subscriptions flock.
fn mutate<T>(
    home: &Path,
    f: impl FnOnce(&mut Map<String, Value>) -> Result<T, String>,
) -> Result<T, String> {
    let lock = home.join(".webhook_subscriptions.lock");
    let _g = fsutil::lock_exclusive(
        &lock,
        std::time::Duration::from_secs(10),
        "Timed out waiting for the webhook subscriptions lock",
    )
    .map_err(|e| e.to_string())?;
    let mut subs = load(home);
    let out = f(&mut subs)?;
    let body = serde_json::to_string_pretty(&Value::Object(subs)).map_err(|e| e.to_string())?;
    fsutil::atomic_write(
        &subs_path(home),
        body.as_bytes(),
        fsutil::Mode::Force(0o600),
    )
    .map_err(|e| e.to_string())?;
    Ok(out)
}

fn enabled(home: &Path, config: &hermes_core::Config) -> bool {
    let gw = hermes_gateway::GatewayConfig::load(home, config, &hermes_platforms::yaml_bridges());
    gw.platforms.get("webhook").is_some_and(|p| p.enabled)
}

fn base_url(config: &hermes_core::Config) -> String {
    let extra = config
        .get("platforms.webhook.extra")
        .unwrap_or(&Value::Null);
    let host = extra["host"].as_str().unwrap_or("");
    let mut display = if host.is_empty() || host == "0.0.0.0" || host == "::" {
        "localhost".to_string()
    } else {
        host.to_string()
    };
    if display.contains(':') && !display.starts_with('[') {
        display = format!("[{display}]");
    }
    let port = extra
        .get("port")
        .map(hermes_core::config::py_display)
        .unwrap_or_else(|| "8644".into());
    format!("http://{display}:{port}")
}

fn route_url(config: &hermes_core::Config, name: &str, route: &Value) -> String {
    let profile = route["profile"].as_str().unwrap_or("default");
    let prefix = if profile != "default" {
        format!("/p/{profile}")
    } else {
        String::new()
    };
    format!("{}{prefix}/webhooks/{name}", base_url(config))
}

fn setup_hint(home: &Path) -> String {
    let dhh = crate::dhh(home);
    format!(
        "\n  Webhook platform is not enabled. To set it up:\n\n  1. Run the gateway setup wizard:\n     hermes-rs gateway setup\n\n  2. Or manually add to {dhh}/config.yaml:\n     platforms:\n       webhook:\n         enabled: true\n         extra:\n           port: 8644\n           secret: \"your-global-hmac-secret\"\n\n  3. Or set environment variables in {dhh}/.env:\n     WEBHOOK_ENABLED=true\n     WEBHOOK_PORT=8644\n     WEBHOOK_SECRET=your-global-secret\n\n  Then start the gateway: hermes-rs gateway run\n"
    )
}

/// `secrets.token_urlsafe(32)`.
fn token_urlsafe() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("os rng");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn split_csv(s: &str) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    s.split(',').map(|x| x.trim().to_string()).collect()
}

fn subscribe(home: &Path, config: &hermes_core::Config, a: WebhookSubscribe) -> i32 {
    let name = a.name.trim().to_lowercase().replace(' ', "-");
    let deliver = if a.deliver.is_empty() {
        "log".to_string()
    } else {
        a.deliver.clone()
    };
    if !valid_name(&name) {
        println!(
            "Error: Invalid name '{name}'. Use lowercase alphanumeric with hyphens/underscores."
        );
        return 1;
    }
    if !hermes_platforms::webhook::is_dispatchable_target(&deliver) {
        println!(
            "Error: Unknown delivery target '{deliver}'. Use a platform name such as 'telegram'; pass its chat ID separately with --deliver-chat-id."
        );
        return 1;
    }
    if a.deliver_only && !a.cron_job.is_empty() {
        println!(
            "Error: --deliver-only and --cron-job are mutually exclusive. --deliver-only pushes the rendered template as a message; --cron-job fires an existing cron job (which handles its own delivery)."
        );
        return 1;
    }
    if a.deliver_only && deliver == "log" {
        println!(
            "Error: --deliver-only requires --deliver to be a real target (telegram, discord, slack, github_comment, etc.) — not 'log'."
        );
        return 1;
    }
    let existing = load(home).get(&name).cloned();
    let is_update = existing.is_some();
    let existing = existing.unwrap_or_else(|| json!({}));
    let profile = match &a.route_profile {
        None => existing["profile"]
            .as_str()
            .unwrap_or("default")
            .to_string(),
        Some(p) => {
            let p = match hermes_core::home::normalize_profile_name(p) {
                Ok(p) => p,
                Err(e) => {
                    println!("Error: {e}");
                    return 1;
                }
            };
            if !hermes_core::home::Resolver::process().profile_exists(&p) {
                println!("Error: Profile '{p}' does not exist.");
                return 1;
            }
            p
        }
    };
    let changed = is_update && existing["profile"].as_str().unwrap_or("default") != profile;
    if changed && !a.secret.is_empty() && existing["secret"].as_str() == Some(a.secret.as_str()) {
        println!(
            "Error: Rebinding a webhook route requires a new HMAC secret. Omit --secret to generate one automatically, or provide a different secret."
        );
        return 1;
    }
    let secret = if !a.secret.is_empty() {
        a.secret.clone()
    } else if !changed && let Some(s) = existing["secret"].as_str().filter(|s| !s.is_empty()) {
        s.to_string()
    } else {
        token_urlsafe()
    };
    let events = split_csv(&a.events);
    let mut route = json!({
        "description": if a.description.is_empty() { format!("Agent-created subscription: {name}") } else { a.description.clone() },
        "events": events, "secret": secret, "prompt": a.prompt, "skills": split_csv(&a.skills),
        "deliver": deliver, "profile": profile,
    });
    match (&a.signature, is_update) {
        (Some(s), _) => route["signature"] = json!(s),
        (None, false) => route["signature"] = json!("generic"),
        (None, true) => {
            if let Some(s) = existing.get("signature") {
                route["signature"] = s.clone();
            }
        }
    }
    route["created_at"] = json!(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string());
    if a.deliver_only {
        route["deliver_only"] = json!(true);
    }
    if a.mirror_to_session {
        route["mirror_to_session"] = json!(true);
    }
    let cron_job = a.cron_job.trim();
    if !cron_job.is_empty() {
        let cron_home = if profile == "default" {
            home.to_path_buf()
        } else {
            hermes_core::home::Resolver::process()
                .profile_dir(&profile)
                .unwrap_or_else(|_| home.to_path_buf())
        };
        match hermes_cron::CronStore::open(&cron_home).resolve_job_ref(cron_job) {
            Ok(Some(j)) => route["cron_job"] = j.get("id").cloned().unwrap_or(Value::Null),
            Ok(None) => {
                println!(
                    "Error: no cron job matches '{cron_job}'. List jobs with: hermes-rs cron list"
                );
                return 1;
            }
            Err(e) => {
                println!("Error: {e}");
                return 1;
            }
        }
    }
    if !a.script.trim().is_empty() {
        route["script"] = json!(a.script.trim());
    }
    if !a.deliver_chat_id.is_empty() {
        route["deliver_extra"] = json!({"chat_id": a.deliver_chat_id});
    }
    let saved = route.clone();
    if let Err(e) = mutate(home, |subs| {
        subs.insert(name.clone(), saved);
        Ok(())
    }) {
        println!("Error: {e}");
        return 1;
    }
    let dhh = crate::dhh(home);
    println!(
        "\n  {} webhook subscription: {name}",
        if is_update { "Updated" } else { "Created" }
    );
    println!("  URL:    {}", route_url(config, &name, &route));
    println!(
        "  Profile: {}",
        route["profile"].as_str().unwrap_or("default")
    );
    println!(
        "  Secret: {} (full value in {dhh}/{FILE})",
        hermes_core::config::mask_secret(&secret)
    );
    println!(
        "  Events: {}",
        if events.is_empty() {
            "(all)".to_string()
        } else {
            events.join(", ")
        }
    );
    println!(
        "  Signature: {}",
        route["signature"]
            .as_str()
            .unwrap_or("any supported scheme (unpinned)")
    );
    println!("  Deliver: {}", route["deliver"].as_str().unwrap_or("log"));
    if a.deliver_only {
        println!("  Mode: direct delivery (no agent, zero LLM cost)");
    }
    if a.mirror_to_session {
        println!("  Replies: each delivery is mirrored into the target chat's session");
    }
    if let Some(j) = route["cron_job"].as_str() {
        println!("  Mode: cron-job trigger — fires job '{j}' on each event");
    }
    if !a.prompt.is_empty() {
        let preview: String = a.prompt.chars().take(80).collect();
        let more = if a.prompt.chars().count() > 80 {
            "..."
        } else {
            ""
        };
        println!(
            "  {}: {preview}{more}",
            if a.deliver_only { "Message" } else { "Prompt" }
        );
    }
    if let Some(s) = route["script"].as_str() {
        println!("  Script: {s}");
    }
    println!("\n  Configure your service to POST to the URL above.");
    println!("  Use the route's stored secret for HMAC-SHA256 signature validation.");
    println!("  The gateway must be running to receive events (hermes-rs gateway run).\n");
    0
}

fn list(config: &hermes_core::Config, home: &Path) -> i32 {
    let subs = load(home);
    if subs.is_empty() {
        println!("  No dynamic webhook subscriptions.");
        println!("  Create one with: hermes-rs webhook subscribe <name>");
        return 0;
    }
    println!("\n  {} webhook subscription(s):\n", subs.len());
    for (name, route) in &subs {
        let events: Vec<String> = route["events"]
            .as_array()
            .map(|a| a.iter().map(hermes_core::config::py_display).collect())
            .unwrap_or_default();
        let mut deliver = route["deliver"].as_str().unwrap_or("log").to_string();
        if !hermes_platforms::webhook::is_dispatchable_target(&deliver) {
            deliver = format!("{deliver} (INVALID)");
        }
        if route["deliver_only"] == true {
            deliver = format!("{deliver} (direct — no agent)");
        }
        if let Some(j) = route["cron_job"].as_str() {
            deliver = format!("cron job '{j}'");
        }
        println!("  ◆ {name}");
        if let Some(d) = route["description"].as_str().filter(|d| !d.is_empty()) {
            println!("    {d}");
        }
        println!("    URL:     {}", route_url(config, name, route));
        println!(
            "    Profile: {}",
            route["profile"].as_str().unwrap_or("default")
        );
        println!(
            "    Events:  {}",
            if events.is_empty() {
                "(all)".into()
            } else {
                events.join(", ")
            }
        );
        println!("    Deliver: {deliver}");
        if let Some(s) = route["script"].as_str() {
            println!("    Script:  {s}");
        }
        println!();
    }
    0
}

/// Signature headers like the route's pinned provider (`_test_signature_headers`).
pub fn test_headers(
    scheme: Option<&str>,
    secret: &str,
    body: &[u8],
    now: i64,
) -> Vec<(String, String)> {
    let body_mac = hex(&hmac_sha256(secret.as_bytes(), body));
    match scheme {
        Some("github") => vec![
            ("X-Hub-Signature-256".into(), format!("sha256={body_mac}")),
            ("X-GitHub-Event".into(), "test".into()),
        ],
        Some("linear") => vec![("Linear-Signature".into(), body_mac)],
        Some("gitlab") => vec![
            ("X-Gitlab-Token".into(), secret.into()),
            ("X-Gitlab-Event".into(), "test".into()),
        ],
        _ => {
            let ts = now.to_string();
            let mut data = ts.clone().into_bytes();
            data.push(b'.');
            data.extend_from_slice(body);
            vec![
                (
                    "X-Webhook-Signature-V2".into(),
                    hex(&hmac_sha256(secret.as_bytes(), &data)),
                ),
                ("X-Webhook-Timestamp".into(), ts),
            ]
        }
    }
}

fn test(config: &hermes_core::Config, home: &Path, name: &str, payload: &str) -> i32 {
    let name = name.trim().to_lowercase();
    let subs = load(home);
    let Some(route) = subs.get(&name) else {
        println!("  No subscription named '{name}'.");
        return 0;
    };
    let secret = route["secret"].as_str().unwrap_or("");
    let url = route_url(config, &name, route);
    let payload = if payload.is_empty() {
        r#"{"test": true, "event_type": "test", "message": "Hello from hermes webhook test"}"#
    } else {
        payload
    };
    let headers = test_headers(
        route["signature"].as_str(),
        secret,
        payload.as_bytes(),
        chrono::Utc::now().timestamp(),
    );
    println!("  Sending test POST to {url}");
    let payload = payload.to_string();
    crate::block_on(async move {
        let client = reqwest::Client::new();
        let mut req = client
            .post(&url)
            .header("Content-Type", "application/json")
            .timeout(std::time::Duration::from_secs(10))
            .body(payload);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        match req.send().await {
            Ok(r) => {
                let st = r.status().as_u16();
                println!("  Response ({st}): {}", r.text().await.unwrap_or_default());
            }
            Err(e) => {
                println!("  Error: {e}");
                println!("  Is the gateway running? (hermes-rs gateway run)");
            }
        }
        0
    })
}

/// Entry.
pub fn run(home: &Path, a: WebhookArgs) -> i32 {
    let Some(cmd) = a.command else {
        println!("Usage: hermes-rs webhook {{subscribe|list|remove|test}}");
        println!("Run 'hermes-rs webhook --help' for details.");
        return 0;
    };
    let config = hermes_core::Config::load(home).unwrap_or_default();
    if !enabled(home, &config) {
        println!("{}", setup_hint(home));
        return 1;
    }
    match cmd {
        WebhookCmd::Subscribe(s) => subscribe(home, &config, s),
        WebhookCmd::List => list(&config, home),
        WebhookCmd::Remove { name } => {
            let name = name.trim().to_lowercase();
            match mutate(home, |subs| Ok(subs.remove(&name).is_some())) {
                Ok(true) => println!("  Removed webhook subscription: {name}"),
                Ok(false) => {
                    println!("  No subscription named '{name}'.");
                    println!("  Note: Static routes from config.yaml cannot be removed here.");
                }
                Err(e) => println!("Error: {e}"),
            }
            0
        }
        WebhookCmd::Test { name, payload } => test(&config, home, &name, &payload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_names_follow_upstream_regex() {
        assert!(valid_name("gh-push_1"));
        assert!(!valid_name("-x"));
        assert!(!valid_name("Bad"));
        assert!(!valid_name(""));
    }

    #[test]
    fn generic_signature_is_timestamp_bound() {
        let h = test_headers(None, "s", b"{}", 1700000000);
        assert_eq!(
            h[1],
            ("X-Webhook-Timestamp".to_string(), "1700000000".to_string())
        );
        assert_eq!(h[0].1, hex(&hmac_sha256(b"s", b"1700000000.{}")));
        let gh = test_headers(Some("github"), "s", b"{}", 0);
        assert_eq!(
            gh[0].1,
            format!("sha256={}", hex(&hmac_sha256(b"s", b"{}")))
        );
    }
}
