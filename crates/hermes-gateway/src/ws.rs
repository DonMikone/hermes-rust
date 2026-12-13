//! Canonical `hermes-gateway-v1` WebSocket endpoint `/api/ws` (upstream `gateway/run_api.py`
//! `GatewayRuntimeAPI` + `tui_gateway/ws.py::handle_ws`): ticket subprotocol admission on loopback,
//! the `gateway.ready` frame, `gateway.ping`, newline-delimited JSON-RPC 2.0 dispatched to the
//! session authority, and event fan-out.

use crate::authority::{Authority, GATEWAY_PROTOCOL, RpcError, Viewer};
use crate::tickets::TicketStore;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

/// `hermes-gateway-ticket.` subprotocol prefix.
pub const TICKET_PREFIX: &str = "hermes-gateway-ticket.";

/// Shared state of the runtime listener.
#[derive(Clone)]
pub struct RuntimeState {
    pub authority: Arc<Authority>,
    pub tickets: Arc<TicketStore>,
    /// The owner is draining (refuses new sockets with 1013).
    pub draining: Arc<AtomicBool>,
}

/// The listener's router: `/api/ws`, plus `/p/<profile>/api/ws` for multiplexed profiles.
pub fn router(state: RuntimeState) -> axum::Router {
    axum::Router::new()
        .route("/api/ws", axum::routing::get(upgrade))
        .route("/p/{profile}/api/ws", axum::routing::get(upgrade_profile))
        .with_state(state)
}

async fn upgrade_profile(
    axum::extract::Path(profile): axum::extract::Path<String>,
    state: State<RuntimeState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    admit(state, peer, headers, ws, Some(profile)).await
}

/// `(ticket, reason)` from `Sec-WebSocket-Protocol`: exactly one ticket beside the protocol.
pub fn ticket_from_subprotocols(headers: &HeaderMap) -> Result<String, &'static str> {
    let offered: Vec<String> = headers
        .get_all("sec-websocket-protocol")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if offered.is_empty() {
        return Err("none");
    }
    let tickets: Vec<&String> = offered
        .iter()
        .filter(|p| p.starts_with(TICKET_PREFIX))
        .collect();
    if tickets.len() != 1 || !offered.iter().any(|p| p == GATEWAY_PROTOCOL) || offered.len() != 2 {
        return Err("malformed");
    }
    Ok(tickets[0][TICKET_PREFIX.len()..].to_string())
}

fn rpc_error(id: Value, e: RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message, "data": e.data}})
}

async fn upgrade(
    state: State<RuntimeState>,
    peer: ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    admit(state, peer, headers, ws, None).await
}

async fn admit(
    State(mut state): State<RuntimeState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    path_profile: Option<String>,
) -> Response {
    if state.draining.load(Ordering::Relaxed) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let tickets = &state.tickets;
    let grant = ticket_from_subprotocols(&headers)
        .ok()
        // Native grants are loopback-only and never carry an Origin (a browser).
        .filter(|_| !headers.contains_key("origin") && peer.ip().is_loopback())
        .and_then(|t| {
            tickets
                .redeem(&t, None, "interactive")
                .or_else(|_| tickets.redeem(&t, None, "worker-adoption"))
                .ok()
        })
        // The ticket names the profile; a `/p/<profile>/` prefix must agree with it.
        .filter(|g| path_profile.as_deref().is_none_or(|p| p == g.profile_id));
    let Some((authority, grant)) =
        grant.and_then(|g| Some((state.authority.for_profile(&g.profile_id)?, g)))
    else {
        return StatusCode::FORBIDDEN.into_response();
    };
    state.authority = authority;
    let host = grant.scope == "host";
    ws.protocols([GATEWAY_PROTOCOL]).on_upgrade(move |socket| {
        serve_socket(socket, state, grant.subject, grant.capabilities, host)
    })
}

/// Serve one admitted socket until it closes.
pub async fn serve_socket(
    mut socket: WebSocket,
    state: RuntimeState,
    principal: String,
    capabilities: Vec<String>,
    host_scope: bool,
) {
    let authority = state.authority.clone();
    let ready = json!({"jsonrpc": "2.0", "method": "event", "params": {"type": "gateway.ready", "payload": {
        "skin": {}, "skin_etag": "", "change_events": true, "heartbeat": true,
        "replay_epoch": authority.replay_epoch, "resumed_handshake": true, "session_authority": true}}});
    if socket
        .send(Message::Text(ready.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    let (viewer, mut events) = Viewer::scoped(&principal, capabilities, host_scope);
    let (reply_tx, mut replies) = mpsc::unbounded_channel::<Value>();
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else { break };
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    let req: Value = match serde_json::from_str(line) {
                        Ok(v) => v,
                        Err(_) => {
                            let _ = reply_tx.send(json!({"jsonrpc": "2.0", "id": null,
                                "error": {"code": -32700, "message": "parse error"}}));
                            continue;
                        }
                    };
                    // A response to a server→client request: nothing to answer.
                    if req.get("method").is_none() && (req.get("result").is_some() || req.get("error").is_some()) {
                        continue;
                    }
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("").to_string();
                    if method == "gateway.ping" {
                        let _ = reply_tx.send(json!({"jsonrpc": "2.0", "result": {"ok": true}, "id": id}));
                        continue;
                    }
                    // `ProfileParams.profile`: route the call to another served profile. Only a
                    // host-scoped ticket may (session_authorities.py:110-113).
                    let routed = req
                        .get("params")
                        .and_then(|p| p.get("profile"))
                        .and_then(Value::as_str)
                        .filter(|p| !p.is_empty() && *p != authority.profile_id)
                        .map(|p| authority.for_profile(p).filter(|_| host_scope));
                    let authority = match routed {
                        None => authority.clone(),
                        Some(Some(a)) => a,
                        Some(None) => {
                            let _ = reply_tx.send(rpc_error(id, RpcError::refusal("profile_mismatch")));
                            continue;
                        }
                    };
                    let viewer = viewer.clone();
                    let tx = reply_tx.clone();
                    tokio::spawn(async move {
                        let answer = match req.get("params") {
                            None | Some(Value::Null) => authority.dispatch(&viewer, &method, &serde_json::Map::new()).await,
                            Some(Value::Object(p)) => authority.dispatch(&viewer, &method, p).await,
                            Some(_) => Err(RpcError::refusal("invalid_params")),
                        };
                        let frame = match answer {
                            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                            Err(e) => rpc_error(id, e),
                        };
                        let _ = tx.send(frame);
                    });
                }
            }
            Some(frame) = replies.recv() => {
                if socket.send(Message::Text(frame.to_string().into())).await.is_err() { break; }
            }
            Some(frame) = events.recv() => {
                if socket.send(Message::Text(frame.to_string().into())).await.is_err() { break; }
            }
        }
    }
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 1000,
            reason: "".into(),
        })))
        .await;
}

/// Bind the runtime listener on an ephemeral loopback port; returns `(api_origin, task)`.
pub async fn serve_loopback(
    state: RuntimeState,
) -> std::io::Result<(String, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((format!("http://127.0.0.1:{}", addr.port()), task))
}
