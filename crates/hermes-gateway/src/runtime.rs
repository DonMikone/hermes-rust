//! The owner process's session runtime bootstrap (upstream `gateway/run_bootstrap.py`,
//! `run_runtime_listener.py`): win the profile, open `state.db` as the single writer, start the
//! session authority, the loopback `/api/ws` listener and the control socket, and keep
//! `gateway_state.json` fresh.

use crate::agent::AgentFactory;
use crate::authority::{Authority, AuthorityOptions, CAPABILITIES};
use crate::control::{ControlServer, ControlState, VerbHandler};
use crate::owner::{Election, ExitError, OwnerGuard, elect_owner};
use crate::status::{self, RuntimeStatus};
use crate::tickets::TicketStore;
use crate::ws::RuntimeState;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How the owner starts.
pub struct OwnerOptions {
    pub home: PathBuf,
    pub config: Arc<hermes_core::Config>,
    pub factory: AgentFactory,
    /// Extra control verbs (cron `run-now`, …).
    pub verbs: HashMap<String, VerbHandler>,
}

/// Why the owner did not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// Another process owns the profile.
    #[error("Gateway already running (PID {0:?})")]
    Taken(Option<i64>),
    #[error(transparent)]
    Exit(#[from] ExitError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("state.db: {0}")]
    Store(String),
}

/// A running owner. Dropping it stops the listeners and releases the profile.
pub struct OwnerRuntime {
    pub home: PathBuf,
    pub authority: Arc<Authority>,
    pub tickets: Arc<TicketStore>,
    pub status: Arc<RuntimeStatus>,
    pub store: Option<Arc<hermes_state::Store>>,
    pub api_origin: String,
    pub draining: Arc<AtomicBool>,
    control: Option<ControlServer>,
    ws_task: tokio::task::JoinHandle<()>,
    heartbeat: tokio::task::JoinHandle<()>,
    _guard: OwnerGuard,
    /// Multiplexed profiles: (lock guard, authority, home) and their control sockets.
    secondaries: Vec<(OwnerGuard, Arc<Authority>, PathBuf)>,
    _sec_controls: Vec<ControlServer>,
}

impl Drop for OwnerRuntime {
    fn drop(&mut self) {
        self.tickets.revoke();
        self.control.take();
        self.ws_task.abort();
        self.heartbeat.abort();
    }
}

/// `INVOCATION_ID` → systemd, launchd job env → launchd, desktop, `--external-supervisor`, else manual.
pub fn detect_supervisor() -> &'static str {
    if std::env::var_os("INVOCATION_ID").is_some() {
        return "systemd";
    }
    if cfg!(target_os = "macos")
        && (std::env::var("XPC_SERVICE_NAME").is_ok_and(|v| v.starts_with("ai.hermes.gateway"))
            || std::env::var_os("LAUNCHD_SOCKET").is_some())
    {
        return "launchd";
    }
    if std::env::var_os("HERMES_DESKTOP_MANAGED").is_some() {
        return "desktop";
    }
    if std::env::args().any(|a| a == "--external-supervisor") {
        "external"
    } else {
        "manual"
    }
}

fn identify_payload(
    home: &std::path::Path,
    instance_id: &str,
    epoch: i64,
    api_origin: &str,
    draining: &AtomicBool,
    served: &[String],
) -> Map<String, Value> {
    let rec = status::build_pid_record(home);
    let launch = detect_supervisor();
    let mut m = Map::new();
    m.insert(
        "protocol".into(),
        json!(crate::control::CONTROL_PROTOCOL_VERSION),
    );
    for k in ["kind", "pid", "start_time", "hermes_home"] {
        m.insert(k.into(), rec.get(k).cloned().unwrap_or(Value::Null));
    }
    let profile = status::profile_label_for_home(home).unwrap_or_else(|| "default".into());
    m.insert("profile".into(), json!(profile));
    m.insert(
        "supervisor".into(),
        json!(if matches!(launch, "manual" | "desktop") {
            "none"
        } else {
            launch
        }),
    );
    m.insert("launch_supervisor".into(), json!(launch));
    m.insert("code_sha".into(), Value::Null);
    m.insert("code_version".into(), json!(env!("CARGO_PKG_VERSION")));
    m.insert("implementation".into(), json!("hermes-rs"));
    m.insert("instance_id".into(), json!(instance_id));
    m.insert("runtime_protocol".into(), json!(1));
    m.insert("authority_epoch".into(), json!(epoch));
    let state = if draining.load(Ordering::Relaxed) {
        "draining"
    } else {
        "ready"
    };
    m.insert("state".into(), json!(state));
    m.insert("api_origin".into(), json!(api_origin));
    m.insert("served_profiles".into(), json!(served));
    m.insert(
        "capabilities".into(),
        if state == "draining" {
            json!([])
        } else {
            json!(CAPABILITIES)
        },
    );
    m
}

fn open_store(
    home: &std::path::Path,
    cfg: &hermes_core::Config,
    profile: &str,
) -> hermes_state::Result<Arc<hermes_state::Store>> {
    let opts = hermes_state::OpenOptions {
        journal_mode: hermes_state::JournalMode::from_config(cfg.get_str("database.journal_mode")),
        profile_name: Some(profile.to_string()),
        ..Default::default()
    };
    hermes_state::Store::open(home.join("state.db"), opts).map(Arc::new)
}

/// Claim the profile and start serving sessions.
pub async fn start_owner(opts: OwnerOptions) -> Result<OwnerRuntime, StartError> {
    let guard = match elect_owner(&opts.home)?? {
        Election::Owner(g) => g,
        Election::Taken(pid) => return Err(StartError::Taken(pid)),
    };
    let home = guard.home().to_path_buf();
    let status = Arc::new(RuntimeStatus::new(&home));
    let _ = status.update(&[], None);
    let profile = status::profile_label_for_home(&home).unwrap_or_else(|| "default".into());
    let store =
        open_store(&home, &opts.config, &profile).map_err(|e| StartError::Store(e.to_string()))?;
    if let Some(ro) = store.read_only() {
        tracing::warn!("state.db opened read-only ({ro:?})");
    }
    let instance_id = uuid::Uuid::new_v4().simple().to_string();
    let authority = Authority::new(AuthorityOptions {
        home: home.clone(),
        profile_id: profile.clone(),
        instance_id: instance_id.clone(),
        config: opts.config.clone(),
        store: Some(store.clone()),
        factory: opts.factory.clone(),
    });
    // Multi-profile hosting: the default-root owner also serves every live named profile,
    // each with its own lock, state.db, config, authority and control identity.
    let mut secondaries: Vec<(OwnerGuard, Arc<Authority>, PathBuf)> = Vec::new();
    let default_root =
        std::fs::canonicalize(hermes_core::home::Resolver::process().default_root()).ok();
    if crate::multiplex::multiplex_enabled(&opts.config)
        && default_root.as_deref() == Some(home.as_path())
    {
        for (name, sec_home) in crate::multiplex::profiles_to_serve(&profile, &home, &home, true) {
            if name == profile {
                continue;
            }
            let g = match elect_owner(&sec_home) {
                Ok(Ok(Election::Owner(g))) => g,
                _ => {
                    tracing::warn!("profile {name} is owned elsewhere; not serving it");
                    continue;
                }
            };
            // Never serve a profile with another profile's config (isolation); its lock
            // guard drops with `continue`.
            let cfg = match hermes_core::Config::load(&sec_home) {
                Ok(c) => Arc::new(c),
                Err(e) => {
                    tracing::warn!("profile {name}: config.yaml unusable ({e}); not serving it");
                    continue;
                }
            };
            let Ok(sec_store) = open_store(&sec_home, &cfg, &name) else {
                tracing::warn!("profile {name}: state.db unavailable; not serving it");
                continue;
            };
            let a = Authority::new(AuthorityOptions {
                home: sec_home.clone(),
                profile_id: name,
                instance_id: instance_id.clone(),
                config: cfg,
                store: Some(sec_store),
                factory: opts.factory.clone(),
            });
            secondaries.push((g, a, sec_home));
        }
        let mut all = vec![authority.clone()];
        all.extend(secondaries.iter().map(|(_, a, _)| a.clone()));
        Authority::link(&all);
    }
    let served = authority.served_profiles();
    let tickets = Arc::new(TicketStore::new(&instance_id, served.clone()));
    let draining = Arc::new(AtomicBool::new(false));
    let (api_origin, ws_task) = crate::ws::serve_loopback(RuntimeState {
        authority: authority.clone(),
        tickets: tickets.clone(),
        draining: draining.clone(),
    })
    .await?;
    let start_control = |home: PathBuf, auth: &Arc<Authority>, st: Arc<RuntimeStatus>, verbs| {
        let (id_home, id_inst, id_epoch, id_origin, id_drain, id_served) = (
            home.clone(),
            instance_id.clone(),
            auth.authority_epoch,
            api_origin.clone(),
            draining.clone(),
            served.clone(),
        );
        ControlServer::start(ControlState {
            home,
            identify: Arc::new(move || {
                identify_payload(
                    &id_home, &id_inst, id_epoch, &id_origin, &id_drain, &id_served,
                )
            }),
            status: Arc::new(move || st.snapshot()),
            tickets: Some(tickets.clone()),
            verbs,
        })
    };
    let control = start_control(home.clone(), &authority, status.clone(), opts.verbs)?;
    let mut sec_controls = Vec::new();
    for (_, a, h) in &secondaries {
        let st = Arc::new(RuntimeStatus::new(h));
        let _ = st.update(&[("gateway_state", json!("running"))], None);
        match start_control(h.clone(), a, st, HashMap::new()) {
            Ok(c) => sec_controls.push(c),
            Err(e) => tracing::warn!("profile {}: control socket failed: {e}", a.profile_id),
        }
    }
    let _ = status.update(&[("gateway_state", json!("running"))], None);
    let hb_status = status.clone();
    let hb_auth = authority.clone();
    let heartbeat = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            let _ = hb_status.update(&[("active_agents", json!(hb_auth.active_agents()))], None);
        }
    });
    Ok(OwnerRuntime {
        home,
        authority,
        tickets,
        status,
        store: Some(store),
        api_origin,
        draining,
        control: Some(control),
        ws_task,
        heartbeat,
        _guard: guard,
        secondaries,
        _sec_controls: sec_controls,
    })
}

impl OwnerRuntime {
    /// Begin draining: new sockets are refused, running turns interrupted.
    pub fn drain(&self, reason: &str) {
        self.draining.store(true, Ordering::Relaxed);
        let _ = self.status.update(
            &[
                ("gateway_state", json!("draining")),
                ("exit_reason", json!(reason)),
            ],
            None,
        );
        self.authority.interrupt_all(REASON_GATEWAY_SHUTDOWN);
        for (_, a, _) in &self.secondaries {
            a.interrupt_all(REASON_GATEWAY_SHUTDOWN);
        }
    }

    /// Final status write before exit.
    pub fn stopped(&self, exit_reason: Option<&str>) {
        let _ = self.status.update(
            &[
                ("gateway_state", json!("stopped")),
                ("exit_reason", json!(exit_reason)),
            ],
            None,
        );
    }
}

/// Upstream `REASON_GATEWAY_SHUTDOWN`.
const REASON_GATEWAY_SHUTDOWN: &str = "gateway shutdown";
