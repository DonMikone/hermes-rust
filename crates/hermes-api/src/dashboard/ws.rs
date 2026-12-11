//! `/api/ws`: the browser's `hermes-gateway-v1` socket, relayed frame-for-frame to the profile
//! owner's canonical socket (upstream `web_routers/chat_ws.py`, `web_server_session_relay.py`;
//! upgrade auth `web_server_chat.py`). The owner is started on demand.

use super::DashState;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use futures::{SinkExt, StreamExt};
use hermes_gateway::authority::GATEWAY_PROTOCOL;
use hermes_gateway::ws::TICKET_PREFIX;
use std::collections::HashMap;
use tokio_tungstenite::tungstenite::Message as TMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Upgrade verdict: `Ok(echo_protocol)` or `Err((close code, reason))`.
pub fn admit(
    st: &super::DashInner,
    headers: &HeaderMap,
    q: &HashMap<String, String>,
) -> Result<bool, (u16, &'static str)> {
    let offered: Vec<String> = headers
        .get_all("sec-websocket-protocol")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if !st.auth.auth_required {
        let token = q.get("token").map(String::as_str).unwrap_or("");
        if token.is_empty() || !crate::util::secrets_match(token, &st.auth.session_token) {
            return Err((4401, "unauthorized"));
        }
        return Ok(offered.iter().any(|p| p == GATEWAY_PROTOCOL));
    }
    let tickets: Vec<&String> = offered
        .iter()
        .filter(|p| p.starts_with(TICKET_PREFIX))
        .collect();
    let ticket = match (tickets.as_slice(), q.get("ticket")) {
        ([one], _) if offered.len() == 2 && offered.iter().any(|p| p == GATEWAY_PROTOCOL) => {
            one[TICKET_PREFIX.len()..].to_string()
        }
        ([], Some(t)) => t.clone(),
        ([], None) => return Err((4401, "unauthorized")),
        _ => return Err((4400, "bad request")),
    };
    if !st.auth.redeem_ws_ticket(&ticket) {
        return Err((4401, "unauthorized"));
    }
    Ok(offered.iter().any(|p| p == GATEWAY_PROTOCOL))
}

/// GET /api/ws.
pub async fn relay(
    State(st): State<DashState>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    let verdict = admit(&st, &headers, &q);
    let ws = match &verdict {
        Ok(true) => ws.protocols([GATEWAY_PROTOCOL]),
        _ => ws,
    };
    ws.on_upgrade(move |socket| async move {
        match verdict {
            Err((code, reason)) => close(socket, code, reason).await,
            Ok(_) => pump(st, socket).await,
        }
    })
}

async fn close(mut socket: WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

async fn pump(st: DashState, socket: WebSocket) {
    let home = st.home.clone();
    let upstream = async {
        let ep = hermes_gateway::client::ensure_gateway_runtime(
            &home,
            true,
            hermes_gateway::client::DEFAULT_ENSURE_TIMEOUT,
        )
        .await
        .ok()?;
        let ep2 = ep.clone();
        let ticket = tokio::task::spawn_blocking(move || {
            hermes_gateway::client::session_ticket(&ep2, "interactive", None)
        })
        .await
        .ok()?
        .ok()?;
        let (url, protos) = hermes_gateway::client::ws_target(&ep, &ticket);
        let mut req = url.into_client_request().ok()?;
        req.headers_mut()
            .insert("sec-websocket-protocol", protos.join(", ").parse().ok()?);
        tokio_tungstenite::connect_async(req)
            .await
            .ok()
            .map(|(s, _)| s)
    }
    .await;
    let Some(up) = upstream else {
        return close(socket, 1011, "gateway unavailable").await;
    };
    let (mut up_tx, mut up_rx) = up.split();
    let (mut down_tx, mut down_rx) = socket.split();
    let to_owner = async {
        while let Some(Ok(m)) = down_rx.next().await {
            let out = match m {
                Message::Text(t) => TMessage::Text(t.as_str().into()),
                Message::Binary(b) => TMessage::Binary(b),
                Message::Close(_) => break,
                _ => continue,
            };
            if up_tx.send(out).await.is_err() {
                break;
            }
        }
        let _ = up_tx.close().await;
    };
    let to_browser = async {
        while let Some(Ok(m)) = up_rx.next().await {
            let out = match m {
                TMessage::Text(t) => Message::Text(t.as_str().into()),
                TMessage::Binary(b) => Message::Binary(b),
                TMessage::Close(f) => {
                    let _ = down_tx
                        .send(Message::Close(f.map(|f| CloseFrame {
                            code: f.code.into(),
                            reason: f.reason.as_str().into(),
                        })))
                        .await;
                    return;
                }
                _ => continue,
            };
            if down_tx.send(out).await.is_err() {
                return;
            }
        }
        let _ = down_tx
            .send(Message::Close(Some(CloseFrame {
                code: 1011,
                reason: "gateway unavailable".into(),
            })))
            .await;
    };
    tokio::select! {
        _ = to_owner => {}
        _ = to_browser => {}
    }
}
