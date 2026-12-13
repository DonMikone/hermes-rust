//! `hermes-rs gateway …` (upstream `hermes_cli/subcommands/gateway.py`, `gateway_runtime*.py`).
//! `run` wires the owner runtime, the messaging adapters and the API server.

use crate::cli::{GatewayArgs, GatewayCmd};
use hermes_gateway::runner::{self, OwnerService, RunOptions};
use hermes_gateway::service::{self, InstallOptions, ServiceCtx};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The API server as an owner service (started after election, aborted on drain).
fn api_service(home: &Path, config: &hermes_core::Config) -> OwnerService {
    let cfg = hermes_api::ApiServerConfig::from_config(home, config);
    Box::new(move |rt: &hermes_gateway::runtime::OwnerRuntime| {
        let authority = rt.authority.clone();
        tokio::spawn(async move {
            if let Err(e) = hermes_api::serve_api(authority, cfg).await {
                tracing::error!("[api_server] {e}");
            }
        })
    })
}

/// `gateway run`.
pub(crate) fn run_foreground(
    home: &Path,
    verbose: u8,
    quiet: bool,
    replace: bool,
    idle_exit: bool,
    sessions_only: bool,
) -> i32 {
    if let Err(code) = crate::python_owner_guard(home) {
        return code;
    }
    let config = match hermes_core::Config::load(home) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {e}");
            return service::GATEWAY_FATAL_CONFIG_EXIT_CODE;
        }
    };
    crate::text::init(home, &config);
    let level = match (quiet, verbose) {
        (true, _) => None,
        (_, 0) => None,
        (_, 1) => Some("INFO".to_string()),
        _ => Some("DEBUG".to_string()),
    };
    let opts = hermes_core::logging::Options {
        level: level.clone(),
        verbose: level.is_some(),
        redact: crate::log_redactor(&config),
        ..Default::default()
    };
    let _ = hermes_core::logging::init(home, &config, hermes_core::logging::Mode::Gateway, &opts);
    let bridges = hermes_platforms::yaml_bridges();
    let gw = hermes_gateway::GatewayConfig::load(home, &config, &bridges);
    let api_enabled = !sessions_only && gw.platforms.get("api_server").is_some_and(|p| p.enabled);
    let mut services: Vec<OwnerService> = Vec::new();
    if api_enabled {
        services.push(api_service(home, &config));
    }
    let home = home.to_path_buf();
    crate::block_on(async move {
        let adapters = if sessions_only {
            Vec::new()
        } else {
            hermes_platforms::build_adapters(&home, &gw)
        };
        if !quiet && !idle_exit {
            let names: Vec<&str> = adapters.iter().map(|a| a.name()).collect();
            eprintln!(
                "hermes-rs gateway: serving {} ({})",
                home.display(),
                if names.is_empty() {
                    "no messaging platforms".to_string()
                } else {
                    names.join(", ")
                }
            );
        }
        let opts = RunOptions {
            home: home.clone(),
            config: Arc::new(config),
            gateway: gw,
            factory: hermes_gateway::agent_bridge::factory(),
            replace,
            idle_exit,
            sessions_only,
            services,
        };
        match runner::run_gateway(opts, adapters, runner::wait_for_signal()).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("{e}");
                match e {
                    hermes_gateway::runtime::StartError::Exit(x) => x.code,
                    _ => 1,
                }
            }
        }
    })
}

/// `/platforms` and `status`: connected platforms from `gateway_state.json`.
pub(crate) fn platforms_text(home: &Path) -> String {
    let Some(st) = hermes_gateway::status::read_runtime_status(home) else {
        return "Gateway is not running.".into();
    };
    let state = st
        .get("gateway_state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let mut out = vec![format!("Gateway: {state}")];
    if let Some(p) = st.get("platforms").and_then(Value::as_object) {
        for (name, v) in p {
            let s = v.get("state").and_then(Value::as_str).unwrap_or("unknown");
            let err = v.get("error_message").and_then(Value::as_str).unwrap_or("");
            out.push(format!(
                "  {name:<10} {s}{}",
                if err.is_empty() {
                    String::new()
                } else {
                    format!(" — {err}")
                }
            ));
        }
    }
    out.join("\n")
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string(v).unwrap_or_default());
}

/// Entry.
pub(crate) fn run(home: &Path, a: GatewayArgs) -> i32 {
    if a.accept_hooks {
        // SAFETY: single-threaded before the runtime starts.
        unsafe { std::env::set_var("HERMES_ACCEPT_HOOKS", "1") };
    }
    let cmd = a.command.unwrap_or(GatewayCmd::Status {
        deep: false,
        full: false,
        system: false,
    });
    let ctx = || ServiceCtx::detect(home);
    let res = |r: Result<(), String>| match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    };
    match cmd {
        GatewayCmd::Run {
            verbose,
            quiet,
            replace,
            accept_hooks,
            idle_exit,
            sessions_only,
            ..
        } => {
            if accept_hooks {
                // SAFETY: single-threaded before the runtime starts.
                unsafe { std::env::set_var("HERMES_ACCEPT_HOOKS", "1") };
            }
            run_foreground(home, verbose, quiet, replace, idle_exit, sessions_only)
        }
        GatewayCmd::Ensure { timeout, .. } => {
            if let Err(code) = crate::python_owner_guard(home) {
                return code;
            }
            let (v, code) = crate::block_on_value(service::ensure(
                home,
                Duration::from_secs_f64(timeout.max(0.0)),
            ));
            print_json(&v);
            code
        }
        GatewayCmd::Attach {
            start,
            recover,
            timeout,
            ..
        } => {
            if let Err(code) = crate::python_owner_guard(home) {
                return code;
            }
            let (v, code) = crate::block_on_value(service::attach(
                home,
                start,
                recover,
                Duration::from_secs_f64(timeout.max(0.0)),
            ));
            print_json(&v);
            code
        }
        GatewayCmd::ServiceStatus { .. } => {
            print_json(&service::service_status(&ctx()));
            0
        }
        GatewayCmd::Start { system, all, .. } | GatewayCmd::Restart { system, all, .. } => {
            if let Err(code) = crate::python_owner_guard(home) {
                return code;
            }
            let restart = matches!(cmd, GatewayCmd::Restart { .. });
            let c = ctx();
            crate::block_on(async move {
                if all {
                    for h in service::all_profile_homes(&c.default_root) {
                        service::stop_pid(&h).await;
                    }
                }
                res(if restart {
                    service::restart(&c, system).await
                } else {
                    service::start(&c, system).await
                })
            })
        }
        GatewayCmd::Stop { system, all, .. } => {
            let c = ctx();
            crate::block_on(async move { res(service::stop(&c, system, all).await) })
        }
        GatewayCmd::Status { system, .. } => {
            println!("{}", service::status_text(&ctx(), system));
            0
        }
        GatewayCmd::Install {
            force,
            system,
            run_as_user,
            start_now,
            no_start_now,
            start_on_login,
            no_start_on_login,
            if_missing,
            decline,
            ..
        } => {
            if decline {
                // `record_service_choice("decline")`.
                if let Err(e) = hermes_core::config::write_config_key(
                    home,
                    "gateway.service_install_choice",
                    Some(serde_json::json!("decline")),
                ) {
                    eprintln!("Error: {e}");
                    return 1;
                }
                println!(
                    "✓ Gateway service declined. Install it any time: hermes-rs gateway install"
                );
                return 0;
            }
            let config = hermes_core::Config::load(home).unwrap_or_default();
            let tri = |on: bool, off: bool| on.then_some(true).or(off.then_some(false));
            let o = InstallOptions {
                force,
                system,
                run_as_user,
                start_now: tri(start_now, no_start_now),
                start_on_login: tri(start_on_login, no_start_on_login),
                if_missing,
            };
            res(service::install(&ctx(), &config, &o))
        }
        GatewayCmd::Uninstall {
            system,
            keep_running,
            ..
        } => res(service::uninstall(&ctx(), system, keep_running)),
        GatewayCmd::List => {
            println!("{}", service::list_text(&ctx().default_root));
            0
        }
        GatewayCmd::Setup => crate::setup::run_section(home, "gateway"),
    }
}
