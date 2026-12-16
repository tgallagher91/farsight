//! The three WebSocket routes: agent control, viewer, and the agent's relay half.

use crate::{
    Active, Agent, App,
    api::{client_ip, logged_in, origin_ok},
    store::{Machine, hex, now_secs},
};
use axum::{
    extract::{
        ConnectInfo, Path, Query, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use farsight_proto::{
    MAX_CONTROL, MAX_MESSAGE, close,
    keys::{is_token, new_token, verify_auth},
    msg::{AgentToServer, ErrorCode, ServerToAgent, parse_control, to_json},
    random_bytes,
};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use serde::Deserialize;
use serde_json::json;
use std::{net::IpAddr, sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc, oneshot, watch},
    time::{Instant, interval_at, timeout},
};

/// Agent sockets that have not authenticated yet.
// ponytail: global, so a flood of idle sockets can keep real agents out for 10 s at a time; add a per-address count if that happens.
pub const MAX_UNAUTH: usize = 128;
/// Assist agents never authenticate; they stay bounded for their whole life.
const MAX_ASSIST: usize = 1000;
/// Viewers waiting for an agent to open its relay.
const MAX_PENDING: usize = 64;
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const PAIR_TIMEOUT: Duration = Duration::from_secs(15);
const PING: Duration = if cfg!(test) {
    Duration::from_millis(250)
} else {
    Duration::from_secs(20)
};
const SILENCE: Duration = if cfg!(test) {
    Duration::from_millis(1500)
} else {
    Duration::from_secs(60)
};
/// One write that makes no progress this long ends the connection.
const SEND_TIMEOUT: Duration = Duration::from_secs(60);
const CLOSE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(2)
};

type S = State<Arc<App>>;

/// Completes once shutdown has started, even for a task that began after it did.
async fn shutdown(down: &mut watch::Receiver<bool>) {
    let _ = down.wait_for(|d| *d).await;
}

async fn send(ws: &mut (impl SinkExt<Message> + Unpin), m: Message) -> bool {
    timeout(SEND_TIMEOUT, ws.send(m))
        .await
        .is_ok_and(|r| r.is_ok())
}

fn close_msg(code: u16) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: "".into(),
    }))
}

/// Sends a close frame and waits briefly for the peer's, so the peer sees the code and not a dropped connection.
async fn close_socket(ws: &mut WebSocket, code: u16) {
    let _ = timeout(CLOSE_TIMEOUT, async {
        if ws.send(close_msg(code)).await.is_ok() {
            while let Some(Ok(_)) = ws.next().await {}
        }
    })
    .await;
}

async fn send_json(ws: &mut WebSocket, m: &ServerToAgent) -> bool {
    send(ws, Message::text(to_json(m))).await
}

fn error(code: ErrorCode, message: &str) -> ServerToAgent {
    ServerToAgent::Error {
        code,
        message: message.into(),
    }
}

// --- agent control connection ---

pub async fn agent(
    State(app): S,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok(permit) = app.unauth.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let addr = client_ip(&headers, peer);
    ws.max_message_size(MAX_CONTROL)
        .max_frame_size(MAX_CONTROL)
        .on_upgrade(move |s| serve_agent(app, s, addr, permit))
}

async fn serve_agent(app: Arc<App>, mut ws: WebSocket, addr: IpAddr, permit: OwnedSemaphorePermit) {
    let nonce = random_bytes::<32>();
    if !send_json(&mut ws, &ServerToAgent::Challenge { nonce }).await {
        return;
    }
    let first = timeout(AUTH_TIMEOUT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(t))) => return Some(t),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return None,
            }
        }
    })
    .await;
    let reply = match first {
        Ok(Some(t)) => match parse_control::<AgentToServer>(t.as_bytes()) {
            Ok(m) => admit(&app, &nonce, addr, m),
            Err(_) => Err(error(ErrorCode::BadRequest, "malformed message")),
        },
        Ok(None) => Err(error(ErrorCode::BadRequest, "expected a text message")),
        Err(_) => return,
    };
    // The machine id, or `None` for an assist agent that still needs a number.
    let (machine, name) = match reply {
        Ok(x) => x,
        Err(e) => {
            send_json(&mut ws, &e).await;
            return close_socket(&mut ws, close::ENDED).await;
        }
    };

    let assist = machine.is_none();
    let (tx, mut rx) = mpsc::channel::<String>(8);
    let registered = {
        let mut hub = app.hub();
        let key = match machine {
            Some(id) => Some(id),
            None if hub.agents.keys().filter(|k| k.len() == 4).count() >= MAX_ASSIST => None,
            None => loop {
                let n = u16::from_le_bytes(random_bytes());
                // Rejection sampling keeps every number equally likely.
                if n < 60000 && !hub.agents.contains_key(&format!("{:04}", n % 10000)) {
                    break Some(format!("{:04}", n % 10000));
                }
            },
        };
        key.map(|key| {
            hub.conns += 1;
            let conn = hub.conns;
            hub.agents.insert(key.clone(), Agent { conn, tx, name });
            (key, conn)
        })
    };
    let Some((key, conn)) = registered else {
        send_json(&mut ws, &error(ErrorCode::Busy, "too many assist agents")).await;
        return close_socket(&mut ws, close::ENDED).await;
    };
    drop(permit);
    let welcome = match assist {
        true => ServerToAgent::AssistReady {
            number: key.clone(),
        },
        false => ServerToAgent::Welcome {
            machine: key.clone(),
        },
    };
    if send_json(&mut ws, &welcome).await {
        agent_loop(&app, &mut ws, &mut rx).await;
        close_socket(&mut ws, close::ENDED).await;
    }
    let mut hub = app.hub();
    if hub.agents.get(&key).is_some_and(|a| a.conn == conn) {
        hub.agents.remove(&key);
    }
    drop(hub);
    if !assist {
        app.store.seen(&key, None);
    }
}

fn admit(
    app: &App,
    nonce: &[u8; 32],
    addr: IpAddr,
    msg: AgentToServer,
) -> Result<(Option<String>, String), ServerToAgent> {
    let origin = &app.cfg.origin;
    match msg {
        AgentToServer::Assist { name, .. } => Ok((None, name)),
        AgentToServer::Enroll {
            token,
            public_key,
            name,
            os,
            version,
            sig,
        } => {
            if !verify_auth(&public_key, nonce, origin, &sig) {
                return Err(error(ErrorCode::Unauthorized, "signature does not verify"));
            }
            let fresh = app
                .hub()
                .tokens
                .remove(&token)
                .is_some_and(|exp| exp > std::time::Instant::now());
            if !fresh {
                return Err(error(ErrorCode::BadToken, "unknown, used or expired token"));
            }
            let id = new_token();
            let m = Machine {
                id: id.clone(),
                name: name.clone(),
                os,
                version,
                public_key: hex(&public_key),
                last_seen: now_secs(),
            };
            if app.store.add(m.clone()).is_err() {
                return Err(error(ErrorCode::Busy, "could not save the machine"));
            }
            app.store.audit(
                "enroll",
                json!({ "machine": id, "name": name, "addr": addr }),
            );
            Ok((Some(id), name))
        }
        AgentToServer::Hello {
            machine,
            name,
            os,
            version,
            sig,
        } => {
            let known = app.store.get(&machine).and_then(|m| m.key());
            let ok = known.is_some_and(|k| verify_auth(&k, nonce, origin, &sig));
            if !ok {
                return Err(error(
                    ErrorCode::Unauthorized,
                    "unknown machine or bad signature",
                ));
            }
            app.store.seen(&machine, Some((&name, &os, &version)));
            Ok((Some(machine), name))
        }
    }
}

async fn agent_loop(app: &App, ws: &mut WebSocket, rx: &mut mpsc::Receiver<String>) {
    let mut down = app.down.clone();
    let mut tick = interval_at(Instant::now() + PING, PING);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            m = rx.recv() => match m {
                Some(text) => if !send(ws, Message::text(text)).await { return },
                None => return,
            },
            m = ws.next() => match m {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => heard = Instant::now(),
                Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                    send_json(ws, &error(ErrorCode::BadRequest, "unexpected message")).await;
                    return;
                }
                _ => return,
            },
            _ = tick.tick() => {
                if heard.elapsed() > SILENCE || !send(ws, Message::Ping(Default::default())).await { return }
            },
            _ = shutdown(&mut down) => return,
        }
    }
}

// --- viewer ---

#[derive(Deserialize)]
pub struct ViewQuery {
    machine: Option<String>,
    assist: Option<String>,
}

pub async fn view(
    State(app): S,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<ViewQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    // A refusal is a close code, not an HTTP error, so the page can say why.
    let allowed = origin_ok(&app, &headers) && logged_in(&app, &headers);
    let addr = client_ip(&headers, peer);
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .write_buffer_size(0)
        .on_upgrade(move |s| serve_view(app, s, allowed.then_some(q), addr))
}

async fn serve_view(app: Arc<App>, mut viewer: WebSocket, q: Option<ViewQuery>, addr: IpAddr) {
    let key = match q {
        Some(ViewQuery {
            machine: Some(m),
            assist: None,
        }) if is_token(&m) => m,
        Some(ViewQuery {
            machine: None,
            assist: Some(n),
        }) if n.len() == 4 && n.bytes().all(|b| b.is_ascii_digit()) => n,
        _ => return close_socket(&mut viewer, close::NOT_ALLOWED).await,
    };
    let label = if key.len() == 4 {
        "assist".to_string()
    } else {
        key.clone()
    };
    let session = new_token();
    let (tx, rx) = oneshot::channel();
    let asked = {
        let mut hub = app.hub();
        match hub.agents.get(&key) {
            None => Err(close::MACHINE_OFFLINE),
            Some(_) if hub.pending.len() >= MAX_PENDING => Err(close::NO_ANSWER),
            Some(agent) => {
                let name = agent.name.clone();
                let connect = to_json(&ServerToAgent::Connect {
                    session: session.clone(),
                    operator: app.cfg.operator.clone(),
                });
                match agent.tx.try_send(connect) {
                    Ok(()) => {
                        hub.pending.insert(session.clone(), tx);
                        Ok(name)
                    }
                    Err(_) => Err(close::NO_ANSWER),
                }
            }
        }
    };
    let name = match asked {
        Ok(name) => name,
        Err(code) => return close_socket(&mut viewer, code).await,
    };
    let mut down = app.down.clone();
    let paired = tokio::select! {
        r = timeout(PAIR_TIMEOUT, rx) => r.ok().and_then(Result::ok),
        _ = shutdown(&mut down) => None,
    };
    let agent = match paired {
        Some(a) => a,
        None => {
            app.hub().pending.remove(&session);
            return close_socket(&mut viewer, close::NO_ANSWER).await;
        }
    };

    // The agent has joined, so only now does this viewer displace an earlier one.
    let (kill, killed) = oneshot::channel();
    if let Some(old) = app.hub().active.insert(
        key.clone(),
        Active {
            session: session.clone(),
            kill,
        },
    ) {
        let _ = old.kill.send(close::REPLACED);
    }
    // The server sees only that the two ends are joined, not whether the handshake
    // succeeds, so it logs the connection and leaves sessions to the agent's own log.
    let fields =
        json!({ "operator": app.cfg.operator, "machine": label, "name": name, "addr": addr });
    app.store.audit("viewer_connected", fields.clone());
    let started = Instant::now();
    relay_pair(viewer, agent, killed, app.down.clone(), |code, by| {
        let mut f = fields;
        f["code"] = code.into();
        f["by"] = by.into();
        f["seconds"] = started.elapsed().as_secs().into();
        app.store.audit("viewer_disconnected", f);
    })
    .await;
    let mut hub = app.hub();
    if hub.active.get(&key).is_some_and(|a| a.session == session) {
        hub.active.remove(&key);
    }
}

// --- relay ---

/// The agent's half. The session token is one use: taking it out of the map is the check.
pub async fn relay(State(app): S, Path(session): Path<String>, ws: WebSocketUpgrade) -> Response {
    let Some(tx) = app.hub().pending.remove(&session) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .write_buffer_size(0)
        .on_upgrade(|s| async move {
            if let Err(mut s) = tx.send(s) {
                close_socket(&mut s, close::ENDED).await;
            }
        })
}

/// Copies binary messages from `src` to `dst` and pings `dst`. Each message is written
/// before the next is read, so at most one is held per direction. Returns the close code
/// for both sides: a code in the 4000s from `src` passes through, anything else is `ENDED`.
/// `Ok` means `src` closed or went silent, `Err` that `dst` did.
async fn forward(
    src: &mut SplitStream<WebSocket>,
    dst: &mut SplitSink<WebSocket, Message>,
) -> Result<u16, u16> {
    let mut tick = interval_at(Instant::now() + PING, PING);
    let mut heard = Instant::now();
    loop {
        tokio::select! {
            m = src.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    heard = Instant::now();
                    if !send(dst, Message::Binary(b)).await { return Err(close::ENDED) }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => heard = Instant::now(),
                Some(Ok(Message::Close(Some(f)))) if (4000..5000).contains(&f.code) => return Ok(f.code),
                _ => return Ok(close::ENDED),
            },
            _ = tick.tick() => {
                if heard.elapsed() > SILENCE { return Ok(close::ENDED) }
                if !send(dst, Message::Ping(Default::default())).await { return Err(close::ENDED) }
            }
        }
    }
}

/// Relays until one side closes, calls `ended` with the close code and who closed
/// ("viewer", "machine" or "server"), and only then closes both sides.
async fn relay_pair(
    viewer: WebSocket,
    agent: WebSocket,
    mut killed: oneshot::Receiver<u16>,
    mut down: watch::Receiver<bool>,
    ended: impl FnOnce(u16, &'static str),
) {
    let (mut vs, mut vr) = viewer.split();
    let (mut a_s, mut ar) = agent.split();
    let side = |r: Result<u16, u16>, src, dst| r.map_or_else(|c| (c, dst), |c| (c, src));
    // A side that can no longer be written to has gone, but what it sent before going may
    // still be on its way the other way, such as the agent's goodbye after the person at
    // the machine pressed Disconnect. That direction gets CLOSE_TIMEOUT to finish first.
    let settle = |r: Result<u16, u16>| async move {
        if r.is_err() {
            tokio::time::sleep(CLOSE_TIMEOUT).await;
        }
        r
    };
    let (code, by) = tokio::select! {
        // A viewer that leaves says goodbye and closes at once, and the agent closes in
        // reply; when both closes are waiting, the viewer's came first.
        biased;
        c = async { settle(forward(&mut vr, &mut a_s).await).await } => side(c, "viewer", "machine"),
        c = async { settle(forward(&mut ar, &mut vs).await).await } => side(c, "machine", "viewer"),
        c = &mut killed => (c.unwrap_or(close::ENDED), "server"),
        _ = shutdown(&mut down) => (close::ENDED, "server"),
    };
    ended(code, by);
    async fn finish(
        mut sink: SplitSink<WebSocket, Message>,
        mut stream: SplitStream<WebSocket>,
        code: u16,
    ) {
        let _ = timeout(CLOSE_TIMEOUT, async {
            if sink.send(close_msg(code)).await.is_ok() {
                while let Some(Ok(_)) = stream.next().await {}
            }
        })
        .await;
    }
    tokio::join!(finish(vs, vr, code), finish(a_s, ar, code));
}
