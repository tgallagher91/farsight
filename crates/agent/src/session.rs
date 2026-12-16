//! One session with one viewer: handshake, consent, video, input, clipboard and files.
//!
//! Threads: the network runs on the caller's tokio runtime; capture, conversion and
//! encoding run on one thread; input on another. Records to the viewer go through one
//! writer task, which owns the `Sealer`; control messages go before video, and the
//! reader never waits for a video write, so input never waits behind video.

#[path = "attempts.rs"]
mod attempts;
#[path = "convert.rs"]
mod convert;
#[path = "pace.rs"]
mod pace;

use crate::net::Ws;
use crate::platform::{self, Answer, CodeState, FromUi, ToUi, UiLink};
use crate::vp9;
use attempts::{CodeLimit, KeyLimit, LogLimit};
use farsight_proto::msg::{
    AgentToViewer, CODEC_VP9, FileChunk, Monitor, Notice, Payload, Scope, Video, ViewerToAgent,
};
use farsight_proto::{
    AgentConfirm, HANDSHAKE_TIMEOUT, MAX_CLIPBOARD, MAX_MESSAGE, MAX_MONITORS, Mode, Opener,
    Password, Sealer, close,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
const ASK_TIMEOUT: Duration = Duration::from_secs(120);
/// Relays that may wait for the handshake slot at once.
const MAX_PENDING: usize = 4;
const MAX_FILES: usize = 4;
/// Bytes `Sealer::seal` adds.
const TAG: usize = 16;
const NO_CHANGE_WAIT: Duration = Duration::from_millis(100);
/// The most a session's end waits for a slow viewer or UI.
const PEER_WAIT: Duration = Duration::from_secs(5);

pub enum Limits {
    Key(KeyLimit),
    Code(CodeLimit),
}

impl Limits {
    fn fail(&mut self, now: Instant) {
        match self {
            Limits::Key(k) => k.fail(now),
            Limits::Code(c) => c.fail(now),
        }
    }
    fn finish(&mut self, ok: bool, now: Instant) {
        match self {
            Limits::Key(k) => k.finish(ok),
            Limits::Code(c) => c.finish(ok, now),
        }
    }
}

/// What all sessions of one agent share.
pub struct Agent {
    pub name: String,
    pub os: String,
    /// The server origin, shown when asking for consent.
    pub server: String,
    /// Unattended: the normalised access key and the most an operator may do.
    key: Option<(String, Scope)>,
    /// Held for a whole handshake, so handshakes run one at a time.
    limits: Mutex<Limits>,
    /// Signalled after each handshake and new code, for the assist code display.
    pub changed: Notify,
    pending: Arc<Semaphore>,
    /// Stops the running session, saying why.
    current: std::sync::Mutex<Option<oneshot::Sender<End>>>,
    /// Held by the running session until it has fully ended.
    slot: Mutex<()>,
    /// Assist: the UI, and where its messages for the running session go.
    assist_ui: Option<(mpsc::Sender<ToUi>, Route)>,
}

type Route = std::sync::Mutex<Option<mpsc::Sender<FromUi>>>;

impl Agent {
    fn new(server: String, name: String, os: String, limits: Limits) -> Self {
        Agent {
            name,
            os,
            server,
            key: None,
            limits: Mutex::new(limits),
            changed: Notify::new(),
            pending: Arc::new(Semaphore::new(MAX_PENDING)),
            current: std::sync::Mutex::new(None),
            slot: Mutex::new(()),
            assist_ui: None,
        }
    }

    pub fn unattended(server: String, name: String, os: String, key: String, scope: Scope) -> Self {
        Agent {
            key: Some((key, scope)),
            ..Agent::new(server, name, os, Limits::Key(KeyLimit::default()))
        }
    }

    pub fn assist(server: String, name: String, os: String, ui: mpsc::Sender<ToUi>) -> Self {
        let limits = Limits::Code(CodeLimit::new(Instant::now()));
        Agent {
            assist_ui: Some((ui, std::sync::Mutex::new(None))),
            ..Agent::new(server, name, os, limits)
        }
    }

    /// A place in the queue for the handshake, or `None` if too many relays wait already.
    pub fn pending_permit(&self) -> Option<OwnedSemaphorePermit> {
        self.pending.clone().try_acquire_owned().ok()
    }

    /// Assist: what the UI should show for routing number `number`, and until when.
    /// `None` while a handshake runs; `changed` fires when it ends.
    pub fn code_state(&self, number: &str) -> Option<(CodeState, Option<Instant>)> {
        let mut limits = self.limits.try_lock().ok()?;
        match &mut *limits {
            Limits::Code(c) => Some((c.state(number, Instant::now()), c.expires())),
            Limits::Key(_) => None,
        }
    }

    /// Assist: the person asked for a new code.
    pub async fn new_code(&self) {
        if let Limits::Code(c) = &mut *self.limits.lock().await {
            c.new_code(Instant::now());
        }
        self.changed.notify_one();
    }

    /// Assist: passes a UI message on to the running session.
    pub fn route(&self, m: FromUi) {
        if let Some((_, route)) = &self.assist_ui
            && let Some(tx) = &*route.lock().unwrap()
        {
            let _ = tx.try_send(m);
        }
    }

    /// Ends the running session for `why` and waits until it has ended, which includes
    /// letting go of the keys and buttons it held.
    pub async fn end(&self, why: End) {
        if let Some(old) = self.current.lock().unwrap().take() {
            let _ = old.send(why);
        }
        drop(self.slot.lock().await);
    }

    fn take_ui(&self) -> Option<UiLink> {
        match &self.assist_ui {
            Some((tx, route)) => {
                let (from_tx, rx) = mpsc::channel(256);
                *route.lock().unwrap() = Some(from_tx);
                Some(UiLink { tx: tx.clone(), rx })
            }
            None => platform::start_ui(),
        }
    }
}

struct NotifyOnDrop<'a>(&'a Notify);
impl Drop for NotifyOnDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Runs one session on a freshly opened relay. `target` is the machine id or the
/// routing number. `permit` is the place in the handshake queue.
pub async fn run(
    agent: Arc<Agent>,
    mut ws: Ws,
    target: String,
    operator: String,
    permit: OwnedSemaphorePermit,
) {
    let shake = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake(&agent, &mut ws, &target)).await;
    drop(permit);
    let (sealer, opener) = match shake {
        Ok(Ok(keys)) => keys,
        Ok(Err(e)) => return refuse(ws, &e).await,
        Err(_) => return refuse(ws, "handshake timed out").await,
    };
    // Authenticated: this viewer replaces the running session, once that has ended.
    let (cancel_tx, mut cancel) = oneshot::channel();
    if let Some(old) = agent.current.lock().unwrap().replace(cancel_tx) {
        let _ = old.send(REPLACED);
    }
    let _slot = agent.slot.lock().await;
    let (sink, stream) = ws.split();
    let mut link = Link { sink, sealer };
    let mut reader = Reader { stream, opener };
    let end = serve(&agent, &mut link, &mut reader, &operator, &mut cancel).await;
    // Then reads until the other side closes too. Dropped any earlier, with the viewer's
    // messages unread, the socket is reset, and the server, failing to write to it, ends
    // the relay before the bye has reached the viewer, which then reconnects.
    let _ = tokio::time::timeout(PEER_WAIT, async {
        link.close(end).await;
        while let Some(Ok(_)) = reader.stream.next().await {}
    })
    .await;
}

/// For viewers that never became a session, which the server can send without end.
pub fn log_limited(text: &str) {
    static LIMIT: std::sync::Mutex<LogLimit> = std::sync::Mutex::new(LogLimit::new());
    limited(
        &mut LIMIT.lock().unwrap(),
        Instant::now(),
        text,
        platform::log_event,
    );
}

fn limited(limit: &mut LogLimit, now: Instant, text: &str, mut log: impl FnMut(&str)) {
    if let Some(left_out) = limit.allow(now) {
        if left_out > 0 {
            log(&format!(
                "{left_out} similar events in the last minute were not logged"
            ));
        }
        log(text);
    }
}

async fn refuse(mut ws: Ws, reason: &str) {
    log_limited(&format!("refused a viewer: {reason}"));
    let _ = ws
        .close(Some(CloseFrame {
            code: close::NOT_ALLOWED.into(),
            reason: "not allowed".into(),
        }))
        .await;
}

async fn recv_binary(ws: &mut Ws) -> Result<Vec<u8>, String> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(b))) => return Ok(b.into()),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(_)) | None => return Err("viewer closed or sent text".into()),
            Some(Err(e)) => return Err(e.to_string()),
        }
    }
}

async fn handshake(agent: &Agent, ws: &mut Ws, target: &str) -> Result<(Sealer, Opener), String> {
    let m1 = recv_binary(ws).await?;
    let mut limits = agent.limits.lock().await;
    let _notify = NotifyOnDrop(&agent.changed);
    let now = Instant::now();
    let (mode, password) = match &mut *limits {
        Limits::Key(k) if !k.allowed(now) => return Err("too many wrong keys".into()),
        Limits::Key(_) => {
            let key = agent.key.as_ref().map(|k| k.0.as_str());
            (
                Mode::Unattended,
                key.and_then(|k| Password::new(Mode::Unattended, k)),
            )
        }
        Limits::Code(c) => (
            Mode::Assist,
            c.secret(now).and_then(|s| Password::new(Mode::Assist, s)),
        ),
    };
    let password = password.ok_or("no valid code")?;
    let (state, m2) = AgentConfirm::new(mode, target, &password, &m1).map_err(|e| e.to_string())?;
    // From here until confirm_a verifies, the attempt counts as failed.
    limits.fail(now);
    let result = async {
        ws.send(Message::binary(m2))
            .await
            .map_err(|e| e.to_string())?;
        let confirm = recv_binary(ws).await?;
        state.receive(&confirm).map_err(|e| e.to_string())
    }
    .await;
    limits.finish(result.is_ok(), Instant::now());
    drop(limits);
    let (sealer, opener, confirm_b) = result?;
    ws.send(Message::binary(confirm_b))
        .await
        .map_err(|e| e.to_string())?;
    Ok((sealer, opener))
}

struct Link {
    sink: SplitSink<Ws, Message>,
    sealer: Sealer,
}

impl Link {
    /// Seals only once the socket has room and then hands the record over at once, so
    /// a send cancelled at any await never uses up a counter value without sending.
    async fn send(&mut self, record: &[u8]) -> Result<(), String> {
        let err = |e: tokio_tungstenite::tungstenite::Error| e.to_string();
        std::future::poll_fn(|cx| self.sink.poll_ready_unpin(cx))
            .await
            .map_err(err)?;
        let sealed = self.sealer.seal(record).map_err(|e| e.to_string())?;
        self.sink
            .start_send_unpin(Message::binary(sealed))
            .map_err(err)?;
        self.sink.flush().await.map_err(err)
    }

    async fn send_json(&mut self, m: AgentToViewer) -> Result<(), String> {
        self.send(&Payload::Json(m).encode()).await
    }

    /// Says `bye`, which tells the viewer not to come back, except when the agent stops:
    /// it is restarting or being updated, and the viewer reconnects as after a lost link.
    async fn close(mut self, (code, reason): End) {
        let bye = if (code, reason) == STOPPED {
            Ok(())
        } else {
            self.send_json(AgentToViewer::Bye {}).await
        };
        if bye.is_ok() {
            let frame = CloseFrame {
                code: code.into(),
                reason: reason.into(),
            };
            let _ = self.sink.send(Message::Close(Some(frame))).await;
        }
        let _ = self.sink.close().await;
    }
}

struct Reader {
    stream: SplitStream<Ws>,
    opener: Opener,
}

impl Reader {
    /// The next decrypted record. Any failure ends the session.
    async fn next(&mut self) -> Result<Vec<u8>, End> {
        loop {
            match self.stream.next().await {
                Some(Ok(Message::Binary(b))) => {
                    return self.opener.open(&b).map_err(|_| BAD_RECORD);
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Err(VIEWER_LEFT),
                Some(Ok(_)) => return Err(BAD_MESSAGE),
            }
        }
    }
}

pub type End = (u16, &'static str);
const VIEWER_LEFT: End = (close::ENDED, "viewer left");
const BAD_MESSAGE: End = (close::ENDED, "bad message");
const BAD_RECORD: End = (close::ENDED, "a record did not decrypt");
const REPLACED: End = (close::REPLACED, "replaced by another viewer");
pub const STOPPED: End = (close::ENDED, "the agent stopped");
pub const ASSIST_CLOSED: End = (close::ENDED, "the person closed assist");

async fn recv_opt<T>(rx: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn serve(
    agent: &Agent,
    link: &mut Link,
    reader: &mut Reader,
    operator: &str,
    cancel: &mut oneshot::Receiver<End>,
) -> End {
    let hello = match tokio::time::timeout(HELLO_TIMEOUT, reader.next()).await {
        Ok(Ok(hello)) => hello,
        Ok(Err(end)) => return end,
        Err(_) => return (close::ENDED, "no hello"),
    };
    if !matches!(
        Payload::<ViewerToAgent>::decode(&hello),
        Ok(Payload::Json(ViewerToAgent::Hello {}))
    ) {
        return BAD_MESSAGE;
    }
    // Nothing that touches the machine happens before this point.
    let mut ui = agent.take_ui();
    let scope = match &agent.key {
        Some((_, scope)) => Scope {
            control: scope.control,
            clipboard: scope.clipboard && ui.is_some(),
            files: scope.files && ui.is_some(),
        },
        None => {
            let Some(ui) = &mut ui else {
                return (close::NOT_ALLOWED, "no one to ask");
            };
            match consent(agent, link, reader, ui, operator, cancel).await {
                Ok(scope) => scope,
                Err(end) => return end,
            }
        }
    };
    let (ui_tx, mut ui_rx) = match ui {
        Some(UiLink { tx, rx }) => (Some(tx), Some(rx)),
        None => (None, None),
    };
    if let Some(tx) = &ui_tx {
        let started = ToUi::SessionStarted {
            operator: operator.into(),
            control: scope.control,
        };
        if tx.send(started).await.is_err() {
            return (close::ENDED, "the machine's UI ended");
        }
    }
    platform::log_event(&format!(
        "session started: operator {operator:?}, control {}, clipboard {}, files {}",
        scope.control, scope.clipboard, scope.files
    ));
    let (end, mut unsent) = live(agent, link, reader, scope, &ui_tx, &mut ui_rx, cancel).await;
    // Input is released and capture stopped by now; the banner goes next.
    if let Some(tx) = &ui_tx {
        let _ = tokio::time::timeout(PEER_WAIT, tx.send(ToUi::SessionEnded)).await;
    }
    platform::log_event(&format!("session ended: operator {operator:?}: {}", end.1));
    // Control messages already decided on, such as a file result, still go out.
    let flush = async {
        while let Ok(rec) = unsent.try_recv() {
            if link.send(&rec).await.is_err() {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(PEER_WAIT, flush).await;
    end
}

/// Assist mode: asks the person at the machine. Returns the scope they allowed.
async fn consent(
    agent: &Agent,
    link: &mut Link,
    reader: &mut Reader,
    ui: &mut UiLink,
    operator: &str,
    cancel: &mut oneshot::Receiver<End>,
) -> Result<Scope, End> {
    const UI_ENDED: End = (close::ENDED, "the machine's UI ended");
    if link.send_json(AgentToViewer::Waiting {}).await.is_err() {
        return Err(VIEWER_LEFT);
    }
    let ask = ToUi::Ask {
        operator: operator.into(),
        server: agent.server.clone(),
    };
    ui.tx.send(ask).await.map_err(|_| UI_ENDED)?;
    let deadline = tokio::time::Instant::now() + ASK_TIMEOUT;
    let answer = loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break Ok(Answer::Decline),
            why = &mut *cancel => break Err(why.unwrap_or(REPLACED)),
            m = ui.rx.recv() => match m {
                Some(FromUi::Answer(a)) => break Ok(a),
                Some(FromUi::Disconnect) => break Ok(Answer::Decline),
                Some(_) => {}
                None => return Err(UI_ENDED),
            },
            r = reader.next() => {
                let plain = match r {
                    Ok(p) => p,
                    Err(end) => break Err(end),
                };
                match Payload::<ViewerToAgent>::decode(&plain) {
                    Ok(Payload::Json(ViewerToAgent::Bye {})) => break Err(VIEWER_LEFT),
                    // Nothing else is allowed before consent; it is ignored.
                    Ok(Payload::Json(_)) => {}
                    _ => break Err(BAD_MESSAGE),
                }
            }
        }
    };
    if !matches!(answer, Ok(Answer::Control | Answer::ViewOnly)) {
        // Takes the question off the screen, so a late click cannot answer the next one.
        let _ = tokio::time::timeout(PEER_WAIT, ui.tx.send(ToUi::SessionEnded)).await;
    }
    match answer? {
        Answer::Control => Ok(Scope {
            control: true,
            clipboard: true,
            files: true,
        }),
        // View only shows what is on the screen and nothing more: no clipboard in either
        // direction, because the clipboard can hold text that is not on show, such as a
        // password copied from a password manager.
        Answer::ViewOnly => Ok(Scope {
            control: false,
            clipboard: false,
            files: false,
        }),
        Answer::Decline => {
            let _ = link.send_json(AgentToViewer::Denied {}).await;
            Err((close::NOT_ALLOWED, "declined at the machine"))
        }
    }
}

/// What a viewer message needs from the scope. `Hello` is never valid once the session runs.
fn allowed(m: &ViewerToAgent, scope: Scope) -> bool {
    use ViewerToAgent::*;
    match m {
        Hello {} => false,
        Mouse { .. }
        | Button { .. }
        | Wheel { .. }
        | Key { .. }
        | Text { .. }
        | ReleaseAll {}
        | Cad {} => scope.control,
        Clipboard { .. } => scope.clipboard,
        FileBegin { .. } | FileEnd { .. } | FileCancel { .. } => scope.files,
        Monitor { .. } | Keyframe {} | Ack { .. } | Bye {} => true,
    }
}

enum CapCmd {
    Select(u32),
    Keyframe,
    Ack(u32, Instant),
}

struct ReadyInfo {
    name: String,
    os: String,
    scope: Scope,
}

async fn live(
    agent: &Agent,
    link: &mut Link,
    reader: &mut Reader,
    scope: Scope,
    ui_tx: &Option<mpsc::Sender<ToUi>>,
    ui_rx: &mut Option<mpsc::Receiver<FromUi>>,
    cancel: &mut oneshot::Receiver<End>,
) -> (End, mpsc::Receiver<Vec<u8>>) {
    let (ctl_tx, mut ctl_rx) = mpsc::channel(64);
    let (vid_tx, vid_rx) = mpsc::channel(4);
    let (cap_tx, cap_rx) = std_mpsc::sync_channel(64);
    let (mon_tx, mon_rx) = watch::channel(Vec::new());
    let (notice_tx, mut notice_rx) = mpsc::channel(8);
    let ready = ReadyInfo {
        name: agent.name.clone(),
        os: agent.os.clone(),
        scope,
    };
    let Ok(capture) = std::thread::Builder::new()
        .name("capture".into())
        .spawn(move || capture_thread(cap_rx, vid_tx, mon_tx, ready))
    else {
        return ((close::ENDED, "cannot start capture"), ctl_rx);
    };
    let mut input = None;
    let mut input_tx = None;
    if scope.control {
        let (tx, rx) = std_mpsc::sync_channel(1024);
        let spawned = std::thread::Builder::new()
            .name("input".into())
            .spawn(move || input_thread(rx, mon_rx, notice_tx));
        input = spawned.ok();
        input_tx = input.is_some().then_some(tx);
    }
    let mut st = State {
        scope,
        ui: ui_tx.clone(),
        ctl: ctl_tx,
        cap: cap_tx,
        input: input_tx,
        files: Files::default(),
    };
    let main = async {
        loop {
            let step = tokio::select! {
                why = &mut *cancel => return why.unwrap_or(REPLACED),
                r = reader.next() => match r {
                    Ok(plain) => st.viewer(&plain),
                    Err(end) => return end,
                },
                m = recv_opt(ui_rx) => match m {
                    Some(m) => st.ui_message(m),
                    None => return (close::ENDED, "the machine's UI ended"),
                },
                Some(code) = notice_rx.recv() => st.send(AgentToViewer::Notice { code }),
            };
            if let Err(end) = step {
                return end;
            }
        }
    };
    let mut vid_rx = vid_rx;
    let end = tokio::select! {
        end = main => end,
        end = write_loop(link, &mut ctl_rx, &mut vid_rx) => end,
    };
    // Dropping these stops both threads, even one blocked on a full video queue; the
    // input thread releases what it holds. Nothing here waits for the viewer.
    drop(vid_rx);
    drop(st);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture.join();
        if let Some(h) = input {
            let _ = h.join();
        }
    })
    .await;
    (end, ctl_rx)
}

/// Sends control records before video. Ends when the socket fails or capture stops.
async fn write_loop(
    link: &mut Link,
    ctl: &mut mpsc::Receiver<Vec<u8>>,
    vid: &mut mpsc::Receiver<Vec<u8>>,
) -> End {
    loop {
        let rec = tokio::select! {
            biased;
            Some(m) = ctl.recv() => m,
            m = vid.recv() => match m {
                Some(m) => m,
                None => return (close::ENDED, "capture stopped"),
            },
        };
        if link.send(&rec).await.is_err() {
            return (close::ENDED, "write failed");
        }
    }
}

type Step = Result<(), End>;

/// The session's handling of viewer and UI messages. Every channel is bounded and
/// nothing here waits: a full channel to the viewer or to input ends the session.
struct State {
    scope: Scope,
    ui: Option<mpsc::Sender<ToUi>>,
    ctl: mpsc::Sender<Vec<u8>>,
    cap: std_mpsc::SyncSender<CapCmd>,
    input: Option<std_mpsc::SyncSender<ViewerToAgent>>,
    files: Files,
}

impl State {
    fn send(&self, m: AgentToViewer) -> Step {
        self.ctl
            .try_send(Payload::Json(m).encode())
            .map_err(|_| (close::ENDED, "viewer not reading"))
    }

    fn to_ui(&self, m: ToUi) -> bool {
        self.ui.as_ref().is_some_and(|u| u.try_send(m).is_ok())
    }

    fn capture(&self, c: CapCmd) -> Step {
        // Full only if the viewer floods; acks beyond the cap carry no information.
        let _ = self.cap.try_send(c);
        Ok(())
    }

    fn viewer(&mut self, plain: &[u8]) -> Step {
        match Payload::<ViewerToAgent>::decode(plain) {
            Ok(Payload::Json(m)) => self.message(m),
            Ok(Payload::File(c)) => self.chunk(c),
            _ => Err(BAD_MESSAGE),
        }
    }

    fn message(&mut self, m: ViewerToAgent) -> Step {
        use ViewerToAgent::*;
        if !allowed(&m, self.scope) {
            return match m {
                Hello {} => Err(BAD_MESSAGE),
                FileBegin { id, .. } => self.send(AgentToViewer::FileDone { id, ok: false }),
                _ => Ok(()),
            };
        }
        match m {
            Hello {} => Err(BAD_MESSAGE),
            Bye {} => Err(VIEWER_LEFT),
            Cad {} => {
                platform::send_cad();
                Ok(())
            }
            Monitor { id } => self.capture(CapCmd::Select(id)),
            Keyframe {} => self.capture(CapCmd::Keyframe),
            Ack { frame } => self.capture(CapCmd::Ack(frame, Instant::now())),
            Clipboard { text } => {
                self.to_ui(ToUi::Clipboard(text));
                Ok(())
            }
            FileBegin { id, name, size } => {
                if self.files.begin(id, size) && self.to_ui(ToUi::FileBegin { id, name, size }) {
                    Ok(())
                } else {
                    self.fail(id)
                }
            }
            FileEnd { id, sha256 } => {
                if self.files.end(id) && self.to_ui(ToUi::FileEnd { id, sha256 }) {
                    Ok(())
                } else {
                    self.fail(id)
                }
            }
            FileCancel { id } => {
                if self.files.remove(id) {
                    self.to_ui(ToUi::FileCancel { id });
                }
                Ok(())
            }
            Mouse { .. }
            | Button { .. }
            | Wheel { .. }
            | Key { .. }
            | Text { .. }
            | ReleaseAll {} => match &self.input {
                Some(tx) => tx.try_send(m).map_err(|_| (close::ENDED, "input stalled")),
                None => Ok(()),
            },
        }
    }

    fn chunk(&mut self, c: FileChunk<'_>) -> Step {
        if !self.scope.files {
            return Ok(());
        }
        // ponytail: no flow control towards the UI; a viewer that keeps more unacknowledged
        // than the UI channel holds (64 KiB a slot) fails the file. Viewers window on
        // `file_ack`; add awaiting here if UI writes prove slow.
        match self.files.chunk(c.id, c.data.len()) {
            // Chunks still on the way after a cancel or a failure.
            None => Ok(()),
            Some(true)
                if self.to_ui(ToUi::FileChunk {
                    id: c.id,
                    data: c.data.to_vec(),
                }) =>
            {
                Ok(())
            }
            Some(_) => self.fail(c.id),
        }
    }

    fn fail(&mut self, id: u32) -> Step {
        if self.files.remove(id) {
            self.to_ui(ToUi::FileCancel { id });
        }
        self.send(AgentToViewer::FileDone { id, ok: false })
    }

    /// `FromUi` may come from a process the logged-on user controls: check everything.
    fn ui_message(&mut self, m: FromUi) -> Step {
        let too_large = AgentToViewer::Notice {
            code: Notice::ClipboardTooLarge,
        };
        match m {
            FromUi::Disconnect => Err((close::ENDED, "disconnected at the machine")),
            FromUi::Clipboard(text) if self.scope.clipboard => {
                if text.len() > MAX_CLIPBOARD {
                    return self.send(too_large);
                }
                let rec = Payload::Json(AgentToViewer::Clipboard { text }).encode();
                if rec.len() + TAG > MAX_MESSAGE {
                    return self.send(too_large);
                }
                self.ctl
                    .try_send(rec)
                    .map_err(|_| (close::ENDED, "viewer not reading"))
            }
            FromUi::ClipboardTooLarge if self.scope.clipboard => self.send(too_large),
            FromUi::FileAck { id, received } if self.files.ui_ack(id, received) => {
                self.send(AgentToViewer::FileAck { id, received })
            }
            FromUi::FileDone { id, ok } => match self.files.ui_done(id) {
                Some(ended) => self.send(AgentToViewer::FileDone {
                    id,
                    ok: ok && ended,
                }),
                None => Ok(()),
            },
            _ => Ok(()),
        }
    }
}

/// Files the viewer is sending: declared size, bytes passed to the UI, and whether
/// `file_end` was passed on.
#[derive(Default)]
struct Files(HashMap<u32, (u64, u64, bool)>);

impl Files {
    fn begin(&mut self, id: u32, size: u64) -> bool {
        if self.0.contains_key(&id) || self.0.len() >= MAX_FILES {
            return false;
        }
        self.0.insert(id, (size, 0, false));
        true
    }

    /// `None` for an unknown id; `Some(false)` if the chunk does not fit.
    fn chunk(&mut self, id: u32, len: usize) -> Option<bool> {
        let (size, received, ended) = self.0.get_mut(&id)?;
        let fits = !*ended && *received + len as u64 <= *size;
        if fits {
            *received += len as u64;
        }
        Some(fits)
    }

    fn end(&mut self, id: u32) -> bool {
        match self.0.get_mut(&id) {
            Some((size, received, ended)) if !*ended && received == size => {
                *ended = true;
                true
            }
            _ => false,
        }
    }

    fn remove(&mut self, id: u32) -> bool {
        self.0.remove(&id).is_some()
    }

    fn ui_ack(&self, id: u32, received: u64) -> bool {
        self.0.get(&id).is_some_and(|f| received <= f.1)
    }

    /// Whether `file_end` was passed on, for an open id.
    fn ui_done(&mut self, id: u32) -> Option<bool> {
        self.0.remove(&id).map(|f| f.2)
    }
}

fn input_thread(
    rx: std_mpsc::Receiver<ViewerToAgent>,
    monitors: watch::Receiver<Vec<Monitor>>,
    notices: mpsc::Sender<Notice>,
) {
    let mut input = platform::Input::new();
    let mut last = None;
    while let Ok(m) = rx.recv() {
        let notice = input.handle(&m, &monitors.borrow());
        if let Some(n) = notice
            && last != notice
        {
            let _ = notices.try_send(n);
        }
        last = notice;
    }
    input.release_all();
}

fn capture_thread(
    cmds: std_mpsc::Receiver<CapCmd>,
    out: mpsc::Sender<Vec<u8>>,
    monitors: watch::Sender<Vec<Monitor>>,
    ready: ReadyInfo,
) {
    platform::keep_awake(true);
    capture(&cmds, &out, &monitors, ready);
    platform::keep_awake(false);
}

/// Captures, converts and encodes until the session ends. Nothing goes out before
/// `ready`; frames are skipped, never dropped once encoded, while the viewer is behind.
fn capture(
    cmds: &std_mpsc::Receiver<CapCmd>,
    out: &mpsc::Sender<Vec<u8>>,
    monitors: &watch::Sender<Vec<Monitor>>,
    ready: ReadyInfo,
) -> Option<()> {
    let json = |m| Payload::Json(m).encode();
    let start = Instant::now();
    let mut screen = platform::Screen::new();
    let mut img = convert::I420::default();
    let mut dirty = false;
    let mut enc: Option<(vp9::Encoder, u32)> = None;
    let mut pacer = pace::Pacer::new(0, 0);
    let mut ready = Some(ready);
    let mut frame = 0u32;
    let mut last_pts = -1;
    let mut pointer = None;
    let mut warned = false;
    loop {
        let apply = |c, pacer: &mut pace::Pacer, screen: &mut platform::Screen| match c {
            CapCmd::Select(id) => screen.select(id),
            CapCmd::Keyframe => pacer.request_key(),
            CapCmd::Ack(f, at) => pacer.acked(f, at),
        };
        loop {
            match cmds.try_recv() {
                Ok(c) => apply(c, &mut pacer, &mut screen),
                Err(std_mpsc::TryRecvError::Empty) => break,
                Err(std_mpsc::TryRecvError::Disconnected) => return None,
            }
        }
        if pacer.over_cap() {
            match cmds.recv_timeout(NO_CHANGE_WAIT) {
                Ok(c) => apply(c, &mut pacer, &mut screen),
                Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                Err(std_mpsc::RecvTimeoutError::Disconnected) => return None,
            }
            continue;
        }
        let refining = !dirty && pacer.refining();
        let timeout = if dirty || refining {
            pacer.wait(Instant::now(), refining).unwrap_or_default()
        } else {
            NO_CHANGE_WAIT
        };
        let update = screen.next(timeout, &mut |f| match img.convert(f) {
            Ok(()) => dirty = true,
            Err(e) if !warned => {
                warned = true;
                platform::log_event(&format!("capture: {e}"));
            }
            Err(_) => {}
        });
        if let Some((mut list, active)) = update.monitors {
            list.truncate(MAX_MONITORS);
            monitors.send_replace(list.clone());
            let m = match ready.take() {
                Some(r) => AgentToViewer::Ready {
                    name: r.name,
                    os: r.os,
                    scope: r.scope,
                    monitors: list,
                    active,
                },
                None => AgentToViewer::Monitors {
                    monitors: list,
                    active,
                },
            };
            out.blocking_send(json(m)).ok()?;
            // A new monitor or size starts a new stream with a keyframe.
            enc = None;
        }
        if ready.is_some() {
            continue;
        }
        if let Some(s) = update.shape
            && s.rgba.len() == usize::from(s.width) * usize::from(s.height) * 4
        {
            let shape = farsight_proto::msg::CursorShape {
                hot_x: s.hot_x,
                hot_y: s.hot_y,
                width: s.width,
                height: s.height,
                rgba: &s.rgba,
            };
            let rec = Payload::<AgentToViewer>::Cursor(shape).encode();
            if rec.len() + TAG <= MAX_MESSAGE {
                out.blocking_send(rec).ok()?;
            }
        }
        if update.pointer.is_some() && update.pointer != pointer {
            pointer = update.pointer;
            let (x, y, visible) = update.pointer?;
            out.blocking_send(json(AgentToViewer::Cursor { x, y, visible }))
                .ok()?;
        }
        if let Some(code) = update.notice {
            out.blocking_send(json(AgentToViewer::Notice { code }))
                .ok()?;
        }

        let now = Instant::now();
        let refining = !dirty && pacer.refining();
        if img.width == 0 || !(dirty || refining) || pacer.wait(now, refining).is_some() {
            continue;
        }
        let (w, h) = (img.width, img.height);
        let fresh = enc.is_none();
        if fresh {
            if frame == 0 {
                pacer = pace::Pacer::new(w, h);
            }
            match vp9::Encoder::new(w, h, pacer.kbps()) {
                Ok(e) => enc = Some((e, pacer.kbps())),
                Err(e) => {
                    platform::log_event(&format!("encoder: {e}"));
                    let notice = AgentToViewer::Notice {
                        code: Notice::CaptureFailed,
                    };
                    let _ = out.blocking_send(json(notice));
                    return None;
                }
            }
        }
        let (encoder, kbps) = enc.as_mut()?;
        if *kbps != pacer.kbps() && encoder.set_bitrate(pacer.kbps()).is_ok() {
            *kbps = pacer.kbps();
        }
        let key = fresh || pacer.key_due(now);
        // Strictly increasing, even for two frames in the same millisecond.
        let pts = (now.duration_since(start).as_millis() as i64).max(last_pts + 1);
        last_pts = pts;
        let packets = match encoder.encode(&img.y, &img.u, &img.v, pts, key) {
            Ok(p) => p,
            Err(e) => {
                platform::log_event(&format!("encoder: {e}"));
                enc = None;
                continue;
            }
        };
        if dirty {
            pacer.changed();
            dirty = false;
        } else {
            pacer.take_refine();
        }
        for p in packets {
            let video = Video {
                codec: CODEC_VP9,
                key: p.key,
                frame,
                width: w as u16,
                height: h as u16,
                time_ms: pts as u32,
                data: &p.data,
            };
            let rec = Payload::<AgentToViewer>::Video(video).encode();
            if rec.len() + TAG > MAX_MESSAGE {
                // ponytail: a frame over 4 MiB is lost and the stream restarts at a
                // keyframe; split frames across records if huge screens hit this.
                enc = None;
                break;
            }
            out.blocking_send(rec).ok()?;
            pacer.sent(frame, p.key, now);
            frame = frame.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ViewerToAgent as V;

    #[test]
    fn refusals_log_at_most_ten_lines_a_minute() {
        let (mut limit, t0) = (LogLimit::new(), Instant::now());
        let mut lines = Vec::new();
        for _ in 0..11 {
            limited(&mut limit, t0, "refused", |l| lines.push(l.to_owned()));
        }
        assert_eq!(lines, ["refused"; 10]);
        lines.clear();
        limited(&mut limit, t0 + Duration::from_secs(60), "refused", |l| {
            lines.push(l.to_owned())
        });
        assert_eq!(
            lines,
            [
                "1 similar events in the last minute were not logged",
                "refused"
            ]
        );
    }

    struct Ends {
        ctl: mpsc::Receiver<Vec<u8>>,
        ui: mpsc::Receiver<ToUi>,
        cap: std_mpsc::Receiver<CapCmd>,
        input: std_mpsc::Receiver<ViewerToAgent>,
    }

    fn state(control: bool, clipboard: bool, files: bool) -> (State, Ends) {
        let (ctl, ctl_rx) = mpsc::channel(64);
        let (ui, ui_rx) = mpsc::channel(64);
        let (cap, cap_rx) = std_mpsc::sync_channel(64);
        let (input, input_rx) = std_mpsc::sync_channel(64);
        let st = State {
            scope: Scope {
                control,
                clipboard,
                files,
            },
            ui: Some(ui),
            ctl,
            cap,
            // As in `live`: no input thread without control.
            input: control.then_some(input),
            files: Files::default(),
        };
        let ends = Ends {
            ctl: ctl_rx,
            ui: ui_rx,
            cap: cap_rx,
            input: input_rx,
        };
        (st, ends)
    }

    impl Ends {
        fn ctl(&mut self) -> Vec<AgentToViewer> {
            std::iter::from_fn(|| self.ctl.try_recv().ok())
                .map(|r| match Payload::<AgentToViewer>::decode(&r) {
                    Ok(Payload::Json(m)) => m,
                    _ => panic!("not json"),
                })
                .collect()
        }
        fn ui(&mut self) -> Vec<ToUi> {
            std::iter::from_fn(|| self.ui.try_recv().ok()).collect()
        }
        fn input(&mut self) -> usize {
            self.input.try_iter().count()
        }
        fn cap(&mut self) -> usize {
            self.cap.try_iter().count()
        }
    }

    fn chunk(id: u32, data: &[u8]) -> Vec<u8> {
        Payload::<ViewerToAgent>::File(FileChunk { id, data }).encode()
    }

    #[test]
    fn scope_is_enforced_on_every_viewer_message() {
        let input = [
            V::Mouse {
                monitor: 0,
                x: 1,
                y: 2,
            },
            V::Button {
                button: 0,
                down: true,
            },
            V::Wheel { dx: 0, dy: 120 },
            V::Key {
                code: "KeyA".into(),
                down: true,
            },
            V::Text { text: "é".into() },
            V::ReleaseAll {},
        ];
        for (control, clipboard, files) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
            (true, true, true),
        ] {
            let (mut st, mut e) = state(control, clipboard, files);
            for m in &input {
                assert!(st.message(m.clone()).is_ok());
            }
            assert_eq!(e.input(), if control { input.len() } else { 0 });
            // Ctrl+Alt+Del goes to the platform directly; out of scope it is ignored.
            assert!(st.message(V::Cad {}).is_ok());

            assert!(st.message(V::Clipboard { text: "x".into() }).is_ok());
            assert_eq!(e.ui().len(), usize::from(clipboard));

            assert!(
                st.message(V::FileBegin {
                    id: 7,
                    name: "a.txt".into(),
                    size: 3
                })
                .is_ok()
            );
            assert!(st.viewer(&chunk(7, b"abc")).is_ok());
            let end = V::FileEnd {
                id: 7,
                sha256: "0".repeat(64),
            };
            assert!(st.message(end).is_ok());
            assert!(st.message(V::FileCancel { id: 7 }).is_ok());
            let ui = e.ui();
            if files {
                assert_eq!(ui.len(), 4);
                assert!(matches!(ui[0], ToUi::FileBegin { id: 7, size: 3, .. }));
                assert!(matches!(&ui[1], ToUi::FileChunk { id: 7, data } if data == b"abc"));
                assert!(matches!(ui[2], ToUi::FileEnd { id: 7, .. }));
                assert!(matches!(ui[3], ToUi::FileCancel { id: 7 }));
                assert!(e.ctl().is_empty());
            } else {
                assert!(ui.is_empty());
                assert_eq!(e.ctl(), [AgentToViewer::FileDone { id: 7, ok: false }]);
            }

            // Always allowed.
            for m in [V::Monitor { id: 1 }, V::Keyframe {}, V::Ack { frame: 0 }] {
                assert!(st.message(m).is_ok());
            }
            assert_eq!(e.cap(), 3);
            assert_eq!(st.message(V::Bye {}), Err(VIEWER_LEFT));
            assert_eq!(st.message(V::Hello {}), Err(BAD_MESSAGE));
        }
    }

    #[test]
    fn allowed_follows_the_scope_for_every_message() {
        let (control, clipboard, files, always, never) = (0, 1, 2, 3, 4);
        let each = [
            (
                V::Mouse {
                    monitor: 0,
                    x: 0,
                    y: 0,
                },
                control,
            ),
            (
                V::Button {
                    button: 0,
                    down: true,
                },
                control,
            ),
            (V::Wheel { dx: 0, dy: 0 }, control),
            (
                V::Key {
                    code: "KeyA".into(),
                    down: true,
                },
                control,
            ),
            (V::Text { text: "a".into() }, control),
            (V::ReleaseAll {}, control),
            (V::Cad {}, control),
            (V::Clipboard { text: "a".into() }, clipboard),
            (
                V::FileBegin {
                    id: 0,
                    name: "a".into(),
                    size: 0,
                },
                files,
            ),
            (
                V::FileEnd {
                    id: 0,
                    sha256: "0".repeat(64),
                },
                files,
            ),
            (V::FileCancel { id: 0 }, files),
            (V::Monitor { id: 0 }, always),
            (V::Keyframe {}, always),
            (V::Ack { frame: 0 }, always),
            (V::Bye {}, always),
            (V::Hello {}, never),
        ];
        for bits in 0..8u8 {
            let scope = Scope {
                control: bits & 1 != 0,
                clipboard: bits & 2 != 0,
                files: bits & 4 != 0,
            };
            for (m, need) in &each {
                let want = match *need {
                    0 => scope.control,
                    1 => scope.clipboard,
                    2 => scope.files,
                    3 => true,
                    _ => false,
                };
                assert_eq!(allowed(m, scope), want, "{m:?} with {scope:?}");
            }
        }
    }

    #[test]
    fn video_and_cursor_records_from_the_viewer_end_the_session() {
        let (mut st, _e) = state(true, true, true);
        let video = Payload::<ViewerToAgent>::Video(Video {
            codec: 0,
            key: true,
            frame: 0,
            width: 1,
            height: 1,
            time_ms: 0,
            data: &[],
        });
        assert_eq!(st.viewer(&video.encode()), Err(BAD_MESSAGE));
        assert_eq!(st.viewer(b"\x00{\"t\":\"nope\"}"), Err(BAD_MESSAGE));
        assert_eq!(st.viewer(b""), Err(BAD_MESSAGE));
    }

    #[test]
    fn file_sizes_are_enforced() {
        let (mut st, mut e) = state(false, false, true);
        assert!(
            st.message(V::FileBegin {
                id: 1,
                name: "a".into(),
                size: 4
            })
            .is_ok()
        );
        // A second transfer with the same id fails both.
        assert!(
            st.message(V::FileBegin {
                id: 1,
                name: "b".into(),
                size: 4
            })
            .is_ok()
        );
        assert_eq!(e.ctl(), [AgentToViewer::FileDone { id: 1, ok: false }]);
        assert!(
            st.message(V::FileBegin {
                id: 2,
                name: "a".into(),
                size: 4
            })
            .is_ok()
        );
        assert!(st.viewer(&chunk(2, b"abc")).is_ok());
        // End before all bytes arrived.
        assert!(
            st.message(V::FileEnd {
                id: 2,
                sha256: "0".repeat(64)
            })
            .is_ok()
        );
        assert_eq!(e.ctl(), [AgentToViewer::FileDone { id: 2, ok: false }]);
        assert!(
            st.message(V::FileBegin {
                id: 3,
                name: "a".into(),
                size: 2
            })
            .is_ok()
        );
        // More bytes than declared.
        assert!(st.viewer(&chunk(3, b"abc")).is_ok());
        assert_eq!(e.ctl(), [AgentToViewer::FileDone { id: 3, ok: false }]);
        // Chunks for a finished or unknown id are dropped.
        assert!(st.viewer(&chunk(3, b"a")).is_ok());
        assert!(e.ctl().is_empty());
        let ui = e.ui();
        assert_eq!(
            ui.iter()
                .filter(|m| matches!(m, ToUi::FileCancel { .. }))
                .count(),
            3
        );
    }

    #[test]
    fn ui_messages_are_checked() {
        let (mut st, mut e) = state(true, false, true);
        // Out of scope or unasked: ignored.
        assert!(st.ui_message(FromUi::Clipboard("secret".into())).is_ok());
        assert!(st.ui_message(FromUi::ClipboardTooLarge).is_ok());
        assert!(st.ui_message(FromUi::Answer(Answer::Control)).is_ok());
        assert!(st.ui_message(FromUi::NewCode).is_ok());
        // Acks and results only for open files, never beyond what was passed on.
        assert!(
            st.ui_message(FromUi::FileAck { id: 1, received: 0 })
                .is_ok()
        );
        assert!(st.ui_message(FromUi::FileDone { id: 1, ok: true }).is_ok());
        assert!(e.ctl().is_empty());
        assert!(
            st.message(V::FileBegin {
                id: 1,
                name: "a".into(),
                size: 2
            })
            .is_ok()
        );
        assert!(st.viewer(&chunk(1, b"a")).is_ok());
        assert!(
            st.ui_message(FromUi::FileAck { id: 1, received: 2 })
                .is_ok()
        );
        assert!(
            st.ui_message(FromUi::FileAck { id: 1, received: 1 })
                .is_ok()
        );
        // Done before `file_end` cannot be a success.
        assert!(st.ui_message(FromUi::FileDone { id: 1, ok: true }).is_ok());
        assert_eq!(
            e.ctl(),
            [
                AgentToViewer::FileAck { id: 1, received: 1 },
                AgentToViewer::FileDone { id: 1, ok: false }
            ]
        );
        assert_eq!(
            st.ui_message(FromUi::Disconnect),
            Err((close::ENDED, "disconnected at the machine"))
        );

        let (mut st, mut e) = state(false, true, false);
        assert!(st.ui_message(FromUi::Clipboard("hi".into())).is_ok());
        assert!(
            st.ui_message(FromUi::Clipboard("x".repeat(MAX_CLIPBOARD + 1)))
                .is_ok()
        );
        // Within 1 MiB but over 4 MiB once escaped.
        assert!(
            st.ui_message(FromUi::Clipboard("\u{1}".repeat(MAX_CLIPBOARD)))
                .is_ok()
        );
        let notice = AgentToViewer::Notice {
            code: Notice::ClipboardTooLarge,
        };
        assert_eq!(
            e.ctl(),
            [
                AgentToViewer::Clipboard { text: "hi".into() },
                notice.clone(),
                notice
            ]
        );
    }
}
