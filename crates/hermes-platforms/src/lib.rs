//! hermes-platforms: the Telegram, Discord, Mattermost, Slack and webhook adapters behind
//! [`hermes_gateway::platform::PlatformAdapter`].

pub mod approval;
pub mod bridge;
pub mod discord;
pub mod email;
pub mod format;
pub mod mattermost;
mod net;
pub mod slack;
pub mod telegram;
pub mod util;
pub mod webhook;

pub use bridge::yaml_bridges;

use hermes_gateway::config::GatewayConfig;
use hermes_gateway::platform::PlatformAdapter;
use std::path::Path;
use std::sync::Arc;

/// Active UI language (`HERMES_LANGUAGE` > `display.language` > `en`).
fn language(home: &Path) -> String {
    let config_lang = hermes_core::config::Config::load(home)
        .ok()
        .and_then(|c| c.get_str("display.language").map(String::from));
    hermes_core::i18n::resolve_language(
        home,
        std::env::var("HERMES_LANGUAGE").ok().as_deref(),
        config_lang.as_deref(),
    )
}

/// Every enabled, configured platform adapter (`telegram`, `discord`, `mattermost`, `slack`,
/// `webhook`). The webhook adapter delivers replies through its siblings.
pub fn build_adapters(home: &Path, gw: &GatewayConfig) -> Vec<Arc<dyn PlatformAdapter>> {
    let lang = language(home);
    let gw = Arc::new(gw.clone());
    let enabled = |name: &str| gw.platforms.get(name).is_some_and(|p| p.enabled);
    let mut out: Vec<Arc<dyn PlatformAdapter>> = Vec::new();
    if enabled("telegram")
        && let Some(a) = telegram::TelegramAdapter::new(home, &lang, gw.clone(), Default::default())
    {
        out.push(Arc::new(a));
    }
    if enabled("discord")
        && let Some(a) = discord::DiscordAdapter::new(home, &lang, gw.clone(), Default::default())
    {
        out.push(Arc::new(a));
    }
    if enabled("mattermost")
        && let Some(a) =
            mattermost::MattermostAdapter::new(home, &lang, gw.clone(), Default::default())
    {
        out.push(Arc::new(a));
    }
    if enabled("slack")
        && let Some(a) = slack::SlackAdapter::new(home, &lang, gw.clone(), Default::default())
    {
        out.push(Arc::new(a));
    }
    if enabled("email")
        && let Some(e) = email::EmailAdapter::new(home, &lang, gw.clone(), Default::default())
    {
        let e = Arc::new(e);
        e.set_siblings(&out);
        out.push(e);
    }
    if enabled("webhook")
        && let Some(w) = webhook::WebhookAdapter::new(home, gw.clone())
    {
        let w = Arc::new(w);
        let mut all = out.clone();
        all.push(w.clone());
        w.set_siblings(&all);
        out.push(w);
    }
    out
}
