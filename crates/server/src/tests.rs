//! End-to-end tests against a listening server, with plain HTTP and WebSocket clients.

use crate::{Config, serve};
use farsight_proto::{
    MAX_CONTROL, close,
    keys::{SigningKey, new_signing_key, sign_auth},
    msg::{AgentToServer, ServerToAgent, parse_control, to_json},
};
use futures_util::{SinkExt, StreamExt};
use std::{net::SocketAddr, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        self, Message,
        client::IntoClientRequest,
        http::{HeaderName, HeaderValue},
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};

const ORIGIN: &str = "https://remote.example.com";
const PASSWORD: &str = "correct horse battery";

struct Srv {
    addr: SocketAddr,
    dir: PathBuf,
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("farsight-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("web")).unwrap();
    dir
}

async fn start(dir: PathBuf) -> Srv {
    let cfg = Config {
        origin: ORIGIN.into(),
        listen: "127.0.0.1:0".parse().unwrap(),
        data: dir.join("data"),
        web: dir.join("web"),
        password: PASSWORD.into(),
        operator: "Op".into(),
        agent_exe: None,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, rx) = oneshot::channel();
    let task = tokio::spawn(serve(cfg, listener, async {
        let _ = rx.await;
    }));
    Srv {
        addr,
        dir,
        stop,
        task,
    }
}

impl Srv {
    async fn stop(self) {
        let _ = self.stop.send(());
        timeout(Duration::from_secs(15), self.task)
            .await
            .expect("shutdown hung")
            .unwrap()
            .unwrap();
    }
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Resp {
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("{req}\r\n{body}").as_bytes())
        .await
        .unwrap();
    let mut raw = Vec::new();
    timeout(Duration::from_secs(5), s.read_to_end(&mut raw))
        .await
        .unwrap()
        .unwrap();
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    Resp {
        status,
        headers,
        body: body.into(),
    }
}

async fn login_with(s: &Srv, password: &str) -> Resp {
    let body = serde_json::json!({ "password": password }).to_string();
    http(
        s.addr,
        "POST",
        "/api/login",
        &[("Origin", ORIGIN), ("Content-Type", "application/json")],
        &body,
    )
    .await
}

/// Logs in and returns the `Cookie` header value.
async fn login(s: &Srv) -> String {
    let r = login_with(s, PASSWORD).await;
    assert_eq!(r.status, 200);
    r.header("set-cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn api(s: &Srv, method: &str, path: &str, cookie: &str) -> Resp {
    http(
        s.addr,
        method,
        path,
        &[("Origin", ORIGIN), ("Cookie", cookie)],
        "",
    )
    .await
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn ws_open(s: &Srv, path: &str, headers: &[(&str, &str)]) -> Result<Ws, tungstenite::Error> {
    let mut req = format!("ws://{}{path}", s.addr)
        .into_client_request()
        .unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            HeaderValue::from_str(v).unwrap(),
        );
    }
    Ok(timeout(Duration::from_secs(5), connect_async(req))
        .await
        .unwrap()?
        .0)
}

async fn viewer(s: &Srv, cookie: &str, query: &str) -> Ws {
    ws_open(
        s,
        &format!("/ws/view?{query}"),
        &[("Origin", ORIGIN), ("Cookie", cookie)],
    )
    .await
    .unwrap()
}

async fn next_text(ws: &mut Ws) -> String {
    loop {
        match timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("no message")
        {
            Some(Ok(Message::Text(t))) => return t.as_str().into(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("expected text, got {other:?}"),
        }
    }
}

async fn next_binary(ws: &mut Ws) -> Vec<u8> {
    loop {
        match timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("no message")
        {
            Some(Ok(Message::Binary(b))) => return b.to_vec(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("expected binary, got {other:?}"),
        }
    }
}

/// Reads until the socket closes and returns the close code, or `None` if it just ended.
async fn close_code(ws: &mut Ws) -> Option<u16> {
    loop {
        match timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("socket stayed open")
        {
            Some(Ok(Message::Close(f))) => return f.map(|f| f.code.into()),
            Some(Ok(_)) => {}
            _ => return None,
        }
    }
}

async fn close_with(ws: &mut Ws, code: u16) {
    ws.send(Message::Close(Some(CloseFrame {
        code: CloseCode::from(code),
        reason: "".into(),
    })))
    .await
    .unwrap();
}

async fn agent_msg(ws: &mut Ws) -> ServerToAgent {
    parse_control(next_text(ws).await.as_bytes()).unwrap()
}

async fn agent_open(s: &Srv) -> (Ws, [u8; 32]) {
    let mut ws = ws_open(s, "/ws/agent", &[]).await.unwrap();
    let ServerToAgent::Challenge { nonce } = agent_msg(&mut ws).await else {
        panic!("no challenge")
    };
    (ws, nonce)
}

async fn new_token_via_api(s: &Srv, cookie: &str) -> String {
    api(s, "POST", "/api/enroll-tokens", cookie).await.json()["token"]
        .as_str()
        .unwrap()
        .into()
}

async fn enroll_with(
    s: &Srv,
    token: &str,
    key: &SigningKey,
    sig_origin: &str,
) -> (Ws, ServerToAgent) {
    let (mut ws, nonce) = agent_open(s).await;
    let m = AgentToServer::Enroll {
        token: token.into(),
        public_key: key.verifying_key().to_bytes(),
        name: "pc1".into(),
        os: "Windows 11".into(),
        version: "0.1.0".into(),
        sig: sign_auth(key, &nonce, sig_origin),
    };
    ws.send(Message::text(to_json(&m))).await.unwrap();
    let reply = agent_msg(&mut ws).await;
    (ws, reply)
}

async fn hello_with(s: &Srv, id: &str, key: &SigningKey, sig_origin: &str) -> (Ws, ServerToAgent) {
    let (mut ws, nonce) = agent_open(s).await;
    let m = AgentToServer::Hello {
        machine: id.into(),
        name: "pc1".into(),
        os: "Windows 11".into(),
        version: "0.1.0".into(),
        sig: sign_auth(key, &nonce, sig_origin),
    };
    ws.send(Message::text(to_json(&m))).await.unwrap();
    let reply = agent_msg(&mut ws).await;
    (ws, reply)
}

/// An enrolled, connected agent.
async fn enrolled(s: &Srv, cookie: &str) -> (Ws, String, SigningKey) {
    let key = new_signing_key();
    let token = new_token_via_api(s, cookie).await;
    let (ws, reply) = enroll_with(s, &token, &key, ORIGIN).await;
    let ServerToAgent::Welcome { machine } = reply else {
        panic!("{reply:?}")
    };
    (ws, machine, key)
}

/// The agent side of a viewer's request: reads `connect` and opens the relay.
async fn join(s: &Srv, control: &mut Ws) -> Ws {
    let ServerToAgent::Connect { session, operator } = agent_msg(control).await else {
        panic!("no connect")
    };
    assert_eq!(operator, "Op");
    ws_open(s, &format!("/ws/relay/{session}"), &[])
        .await
        .unwrap()
}

#[tokio::test]
async fn login_and_logout() {
    let s = start(scratch("login")).await;
    let r = login_with(&s, "wrong password!").await;
    assert_eq!(r.status, 401);
    assert!(r.header("set-cookie").is_none());

    let r = login_with(&s, PASSWORD).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["operator"], "Op");
    let set = r.header("set-cookie").unwrap();
    for flag in ["HttpOnly", "SameSite=Strict", "Path=/", "Secure"] {
        assert!(set.contains(flag), "{set}");
    }
    let cookie = set.split(';').next().unwrap();
    assert_eq!(cookie.len(), "farsight_session=".len() + 64);

    assert_eq!(http(s.addr, "GET", "/api/me", &[], "").await.status, 401);
    let me = api(&s, "GET", "/api/me", cookie).await;
    assert_eq!(
        (me.status, me.json()["operator"].clone()),
        (200, "Op".into())
    );
    assert_eq!(api(&s, "POST", "/api/logout", cookie).await.status, 204);
    assert_eq!(api(&s, "GET", "/api/me", cookie).await.status, 401);
    assert_eq!(http(s.addr, "GET", "/healthz", &[], "").await.status, 200);

    let audit = api(&s, "GET", "/api/audit?limit=2", &login(&s).await)
        .await
        .json();
    assert_eq!(audit[0]["event"], "login_ok");
    assert!(
        !audit
            .to_string()
            .contains(&cookie["farsight_session=".len()..])
    );
    s.stop().await;
}

#[tokio::test]
async fn failed_logins_are_limited() {
    let s = start(scratch("limit")).await;
    for _ in 0..5 {
        assert_eq!(login_with(&s, "wrong password!").await.status, 401);
    }
    assert_eq!(login_with(&s, "wrong password!").await.status, 429);
    assert_eq!(login_with(&s, PASSWORD).await.status, 429);

    // A different client behind a proxy on a private address is counted on its own.
    assert_eq!(login_from(&s, "9.9.9.9", PASSWORD).await, 200);

    // No total limit: failures from many addresses do not keep the operator out.
    for i in 0..10 {
        for _ in 0..5 {
            assert_eq!(
                login_from(&s, &format!("198.51.100.{i}"), "nope nope").await,
                401
            );
        }
    }
    // Good logins do not use up the limit.
    for _ in 0..7 {
        assert_eq!(login_from(&s, "203.0.113.5", PASSWORD).await, 200);
    }

    // An IPv6 client is counted by its /48.
    for i in 1..=5 {
        assert_eq!(
            login_from(&s, &format!("2001:db8:0:{i}::1"), "nope nope").await,
            401
        );
    }
    assert_eq!(login_from(&s, "2001:db8:0:ffff::1", PASSWORD).await, 429);
    assert_eq!(login_from(&s, "2001:db8:1::1", PASSWORD).await, 200);
    s.stop().await;
}

/// Logs in as a client behind a proxy on loopback, and returns the status.
async fn login_from(s: &Srv, client: &str, password: &str) -> u16 {
    let body = serde_json::json!({ "password": password }).to_string();
    let headers = [
        ("Origin", ORIGIN),
        ("Content-Type", "application/json"),
        ("X-Forwarded-For", client),
    ];
    http(s.addr, "POST", "/api/login", &headers, &body)
        .await
        .status
}

#[tokio::test]
async fn origin_is_required_for_changes_and_viewers() {
    let s = start(scratch("origin")).await;
    let cookie = login(&s).await;
    for origin in [
        None,
        Some("https://evil.example"),
        Some("https://remote.example.com/"),
    ] {
        let mut h = vec![("Cookie", cookie.as_str())];
        h.extend(origin.map(|o| ("Origin", o)));
        assert_eq!(
            http(s.addr, "POST", "/api/enroll-tokens", &h, "")
                .await
                .status,
            403,
            "{origin:?}"
        );
        assert_eq!(
            http(s.addr, "POST", "/api/login", &h, r#"{"password":"x"}"#)
                .await
                .status,
            403
        );
    }
    assert_eq!(
        api(&s, "POST", "/api/enroll-tokens", &cookie).await.status,
        200
    );

    let mut ws = ws_open(
        &s,
        "/ws/view?assist=1234",
        &[("Origin", "https://evil.example"), ("Cookie", &cookie)],
    )
    .await
    .unwrap();
    assert_eq!(close_code(&mut ws).await, Some(close::NOT_ALLOWED));
    let mut ws = ws_open(&s, "/ws/view?assist=1234", &[("Cookie", &cookie)])
        .await
        .unwrap();
    assert_eq!(close_code(&mut ws).await, Some(close::NOT_ALLOWED));
    let mut ws = ws_open(&s, "/ws/view?assist=1234", &[("Origin", ORIGIN)])
        .await
        .unwrap();
    assert_eq!(close_code(&mut ws).await, Some(close::NOT_ALLOWED));
    s.stop().await;
}

#[tokio::test]
async fn enroll_then_reconnect_with_a_signature() {
    let s = start(scratch("enroll")).await;
    let cookie = login(&s).await;
    let t = api(&s, "POST", "/api/enroll-tokens", &cookie).await.json();
    let token = t["token"].as_str().unwrap();
    assert_eq!(
        t["command"],
        format!("farsight.exe install --server {ORIGIN} --token {token}")
    );

    let key = new_signing_key();
    let (first, reply) = enroll_with(&s, token, &key, ORIGIN).await;
    let ServerToAgent::Welcome { machine } = reply else {
        panic!("{reply:?}")
    };
    let list = api(&s, "GET", "/api/machines", &cookie).await.json();
    assert_eq!(
        (
            list[0]["id"].clone(),
            list[0]["name"].clone(),
            list[0]["online"].clone()
        ),
        (machine.clone().into(), "pc1".into(), true.into())
    );

    // The token works once.
    let (_, reply) = enroll_with(&s, token, &new_signing_key(), ORIGIN).await;
    assert!(
        matches!(
            reply,
            ServerToAgent::Error {
                code: farsight_proto::msg::ErrorCode::BadToken,
                ..
            }
        ),
        "{reply:?}"
    );

    // A signature made for another server, or by another key, is refused.
    let (_, reply) = hello_with(&s, &machine, &key, "https://other.example.com").await;
    assert!(
        matches!(
            reply,
            ServerToAgent::Error {
                code: farsight_proto::msg::ErrorCode::Unauthorized,
                ..
            }
        ),
        "{reply:?}"
    );
    let (_, reply) = hello_with(&s, &machine, &new_signing_key(), ORIGIN).await;
    assert!(
        matches!(
            reply,
            ServerToAgent::Error {
                code: farsight_proto::msg::ErrorCode::Unauthorized,
                ..
            }
        ),
        "{reply:?}"
    );
    let fresh = new_token_via_api(&s, &cookie).await;
    let (_, reply) = enroll_with(&s, &fresh, &new_signing_key(), "https://other.example.com").await;
    assert!(
        matches!(
            reply,
            ServerToAgent::Error {
                code: farsight_proto::msg::ErrorCode::Unauthorized,
                ..
            }
        ),
        "{reply:?}"
    );

    // A second connection with a good signature replaces the first.
    let (_second, reply) = hello_with(&s, &machine, &key, ORIGIN).await;
    assert!(matches!(reply, ServerToAgent::Welcome { .. }), "{reply:?}");
    let mut first = first;
    assert_eq!(close_code(&mut first).await, Some(close::ENDED));
    assert_eq!(
        api(&s, "GET", "/api/machines", &cookie).await.json()[0]["online"],
        true
    );

    // The machine survives a restart.
    let dir = s.dir.clone();
    s.stop().await;
    let s = start(dir).await;
    let cookie = login(&s).await;
    let list = api(&s, "GET", "/api/machines", &cookie).await.json();
    assert_eq!(
        (list[0]["id"].clone(), list[0]["online"].clone()),
        (machine.clone().into(), false.into())
    );
    let (_, reply) = hello_with(&s, &machine, &key, ORIGIN).await;
    assert!(matches!(reply, ServerToAgent::Welcome { .. }), "{reply:?}");

    let events: Vec<_> = api(&s, "GET", "/api/audit", &cookie)
        .await
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap().to_string())
        .collect();
    assert!(
        events.contains(&"enroll".to_string()) && events.contains(&"token_created".to_string())
    );
    s.stop().await;
}

#[tokio::test]
async fn relay_copies_both_ways_and_passes_close_codes() {
    let s = start(scratch("relay")).await;
    let cookie = login(&s).await;
    let (mut control, machine, _) = enrolled(&s, &cookie).await;

    let mut v = viewer(&s, &cookie, &format!("machine={machine}")).await;
    let mut a = join(&s, &mut control).await;
    v.send(Message::binary(vec![1, 2, 3])).await.unwrap();
    assert_eq!(next_binary(&mut a).await, [1, 2, 3]);
    let big = vec![7u8; 1 << 20];
    a.send(Message::binary(big.clone())).await.unwrap();
    assert_eq!(next_binary(&mut v).await, big);

    close_with(&mut a, close::NOT_ALLOWED).await;
    assert_eq!(close_code(&mut v).await, Some(close::NOT_ALLOWED));

    // A session that just ends gets the ended code on the other side.
    let mut v = viewer(&s, &cookie, &format!("machine={machine}")).await;
    let mut a = join(&s, &mut control).await;
    v.send(Message::Close(None)).await.unwrap();
    // The end is logged before either side is told, so a viewer that has seen its socket
    // close finds the entry, even while the agent has not answered the close yet.
    close_code(&mut v).await;
    let audit = api(&s, "GET", "/api/audit?limit=6", &cookie).await.json();
    assert_eq!(close_code(&mut a).await, Some(close::ENDED));
    let of = |event: &str| -> Vec<serde_json::Value> {
        audit
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["event"] == event)
            .cloned()
            .collect()
    };
    let connected = of("viewer_connected");
    assert_eq!(connected.len(), 2, "{audit}");
    assert!(connected.iter().all(|e| e["machine"] == machine
        && e["name"] == "pc1"
        && e["operator"] == "Op"
        && e["addr"] == "127.0.0.1"));
    let ends: Vec<_> = of("viewer_disconnected")
        .iter()
        .map(|e| (e["code"].clone(), e["by"].clone(), e["seconds"].is_u64()))
        .collect();
    assert_eq!(
        ends,
        [
            (close::ENDED.into(), "viewer".into(), true),
            (close::NOT_ALLOWED.into(), "machine".into(), true)
        ]
    );
    s.stop().await;
}

#[tokio::test]
async fn relay_pings_both_sides_and_drops_a_silent_one() {
    let s = start(scratch("ping")).await;
    let cookie = login(&s).await;
    let (mut control, machine, _) = enrolled(&s, &cookie).await;
    let mut v = viewer(&s, &cookie, &format!("machine={machine}")).await;
    let mut a = join(&s, &mut control).await;

    // Both sides read, so they answer pings, and the session outlives the silence limit.
    let idle = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(idle);
    loop {
        tokio::select! {
            m = v.next() => assert!(matches!(m, Some(Ok(Message::Ping(_)))), "{m:?}"),
            m = a.next() => assert!(matches!(m, Some(Ok(Message::Ping(_)))), "{m:?}"),
            () = &mut idle => break,
        }
    }
    v.send(Message::binary(vec![1])).await.unwrap();
    assert_eq!(next_binary(&mut a).await, [1]);

    // The agent stops reading, so it never answers; the viewer is told the session ended.
    assert_eq!(close_code(&mut v).await, Some(close::ENDED));
    s.stop().await;
}

#[tokio::test]
async fn a_new_viewer_replaces_the_old_one_once_the_agent_joins() {
    let s = start(scratch("replace")).await;
    let cookie = login(&s).await;
    let (mut control, machine, _) = enrolled(&s, &cookie).await;

    let mut v1 = viewer(&s, &cookie, &format!("machine={machine}")).await;
    let mut a1 = join(&s, &mut control).await;
    let mut v2 = viewer(&s, &cookie, &format!("machine={machine}")).await;
    let ServerToAgent::Connect { session, .. } = agent_msg(&mut control).await else {
        panic!()
    };

    // The agent has not joined the second session, so the first still works.
    v1.send(Message::binary(vec![9])).await.unwrap();
    assert_eq!(next_binary(&mut a1).await, [9]);

    let mut a2 = ws_open(&s, &format!("/ws/relay/{session}"), &[])
        .await
        .unwrap();
    assert_eq!(close_code(&mut v1).await, Some(close::REPLACED));
    assert_eq!(close_code(&mut a1).await, Some(close::REPLACED));
    v2.send(Message::binary(vec![5])).await.unwrap();
    assert_eq!(next_binary(&mut a2).await, [5]);
    s.stop().await;
}

#[tokio::test]
async fn offline_and_unanswered_machines() {
    let s = start(scratch("offline")).await;
    let cookie = login(&s).await;
    let (control, machine, _) = enrolled(&s, &cookie).await;
    drop(control);
    for _ in 0..50 {
        if api(&s, "GET", "/api/machines", &cookie).await.json()[0]["online"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut v = viewer(&s, &cookie, &format!("machine={machine}")).await;
    assert_eq!(close_code(&mut v).await, Some(close::MACHINE_OFFLINE));
    let mut v = viewer(&s, &cookie, "assist=4321").await;
    assert_eq!(close_code(&mut v).await, Some(close::MACHINE_OFFLINE));
    let mut v = viewer(&s, &cookie, "machine=nonsense").await;
    assert_eq!(close_code(&mut v).await, Some(close::NOT_ALLOWED));
    s.stop().await;
}

#[tokio::test]
async fn session_tokens_work_once() {
    let s = start(scratch("reuse")).await;
    let cookie = login(&s).await;
    let (mut control, machine, _) = enrolled(&s, &cookie).await;
    let _v = viewer(&s, &cookie, &format!("machine={machine}")).await;
    let ServerToAgent::Connect { session, .. } = agent_msg(&mut control).await else {
        panic!()
    };
    let path = format!("/ws/relay/{session}");
    let _first = ws_open(&s, &path, &[]).await.unwrap();
    assert!(
        matches!(ws_open(&s, &path, &[]).await, Err(tungstenite::Error::Http(r)) if r.status() == 404)
    );
    let unknown = format!("/ws/relay/{}", "0".repeat(32));
    assert!(ws_open(&s, &unknown, &[]).await.is_err());
    s.stop().await;
}

#[tokio::test]
async fn assist_numbers_are_unique_and_freed() {
    let s = start(scratch("assist")).await;
    let cookie = login(&s).await;
    let hello = Message::text(to_json(&AgentToServer::Assist {
        name: "pc".into(),
        os: "Windows".into(),
        version: "0.1.0".into(),
    }));
    let mut agents = Vec::new();
    for _ in 0..3 {
        let (mut ws, _) = agent_open(&s).await;
        ws.send(hello.clone()).await.unwrap();
        let ServerToAgent::AssistReady { number } = agent_msg(&mut ws).await else {
            panic!()
        };
        assert!(number.len() == 4 && number.bytes().all(|b| b.is_ascii_digit()));
        agents.push((number, ws));
    }
    let mut numbers: Vec<_> = agents.iter().map(|(n, _)| n.clone()).collect();
    numbers.sort();
    numbers.dedup();
    assert_eq!(numbers.len(), 3);

    let (number, mut control) = agents.remove(1);
    let mut v = viewer(&s, &cookie, &format!("assist={number}")).await;
    let mut a = join(&s, &mut control).await;
    v.send(Message::binary(vec![4])).await.unwrap();
    assert_eq!(next_binary(&mut a).await, [4]);
    let audit = api(&s, "GET", "/api/audit?limit=1", &cookie).await.json();
    assert_eq!(
        (
            audit[0]["event"].clone(),
            audit[0]["machine"].clone(),
            audit[0]["name"].clone()
        ),
        ("viewer_connected".into(), "assist".into(), "pc".into())
    );

    drop(control);
    for _ in 0..50 {
        let mut v = viewer(&s, &cookie, &format!("assist={number}")).await;
        if close_code(&mut v).await == Some(close::MACHINE_OFFLINE) {
            return s.stop().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the routing number was not freed");
}

#[tokio::test]
async fn oversized_control_message_is_refused() {
    let s = start(scratch("big")).await;
    let (mut ws, _) = agent_open(&s).await;
    let junk = format!(
        r#"{{"t":"assist","name":"{}","os":"x","version":"1"}}"#,
        "a".repeat(MAX_CONTROL)
    );
    let _ = ws.send(Message::text(junk)).await;
    loop {
        match timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("connection stayed open")
        {
            Some(Ok(Message::Text(t))) => {
                // This reply means the socket's own limit tripped; a parse failure would say "malformed message".
                let m: ServerToAgent = parse_control(t.as_bytes()).unwrap();
                assert!(
                    matches!(&m, ServerToAgent::Error { message, .. } if message == "expected a text message"),
                    "{m:?}"
                );
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
            Some(Ok(_)) => {}
        }
    }
    s.stop().await;
}

#[tokio::test]
async fn shutdown_waits_for_sockets_to_close() {
    let s = start(scratch("shutdown")).await;
    let cookie = login(&s).await;
    let (mut control, machine, _) = enrolled(&s, &cookie).await;
    let mut v = viewer(&s, &cookie, &format!("machine={machine}")).await;
    let mut a = join(&s, &mut control).await;
    v.send(Message::binary(vec![1])).await.unwrap();
    assert_eq!(next_binary(&mut a).await, [1]);

    // No client reads, so none answers the close frame, and the server waits out its close timeout.
    let started = std::time::Instant::now();
    s.stop().await;
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "{:?}",
        started.elapsed()
    );
    for ws in [&mut v, &mut a, &mut control] {
        assert_eq!(close_code(ws).await, Some(close::ENDED));
    }
}

#[tokio::test]
async fn static_files_carry_security_headers() {
    let dir = scratch("static");
    std::fs::write(dir.join("web/index.html"), "<p>hi").unwrap();
    std::fs::write(dir.join("web/a.wasm"), b"\0asm").unwrap();
    let s = start(dir).await;
    for (path, ty) in [("/", "text/html"), ("/a.wasm", "application/wasm")] {
        let r = http(s.addr, "GET", path, &[], "").await;
        assert_eq!(r.status, 200, "{path}");
        assert!(r.header("content-type").unwrap().starts_with(ty), "{path}");
        assert_eq!(r.header("cache-control"), Some("no-cache"));
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(r.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(r.header("cross-origin-opener-policy"), Some("same-origin"));
        assert!(
            r.header("content-security-policy")
                .unwrap()
                .contains("script-src 'self' 'wasm-unsafe-eval'")
        );
    }
    let r = http(s.addr, "GET", "/../etc/passwd", &[], "").await;
    assert_eq!(r.status, 404);
    assert!(r.header("content-security-policy").is_some());
    s.stop().await;
}

#[tokio::test]
async fn removing_a_machine_drops_it() {
    let s = start(scratch("remove")).await;
    let cookie = login(&s).await;
    let (mut control, machine, _) = enrolled(&s, &cookie).await;
    assert_eq!(
        api(&s, "DELETE", &format!("/api/machines/{machine}"), &cookie)
            .await
            .status,
        204
    );
    assert_eq!(close_code(&mut control).await, Some(close::ENDED));
    assert_eq!(
        api(&s, "GET", "/api/machines", &cookie)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        api(&s, "DELETE", &format!("/api/machines/{machine}"), &cookie)
            .await
            .status,
        404
    );
    s.stop().await;
}
