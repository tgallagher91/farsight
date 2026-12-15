//! Messages, handshake and encryption shared by the agent, the server and the viewer.
//!
//! - [`msg`]: JSON messages on `/ws/agent` and inside a session, and the binary layouts.
//! - [`handshake`]: SPAKE2 key exchange and the [`Sealer`]/[`Opener`] record layer.
//! - [`keys`]: agent signatures, access keys, assist codes and the handshake [`Password`].

pub mod handshake;
pub mod keys;
pub mod msg;
#[cfg(feature = "wasm")]
mod wasm;

pub use handshake::{AgentConfirm, Mode, Opener, Sealer, ViewerConfirm, ViewerStart};
pub use keys::Password;

use core::{fmt, time::Duration};

/// Largest relay WebSocket message in either direction, sealed or not.
pub const MAX_MESSAGE: usize = 4 * 1024 * 1024;
/// Largest message on `/ws/agent`, which is read before the agent is authenticated.
/// The largest legitimate one, `enroll` with every field fully `\u`-escaped, is about 19 KiB.
pub const MAX_CONTROL: usize = 64 * 1024;
/// Largest clipboard text, in UTF-8 bytes. JSON escaping can still push a message of
/// this size past [`MAX_MESSAGE`]; then `seal` fails with [`Error::Length`] and the
/// sender treats the text as too large.
pub const MAX_CLIPBOARD: usize = 1024 * 1024;
/// File data per file chunk; the last chunk of a file may be shorter.
pub const FILE_CHUNK: usize = 64 * 1024;
/// Largest file that can be sent.
pub const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024 * 1024;
/// Largest name, key code, version, typed text or error message, in UTF-8 bytes.
pub const MAX_FIELD: usize = 1024;
/// Most monitors in a monitor list.
pub const MAX_MONITORS: usize = 64;
/// Time either side allows from opening the relay to finishing the handshake.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// WebSocket close codes used by the server and the agent.
pub mod close {
    /// The session ended normally.
    pub const ENDED: u16 = 4000;
    /// The machine is not connected to the server.
    pub const MACHINE_OFFLINE: u16 = 4001;
    /// The agent did not open the relay in time.
    pub const NO_ANSWER: u16 = 4002;
    /// Not logged in, wrong origin, or the agent refused.
    pub const NOT_ALLOWED: u16 = 4003;
    /// Another viewer took over this machine.
    pub const REPLACED: u16 = 4004;
}

/// Every failure in this crate. Each one means: close the connection, except
/// [`Error::Length`] from [`Sealer::seal`], which only refuses that one record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The peer uses another handshake version.
    Version,
    /// A message has the wrong length, or would exceed [`MAX_MESSAGE`] ([`MAX_CONTROL`] on `/ws/agent`).
    Length,
    /// A PAKE message is malformed, from the wrong side, a small-order point, or our own reflected.
    Pake,
    /// Key confirmation failed: wrong password, mode or target, or tampering.
    Confirm,
    /// A record did not decrypt: tampered, replayed, reordered or truncated.
    Open,
    /// The record counter is used up.
    Exhausted,
    /// Bad JSON, an unknown type or field, a value out of range, or a bad binary layout.
    Decode,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Version => "unsupported handshake version",
            Error::Length => "wrong message length",
            Error::Pake => "bad key exchange message",
            Error::Confirm => "key confirmation failed",
            Error::Open => "record did not decrypt",
            Error::Exhausted => "record counter exhausted",
            Error::Decode => "malformed message",
        })
    }
}

impl std::error::Error for Error {}

/// `N` bytes from the operating system's random number generator.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the operating system's random number generator failed");
    b
}
