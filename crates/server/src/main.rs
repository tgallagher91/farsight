mod api;
mod config;
mod store;
#[cfg(test)]
mod tests;
mod ws;

use axum::{
    Router,
    extract::Request,
    http::{HeaderName, HeaderValue, header},
    middleware::{self, Next},
    response::Response,
    routing::get,
};
use config::Config;
use std::{
    collections::HashMap,
    future::Future,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use store::Store;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc, oneshot, watch},
};
use tower_http::services::{ServeDir, ServeFile};

const USAGE: &str = "usage: farsight-server [--version | --help]\nconfiguration is read from FARSIGHT_* environment variables";

const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; img-src 'self' data: blob:; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

pub struct App {
    pub cfg: Config,
    pub store: Store,
    hub: Mutex<Hub>,
    /// Sockets that have connected to `/ws/agent` and not yet authenticated.
    pub unauth: Arc<Semaphore>,
    pub down: watch::Receiver<bool>,
    /// Every socket task keeps the `App` alive, so `serve` can wait for them by waiting for this to close.
    _alive: mpsc::Sender<()>,
}

/// Everything that lives only as long as the process. Held briefly, never across an await.
#[derive(Default)]
pub struct Hub {
    /// Login cookie to expiry.
    pub sessions: HashMap<String, Instant>,
    /// Enrolment token to expiry.
    pub tokens: HashMap<String, Instant>,
    pub fails: api::Fails,
    /// Connected agents by machine id, or by routing number for assist agents.
    pub agents: HashMap<String, Agent>,
    /// Session token to the viewer waiting for the agent's relay socket.
    pub pending: HashMap<String, oneshot::Sender<axum::extract::ws::WebSocket>>,
    /// The relay in progress for each machine or routing number.
    pub active: HashMap<String, Active>,
    pub conns: u64,
}

pub struct Agent {
    /// Distinguishes a connection from the one that replaced it.
    pub conn: u64,
    /// JSON for the agent's control socket. Dropping this ends that connection.
    pub tx: mpsc::Sender<String>,
    /// The name the agent gave. An assist agent's is unchecked.
    pub name: String,
}

pub struct Active {
    pub session: String,
    /// Tells the relay to close both sides with this code.
    pub kill: oneshot::Sender<u16>,
}

impl App {
    pub fn hub(&self) -> MutexGuard<'_, Hub> {
        self.hub.lock().unwrap()
    }
}

/// Runs the server until `stop` completes, then closes every socket and returns.
pub async fn serve(
    cfg: Config,
    listener: TcpListener,
    stop: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let (down_tx, down) = watch::channel(false);
    let (alive, mut all_gone) = mpsc::channel(1);
    let mut stopped = down.clone();
    let agent_exe = cfg.agent_exe.clone();
    let web = cfg.web.clone();
    let app = Arc::new(App {
        store: Store::open(&cfg.data)?,
        cfg,
        hub: Mutex::default(),
        unauth: Arc::new(Semaphore::new(ws::MAX_UNAUTH)),
        down,
        _alive: alive,
    });

    let mut router = Router::new()
        .nest("/api", api::router(app.clone()))
        .route("/healthz", get(|| async { "ok" }))
        .route("/ws/agent", get(ws::agent))
        .route("/ws/view", get(ws::view))
        .route("/ws/relay/{session}", get(ws::relay));
    if let Some(exe) = agent_exe {
        router = router.route_service("/download/farsight.exe", ServeFile::new(exe));
    }
    let router = router
        .fallback_service(ServeDir::new(web))
        .layer(middleware::from_fn(secure_headers))
        .with_state(app);

    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        stop.await;
        let _ = down_tx.send(true);
    });
    // On shutdown every socket sends its close frame and ends; wait for that, but not for ever.
    tokio::select! {
        r = async {
            let r = server.await;
            let _ = all_gone.recv().await;
            r
        } => r,
        _ = async { let _ = stopped.wait_for(|d| *d).await; tokio::time::sleep(Duration::from_secs(10)).await } => Ok(()),
    }
}

async fn secure_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    for (name, value) in [
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            HeaderName::from_static("cross-origin-opener-policy"),
            "same-origin",
        ),
        (header::CACHE_CONTROL, "no-cache"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    res
}

#[cfg(unix)]
async fn signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
}

#[cfg(not(unix))]
async fn signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            return println!("farsight-server {}", env!("CARGO_PKG_VERSION"));
        }
        Some("--help" | "-h") => return println!("{USAGE}"),
        Some(other) => {
            eprintln!("unknown argument: {other}\n{USAGE}");
            std::process::exit(2);
        }
        None => {}
    }
    let cfg = Config::from_env().unwrap_or_else(|e| {
        eprintln!("farsight-server: {e}");
        std::process::exit(2);
    });
    let listener = TcpListener::bind(cfg.listen).await.unwrap_or_else(|e| {
        eprintln!("farsight-server: cannot listen on {}: {e}", cfg.listen);
        std::process::exit(1);
    });
    eprintln!(
        "farsight-server {} listening on {} for {}",
        env!("CARGO_PKG_VERSION"),
        cfg.listen,
        cfg.origin
    );
    if let Err(e) = serve(cfg, listener, signal()).await {
        eprintln!("farsight-server: {e}");
        std::process::exit(1);
    }
}
