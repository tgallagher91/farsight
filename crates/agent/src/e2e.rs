//! Whole sessions in one process: the agent's network code and the fake platform against
//! a stand-in server on loopback, with a viewer made from farsight-proto.

use super::*;
use crate::platform::Answer;
use farsight_proto::msg::{AgentToViewer, FileChunk, Monitor, Payload, Scope, ViewerToAgent as V};
use farsight_proto::{Opener, Password, Sealer, ViewerStart, close, handshake::Mode, keys};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

type Srv = WebSocketStream<TcpStream>;

const WAIT: Duration = Duration::from_secs(20);

/// The fake platform reads process-wide variables, so these tests take turns.
static ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Env {
    _turn: tokio::sync::MutexGuard<'static, ()>,
    log: PathBuf,
    files: PathBuf,
}

async fn env(answer: &str) -> Env {
    let turn = ENV.lock().await;
    let dir = std::env::temp_dir().join(format!("farsight-e2e-{}", keys::new_token()));
    std::fs::create_dir_all(&dir).unwrap();
    let (log, files) = (dir.join("input.jsonl"), dir.join("files"));
    // SAFETY: only these tests read the variables, and they hold `ENV` while they run.
    unsafe {
        std::env::set_var("FARSIGHT_FAKE_LOG", &log);
        std::env::set_var("FARSIGHT_FAKE_FILES", &files);
        std::env::set_var("FARSIGHT_FAKE_ANSWER", answer);
    }
    Env {
        _turn: turn,
        log,
        files,
    }
}

impl Env {
    fn input(&self) -> Vec<V> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Waits until the input log satisfies `ok`.
    async fn input_until(&self, ok: impl Fn(&[V]) -> bool) -> Vec<V> {
        let end = Instant::now() + WAIT;
        loop {
            let lines = self.input();
            if ok(&lines) || Instant::now() > end {
                return lines;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn accept(l: &TcpListener) -> (String, Srv) {
    let (tcp, _) = tokio::time::timeout(WAIT, l.accept())
        .await
        .unwrap()
        .unwrap();
    let mut path = String::new();
    let ws = accept_hdr_async(tcp, |req: &Request, resp: Response| {
        path = req.uri().to_string();
        Ok(resp)
    })
    .await
    .unwrap();
    (path, ws)
}

async fn recv_text(ws: &mut Srv) -> String {
    loop {
        match tokio::time::timeout(WAIT, ws.next()).await.unwrap() {
            Some(Ok(Message::Text(t))) => return t.to_string(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("expected text, got {other:?}"),
        }
    }
}

/// A stand-in for the server: the control connection and a listener for relays.
struct Server {
    l: TcpListener,
    ctl: Srv,
}

impl Server {
    async fn bind() -> (TcpListener, String) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        (l, origin)
    }

    /// Accepts the agent's control connection and answers its first message with `reply`.
    async fn control(
        l: TcpListener,
        reply: impl FnOnce(AgentToServer, &[u8; 32]) -> ServerToAgent,
    ) -> Server {
        let (path, mut ctl) = accept(&l).await;
        assert_eq!(path, "/ws/agent");
        let nonce = farsight_proto::random_bytes();
        let challenge = to_json(&ServerToAgent::Challenge { nonce });
        ctl.send(Message::text(challenge)).await.unwrap();
        let first = parse_control(recv_text(&mut ctl).await.as_bytes()).unwrap();
        let reply = reply(first, &nonce);
        ctl.send(Message::text(to_json(&reply))).await.unwrap();
        Server { l, ctl }
    }

    /// Asks the agent to open a relay and returns the server's end of it.
    async fn relay(&mut self) -> Srv {
        let session = keys::new_token();
        let connect = ServerToAgent::Connect {
            session: session.clone(),
            operator: "Operator".into(),
        };
        self.ctl
            .send(Message::text(to_json(&connect)))
            .await
            .unwrap();
        let (path, ws) = accept(&self.l).await;
        assert_eq!(path, format!("/ws/relay/{session}"));
        ws
    }
}

struct Unattended {
    server: Server,
    machine: String,
    key: String,
    /// Stops the agent, as the service does. Dropping it stops it too.
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    /// Ends when the agent has stopped.
    stopped: tokio::task::JoinHandle<()>,
}

async fn unattended(scope: Scope) -> Unattended {
    let (l, origin) = Server::bind().await;
    let identity = keys::new_signing_key();
    let public = identity.verifying_key().to_bytes();
    let machine = keys::new_token();
    let key = keys::normalize_access_key(&keys::new_access_key()).unwrap();
    use base64::{Engine, engine::general_purpose::STANDARD};
    let config = Config {
        server: origin.clone(),
        machine: machine.clone(),
        name: "Front desk".into(),
        identity: STANDARD.encode(identity.to_bytes()),
        access_key: key.clone(),
        scope,
    };
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let stopped = tokio::spawn(run_unattended(config, async {
        let _ = stop_rx.await;
    }));
    let server = Server::control(l, |first, nonce| match first {
        AgentToServer::Hello {
            machine: m,
            name,
            sig,
            ..
        } => {
            assert_eq!(m, machine);
            // The enrolled name, not this computer's.
            assert_eq!(name, "Front desk");
            assert!(keys::verify_auth(&public, nonce, &origin, &sig));
            ServerToAgent::Welcome { machine: m }
        }
        other => panic!("expected hello, got {other:?}"),
    })
    .await;
    Unattended {
        server,
        machine,
        key,
        stop: Some(stop),
        stopped,
    }
}

#[derive(Debug)]
enum Rec {
    Json(AgentToViewer),
    Video {
        frame: u32,
        key: bool,
        size: (u16, u16),
    },
    Shape,
    Closed(Option<u16>),
}

struct Viewer {
    ws: Srv,
    sealer: Sealer,
    opener: Opener,
}

async fn recv_bin(ws: &mut Srv) -> Result<Vec<u8>, Option<u16>> {
    loop {
        match tokio::time::timeout(WAIT, ws.next()).await.unwrap() {
            Some(Ok(Message::Binary(b))) => return Ok(b.into()),
            Some(Ok(Message::Close(f))) => return Err(f.map(|f| f.code.into())),
            Some(Ok(_)) => {}
            _ => return Err(None),
        }
    }
}

impl Viewer {
    /// Runs the viewer's handshake; on failure, the close code the agent sent.
    async fn connect(
        mut ws: Srv,
        mode: Mode,
        target: &str,
        password: &str,
    ) -> Result<Viewer, Option<u16>> {
        let password = Password::new(mode, password).unwrap();
        let (start, m1) = ViewerStart::new(mode, target, &password);
        ws.send(Message::binary(m1)).await.unwrap();
        let m2 = recv_bin(&mut ws).await?;
        let (confirm, confirm_a) = start.receive(&m2).unwrap();
        ws.send(Message::binary(confirm_a)).await.unwrap();
        let confirm_b = recv_bin(&mut ws).await?;
        let (sealer, opener) = confirm.receive(&confirm_b).unwrap();
        let mut v = Viewer { ws, sealer, opener };
        v.send(V::Hello {}).await;
        Ok(v)
    }

    async fn send(&mut self, m: V) {
        self.record(&Payload::Json(m).encode()).await;
    }

    async fn chunk(&mut self, id: u32, data: &[u8]) {
        self.record(&Payload::<V>::File(FileChunk { id, data }).encode())
            .await;
    }

    async fn record(&mut self, plain: &[u8]) {
        let sealed = self.sealer.seal(plain).unwrap();
        self.ws.send(Message::binary(sealed)).await.unwrap();
    }

    async fn next(&mut self) -> Rec {
        match recv_bin(&mut self.ws).await {
            Err(code) => Rec::Closed(code),
            Ok(sealed) => {
                let plain = self.opener.open(&sealed).unwrap();
                match Payload::<AgentToViewer>::decode(&plain).unwrap() {
                    Payload::Json(m) => Rec::Json(m),
                    Payload::Video(v) => Rec::Video {
                        frame: v.frame,
                        key: v.key,
                        size: (v.width, v.height),
                    },
                    Payload::Cursor(_) => Rec::Shape,
                    Payload::File(_) => panic!("file chunk from the agent"),
                }
            }
        }
    }

    /// The next message other than video and pointer updates; acks every frame.
    async fn json(&mut self) -> AgentToViewer {
        loop {
            match self.next().await {
                Rec::Json(AgentToViewer::Cursor { .. }) | Rec::Shape => {}
                Rec::Json(m) => return m,
                Rec::Video { frame, .. } => self.send(V::Ack { frame }).await,
                Rec::Closed(code) => panic!("closed with {code:?}"),
            }
        }
    }

    /// The next video frame, acked.
    async fn video(&mut self) -> (bool, (u16, u16)) {
        loop {
            match self.next().await {
                Rec::Video { frame, key, size } => {
                    self.send(V::Ack { frame }).await;
                    return (key, size);
                }
                Rec::Closed(code) => panic!("closed with {code:?}"),
                _ => {}
            }
        }
    }

    /// Everything but video and pointer updates until the agent closes, and the close code.
    async fn until_closed(&mut self) -> (Vec<AgentToViewer>, Option<u16>) {
        let mut seen = Vec::new();
        loop {
            match self.next().await {
                Rec::Json(AgentToViewer::Cursor { .. }) | Rec::Shape => {}
                Rec::Json(m) => seen.push(m),
                Rec::Video { frame, .. } => self.send(V::Ack { frame }).await,
                Rec::Closed(code) => return (seen, code),
            }
        }
    }
}

const ALL: Scope = Scope {
    control: true,
    clipboard: true,
    files: true,
};
const NONE: Scope = Scope {
    control: false,
    clipboard: false,
    files: false,
};

impl Unattended {
    async fn viewer(&mut self) -> Result<Viewer, Option<u16>> {
        let ws = self.server.relay().await;
        Viewer::connect(ws, Mode::Unattended, &self.machine, &self.key).await
    }

    async fn wrong_viewer(&mut self) -> Result<Viewer, Option<u16>> {
        let ws = self.server.relay().await;
        let wrong = keys::new_access_key();
        Viewer::connect(ws, Mode::Unattended, &self.machine, &wrong).await
    }
}

fn sizes(monitors: &[Monitor]) -> Vec<(u32, u32)> {
    monitors.iter().map(|m| (m.width, m.height)).collect()
}

#[tokio::test]
async fn unattended_session_flow() {
    let env = env("decline").await;
    let mut agent = unattended(ALL).await;
    let mut v = agent.viewer().await.unwrap();
    let AgentToViewer::Ready {
        scope,
        monitors,
        active,
        ..
    } = v.json().await
    else {
        panic!("expected ready");
    };
    assert_eq!((scope, active), (ALL, 0));
    assert_eq!(sizes(&monitors), [(1280, 720), (1001, 601)]);
    assert_eq!(v.video().await, (true, (1280, 720)));
    assert!(!v.video().await.0);

    // Another monitor, at an odd size, starts with a keyframe.
    v.send(V::Monitor { id: 1 }).await;
    let AgentToViewer::Monitors { active: 1, .. } = v.json().await else {
        panic!("expected monitors");
    };
    assert_eq!(v.video().await, (true, (1001, 601)));
    v.send(V::Keyframe {}).await;

    v.send(V::Key {
        code: "KeyA".into(),
        down: true,
    })
    .await;
    v.send(V::Mouse {
        monitor: 1,
        x: 5000,
        y: -3,
    })
    .await;
    v.send(V::Key {
        code: "KeyA".into(),
        down: false,
    })
    .await;
    // The fake UI hands clipboard text straight back as a change at the machine.
    v.send(V::Clipboard {
        text: "hello".into(),
    })
    .await;
    assert_eq!(
        v.json().await,
        AgentToViewer::Clipboard {
            text: "hello".into()
        }
    );
    v.send(V::Bye {}).await;
    let (seen, code) = v.until_closed().await;
    assert_eq!(
        (seen, code),
        (vec![AgentToViewer::Bye {}], Some(close::ENDED))
    );
    assert_eq!(
        env.input(),
        [
            V::Key {
                code: "KeyA".into(),
                down: true
            },
            V::Mouse {
                monitor: 1,
                x: 1000,
                y: 0
            },
            V::Key {
                code: "KeyA".into(),
                down: false
            },
        ]
    );
}

#[tokio::test]
async fn scope_is_enforced() {
    let env = env("decline").await;
    let mut agent = unattended(NONE).await;
    let mut v = agent.viewer().await.unwrap();
    let AgentToViewer::Ready { scope, .. } = v.json().await else {
        panic!("expected ready");
    };
    assert_eq!(scope, NONE);
    v.send(V::Key {
        code: "KeyA".into(),
        down: true,
    })
    .await;
    v.send(V::Button {
        button: 0,
        down: true,
    })
    .await;
    v.send(V::Cad {}).await;
    v.send(V::Clipboard { text: "in".into() }).await;
    v.send(V::FileBegin {
        id: 1,
        name: "a".into(),
        size: 1,
    })
    .await;
    v.chunk(1, b"a").await;
    v.send(V::Bye {}).await;
    let (seen, code) = v.until_closed().await;
    assert_eq!(code, Some(close::ENDED));
    assert_eq!(
        seen,
        [
            AgentToViewer::FileDone { id: 1, ok: false },
            AgentToViewer::Bye {}
        ]
    );
    assert_eq!(env.input(), []);
}

#[tokio::test]
async fn wrong_keys_fail_and_pause() {
    let _env = env("decline").await;
    let mut agent = unattended(ALL).await;
    for _ in 0..5 {
        // The agent sends message 2 and closes after a wrong confirm_a.
        assert_eq!(
            agent.wrong_viewer().await.err(),
            Some(Some(close::NOT_ALLOWED))
        );
    }
    // Paused: even the right key is refused before message 2.
    assert_eq!(agent.viewer().await.err(), Some(Some(close::NOT_ALLOWED)));
}

#[tokio::test]
async fn a_newer_authenticated_viewer_replaces_the_session() {
    let env = env("decline").await;
    let mut agent = unattended(ALL).await;
    let mut a = agent.viewer().await.unwrap();
    assert!(matches!(a.json().await, AgentToViewer::Ready { .. }));
    a.video().await;
    a.send(V::Key {
        code: "ShiftLeft".into(),
        down: true,
    })
    .await;

    // A viewer with the wrong key does not disturb it.
    assert!(agent.wrong_viewer().await.is_err());
    a.send(V::Keyframe {}).await;
    a.video().await;
    let (key, _) = loop {
        let v = a.video().await;
        if v.0 {
            break v;
        }
    };
    assert!(key);

    let mut b = agent.viewer().await.unwrap();
    let (seen, code) = a.until_closed().await;
    assert_eq!(
        (seen, code),
        (vec![AgentToViewer::Bye {}], Some(close::REPLACED))
    );
    assert!(matches!(b.json().await, AgentToViewer::Ready { .. }));
    // The old session released what it held before the new one started.
    assert_eq!(
        env.input(),
        [
            V::Key {
                code: "ShiftLeft".into(),
                down: true
            },
            V::Key {
                code: "ShiftLeft".into(),
                down: false
            },
        ]
    );
}

#[tokio::test]
async fn a_dropped_viewer_releases_input() {
    let env = env("decline").await;
    let mut agent = unattended(ALL).await;
    let mut v = agent.viewer().await.unwrap();
    assert!(matches!(v.json().await, AgentToViewer::Ready { .. }));
    v.send(V::Key {
        code: "ControlLeft".into(),
        down: true,
    })
    .await;
    v.send(V::Button {
        button: 2,
        down: true,
    })
    .await;
    drop(v);
    let input = env.input_until(|l| l.len() >= 4).await;
    assert_eq!(
        input,
        [
            V::Key {
                code: "ControlLeft".into(),
                down: true
            },
            V::Button {
                button: 2,
                down: true
            },
            V::Key {
                code: "ControlLeft".into(),
                down: false
            },
            V::Button {
                button: 2,
                down: false
            },
        ]
    );
}

#[tokio::test]
async fn stopping_the_agent_releases_input_and_ends_the_session() {
    let env = env("decline").await;
    let mut agent = unattended(ALL).await;
    let mut v = agent.viewer().await.unwrap();
    assert!(matches!(v.json().await, AgentToViewer::Ready { .. }));
    let shift = |down| V::Key {
        code: "ShiftLeft".into(),
        down,
    };
    let left = |down| V::Button { button: 0, down };
    v.send(shift(true)).await;
    v.send(left(true)).await;
    env.input_until(|l| l.len() >= 2).await;
    let _ = agent.stop.take().unwrap().send(());
    tokio::time::timeout(WAIT, &mut agent.stopped)
        .await
        .expect("the agent stops")
        .unwrap();
    // Let go before run_unattended returned, and the viewer was told.
    assert_eq!(
        env.input(),
        [shift(true), left(true), shift(false), left(false)]
    );
    // No bye, so the viewer reconnects as after a lost link.
    let (seen, code) = v.until_closed().await;
    assert!(!seen.contains(&AgentToViewer::Bye {}), "{seen:?}");
    assert_eq!(code, Some(close::ENDED));
}

#[tokio::test]
async fn after_its_close_the_agent_waits_for_the_other_side() {
    use tokio::io::AsyncWriteExt;
    let _env = env("decline").await;
    let mut agent = unattended(ALL).await;
    let mut v = agent.viewer().await.unwrap();
    assert!(matches!(v.json().await, AgentToViewer::Ready { .. }));
    // A record that does not decrypt ends the session; the viewer, not knowing yet, keeps
    // sending, as it acknowledges frames.
    v.ws.send(Message::binary(vec![0u8; 64])).await.unwrap();
    for _ in 0..20 {
        let sealed = v
            .sealer
            .seal(&Payload::Json(V::Keyframe {}).encode())
            .unwrap();
        v.ws.send(Message::binary(sealed)).await.unwrap();
    }
    // The agent's bye and close are here, unanswered. An agent that dropped its socket
    // now, with those messages unread, would reset the connection, and a relay writing
    // to it would end the relay before passing the bye on.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let open = v.ws.get_mut().write_all(&[0x81]).await.is_ok();
    assert!(
        open,
        "the agent closed its socket before the other side did"
    );
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Sends a file as a viewer should: at most 2 MiB ahead of the agent's acks.
async fn send_file(v: &mut Viewer, id: u32, data: &[u8], hash: &str) -> Vec<AgentToViewer> {
    const WINDOW: usize = 2 * 1024 * 1024;
    v.send(V::FileBegin {
        id,
        name: "../report.pdf".into(),
        size: data.len() as u64,
    })
    .await;
    let mut seen = Vec::new();
    let mut acked = 0;
    for (i, c) in data.chunks(farsight_proto::FILE_CHUNK).enumerate() {
        while i * farsight_proto::FILE_CHUNK - acked >= WINDOW {
            let m = v.json().await;
            if let AgentToViewer::FileAck { received, .. } = m {
                acked = received as usize;
            }
            seen.push(m);
        }
        v.chunk(id, c).await;
    }
    v.send(V::FileEnd {
        id,
        sha256: hash.into(),
    })
    .await;
    loop {
        let m = v.json().await;
        let done = matches!(m, AgentToViewer::FileDone { .. });
        seen.push(m);
        if done {
            return seen;
        }
    }
}

#[tokio::test]
async fn files_arrive_with_acks_and_hash_checks() {
    let env = env("decline").await;
    let mut agent = unattended(ALL).await;
    let mut v = agent.viewer().await.unwrap();
    assert!(matches!(v.json().await, AgentToViewer::Ready { .. }));
    // Several times what the UI channel holds.
    let data: Vec<u8> = (0..6_500_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let n = data.len() as u64;
    let seen = send_file(&mut v, 1, &data, &sha256(&data)).await;
    let mib = 1024 * 1024;
    let mut want: Vec<_> = (1..=6)
        .map(|k| AgentToViewer::FileAck {
            id: 1,
            received: k * mib,
        })
        .collect();
    want.push(AgentToViewer::FileAck { id: 1, received: n });
    want.push(AgentToViewer::FileDone { id: 1, ok: true });
    assert_eq!(seen, want);
    assert_eq!(std::fs::read(env.files.join("report.pdf")).unwrap(), data);

    let seen = send_file(&mut v, 2, b"abc", &sha256(b"abd")).await;
    assert_eq!(
        seen.last(),
        Some(&AgentToViewer::FileDone { id: 2, ok: false })
    );
    assert_eq!(std::fs::read_dir(&env.files).unwrap().count(), 1);
}

#[tokio::test]
async fn a_cancelled_file_is_removed() {
    let env = env("decline").await;
    let mut agent = unattended(ALL).await;
    let mut v = agent.viewer().await.unwrap();
    assert!(matches!(v.json().await, AgentToViewer::Ready { .. }));
    v.send(V::FileBegin {
        id: 3,
        name: "big".into(),
        size: 300_000,
    })
    .await;
    v.chunk(3, &[1; 1000]).await;
    let count = || std::fs::read_dir(&env.files).map_or(0, |d| d.count());
    let end = Instant::now() + WAIT;
    while count() == 0 && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(count(), 1);
    v.send(V::FileCancel { id: 3 }).await;
    while count() > 0 && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(count(), 0);
    // The id is free again.
    let seen = send_file(&mut v, 3, b"again", &sha256(b"again")).await;
    assert_eq!(
        seen.last(),
        Some(&AgentToViewer::FileDone { id: 3, ok: true })
    );
}

/// The test plays the UI.
struct Ui {
    rx: mpsc::Receiver<ToUi>,
    tx: mpsc::Sender<FromUi>,
    /// Every code shown so far.
    codes: Vec<String>,
}

impl Ui {
    /// The next UI message for which `pick` returns something.
    async fn wait<T>(&mut self, mut pick: impl FnMut(&ToUi) -> Option<T>) -> T {
        loop {
            let m = tokio::time::timeout(WAIT, self.rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let ToUi::Code(CodeState::Ready(c)) = &m {
                self.codes.push(c.clone());
            }
            if let Some(t) = pick(&m) {
                return t;
            }
        }
    }

    /// Waits for a code other than `old`.
    async fn new_code(&mut self, old: Option<&str>) -> String {
        if let Some(c) = self.codes.last().filter(|c| Some(c.as_str()) != old) {
            return c.clone();
        }
        self.wait(|m| match m {
            ToUi::Code(CodeState::Ready(c)) if Some(c.as_str()) != old => Some(c.clone()),
            _ => None,
        })
        .await
    }
}

#[tokio::test]
async fn assist_asks_first_and_ends_on_disconnect() {
    let env = env("decline").await;
    let (l, origin) = Server::bind().await;
    let (to_ui, rx) = mpsc::channel(64);
    let (tx, from_ui) = mpsc::channel(64);
    let mut ui = Ui {
        rx,
        tx,
        codes: Vec::new(),
    };
    tokio::spawn(run_assist(
        origin.clone(),
        UiLink {
            tx: to_ui,
            rx: from_ui,
        },
    ));
    let mut server = Server::control(l, |first, _| {
        assert!(matches!(first, AgentToServer::Assist { .. }), "{first:?}");
        ServerToAgent::AssistReady {
            number: "0042".into(),
        }
    })
    .await;
    let code = ui.new_code(None).await;
    let (number, secret) = keys::split_assist_code(&code).unwrap();
    assert_eq!(number, "0042");

    let ws = server.relay().await;
    let mut v = Viewer::connect(ws, Mode::Assist, "0042", &secret)
        .await
        .unwrap();
    assert_eq!(v.json().await, AgentToViewer::Waiting {});
    let (operator, asked) = ui
        .wait(|m| match m {
            ToUi::Ask { operator, server } => Some((operator.clone(), server.clone())),
            _ => None,
        })
        .await;
    assert_eq!((operator.as_str(), asked), ("Operator", origin.clone()));
    // Nothing is captured before the answer.
    let early = tokio::time::timeout(Duration::from_millis(300), v.next()).await;
    assert!(early.is_err(), "{early:?}");
    // The code was used up.
    let next_code = ui.new_code(Some(&code)).await;
    assert_ne!(next_code, code);

    ui.tx.send(FromUi::Answer(Answer::ViewOnly)).await.unwrap();
    let AgentToViewer::Ready { scope, .. } = v.json().await else {
        panic!("expected ready");
    };
    assert_eq!(scope, NONE);
    let control = ui
        .wait(|m| match m {
            ToUi::SessionStarted { control, .. } => Some(*control),
            _ => None,
        })
        .await;
    assert!(!control);
    v.video().await;
    v.send(V::Key {
        code: "KeyA".into(),
        down: true,
    })
    .await;
    ui.tx.send(FromUi::Disconnect).await.unwrap();
    let (seen, close_code) = v.until_closed().await;
    assert_eq!(
        (seen, close_code),
        (vec![AgentToViewer::Bye {}], Some(close::ENDED))
    );
    ui.wait(|m| matches!(m, ToUi::SessionEnded).then_some(()))
        .await;
    assert_eq!(env.input(), []);

    // Declining.
    let (_, secret) = keys::split_assist_code(&next_code).unwrap();
    let ws = server.relay().await;
    let mut v = Viewer::connect(ws, Mode::Assist, "0042", &secret)
        .await
        .unwrap();
    assert_eq!(v.json().await, AgentToViewer::Waiting {});
    ui.wait(|m| matches!(m, ToUi::Ask { .. }).then_some(()))
        .await;
    ui.tx.send(FromUi::Answer(Answer::Decline)).await.unwrap();
    let (seen, close_code) = v.until_closed().await;
    assert_eq!(
        (seen, close_code),
        (
            vec![AgentToViewer::Denied {}, AgentToViewer::Bye {}],
            Some(close::NOT_ALLOWED)
        )
    );

    // The person closes the assist window: the viewer is told the session ended.
    let code = ui.new_code(Some(&next_code)).await;
    let (_, secret) = keys::split_assist_code(&code).unwrap();
    let ws = server.relay().await;
    let mut v = Viewer::connect(ws, Mode::Assist, "0042", &secret)
        .await
        .unwrap();
    assert_eq!(v.json().await, AgentToViewer::Waiting {});
    ui.wait(|m| matches!(m, ToUi::Ask { .. }).then_some(()))
        .await;
    ui.tx.send(FromUi::Answer(Answer::ViewOnly)).await.unwrap();
    assert!(matches!(v.json().await, AgentToViewer::Ready { .. }));
    v.video().await;
    // Only the UI's sending side goes, so the session can still write to the UI.
    drop(ui.tx);
    let (seen, close_code) = v.until_closed().await;
    assert_eq!(
        (seen, close_code),
        (vec![AgentToViewer::Bye {}], Some(close::ENDED))
    );
}

#[tokio::test]
async fn enrolment_signs_for_this_server() {
    let (l, origin) = Server::bind().await;
    let key = keys::new_signing_key();
    let token = keys::new_token();
    let machine = keys::new_token();
    let enrolled = tokio::spawn({
        let (origin, key, token) = (origin.clone(), key.clone(), token.clone());
        async move { enroll(&format!("{origin}/"), &token, &key, "desk").await }
    });
    let _server = Server::control(l, |first, nonce| match first {
        AgentToServer::Enroll {
            token: t,
            public_key,
            name,
            sig,
            ..
        } => {
            assert_eq!((t, name.as_str()), (token, "desk"));
            assert_eq!(public_key, key.verifying_key().to_bytes());
            assert!(keys::verify_auth(&public_key, nonce, &origin, &sig));
            ServerToAgent::Welcome {
                machine: machine.clone(),
            }
        }
        other => panic!("expected enroll, got {other:?}"),
    })
    .await;
    assert_eq!(enrolled.await.unwrap(), Ok(machine));
}

#[test]
fn the_fake_screen_shows_known_colours() {
    let mut screen = crate::fake::Screen::new();
    screen.select(1);
    let mut seen = None;
    let update = screen.next(Duration::ZERO, &mut |f| {
        let px = |x: u32, y: u32| {
            let i = y as usize * f.stride + x as usize * 4;
            [f.bgra[i + 2], f.bgra[i + 1], f.bgra[i]]
        };
        seen = Some((
            (f.width, f.height),
            [
                px(0, 0),
                px(1000, 0),
                px(0, 600),
                px(1000, 600),
                px(500, 40),
                px(0, 300),
                px(404, 580),
                px(596, 580),
            ],
        ));
    });
    let (size, colours) = seen.unwrap();
    assert_eq!(size, (1001, 601));
    assert_eq!(
        colours,
        [
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [255, 255, 255],
            [128; 3],
            [0; 3],
            [64; 3],
            [64, 192, 192]
        ]
    );
    assert_eq!(update.monitors.map(|m| m.1), Some(1));
    assert!(update.shape.is_some_and(|s| s.rgba.len() == 8 * 8 * 4));
}

#[tokio::test]
async fn the_control_connection_answers_pings_and_refuses_messages_out_of_order() {
    let _env = env("decline").await;
    let mut agent = unattended(ALL).await;
    let ctl = &mut agent.server.ctl;
    ctl.send(Message::Ping(b"x".to_vec().into())).await.unwrap();
    loop {
        match tokio::time::timeout(WAIT, ctl.next()).await.unwrap() {
            Some(Ok(Message::Pong(p))) if &p[..] == b"x" => break,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("expected a pong, got {other:?}"),
        }
    }
    // A second welcome is out of order: the agent drops the connection and comes back.
    let welcome = ServerToAgent::Welcome {
        machine: agent.machine.clone(),
    };
    ctl.send(Message::text(to_json(&welcome))).await.unwrap();
    let (path, _again) = accept(&agent.server.l).await;
    assert_eq!(path, "/ws/agent");
}

#[tokio::test]
async fn a_stalled_viewer_cannot_hold_the_machine() {
    let env = env("decline").await;
    let (l, origin) = Server::bind().await;
    let (to_ui, rx) = mpsc::channel(1024);
    let (tx, from_ui) = mpsc::channel(1024);
    let mut ui = Ui {
        rx,
        tx,
        codes: Vec::new(),
    };
    tokio::spawn(run_assist(
        origin.clone(),
        UiLink {
            tx: to_ui,
            rx: from_ui,
        },
    ));
    let mut server = Server::control(l, |_, _| ServerToAgent::AssistReady {
        number: "0042".into(),
    })
    .await;
    let (_, secret) = keys::split_assist_code(&ui.new_code(None).await).unwrap();
    let ws = server.relay().await;
    let mut v = Viewer::connect(ws, Mode::Assist, "0042", &secret)
        .await
        .unwrap();
    assert_eq!(v.json().await, AgentToViewer::Waiting {});
    ui.wait(|m| matches!(m, ToUi::Ask { .. }).then_some(()))
        .await;
    ui.tx.send(FromUi::Answer(Answer::Control)).await.unwrap();
    assert!(matches!(v.json().await, AgentToViewer::Ready { .. }));
    v.send(V::Key {
        code: "AltLeft".into(),
        down: true,
    })
    .await;
    env.input_until(|l| !l.is_empty()).await;
    // The viewer stops reading while the machine's clipboard changes a lot.
    for _ in 0..100 {
        ui.tx
            .send(FromUi::Clipboard("x".repeat(1 << 20)))
            .await
            .unwrap();
    }
    ui.tx.send(FromUi::Disconnect).await.unwrap();
    let start = Instant::now();
    ui.wait(|m| matches!(m, ToUi::SessionEnded).then_some(()))
        .await;
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(
        env.input(),
        [
            V::Key {
                code: "AltLeft".into(),
                down: true
            },
            V::Key {
                code: "AltLeft".into(),
                down: false
            },
        ]
    );
    drop(v);
}
