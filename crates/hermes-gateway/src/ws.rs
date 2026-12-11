//! Canonical `hermes-gateway-v1` WebSocket endpoint `/api/ws` (upstream `gateway/run_api.py`
//! `GatewayRuntimeAPI` + `tui_gateway/ws.py::handle_ws`): ticket subprotocol admission on loopback,
//! the `gateway.ready` frame, `gateway.ping`, newline-delimited JSON-RPC 2.0 dispatched to the
//! session authority, and event fan-out.

use crate::authority::{Authority, GATEWAY_PROTOCOL, Viewer};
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

/// The listener's router (`/api/ws` only).
pub fn router(state: RuntimeState) -> axum::Router {
    axum::Router::new()
        .route("/api/ws", axum::routing::get(upgrade))
        .with_state(state)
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

fn refuse(status: StatusCode) -> Response {
    status.into_response()
}

async fn upgrade(
    State(state): State<RuntimeState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if state.draining.load(Ordering::Relaxed) {
        return refuse(StatusCode::SERVICE_UNAVAILABLE);
    }
    // Native grants are loopback-only and never carry an Origin (a browser).
    if headers.contains_key("origin") || !peer.ip().is_loopback() {
        return refuse(StatusCode::FORBIDDEN);
    }
    let Ok(ticket) = ticket_from_subprotocols(&headers) else {
        return refuse(StatusCode::FORBIDDEN);
    };
    let (grant, operator) = match state.tickets.redeem(&ticket, None, "interactive") {
        Ok(g) => (g, true),
        Err(_) => match state.tickets.redeem(&ticket, None, "worker-adoption") {
            Ok(g) => (g, false),
            Err(_) => return refuse(StatusCode::FORBIDDEN),
        },
    };
    if grant.profile_id != state.authority.profile_id {
        return refuse(StatusCode::FORBIDDEN);
    }
    let _ = operator;
    ws.protocols([GATEWAY_PROTOCOL])
        .on_upgrade(move |socket| serve_socket(socket, state, grant.subject, grant.capabilities))
}

/// Serve one admitted socket until it closes.
pub async fn serve_socket(
    mut socket: WebSocket,
    state: RuntimeState,
    principal: String,
    capabilities: Vec<String>,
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
    let (viewer, mut events) = Viewer::new(&principal, capabilities);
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
                    let authority = authority.clone();
                    let viewer = viewer.clone();
                    let tx = reply_tx.clone();
                    tokio::spawn(async move {
                        let answer = match req.get("params") {
                            None | Some(Value::Null) => dispatch(&authority, &viewer, &method, &serde_json::Map::new()).await,
                            Some(Value::Object(p)) => dispatch(&authority, &viewer, &method, p).await,
                            Some(_) => Err(crate::authority::RpcError::refusal("invalid_params")),
                        };
                        let frame = match answer {
                            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": e.code, "message": e.message, "data": e.data}}),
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

async fn dispatch(
    authority: &Authority,
    viewer: &Arc<Viewer>,
    method: &str,
    params: &serde_json::Map<String, Value>,
) -> Result<Value, crate::authority::RpcError> {
    authority.dispatch(viewer, method, params).await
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
