//! Socket Mode transport (slack_sdk `SocketModeClient` + Bolt's dispatch, hand-rolled):
//! `apps.connections.open` with the app token → WebSocket; every envelope is acked at once, then
//! dispatched. `disconnect` reconnects without backoff; errors back off; a ping/pong watchdog
//! (`_socket_watchdog_loop`) replaces a silently wedged socket.

use super::{FATAL_AUTH_ERRORS, Inner};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, info, warn};

/// slack_sdk `SocketModeClient(ping_interval=5)`.
const PING_INTERVAL: Duration = Duration::from_secs(5);
/// `_socket_watchdog_interval_s`.
const WATCHDOG_INTERVAL: Duration = Duration::from_secs(15);
/// `_socket_ping_stale_factor`.
const PING_STALE_FACTOR: u32 = 4;
/// `_socket_first_ping_grace_s` (`max(60, 2 * ping_interval)`).
const FIRST_PING_GRACE: Duration = Duration::from_secs(60);

enum Open {
    Fatal(String),
    Retry(String),
}

impl Inner {
    /// Reconnect loop: runs until stop or a fatal auth error.
    pub(super) async fn socket_loop(self: Arc<Self>) {
        let mut backoff = self.backoff.0;
        while !self.stop.is_set() {
            let res = match self.open_socket_url().await {
                Ok(url) => self.socket_session(&url).await,
                Err(Open::Fatal(f)) => {
                    warn!("[Slack] {f}");
                    self.st.lock().unwrap().fatal = Some(f);
                    self.connected.store(false, Ordering::SeqCst);
                    self.ready.notify_waiters();
                    return;
                }
                Err(Open::Retry(e)) => Err(e),
            };
            if self.stop.is_set() {
                return;
            }
            match res {
                Ok(()) => {
                    backoff = self.backoff.0;
                    continue;
                }
                Err(e) => warn!("[Slack] Socket Mode unhealthy ({e}); reconnecting"),
            }
            tokio::select! { _ = (self.sleep)(backoff) => {}, _ = self.stop.wait() => return }
            backoff = (backoff * 2).min(self.backoff.1);
        }
    }

    async fn open_socket_url(&self) -> Result<String, Open> {
        match self
            .api
            .call(&self.app_token, "apps.connections.open", &json!({}))
            .await
        {
            Ok(v) => v
                .get("url")
                .and_then(Value::as_str)
                .map(String::from)
                .ok_or_else(|| Open::Retry("apps.connections.open returned no url".into())),
            Err(e) if FATAL_AUTH_ERRORS.contains(&e.error.as_str()) => Err(Open::Fatal(format!(
                "Slack app token rejected by apps.connections.open ({}); not reconnecting",
                e.error
            ))),
            Err(e) => Err(Open::Retry(format!("apps.connections.open failed: {e}"))),
        }
    }

    /// One WebSocket session; `Ok` = Slack asked for a reconnect (or we stopped).
    async fn socket_session(self: &Arc<Self>, url: &str) -> Result<(), String> {
        let (mut ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        let mut last_ping_pong: Option<Instant> = None;
        let mut ping = tokio::time::interval_at(started + PING_INTERVAL, PING_INTERVAL);
        let mut watchdog = tokio::time::interval_at(started + WATCHDOG_INTERVAL, WATCHDOG_INTERVAL);
        loop {
            let frame = tokio::select! {
                f = ws.next() => f,
                _ = ping.tick() => {
                    ws.send(WsMessage::Ping(Vec::new().into())).await.map_err(|e| e.to_string())?;
                    continue;
                }
                _ = watchdog.tick() => {
                    let stale = match last_ping_pong {
                        None => started.elapsed() > FIRST_PING_GRACE,
                        Some(t) => t.elapsed() > PING_INTERVAL * PING_STALE_FACTOR,
                    };
                    if stale {
                        let _ = ws.close(None).await;
                        return Err("ping/pong stale".into());
                    }
                    continue;
                }
                _ = self.stop.wait() => {
                    let _ = ws.close(None).await;
                    return Ok(());
                }
            };
            let text = match frame {
                None => return Err("socket stream ended".into()),
                Some(Err(e)) => return Err(e.to_string()),
                Some(Ok(WsMessage::Text(t))) => t.to_string(),
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {
                    last_ping_pong = Some(Instant::now());
                    continue;
                }
                Some(Ok(WsMessage::Close(_))) => return Err("transport disconnected".into()),
                Some(Ok(_)) => continue,
            };
            let Ok(env) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let kind = env.get("type").and_then(Value::as_str).unwrap_or_default();
            match kind {
                "hello" => {
                    self.connected.store(true, Ordering::SeqCst);
                    self.ready.notify_waiters();
                    continue;
                }
                "disconnect" => {
                    info!(
                        "[Slack] Socket Mode disconnect requested (reason={}); reconnecting",
                        env.get("reason")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("unknown")
                    );
                    let _ = ws.close(None).await;
                    return Ok(());
                }
                _ => {}
            }
            let Some(id) = env.get("envelope_id").and_then(Value::as_str) else {
                continue;
            };
            let payload = env.get("payload").cloned().unwrap_or(Value::Null);
            let mut ack = json!({"envelope_id": id});
            if kind == "slash_commands"
                && !self.slash_channel_gated(
                    payload
                        .get("channel_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )
            {
                let slash = payload
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim_start_matches('/');
                ack["payload"] = json!({"response_type": "ephemeral",
                    "text": self.t("platform.slack.slash.running", &[("command", slash)])});
            }
            ws.send(WsMessage::text(ack.to_string()))
                .await
                .map_err(|e| e.to_string())?;
            self.dispatch(kind, payload);
        }
    }

    /// Route an acked envelope (Bolt's listener table).
    fn dispatch(self: &Arc<Self>, kind: &str, payload: Value) {
        let me = self.clone();
        match kind {
            "events_api" => {
                let event = payload.get("event").cloned().unwrap_or(Value::Null);
                match event
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                {
                    "message" | "app_mention" => self.enqueue_message(event, payload),
                    "file_shared" => {
                        tokio::spawn(async move { me.on_file_shared(event, payload).await });
                    }
                    other => debug!(
                        "[Slack] Ignoring unhandled event type={other} (no listener registered; subscribed events not handled by Hermes can be removed from the Slack app manifest via `hermes slack manifest`)"
                    ),
                }
            }
            "slash_commands" => {
                tokio::spawn(async move { me.on_slash(payload).await });
            }
            "interactive" => {
                tokio::spawn(async move { me.on_interactive(payload).await });
            }
            other => debug!("[Slack] Ignoring Socket Mode envelope type={other}"),
        }
    }
}
