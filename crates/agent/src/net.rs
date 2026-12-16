//! The connection to the server: enrolment, the control connection and relays.
//!
//! TLS: on Windows, tokio-tungstenite is built with `native-tls` (Schannel). With no
//! connector given it builds `native_tls::TlsConnector::new()`, which verifies the
//! certificate chain and host name and requires TLS 1.2 or later. Elsewhere no TLS is
//! compiled in, so `wss://` fails instead of falling back to plain text, and only
//! `ws://` to this machine works.

use crate::config::Config;
use crate::platform::{self, CodeState, FromUi, ToUi, UiLink};
use crate::session::{self, Agent};
use farsight_proto::keys::{self, SigningKey};
use farsight_proto::msg::{AgentToServer, ServerToAgent, parse_control, to_json};
use farsight_proto::{MAX_CONTROL, MAX_FIELD, MAX_MESSAGE};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A control connection with no message for this long is dead.
const SILENCE: Duration = Duration::from_secs(60);
/// Our own pings, so a quiet but healthy connection is never silent that long.
const PING_EVERY: Duration = Duration::from_secs(25);
/// Shorter than the 15 s a relay session token lasts.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Checks and normalises a server address typed by a person: adds `https://`, drops a
/// path or trailing slash, and allows `http://` only for this machine itself.
pub fn parse_origin(input: &str) -> Result<String, String> {
    let input = input.trim();
    let (scheme, rest) = match input.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => ("https".to_string(), input),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let bad = || format!("not a server address: {input:?}");
    if authority.contains('@') || authority.is_empty() {
        return Err(bad());
    }
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => {
            let (h, after) = v6.split_once(']').ok_or_else(bad)?;
            if h.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(bad());
            }
            (format!("[{}]", h.to_ascii_lowercase()), after)
        }
        None => {
            let end = authority.find(':').unwrap_or(authority.len());
            let h = authority[..end].to_ascii_lowercase();
            let ok = h.split('.').all(|l| {
                !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
            if !ok {
                return Err(bad());
            }
            (h, &authority[end..])
        }
    };
    let port = match port {
        "" => None,
        p => {
            let n = p
                .strip_prefix(':')
                .filter(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|d| d.parse::<u16>().ok())
                .filter(|n| *n != 0)
                .ok_or_else(bad)?;
            Some(n)
        }
    };
    let default = match scheme.as_str() {
        "https" => 443,
        "http" if is_loopback(&host) => 80,
        "http" => {
            return Err(format!(
                "http:// is only allowed for this machine: {input:?}"
            ));
        }
        _ => return Err(bad()),
    };
    Ok(match port.filter(|p| *p != default) {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    })
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host == "[::1]"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Opens `path` on the server `origin`, which is checked again here because a
/// configuration file is another input.
async fn connect(origin: &str, path: &str, max: usize) -> Result<Ws, String> {
    if parse_origin(origin).as_deref() != Ok(origin) {
        return Err(format!("not a server origin: {origin:?}"));
    }
    let url = match origin.strip_prefix("https://") {
        Some(rest) => format!("wss://{rest}{path}"),
        None => format!("ws://{}{path}", &origin["http://".len()..]),
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(max))
        .max_frame_size(Some(max));
    let connecting = tokio_tungstenite::connect_async_with_config(url, Some(config), true);
    let (ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, connecting)
        .await
        .map_err(|_| format!("cannot reach {origin}: timed out"))?
        .map_err(|e| format!("cannot reach {origin}: {e}"))?;
    Ok(ws)
}

/// Reads the next control message within `SILENCE`, skipping pings and pongs.
async fn recv_control(ws: &mut Ws) -> Result<ServerToAgent, String> {
    loop {
        let m = tokio::time::timeout(SILENCE, ws.next())
            .await
            .map_err(|_| "the server went silent")?;
        match m {
            Some(Ok(Message::Text(t))) => {
                return parse_control(t.as_bytes()).map_err(|e| format!("server: {e}"));
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(_)) | None => return Err("the server closed the connection".into()),
            Some(Err(e)) => return Err(e.to_string()),
        }
    }
}

/// Opens `/ws/agent`, answers the challenge with `answer(nonce)` and returns the reply.
async fn open_control(
    origin: &str,
    answer: impl FnOnce(&[u8; 32]) -> AgentToServer,
) -> Result<(Ws, ServerToAgent), String> {
    let mut ws = connect(origin, "/ws/agent", MAX_CONTROL).await?;
    let ServerToAgent::Challenge { nonce } = recv_control(&mut ws).await? else {
        return Err("the server did not start with a challenge".into());
    };
    ws.send(Message::text(to_json(&answer(&nonce))))
        .await
        .map_err(|e| e.to_string())?;
    let reply = recv_control(&mut ws).await?;
    if let ServerToAgent::Error { code, message } = &reply {
        return Err(format!("the server refused ({code:?}): {message}"));
    }
    Ok((ws, reply))
}

fn machine_name() -> String {
    let name = std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .unwrap_or_default();
    let name = name.trim();
    let mut end = name.len().min(MAX_FIELD);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_string()
}

fn os_name() -> String {
    std::env::consts::OS.to_string()
}

fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Enrols this machine and returns its machine id. Called by `install`.
pub async fn enroll(
    server: &str,
    token: &str,
    key: &SigningKey,
    name: &str,
) -> Result<String, String> {
    let origin = parse_origin(server)?;
    if !keys::is_token(token) {
        return Err("not an enrolment token".into());
    }
    if name.len() > MAX_FIELD {
        return Err("the name is too long".into());
    }
    let (mut ws, reply) = open_control(&origin, |nonce| AgentToServer::Enroll {
        token: token.into(),
        public_key: key.verifying_key().to_bytes(),
        name: name.into(),
        os: os_name(),
        version: version(),
        sig: keys::sign_auth(key, nonce, &origin),
    })
    .await?;
    let _ = ws.close(None).await;
    match reply {
        ServerToAgent::Welcome { machine } => Ok(machine),
        _ => Err("unexpected reply from the server".into()),
    }
}

/// Exponential back-off with jitter, from 1 s up to 60 s.
struct Backoff(Duration);

impl Backoff {
    fn reset(&mut self) {
        self.0 = MIN_BACKOFF;
    }

    /// The next delay: between half and all of the current step, which then doubles.
    fn next(&mut self) -> Duration {
        let step = self.0;
        self.0 = (step * 2).min(MAX_BACKOFF);
        let r = u16::from_le_bytes(farsight_proto::random_bytes());
        step / 2 + step / 2 * u32::from(r) / u32::from(u16::MAX)
    }
}

/// What the control loop does besides reading the server.
enum Extra<'a> {
    None,
    /// Assist: keep the code shown for routing number `number` up to date.
    Code {
        number: String,
        ui: &'a tokio::sync::mpsc::Sender<ToUi>,
    },
}

/// Serves `connect` messages until the connection fails. `target` is the machine id
/// or the routing number.
async fn control_loop(
    ws: Ws,
    origin: &str,
    agent: &Arc<Agent>,
    target: &str,
    extra: Extra<'_>,
) -> Result<(), String> {
    let (mut sink, mut stream) = ws.split();
    let mut last = Instant::now();
    let mut ping = tokio::time::interval(PING_EVERY);
    let mut shown = None;
    let mut expires: Option<std::time::Instant> = None;
    loop {
        if let Extra::Code { number, ui } = &extra {
            // `None` while a handshake runs; `changed` fires when it ends.
            expires = None;
            if let Some((state, until)) = agent.code_state(number) {
                expires = until;
                if shown.as_ref() != Some(&state) {
                    shown = Some(state.clone());
                    let _ = ui.send(ToUi::Code(state)).await;
                }
            }
        }
        let refresh = expires.map_or(Instant::now() + SILENCE * 10, Instant::from_std);
        tokio::select! {
            m = stream.next() => {
                last = Instant::now();
                match m {
                    Some(Ok(Message::Text(t))) => match parse_control(t.as_bytes()) {
                        Ok(ServerToAgent::Connect { session, operator }) => {
                            relay(origin, agent, target, session, operator);
                        }
                        Ok(ServerToAgent::Error { code, message }) => {
                            return Err(format!("the server refused ({code:?}): {message}"));
                        }
                        Ok(_) => return Err("message out of order from the server".into()),
                        Err(e) => return Err(format!("server: {e}")),
                    },
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(_)) | None => return Err("the server closed the connection".into()),
                    Some(Err(e)) => return Err(e.to_string()),
                }
            }
            _ = tokio::time::sleep_until(last + SILENCE) => {
                return Err("the server went silent".into());
            }
            _ = ping.tick() => {
                sink.send(Message::Ping(Default::default())).await.map_err(|e| e.to_string())?;
            }
            _ = agent.changed.notified(), if matches!(extra, Extra::Code { .. }) => {}
            _ = tokio::time::sleep_until(refresh), if expires.is_some() => {}
        }
    }
}

/// Opens the relay for one viewer and runs the session in its own task.
fn relay(origin: &str, agent: &Arc<Agent>, target: &str, session: String, operator: String) {
    let Some(permit) = agent.pending_permit() else {
        session::log_limited("too many viewers waiting; one ignored");
        return;
    };
    let (origin, agent, target) = (origin.to_string(), agent.clone(), target.to_string());
    tokio::spawn(async move {
        match connect(&origin, &format!("/ws/relay/{session}"), MAX_MESSAGE).await {
            Ok(ws) => session::run(agent, ws, target, operator, permit).await,
            Err(e) => session::log_limited(&e),
        }
    });
}

/// Serves sessions for an installed agent, reconnecting, until `stop`. Then ends the
/// running session, so that the keys and buttons it held are let go, and returns.
pub async fn run_unattended(config: Config, stop: impl std::future::Future<Output = ()>) {
    let key = match config.signing_key() {
        Ok(k) => k,
        Err(e) => return platform::log_event(&e),
    };
    let agent = Arc::new(Agent::unattended(
        config.server.clone(),
        config.name.clone(),
        os_name(),
        config.access_key.clone(),
        config.scope,
    ));
    let serve = async {
        let mut backoff = Backoff(MIN_BACKOFF);
        loop {
            let origin = &config.server;
            let opened = open_control(origin, |nonce| AgentToServer::Hello {
                machine: config.machine.clone(),
                name: agent.name.clone(),
                os: agent.os.clone(),
                version: version(),
                sig: keys::sign_auth(&key, nonce, origin),
            })
            .await;
            let result = match opened {
                Ok((ws, ServerToAgent::Welcome { machine })) if machine == config.machine => {
                    backoff.reset();
                    control_loop(ws, origin, &agent, &config.machine, Extra::None).await
                }
                Ok(_) => Err("unexpected reply from the server".into()),
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                platform::log_event(&e);
            }
            tokio::time::sleep(backoff.next()).await;
        }
    };
    tokio::select! {
        () = serve => {}
        () = stop => {}
    }
    agent.end(session::STOPPED).await;
}

/// Serves assist sessions until the UI goes away.
pub async fn run_assist(server: String, ui: UiLink) {
    let UiLink { tx, mut rx } = ui;
    let origin = match parse_origin(&server) {
        Ok(o) => o,
        Err(e) => {
            let _ = tx.send(ToUi::Code(CodeState::Failed(e))).await;
            while rx.recv().await.is_some() {}
            return;
        }
    };
    let agent = Arc::new(Agent::assist(
        origin.clone(),
        machine_name(),
        os_name(),
        tx.clone(),
    ));
    let serve = async {
        let mut backoff = Backoff(MIN_BACKOFF);
        loop {
            let _ = tx.send(ToUi::Code(CodeState::Connecting)).await;
            let opened = open_control(&origin, |_| AgentToServer::Assist {
                name: agent.name.clone(),
                os: agent.os.clone(),
                version: version(),
            })
            .await;
            let result = match opened {
                Ok((ws, ServerToAgent::AssistReady { number })) => {
                    backoff.reset();
                    let extra = Extra::Code {
                        number: number.clone(),
                        ui: &tx,
                    };
                    control_loop(ws, &origin, &agent, &number, extra).await
                }
                Ok(_) => Err("unexpected reply from the server".into()),
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                platform::log_event(&e);
                let _ = tx.send(ToUi::Code(CodeState::Failed(e))).await;
            }
            tokio::time::sleep(backoff.next()).await;
        }
    };
    // The UI's messages: a new code here, the rest to the running session.
    let route = async {
        while let Some(m) = rx.recv().await {
            match m {
                // Waits for a running handshake, so it must not hold up the rest.
                FromUi::NewCode => drop(tokio::spawn({
                    let agent = agent.clone();
                    async move { agent.new_code().await }
                })),
                m => agent.route(m),
            }
        }
    };
    tokio::select! {
        () = serve => {}
        () = route => {}
    }
    agent.end(session::ASSIST_CLOSED).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        let ok = |i: &str, o: &str| assert_eq!(parse_origin(i).as_deref(), Ok(o), "{i}");
        ok("remote.example.com", "https://remote.example.com");
        ok(
            " HTTPS://Remote.Example.com/path?x#y ",
            "https://remote.example.com",
        );
        ok("remote.example.com:443/", "https://remote.example.com");
        ok("remote.example.com:8443", "https://remote.example.com:8443");
        ok("http://localhost:8080/", "http://localhost:8080");
        ok("http://127.0.0.2", "http://127.0.0.2");
        ok("http://[::1]:80", "http://[::1]");
        ok("https://[2001:DB8::1]:9000", "https://[2001:db8::1]:9000");
        for bad in [
            "",
            "http://remote.example.com",
            "http://10.0.0.1",
            "http://localhost.example.com",
            "ftp://remote.example.com",
            "https://user@remote.example.com",
            "https://remote.example.com:0",
            "https://remote.example.com:65536",
            "https://remote.example.com:",
            "https://remote..example.com",
            "https://exämple.com",
            "https://[::1",
            "https://[nothost]",
            "https://remote.example.com:44a",
        ] {
            assert!(parse_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn backoff_grows_with_jitter_and_resets() {
        let mut b = Backoff(MIN_BACKOFF);
        let steps: Vec<Duration> = (0..9).map(|_| b.next()).collect();
        for (i, d) in steps.iter().enumerate() {
            let step = (MIN_BACKOFF * 2u32.pow(i as u32)).min(MAX_BACKOFF);
            assert!(*d >= step / 2 && *d <= step, "{i}: {d:?}");
        }
        b.reset();
        assert!(b.next() <= MIN_BACKOFF);
    }
}

#[cfg(all(test, not(windows)))]
#[tokio::test]
async fn without_tls_wss_fails_before_sending_anything() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("https://127.0.0.1:{}", l.local_addr().unwrap().port());
    let accept = tokio::time::timeout(Duration::from_secs(2), l.accept());
    let (result, accepted) = tokio::join!(connect(&origin, "/ws/agent", 1024), accept);
    let err = result.err().unwrap();
    assert!(err.contains("TLS"), "{err}");
    if let Ok(Ok((tcp, _))) = accepted {
        tcp.readable().await.unwrap();
        assert_eq!(
            tcp.try_read(&mut [0; 16]).unwrap(),
            0,
            "bytes sent in the clear"
        );
    }
}

#[cfg(all(test, not(windows)))]
#[path = "e2e.rs"]
mod e2e;
