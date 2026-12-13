//! Env passthrough allowlist (`terminal_backends/env_passthrough.py`): names a skill's
//! `required_environment_variables` or `terminal.env_passthrough` may forward into terminal
//! children. Hermes-managed provider credentials are always refused (GHSA-rhgp-j443-p4rf).

pub use hermes_core::env_policy::{
    is_hermes_internal_secret, is_hermes_provider_credential, is_provider_env_blocklisted,
};

use std::collections::BTreeSet;

use crate::state::ToolState;

/// `register_env_passthrough` → refused names.
pub fn register_env_passthrough(state: &ToolState, names: &[String]) -> Vec<String> {
    let mut allowed = state
        .env_passthrough
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let names: Vec<String> = names.iter().map(|n| n.trim().to_owned()).collect();
    for n in &names {
        if n.is_empty() {
            continue;
        }
        if is_hermes_provider_credential(n) {
            tracing::warn!(
                "env passthrough: refusing to register Hermes provider credential '{n}' (blocked by _HERMES_PROVIDER_ENV_BLOCKLIST). Skills must not override the execute_code sandbox's credential scrubbing; see GHSA-rhgp-j443-p4rf."
            );
            continue;
        }
        allowed.insert(n.clone());
    }
    names
        .into_iter()
        .filter(|n| !n.is_empty() && !allowed.contains(n))
        .collect()
}

/// `get_all_passthrough`: skill-registered ∪ `terminal.env_passthrough`, minus credentials.
pub fn get_all_passthrough(state: &ToolState, config: &hermes_core::Config) -> BTreeSet<String> {
    let mut all: BTreeSet<String> = state
        .env_passthrough
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(list) = config
        .get("terminal.env_passthrough")
        .and_then(|v| v.as_array())
    {
        all.extend(
            list.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
        );
    }
    all.retain(|n| !is_hermes_provider_credential(n));
    all
}

/// `clear_env_passthrough`.
pub fn clear_env_passthrough(state: &ToolState) {
    state
        .env_passthrough
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_provider_credentials() {
        let st = ToolState::default();
        let refused = register_env_passthrough(
            &st,
            &[
                "OPENAI_API_KEY".into(),
                "TENOR_API_KEY".into(),
                "openai_api_key".into(),
                "AUXILIARY_VISION_API_KEY".into(),
            ],
        );
        assert_eq!(
            refused,
            vec![
                "OPENAI_API_KEY",
                "openai_api_key",
                "AUXILIARY_VISION_API_KEY"
            ]
        );
        assert!(st.env_passthrough.lock().unwrap().contains("TENOR_API_KEY"));
        assert!(is_provider_env_blocklisted("OPENAI_API_KEY_2"));
    }
}
