//! The seam between the session logic and the operating system. `win` is the real
//! platform. `fake` is a test pattern for Linux, so the whole path can be tested there.
//! Both export the same names: `Screen`, `Input`, `start_ui`, `send_cad` and `log_event`.

use farsight_proto::msg::{Monitor, Notice};

#[cfg(not(windows))]
pub use crate::fake::{Input, Screen, log_event, send_cad, start_ui};
#[cfg(windows)]
pub use crate::win::{input::Input, log_event, screen::Screen, service::send_cad, spawn::start_ui};

/// One captured image, valid only during the callback. `bgra` rows are `stride` bytes apart.
pub struct Frame<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgra: &'a [u8],
}

/// Everything but the image that one `Screen::next` call found out.
#[derive(Default)]
pub struct Update {
    /// Position in pixels of the active monitor's frame, and whether the pointer is shown.
    pub pointer: Option<(i32, i32, bool)>,
    pub shape: Option<Shape>,
    /// Set when the monitor list or the active monitor changed, and on the first call.
    pub monitors: Option<(Vec<Monitor>, u32)>,
    /// Trouble the operator should know about. Reported once each time it starts.
    pub notice: Option<Notice>,
}

/// A pointer image: `width * height` RGBA pixels, rows top first.
pub struct Shape {
    pub hot_x: u16,
    pub hot_y: u16,
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

// Screen, used on one dedicated thread that owns no windows:
//   Screen::new() -> Screen
//   screen.select(id: u32)                  show another monitor; an unknown id is ignored
//   screen.next(timeout, on_frame) -> Update
//       Waits up to `timeout` for a change, and calls `on_frame(&Frame)` at most once, when
//       the image changed or a new monitor was selected. It never fails: after an error it
//       rebuilds by itself, backs off within `timeout`, and reports a notice.
//
// Input, used on one dedicated thread that owns no windows:
//   Input::new() -> Input
//   input.handle(&ViewerToAgent, &[Monitor]) -> Option<Notice>
//       Takes Mouse, Button, Wheel, Key, Text and ReleaseAll, and ignores the rest.
//   input.release_all()                     also runs on drop
//
// send_cad() -> bool                        asks for Ctrl+Alt+Del; false if this agent cannot
// log_event(&str)                           Windows event log, or stderr
// start_ui() -> Option<UiLink>             unattended only; None if nobody is logged on

/// Keeps the machine and its display awake (`true`) or lets them sleep again (`false`).
/// The state belongs to the calling thread, so call both on the same long-lived thread.
pub fn keep_awake(on: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::System::Power::{
            ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        let flags = if on {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: takes flags only.
        unsafe { SetThreadExecutionState(flags) };
    }
    #[cfg(not(windows))]
    let _ = on;
}

/// Capacity of each `UiLink` channel. File chunks go to the UI without waiting, and a
/// viewer keeps up to 2 MiB unacknowledged, which is 32 chunks; the rest is headroom.
pub const UI_QUEUE: usize = 64;

/// The link to the process or thread that talks to the person at the machine. It is
/// either a child process running as the logged-on user or, in assist mode, the main
/// thread of this process. When `rx` ends, the UI is gone and the session must end.
pub struct UiLink {
    pub tx: tokio::sync::mpsc::Sender<ToUi>,
    pub rx: tokio::sync::mpsc::Receiver<FromUi>,
}

/// Session logic to UI.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ToUi {
    /// Assist mode: the code to read out, or why there is none.
    Code(CodeState),
    /// Assist mode: ask the person whether to allow this operator.
    Ask {
        operator: String,
        server: String,
    },
    /// Show the banner for as long as the session lasts.
    SessionStarted {
        operator: String,
        control: bool,
    },
    /// Hide the banner, drop unfinished files.
    SessionEnded,
    /// Put this text on the clipboard.
    Clipboard(String),
    FileBegin {
        id: u32,
        name: String,
        size: u64,
    },
    FileChunk {
        id: u32,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    FileEnd {
        id: u32,
        sha256: String,
    },
    FileCancel {
        id: u32,
    },
}

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CodeState {
    Connecting,
    /// For example `1234 567 890`.
    Ready(String),
    /// Nine wrong attempts. The person must ask for a new code.
    TooManyAttempts,
    /// The server cannot be reached or refused, with a reason to show.
    Failed(String),
}

/// UI to session logic. In unattended mode this comes from a process the logged-on
/// user controls, so treat it as untrusted.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FromUi {
    Answer(Answer),
    /// The person pressed Disconnect.
    Disconnect,
    /// Assist mode: the person asked for a new code.
    NewCode,
    /// The clipboard text changed. Never an echo of `ToUi::Clipboard`.
    Clipboard(String),
    ClipboardTooLarge,
    FileAck {
        id: u32,
        received: u64,
    },
    FileDone {
        id: u32,
        ok: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Answer {
    Control,
    ViewOnly,
    Decline,
}

mod b64 {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(d)?)
            .map_err(D::Error::custom)
    }
}
