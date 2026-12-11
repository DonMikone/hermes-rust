//! Private local bootstrap grants (upstream `gateway/runtime_bootstrap.py::TicketStore`):
//! one-use, 30 s tickets minted on the control socket and redeemed at the WebSocket upgrade.

use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `DASHBOARD_LOGIN`.
pub const DASHBOARD_LOGIN: &str = "dashboard-login";
/// Ticket lifetime.
pub const TTL: Duration = Duration::from_secs(30);
const MAX_ENTRIES: usize = 1024;

/// Capabilities per purpose (`_PURPOSE_CAPABILITIES`).
pub fn purpose_capabilities(purpose: &str) -> Option<&'static [&'static str]> {
    Some(match purpose {
        "interactive" => &[
            "session:create",
            "session:read",
            "session:submit",
            "session:control",
            "session:approve",
            "session:respond",
        ],
        "native-http" => &["http:owner"],
        "native-profile-create" => &["profiles:create"],
        "native-profile-registry" => &["profiles:registry"],
        "exposure" => &["transport:delegate"],
        "worker-adoption" => &["worker:adopt"],
        _ => return None,
    })
}

/// A redeemed grant.
#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    pub instance_id: String,
    pub profile_id: String,
    pub subject: String,
    pub purpose: String,
    pub capabilities: Vec<String>,
    /// `profile` | `host`.
    pub scope: String,
    pub refuse_restart_wait: bool,
    pub via: Option<String>,
}

/// Mint/redeem failures (upstream raises `PermissionError` with these texts).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TicketError {
    #[error("bootstrap binding rejected")]
    Rejected,
    #[error("bootstrap capacity exhausted")]
    Capacity,
    #[error("invalid bootstrap ticket")]
    Invalid,
    #[error("expired bootstrap ticket")]
    Expired,
}

/// In-memory ticket store, keyed by `sha256(ticket)`.
#[derive(Debug)]
pub struct TicketStore {
    pub instance_id: String,
    profile_ids: BTreeSet<String>,
    entries: Mutex<HashMap<String, (Instant, Grant)>>,
}

/// `secrets.token_urlsafe(32)`.
pub fn token_urlsafe32() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("os rng");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn key(ticket: &str) -> String {
    Sha256::digest(ticket.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl TicketStore {
    /// Store for `instance_id` serving `profile_ids`.
    pub fn new(instance_id: &str, profile_ids: impl IntoIterator<Item = String>) -> Self {
        TicketStore {
            instance_id: instance_id.to_string(),
            profile_ids: profile_ids.into_iter().collect(),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Add a served profile (multiplex hot-serve).
    pub fn serve_profile(&mut self, id: &str) {
        self.profile_ids.insert(id.to_string());
    }

    /// Mint a one-use ticket.
    pub fn mint(
        &self,
        profile_id: &str,
        subject: &str,
        purpose: &str,
        scope: &str,
        refuse_restart_wait: bool,
        via: Option<&str>,
    ) -> Result<String, TicketError> {
        let caps = purpose_capabilities(purpose).ok_or(TicketError::Rejected)?;
        if !self.profile_ids.contains(profile_id)
            || subject.is_empty()
            || !matches!(scope, "profile" | "host")
            || (scope == "host" && purpose != "interactive")
            || via.is_some_and(|v| v != DASHBOARD_LOGIN || purpose != "interactive")
        {
            return Err(TicketError::Rejected);
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        entries.retain(|_, (exp, _)| *exp > now);
        if entries.len() >= MAX_ENTRIES {
            return Err(TicketError::Capacity);
        }
        let ticket = token_urlsafe32();
        entries.insert(
            key(&ticket),
            (
                now + TTL,
                Grant {
                    instance_id: self.instance_id.clone(),
                    profile_id: profile_id.into(),
                    subject: subject.into(),
                    purpose: purpose.into(),
                    capabilities: caps.iter().map(|s| s.to_string()).collect(),
                    scope: scope.into(),
                    refuse_restart_wait,
                    via: via.map(Into::into),
                },
            ),
        );
        Ok(ticket)
    }

    /// Redeem once. `profile_id: None` accepts any served profile.
    pub fn redeem(
        &self,
        ticket: &str,
        profile_id: Option<&str>,
        purpose: &str,
    ) -> Result<Grant, TicketError> {
        if ticket.len() > 256 {
            return Err(TicketError::Invalid);
        }
        let k = key(ticket);
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let (expires, grant) = entries.get(&k).cloned().ok_or(TicketError::Invalid)?;
        if expires <= Instant::now() {
            entries.remove(&k);
            return Err(TicketError::Expired);
        }
        let served = match profile_id {
            None => self.profile_ids.contains(&grant.profile_id),
            Some(p) => grant.profile_id == p,
        };
        if !served || grant.purpose != purpose {
            return Err(TicketError::Rejected);
        }
        entries.remove(&k);
        Ok(grant)
    }

    /// An unexpired ticket is outstanding (a client is attaching).
    pub fn outstanding(&self) -> bool {
        let now = Instant::now();
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|(e, _)| *e > now)
    }

    /// Drop every ticket.
    pub fn revoke(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_are_one_use_and_bound() {
        let s = TicketStore::new("inst", ["default".to_string()]);
        let t = s
            .mint("default", "uid:501", "interactive", "profile", false, None)
            .unwrap();
        assert_eq!(t.len(), 43);
        assert!(s.outstanding());
        assert_eq!(
            s.redeem(&t, None, "worker-adoption"),
            Err(TicketError::Rejected)
        );
        let g = s.redeem(&t, None, "interactive").unwrap();
        assert_eq!(
            (g.profile_id.as_str(), g.subject.as_str()),
            ("default", "uid:501")
        );
        assert!(g.capabilities.contains(&"session:submit".to_string()));
        assert_eq!(s.redeem(&t, None, "interactive"), Err(TicketError::Invalid));
        assert_eq!(
            s.mint("other", "u", "interactive", "profile", false, None),
            Err(TicketError::Rejected)
        );
        assert_eq!(
            s.mint("default", "u", "worker-adoption", "host", false, None),
            Err(TicketError::Rejected)
        );
        assert_eq!(
            s.mint(
                "default",
                "u",
                "native-http",
                "profile",
                false,
                Some(DASHBOARD_LOGIN)
            ),
            Err(TicketError::Rejected)
        );
        let t = s
            .mint("default", "u", "interactive", "profile", false, None)
            .unwrap();
        s.revoke();
        assert_eq!(
            s.redeem(&t, Some("default"), "interactive"),
            Err(TicketError::Invalid)
        );
    }
}
