//! Messages. JSON messages are objects whose `t` field names the type in snake_case.
//! Decoding rejects unknown types, unknown fields and out-of-range values.
//!
//! On `/ws/agent` (text frames): [`ServerToAgent`] and [`AgentToServer`].
//! Inside a session, each decrypted record is a [`Payload`]: its first byte is the kind.

use crate::{
    Error, FILE_CHUNK, MAX_CLIPBOARD, MAX_CONTROL, MAX_FIELD, MAX_FILE_SIZE, MAX_MESSAGE,
    MAX_MONITORS,
};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};

/// Server to agent on `/ws/agent`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServerToAgent {
    /// The first message: 32 random bytes, base64 in JSON, for the agent to sign.
    Challenge {
        #[serde(with = "b64")]
        nonce: [u8; 32],
    },
    /// `enroll` or `hello` was accepted. `machine` is the machine's id (a [`token`](crate::keys::new_token)).
    Welcome {
        #[serde(deserialize_with = "token")]
        machine: String,
    },
    /// `assist` was accepted. `number` is the 4-digit routing number that starts the assist code.
    AssistReady {
        #[serde(deserialize_with = "routing")]
        number: String,
    },
    /// The request was refused; the server closes the connection after this.
    Error {
        code: ErrorCode,
        #[serde(deserialize_with = "field")]
        message: String,
    },
    /// A viewer is waiting: open `/ws/relay/{session}`. `operator` is the name shown at the machine.
    Connect {
        #[serde(deserialize_with = "token")]
        session: String,
        #[serde(deserialize_with = "field")]
        operator: String,
    },
}

/// Why the server refused an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The message was malformed or not expected now.
    BadRequest,
    /// The machine is unknown or removed, or the signature does not verify.
    Unauthorized,
    /// The enrolment token is unknown, used or expired.
    BadToken,
    /// The server does not support this agent version.
    Version,
    /// The server cannot take the agent now; try again later.
    Busy,
}

/// Agent to server on `/ws/agent`, answering `challenge`. `sig` is
/// [`keys::sign_auth`](crate::keys::sign_auth) over the challenge nonce, base64 in JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentToServer {
    /// First connection of an unattended agent: registers `public_key` with a one-time token.
    Enroll {
        #[serde(deserialize_with = "token")]
        token: String,
        #[serde(with = "b64")]
        public_key: [u8; 32],
        #[serde(deserialize_with = "field")]
        name: String,
        #[serde(deserialize_with = "field")]
        os: String,
        #[serde(deserialize_with = "field")]
        version: String,
        #[serde(with = "b64")]
        sig: [u8; 64],
    },
    /// Every later connection of an enrolled agent.
    Hello {
        #[serde(deserialize_with = "token")]
        machine: String,
        #[serde(deserialize_with = "field")]
        name: String,
        #[serde(deserialize_with = "field")]
        os: String,
        #[serde(deserialize_with = "field")]
        version: String,
        #[serde(with = "b64")]
        sig: [u8; 64],
    },
    /// An assist-mode agent asking for a routing number.
    Assist {
        #[serde(deserialize_with = "field")]
        name: String,
        #[serde(deserialize_with = "field")]
        os: String,
        #[serde(deserialize_with = "field")]
        version: String,
    },
}

/// Viewer to agent, inside a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum ViewerToAgent {
    /// First message after the handshake. The agent answers `waiting`, `denied` or `ready`.
    Hello {},
    /// Pointer position in whole pixels of monitor `monitor`'s frame. The agent clamps it to the monitor.
    Mouse { monitor: u32, x: i32, y: i32 },
    /// Button 0 to 4 as in `MouseEvent.button`: main, middle, secondary, back, forward.
    Button {
        #[serde(deserialize_with = "button")]
        button: u8,
        down: bool,
    },
    /// Wheel movement in whole 120ths of a notch. Positive `dy` scrolls down, positive `dx` right.
    Wheel { dx: i32, dy: i32 },
    /// A key by `KeyboardEvent.code`, for example `KeyA` or `ShiftLeft`.
    Key {
        #[serde(deserialize_with = "field")]
        code: String,
        down: bool,
    },
    /// Composed text typed as Unicode characters, for input that has no single key.
    Text {
        #[serde(deserialize_with = "field")]
        text: String,
    },
    /// Release every key and button the agent holds down.
    ReleaseAll {},
    /// Send Ctrl+Alt+Del.
    Cad {},
    /// Show monitor `id`.
    Monitor { id: u32 },
    /// Send a keyframe next.
    Keyframe {},
    /// Frame `frame` was decoded.
    Ack { frame: u32 },
    /// Set the machine's clipboard text.
    Clipboard {
        #[serde(deserialize_with = "clipboard")]
        text: String,
    },
    /// Start sending file `id`: `size` bytes follow as file chunks with this id.
    FileBegin {
        id: u32,
        #[serde(deserialize_with = "field")]
        name: String,
        #[serde(deserialize_with = "file_size")]
        size: u64,
    },
    /// All chunks of `id` are sent. `sha256` is the file's hash in lowercase hex.
    FileEnd {
        id: u32,
        #[serde(deserialize_with = "sha256")]
        sha256: String,
    },
    /// Stop file `id`; the agent deletes what it received.
    FileCancel { id: u32 },
    /// The viewer is closing the session.
    Bye {},
}

/// Agent to viewer, inside a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentToViewer {
    /// Assist mode: waiting for the person at the machine to allow the session.
    Waiting {},
    /// The person at the machine refused. The agent closes the session.
    Denied {},
    /// The session is live. Video of monitor `active` follows.
    Ready {
        #[serde(deserialize_with = "field")]
        name: String,
        #[serde(deserialize_with = "field")]
        os: String,
        scope: Scope,
        #[serde(deserialize_with = "monitors")]
        monitors: Vec<Monitor>,
        active: u32,
    },
    /// The monitor list or the shown monitor changed.
    Monitors {
        #[serde(deserialize_with = "monitors")]
        monitors: Vec<Monitor>,
        active: u32,
    },
    /// Pointer position in pixels of the active monitor's frame, and whether the pointer is shown.
    Cursor { x: i32, y: i32, visible: bool },
    /// The machine's clipboard text changed.
    Clipboard {
        #[serde(deserialize_with = "clipboard")]
        text: String,
    },
    /// `received` bytes of file `id` are written. Sent at least every 1 MiB and at the end.
    FileAck { id: u32, received: u64 },
    /// File `id` is finished: `ok` is true if it was saved with the right hash.
    FileDone { id: u32, ok: bool },
    /// Something the operator should know about.
    Notice { code: Notice },
    /// The agent is closing the session.
    Bye {},
}

/// What the operator may do in this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    /// Mouse, keyboard and Ctrl+Alt+Del.
    pub control: bool,
    /// Clipboard text in both directions.
    pub clipboard: bool,
    /// Sending files to the machine.
    pub files: bool,
}

/// One monitor. Position and size are in physical pixels of the virtual desktop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Monitor {
    pub id: u32,
    #[serde(deserialize_with = "field")]
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
}

/// Notices from the agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Notice {
    /// The secure desktop (UAC or lock screen) is showing and this agent cannot see it.
    SecureDesktop,
    /// Windows dropped input, for example into an elevated window in assist mode.
    InputBlocked,
    /// No monitor is attached.
    NoMonitor,
    /// Capture failed and is being retried.
    CaptureFailed,
    /// The machine's clipboard text is larger than [`MAX_CLIPBOARD`] and was not sent.
    ClipboardTooLarge,
}

/// Parses one `/ws/agent` message, [`ServerToAgent`] or [`AgentToServer`], of at most
/// [`MAX_CONTROL`] bytes. Session messages go through [`Payload::decode`].
pub fn parse_control<M: DeserializeOwned>(json: &[u8]) -> Result<M, Error> {
    parse(json, MAX_CONTROL)
}

// Serde buffers a whole tagged message before it rejects an unknown field, at many
// times the input size, so the limit must suit the channel.
fn parse<M: DeserializeOwned>(json: &[u8], max: usize) -> Result<M, Error> {
    if json.len() > max {
        return Err(Error::Length);
    }
    // Serde also accepts a tagged enum as an array, `["cursor",1,2,true]`; that shape is refused.
    if json.first() != Some(&b'{') {
        return Err(Error::Decode);
    }
    serde_json::from_slice(json).map_err(|_| Error::Decode)
}

/// Serialises one JSON message.
pub fn to_json<M: Serialize>(m: &M) -> String {
    serde_json::to_string(m).expect("messages always serialise")
}

/// Record kinds: the first byte of every decrypted record.
pub const KIND_JSON: u8 = 0;
pub const KIND_VIDEO: u8 = 1;
pub const KIND_FILE: u8 = 2;
pub const KIND_CURSOR: u8 = 3;

/// Codec number in [`Video`].
pub const CODEC_VP9: u8 = 0;

/// Bytes before the data in a video record, including the kind byte.
pub const VIDEO_HEADER: usize = 16;
const FILE_HEADER: usize = 5;
const CURSOR_HEADER: usize = 9;

/// One decrypted session record. `M` is [`ViewerToAgent`] or [`AgentToViewer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Payload<'a, M> {
    Json(M),
    Video(Video<'a>),
    File(FileChunk<'a>),
    Cursor(CursorShape<'a>),
}

/// One encoded frame. Layout after the kind byte: codec u8, flags u8 (bit 0 keyframe),
/// reserved u8, frame id u32, width u16, height u16, capture time in ms u32, then data.
/// Integers are little-endian. Decoding ignores the reserved byte and other flag bits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Video<'a> {
    pub codec: u8,
    pub key: bool,
    pub frame: u32,
    pub width: u16,
    pub height: u16,
    pub time_ms: u32,
    pub data: &'a [u8],
}

/// Part of file `id`: at most [`FILE_CHUNK`] bytes, in order. Layout: id u32, then data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChunk<'a> {
    pub id: u32,
    pub data: &'a [u8],
}

/// Pointer image. Layout: hot x, hot y, width, height as u16, then width * height RGBA pixels, rows top first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorShape<'a> {
    pub hot_x: u16,
    pub hot_y: u16,
    pub width: u16,
    pub height: u16,
    pub rgba: &'a [u8],
}

impl<'a, M: DeserializeOwned> Payload<'a, M> {
    /// Decodes a decrypted record. Every length is checked; nothing here panics.
    pub fn decode(record: &'a [u8]) -> Result<Self, Error> {
        let (&kind, rest) = record.split_first().ok_or(Error::Decode)?;
        let u16_at = |i: usize| u16::from_le_bytes([rest[i], rest[i + 1]]);
        let u32_at =
            |i: usize| u32::from_le_bytes([rest[i], rest[i + 1], rest[i + 2], rest[i + 3]]);
        match kind {
            KIND_JSON => parse(rest, MAX_MESSAGE).map(Payload::Json),
            KIND_VIDEO if rest.len() >= VIDEO_HEADER - 1 => Ok(Payload::Video(Video {
                codec: rest[0],
                key: rest[1] & 1 != 0,
                frame: u32_at(3),
                width: u16_at(7),
                height: u16_at(9),
                time_ms: u32_at(11),
                data: &rest[VIDEO_HEADER - 1..],
            })),
            KIND_FILE if (FILE_HEADER - 1..=FILE_HEADER - 1 + FILE_CHUNK).contains(&rest.len()) => {
                Ok(Payload::File(FileChunk {
                    id: u32_at(0),
                    data: &rest[FILE_HEADER - 1..],
                }))
            }
            KIND_CURSOR if rest.len() >= CURSOR_HEADER - 1 => {
                let (width, height) = (u16_at(4), u16_at(6));
                let rgba = &rest[CURSOR_HEADER - 1..];
                // u64: on wasm32 a usize product can overflow.
                if rgba.len() as u64 != u64::from(width) * u64::from(height) * 4 {
                    return Err(Error::Decode);
                }
                Ok(Payload::Cursor(CursorShape {
                    hot_x: u16_at(0),
                    hot_y: u16_at(2),
                    width,
                    height,
                    rgba,
                }))
            }
            _ => Err(Error::Decode),
        }
    }
}

impl<M: Serialize> Payload<'_, M> {
    /// Encodes a record for [`Sealer::seal`](crate::Sealer::seal). The limits are not
    /// checked here; a value the peer's decoder rejects ends the session.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Payload::Json(m) => [&[KIND_JSON][..], to_json(m).as_bytes()].concat(),
            Payload::Video(v) => [
                &[KIND_VIDEO, v.codec, v.key as u8, 0][..],
                &v.frame.to_le_bytes(),
                &v.width.to_le_bytes(),
                &v.height.to_le_bytes(),
                &v.time_ms.to_le_bytes(),
                v.data,
            ]
            .concat(),
            Payload::File(c) => [&[KIND_FILE][..], &c.id.to_le_bytes(), c.data].concat(),
            Payload::Cursor(c) => [
                &[KIND_CURSOR][..],
                &c.hot_x.to_le_bytes(),
                &c.hot_y.to_le_bytes(),
                &c.width.to_le_bytes(),
                &c.height.to_le_bytes(),
                c.rgba,
            ]
            .concat(),
        }
    }
}

fn check<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
    ok: impl Fn(&T) -> bool,
) -> Result<T, D::Error> {
    let v = T::deserialize(d)?;
    if ok(&v) {
        Ok(v)
    } else {
        Err(D::Error::custom("value out of range"))
    }
}

pub(crate) fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn field<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    check(d, |s: &String| s.len() <= MAX_FIELD)
}
fn clipboard<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    check(d, |s: &String| s.len() <= MAX_CLIPBOARD)
}
fn token<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    check(d, |s: &String| crate::keys::is_token(s))
}
fn sha256<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    check(d, |s: &String| is_hex(s, 64))
}
fn routing<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    check(d, |s: &String| {
        s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit())
    })
}
fn button<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    check(d, |b: &u8| *b <= 4)
}
fn file_size<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    check(d, |n: &u64| *n <= MAX_FILE_SIZE)
}
fn monitors<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Monitor>, D::Error> {
    check(d, |m: &Vec<Monitor>| m.len() <= MAX_MONITORS)
}

mod b64 {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer, const N: usize>(v: &[u8; N], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>, const N: usize>(
        d: D,
    ) -> Result<[u8; N], D::Error> {
        let s = String::deserialize(d)?;
        let v = STANDARD.decode(s).map_err(D::Error::custom)?;
        v.try_into().map_err(|_| D::Error::custom("wrong length"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn monitor(id: u32) -> Monitor {
        Monitor {
            id,
            name: format!("Display {id}"),
            width: 2560,
            height: 1440,
            x: -2560,
            y: 0,
            primary: id == 1,
        }
    }

    fn round_trip<M: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(all: Vec<M>) {
        for m in all {
            let json = to_json(&m);
            assert_eq!(
                parse::<M>(json.as_bytes(), MAX_MESSAGE).unwrap(),
                m,
                "{json}"
            );
            let record = Payload::Json(m).encode();
            assert!(matches!(
                Payload::<M>::decode(&record),
                Ok(Payload::Json(_))
            ));
        }
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn json_round_trips() {
        let s = String::from;
        round_trip(vec![
            ServerToAgent::Challenge { nonce: [7; 32] },
            ServerToAgent::Welcome { machine: s(TOKEN) },
            ServerToAgent::AssistReady { number: s("0042") },
            ServerToAgent::Error {
                code: ErrorCode::BadToken,
                message: s("token expired"),
            },
            ServerToAgent::Connect {
                session: s(TOKEN),
                operator: s("admin"),
            },
        ]);
        round_trip(vec![
            AgentToServer::Enroll {
                token: s(TOKEN),
                public_key: [1; 32],
                name: s("PC-1"),
                os: s("Windows 11"),
                version: s("0.1.0"),
                sig: [2; 64],
            },
            AgentToServer::Hello {
                machine: s(TOKEN),
                name: s("PC-1"),
                os: s("Windows 11"),
                version: s("0.1.0"),
                sig: [3; 64],
            },
            AgentToServer::Assist {
                name: s("PC-1"),
                os: s("Windows 11"),
                version: s("0.1.0"),
            },
        ]);
        round_trip(vec![
            ViewerToAgent::Hello {},
            ViewerToAgent::Mouse {
                monitor: 2,
                x: -5,
                y: 1439,
            },
            ViewerToAgent::Button {
                button: 4,
                down: true,
            },
            ViewerToAgent::Wheel { dx: 0, dy: -120 },
            ViewerToAgent::Key {
                code: s("KeyA"),
                down: false,
            },
            ViewerToAgent::Text { text: s("é€") },
            ViewerToAgent::ReleaseAll {},
            ViewerToAgent::Cad {},
            ViewerToAgent::Monitor { id: 2 },
            ViewerToAgent::Keyframe {},
            ViewerToAgent::Ack { frame: u32::MAX },
            ViewerToAgent::Clipboard {
                text: s("line 1\nline 2"),
            },
            ViewerToAgent::FileBegin {
                id: 1,
                name: s("report.pdf"),
                size: MAX_FILE_SIZE,
            },
            ViewerToAgent::FileEnd {
                id: 1,
                sha256: "ab".repeat(32),
            },
            ViewerToAgent::FileCancel { id: 1 },
            ViewerToAgent::Bye {},
        ]);
        let scope = Scope {
            control: true,
            clipboard: false,
            files: true,
        };
        round_trip(vec![
            AgentToViewer::Waiting {},
            AgentToViewer::Denied {},
            AgentToViewer::Ready {
                name: s("PC-1"),
                os: s("Windows 11"),
                scope,
                monitors: vec![monitor(1), monitor(2)],
                active: 1,
            },
            AgentToViewer::Monitors {
                monitors: vec![monitor(1)],
                active: 1,
            },
            AgentToViewer::Cursor {
                x: 10,
                y: -3,
                visible: true,
            },
            AgentToViewer::Clipboard { text: s("") },
            AgentToViewer::FileAck {
                id: 1,
                received: 65536,
            },
            AgentToViewer::FileDone { id: 1, ok: true },
            AgentToViewer::Notice {
                code: Notice::ClipboardTooLarge,
            },
            AgentToViewer::Bye {},
        ]);
    }

    #[test]
    fn json_wire_names() {
        assert_eq!(
            to_json(&ViewerToAgent::ReleaseAll {}),
            r#"{"t":"release_all"}"#
        );
        assert_eq!(
            to_json(&AgentToViewer::Notice {
                code: Notice::SecureDesktop
            }),
            r#"{"t":"notice","code":"secure_desktop"}"#
        );
        assert_eq!(
            to_json(&ServerToAgent::AssistReady {
                number: "0042".into()
            }),
            r#"{"t":"assist_ready","number":"0042"}"#
        );
    }

    #[test]
    fn json_rejects_bad_shapes() {
        let long = "x".repeat(MAX_FIELD + 1);
        let clip = "x".repeat(MAX_CLIPBOARD + 1);
        let too_many = format!(
            r#"{{"t":"monitors","active":1,"monitors":[{}]}}"#,
            vec![to_json(&monitor(1)); MAX_MONITORS + 1].join(",")
        );
        for bad in [
            r#"{"t":"teleport"}"#.to_string(),
            r#"{"x":1}"#.into(),
            r#"{"t":"cursor","x":1,"y":2,"visible":true,"extra":0}"#.into(),
            r#"{"t":"cursor","x":1,"y":2}"#.into(),
            r#"{"t":"cursor","x":"1","y":2,"visible":true}"#.into(),
            r#"["cursor",1,2,true]"#.into(),
            r#"{"t":"cursor","x":1.5,"y":2,"visible":true}"#.into(),
            r#"{"t":"cursor","x":4294967296,"y":2,"visible":true}"#.into(),
            format!(r#"{{"t":"clipboard","text":"{clip}"}}"#),
            r#"{"t":"notice","code":"on_fire"}"#.into(),
            r#"{"t":"ready","name":"a","os":"b","scope":{"control":true,"clipboard":true,"files":true,"admin":true},"monitors":[],"active":0}"#.into(),
            too_many,
            "[]".into(),
            "".into(),
            "{".into(),
            "[".repeat(10_000),
        ] {
            assert_eq!(
                parse::<AgentToViewer>(bad.as_bytes(), MAX_MESSAGE),
                Err(Error::Decode),
                "{bad:.80}"
            );
        }
        for bad in [
            format!(r#"{{"t":"key","code":"{long}","down":true}}"#),
            r#"{"t":"button","button":5,"down":true}"#.into(),
            r#"{"t":"file_begin","id":1,"name":"a","size":2147483649}"#.into(),
            r#"{"t":"file_end","id":1,"sha256":"AB"}"#.into(),
            format!(
                r#"{{"t":"file_end","id":1,"sha256":"{}"}}"#,
                "AB".repeat(32)
            ),
            r#"{"t":"ack","frame":-1}"#.into(),
            r#"{"t":"waiting"}"#.into(),
            r#"{"t":"bye","x":1}"#.into(),
            r#"["bye"]"#.into(),
            r#"["key","KeyA",true]"#.into(),
        ] {
            assert_eq!(
                parse::<ViewerToAgent>(bad.as_bytes(), MAX_MESSAGE),
                Err(Error::Decode),
                "{bad:.80}"
            );
        }
        for bad in [
            r#"{"t":"assist_ready","number":"42"}"#,
            r#"{"t":"assist_ready","number":"00a2"}"#,
            r#"{"t":"welcome","machine":"../../etc"}"#,
            r#"{"t":"challenge","nonce":"AAAA"}"#,
            r#"{"t":"challenge","nonce":"not base64!"}"#,
            r#"{"t":"error","code":"teapot","message":""}"#,
        ] {
            assert_eq!(
                parse_control::<ServerToAgent>(bad.as_bytes()),
                Err(Error::Decode),
                "{bad}"
            );
        }
        let huge = vec![b' '; MAX_MESSAGE + 1];
        assert_eq!(
            parse::<AgentToViewer>(&huge, MAX_MESSAGE),
            Err(Error::Length)
        );
    }

    #[test]
    fn control_limit() {
        // The largest legitimate message: every field at MAX_FIELD, each byte `\u`-escaped.
        let worst = "\u{1}".repeat(MAX_FIELD);
        let enroll = AgentToServer::Enroll {
            token: TOKEN.into(),
            public_key: [1; 32],
            name: worst.clone(),
            os: worst.clone(),
            version: worst,
            sig: [2; 64],
        };
        let json = to_json(&enroll);
        assert!(json.len() > 6 * 3 * MAX_FIELD && json.len() < MAX_CONTROL / 3);
        let padded = format!("{json}{}", " ".repeat(MAX_CONTROL - json.len()));
        assert_eq!(parse_control(padded.as_bytes()), Ok(enroll));
        let over = format!("{padded} ");
        assert_eq!(
            parse_control::<AgentToServer>(over.as_bytes()),
            Err(Error::Length)
        );
        assert_eq!(
            parse_control::<ServerToAgent>(over.as_bytes()),
            Err(Error::Length)
        );
    }

    #[test]
    fn binary_round_trips() {
        let data = [9u8; 100];
        let rgba = [1u8; 2 * 3 * 4];
        let all: [Payload<'_, ViewerToAgent>; 3] = [
            Payload::Video(Video {
                codec: CODEC_VP9,
                key: true,
                frame: 7,
                width: 2560,
                height: 1440,
                time_ms: 123456,
                data: &data,
            }),
            Payload::File(FileChunk { id: 3, data: &data }),
            Payload::Cursor(CursorShape {
                hot_x: 1,
                hot_y: 2,
                width: 2,
                height: 3,
                rgba: &rgba,
            }),
        ];
        for p in all {
            assert_eq!(Payload::decode(&p.encode()), Ok(p));
        }
        let video = Payload::<ViewerToAgent>::Video(Video {
            codec: 0,
            key: false,
            frame: 1,
            width: 0,
            height: 0,
            time_ms: 0,
            data: &[],
        });
        assert_eq!(video.encode().len(), VIDEO_HEADER);
    }

    #[test]
    fn binary_rejects_bad_lengths() {
        let decode = |b: &[u8]| Payload::<AgentToViewer>::decode(b).map(|_| ());
        assert_eq!(decode(&[]), Err(Error::Decode));
        assert_eq!(decode(&[9, 0, 0, 0, 0]), Err(Error::Decode));
        assert_eq!(decode(&[KIND_VIDEO; VIDEO_HEADER - 1]), Err(Error::Decode));
        assert_eq!(decode(&[KIND_FILE, 0, 0, 0]), Err(Error::Decode));
        let big_chunk = [&[KIND_FILE, 0, 0, 0, 0][..], &[0; FILE_CHUNK + 1]].concat();
        assert_eq!(decode(&big_chunk), Err(Error::Decode));
        // 32768 * 32768 * 4 is 2^32, which a 32-bit usize wraps to 0.
        assert_eq!(
            decode(&[KIND_CURSOR, 0, 0, 0, 0, 0, 0x80, 0, 0x80]),
            Err(Error::Decode)
        );
        assert_eq!(
            decode(&[KIND_CURSOR, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]),
            Err(Error::Decode)
        );
    }

    /// xorshift64*: enough to throw junk at the decoders without a dependency.
    pub(crate) struct Junk(pub u64);
    impl Junk {
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        pub fn bytes(&mut self, max: usize) -> Vec<u8> {
            let len = (self.next() as usize) % (max + 1);
            (0..len).map(|_| self.next() as u8).collect()
        }
    }

    #[test]
    fn decoders_survive_junk() {
        let mut junk = Junk(0x9e37_79b9_7f4a_7c15);
        let samples: Vec<Vec<u8>> = [
            Payload::<AgentToViewer>::Json(AgentToViewer::Monitors {
                monitors: vec![monitor(1)],
                active: 1,
            })
            .encode(),
            Payload::<AgentToViewer>::Video(Video {
                codec: 0,
                key: true,
                frame: 1,
                width: 2,
                height: 2,
                time_ms: 3,
                data: &[5; 40],
            })
            .encode(),
            Payload::<AgentToViewer>::File(FileChunk {
                id: 1,
                data: &[5; 40],
            })
            .encode(),
            Payload::<AgentToViewer>::Cursor(CursorShape {
                hot_x: 0,
                hot_y: 0,
                width: 2,
                height: 2,
                rgba: &[5; 16],
            })
            .encode(),
        ]
        .into();
        for _ in 0..20_000 {
            let mut b = junk.bytes(64);
            if let Some(k) = b.first_mut() {
                *k %= 5;
            }
            let _ = Payload::<AgentToViewer>::decode(&b);
            let _ = Payload::<ViewerToAgent>::decode(&b);
            let _ = parse_control::<ServerToAgent>(&b);
            let _ = parse_control::<AgentToServer>(&b);
        }
        for s in &samples {
            for cut in 0..s.len() {
                let _ = Payload::<AgentToViewer>::decode(&s[..cut]);
            }
            for _ in 0..2_000 {
                let mut b = s.clone();
                let i = junk.next() as usize % b.len();
                b[i] = junk.next() as u8;
                let _ = Payload::<AgentToViewer>::decode(&b);
            }
        }
    }
}
