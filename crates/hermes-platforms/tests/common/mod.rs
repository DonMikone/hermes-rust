//! Shared test scaffolding: isolated token-lock dir, gateway config builder, sleep recorder.
#![allow(dead_code)]

use hermes_gateway::config::{GatewayConfig, PlatformConfig};
use hermes_platforms::util::SleepFn;
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

static LOCK_DIR: Once = Once::new();

/// Token locks go to a throwaway dir, never the developer's `~/.local/state`.
pub fn isolate_locks() {
    LOCK_DIR.call_once(|| {
        let dir =
            std::env::temp_dir().join(format!("hermes-platforms-locks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: set once before any test thread reads it.
        unsafe { std::env::set_var("HERMES_GATEWAY_LOCK_DIR", &dir) };
    });
}

pub fn gateway(
    home: &Path,
    platform: &str,
    token: Option<&str>,
    extra: Value,
    env: &[(&str, &str)],
) -> Arc<GatewayConfig> {
    isolate_locks();
    let mut gw = GatewayConfig::new(home);
    let pc = PlatformConfig {
        enabled: true,
        token: token.map(String::from),
        extra: extra.as_object().cloned().unwrap_or_else(Map::new),
        ..Default::default()
    };
    gw.platforms.insert(platform.into(), pc);
    for (k, v) in env {
        gw.env.insert((*k).into(), (*v).into());
    }
    Arc::new(gw)
}

/// Records every requested sleep instead of sleeping.
pub fn recording_sleep() -> (SleepFn, Arc<Mutex<Vec<Duration>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    let f: SleepFn = Arc::new(move |d| {
        l.lock().unwrap().push(d);
        Box::pin(async {})
    });
    (f, log)
}

pub async fn recv<T>(rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting")
        .expect("channel closed")
}

pub async fn expect_none<T: std::fmt::Debug>(rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>) {
    if let Ok(Some(v)) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
        panic!("unexpected inbound: {v:?}");
    }
}
