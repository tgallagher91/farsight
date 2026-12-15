//! Login, sessions and the JSON API.

use crate::{App, store::now_secs};
use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use farsight_proto::keys::new_token;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const COOKIE: &str = "farsight_session";
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
pub const TOKEN_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_TOKENS: usize = 100;
const FAIL_WINDOW: Duration = Duration::from_secs(10 * 60);
const MAX_FAILS_ADDR: usize = 5;
/// Addresses with recent failed logins that are remembered.
const MAX_ADDRS: usize = 10_000;

type S = State<Arc<App>>;

pub fn router(app: Arc<App>) -> Router<Arc<App>> {
    Router::new()
        .route("/me", get(me))
        .route("/logout", post(logout))
        .route("/machines", get(machines))
        .route("/machines/{id}", delete(remove_machine))
        .route("/enroll-tokens", post(enroll_token))
        .route("/audit", get(audit))
        .route_layer(middleware::from_fn_with_state(app.clone(), require_login))
        .route("/login", post(login))
        .layer(middleware::from_fn_with_state(app, require_origin))
        .layer(DefaultBodyLimit::max(16 * 1024))
}

/// The address to blame for a request. Behind a reverse proxy on a loopback or private
/// address, that is the last `X-Forwarded-For` entry, which the proxy itself wrote.
pub fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    let ip = peer.ip().to_canonical();
    let trusted = match ip {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => a.is_loopback() || a.is_unique_local() || a.is_unicast_link_local(),
    };
    if !trusted {
        return ip;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .next_back()
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
        .map_or(ip, |a| a.to_canonical())
}

pub fn origin_ok(app: &App, headers: &HeaderMap) -> bool {
    headers
        .get(header::ORIGIN)
        .is_some_and(|o| o.as_bytes() == app.cfg.origin.as_bytes())
}

fn cookie_value(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

pub fn logged_in(app: &App, headers: &HeaderMap) -> bool {
    let Some(v) = cookie_value(headers) else {
        return false;
    };
    let mut hub = app.hub();
    match hub.sessions.get(v) {
        Some(exp) if *exp > Instant::now() => true,
        Some(_) => {
            hub.sessions.remove(v);
            false
        }
        None => false,
    }
}

async fn require_origin(State(app): S, req: Request, next: Next) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS)
        && !origin_ok(&app, req.headers())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

async fn require_login(State(app): S, req: Request, next: Next) -> Response {
    if !logged_in(&app, req.headers()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(req).await
}

/// Recent login attempts per address, an IPv6 address counted by its /48. There is no
/// total limit, so nobody can lock the operator out from addresses of their own.
// ponytail: someone with more than `MAX_ADDRS` IPv4 addresses or IPv6 /48s can push their
// own blocked entries out of a full table and keep guessing. Only a long password stops
// that. A full table is also scanned to make room; fine at this size.
#[derive(Default)]
pub struct Fails(HashMap<IpAddr, Vec<Instant>>);

/// The unit that is counted: an IPv4 address, or the /48 of an IPv6 one, the most that
/// one customer usually gets.
fn bucket(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(a) => IpAddr::V6(Ipv6Addr::from_bits(a.to_bits() & (u128::MAX << 80))),
        v4 => v4,
    }
}

impl Fails {
    /// Counts an attempt, or returns false if the address must wait. Counting before the
    /// password is checked means parallel requests cannot all slip under the limit.
    fn attempt(&mut self, ip: IpAddr, now: Instant) -> bool {
        let fresh = |t: &Instant| now.duration_since(*t) < FAIL_WINDOW;
        let key = bucket(ip);
        if !self.0.contains_key(&key) && self.0.len() >= MAX_ADDRS {
            self.0.retain(|_, v| {
                v.retain(fresh);
                !v.is_empty()
            });
        }
        if !self.0.contains_key(&key) && self.0.len() >= MAX_ADDRS {
            // Fewest attempts first, then the oldest, so a flood of addresses that each try
            // once does not clear a blocked one.
            let evict = self
                .0
                .iter()
                .min_by_key(|(_, v)| (v.len(), v.last().copied()))
                .map(|(k, _)| *k);
            if let Some(k) = evict {
                self.0.remove(&k);
            }
        }
        let v = self.0.entry(key).or_default();
        v.retain(fresh);
        if v.len() >= MAX_FAILS_ADDR {
            return false;
        }
        v.push(now);
        true
    }

    /// Takes back the attempt counted at `now`, because it succeeded.
    fn forgive(&mut self, ip: IpAddr, now: Instant) {
        let key = bucket(ip);
        if let Some(v) = self.0.get_mut(&key) {
            if let Some(i) = v.iter().position(|t| *t == now) {
                v.remove(i);
            }
            if v.is_empty() {
                self.0.remove(&key);
            }
        }
    }
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

async fn login(
    State(app): S,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let ip = client_ip(&headers, peer);
    let now = Instant::now();
    if !app.hub().fails.attempt(ip, now) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "600")],
        )
            .into_response();
    }
    // Hashing first makes the comparison independent of the lengths.
    let ok: bool = Sha256::digest(body.password.as_bytes())
        .ct_eq(&Sha256::digest(app.cfg.password.as_bytes()))
        .into();
    if !ok {
        app.store.audit("login_failed", json!({ "addr": ip }));
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let session = new_token() + &new_token();
    {
        let mut hub = app.hub();
        hub.fails.forgive(ip, now);
        hub.sessions.retain(|_, exp| *exp > now);
        hub.sessions.insert(session.clone(), now + SESSION_TTL);
    }
    app.store.audit(
        "login_ok",
        json!({ "operator": app.cfg.operator, "addr": ip }),
    );
    let secure = if app.cfg.origin.starts_with("https:") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{COOKIE}={session}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}{secure}",
        SESSION_TTL.as_secs()
    );
    (
        [(header::SET_COOKIE, cookie)],
        Json(json!({ "operator": app.cfg.operator })),
    )
        .into_response()
}

async fn logout(State(app): S, headers: HeaderMap) -> Response {
    if let Some(v) = cookie_value(&headers) {
        app.hub().sessions.remove(v);
    }
    let cookie = format!("{COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    (
        [(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap())],
        StatusCode::NO_CONTENT,
    )
        .into_response()
}

async fn me(State(app): S) -> Json<serde_json::Value> {
    Json(json!({ "operator": app.cfg.operator }))
}

async fn machines(State(app): S) -> Json<serde_json::Value> {
    let mut list = app.store.list();
    list.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    let hub = app.hub();
    let now = now_secs();
    Json(
        list.iter()
            .map(|m| {
                let online = hub.agents.contains_key(&m.id);
                json!({
                    "id": m.id, "name": m.name, "os": m.os, "version": m.version,
                    "online": online, "last_seen": if online { now } else { m.last_seen },
                })
            })
            .collect(),
    )
}

async fn remove_machine(
    State(app): S,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let name = app.store.get(&id).map(|m| m.name);
    match app.store.remove(&id) {
        Ok(true) => {}
        Ok(false) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            eprintln!("could not save machines.json: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    {
        let mut hub = app.hub();
        hub.agents.remove(&id);
        if let Some(a) = hub.active.remove(&id) {
            let _ = a.kill.send(farsight_proto::close::NOT_ALLOWED);
        }
    }
    app.store.audit(
        "machine_removed",
        json!({
            "operator": app.cfg.operator,
            "machine": id,
            "name": name,
            "addr": client_ip(&headers, peer),
        }),
    );
    StatusCode::NO_CONTENT.into_response()
}

async fn enroll_token(
    State(app): S,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let token = new_token();
    {
        let mut hub = app.hub();
        let now = Instant::now();
        hub.tokens.retain(|_, exp| *exp > now);
        if hub.tokens.len() >= MAX_TOKENS {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        hub.tokens.insert(token.clone(), now + TOKEN_TTL);
    }
    app.store.audit(
        "token_created",
        json!({ "operator": app.cfg.operator, "addr": client_ip(&headers, peer) }),
    );
    Json(json!({
        "command": format!("farsight.exe install --server {} --token {token}", app.cfg.origin),
        "expires_at": now_secs() + TOKEN_TTL.as_secs(),
        "token": token,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct AuditQuery {
    limit: Option<usize>,
}

async fn audit(State(app): S, Query(q): Query<AuditQuery>) -> Json<Vec<serde_json::Value>> {
    Json(app.store.audit_tail(q.limit.unwrap_or(100).min(1000)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn attempts_count_per_address_and_per_ipv6_48() {
        let mut f = Fails::default();
        let t = Instant::now();
        for _ in 0..MAX_FAILS_ADDR {
            assert!(f.attempt(ip("203.0.113.1"), t));
        }
        assert!(!f.attempt(ip("203.0.113.1"), t));
        assert!(
            !f.attempt(ip("::ffff:203.0.113.1"), t),
            "mapped is the same"
        );
        assert!(
            f.attempt(ip("::ffff:203.0.113.2"), t),
            "mapped are not one /48"
        );
        // No total: many blocked addresses do not block another.
        for i in 0..100u32 {
            for _ in 0..MAX_FAILS_ADDR {
                f.attempt(IpAddr::from((0x0a00_0000 + i).to_be_bytes()), t);
            }
        }
        assert!(f.attempt(ip("198.51.100.7"), t));

        for i in 1..=MAX_FAILS_ADDR {
            assert!(f.attempt(ip(&format!("2001:db8:5:{i}::1")), t));
        }
        assert!(!f.attempt(ip("2001:db8:5:ffff::1"), t));
        assert!(f.attempt(ip("2001:db8:6::1"), t));

        // A success does not count, and the window passes.
        let later = t + Duration::from_secs(1);
        assert!(f.attempt(ip("192.0.2.9"), later));
        f.forgive(ip("192.0.2.9"), later);
        assert!(!f.0.contains_key(&ip("192.0.2.9")));
        assert!(f.attempt(ip("203.0.113.1"), t + FAIL_WINDOW));
    }

    #[test]
    fn a_full_table_keeps_blocked_addresses_and_lets_new_ones_in() {
        let mut f = Fails::default();
        let t = Instant::now();
        let blocked = ip("203.0.113.1");
        for _ in 0..MAX_FAILS_ADDR {
            f.attempt(blocked, t);
        }
        // A flood of one-try addresses evicts its own entries, never the blocked one.
        for i in 0..MAX_ADDRS as u32 + 50 {
            let a = IpAddr::from((0x0a00_0000 + i).to_be_bytes());
            assert!(f.attempt(a, t + Duration::from_millis(1)));
        }
        assert_eq!(f.0.len(), MAX_ADDRS);
        assert!(!f.attempt(blocked, t + Duration::from_millis(2)));

        // Full of blocked addresses: a new one still gets in.
        let mut f = Fails::default();
        for i in 0..MAX_ADDRS as u32 {
            let a = IpAddr::from((0x0a00_0000 + i).to_be_bytes());
            for _ in 0..MAX_FAILS_ADDR {
                f.attempt(a, t);
            }
        }
        assert!(f.attempt(ip("198.51.100.7"), t));
        assert!(f.0.len() <= MAX_ADDRS);
    }
}
