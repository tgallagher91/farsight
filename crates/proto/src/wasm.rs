//! JavaScript API for the viewer. Any exception means: close the connection.
//!
//! ```js
//! splitAssistCode("0042 583 920")   // ["0042", "583920"], or undefined
//! normalizeAccessKey(" abcd-... ")  // "ABCD...", or undefined
//! const s = new Session(mode, target, password)
//!     // mode "unattended": target is the machine id, password the access key as typed.
//!     // mode "assist": target is the routing number, password the 6-digit secret.
//! ws.send(s.start())                // message 1
//! s.feed(message)                   // the next message to send, or undefined when the session is ready
//! s.ready                           // true once the agent proved it knows the password
//! s.seal(plaintext)                 // a record to send
//! s.open(record)                    // the plaintext of a received record
//! const h = new Sha256(); h.update(bytes); h.finishHex()  // streaming file hash
//! ```

use crate::{Mode, Opener, Password, Sealer, ViewerConfirm, ViewerStart, keys};
use wasm_bindgen::prelude::*;

/// The crate version.
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").into()
}

#[wasm_bindgen(js_name = splitAssistCode)]
pub fn split_assist_code(code: &str) -> Option<Vec<String>> {
    keys::split_assist_code(code).map(|(number, secret)| vec![number, secret])
}

#[wasm_bindgen(js_name = normalizeAccessKey)]
pub fn normalize_access_key(key: &str) -> Option<String> {
    keys::normalize_access_key(key)
}

enum State {
    ViewerStart(ViewerStart),
    ViewerConfirm(ViewerConfirm),
    #[cfg(feature = "test-agent")]
    AgentStart(Mode, String, Password),
    #[cfg(feature = "test-agent")]
    AgentConfirm(crate::AgentConfirm),
    Ready(Sealer, Opener),
    Failed,
}

#[wasm_bindgen]
pub struct Session {
    first: Option<Vec<u8>>,
    state: State,
}

fn args(mode: &str, password: &str) -> Result<(Mode, Password), JsError> {
    let mode = match mode {
        "unattended" => Mode::Unattended,
        "assist" => Mode::Assist,
        _ => return Err(JsError::new("mode must be \"unattended\" or \"assist\"")),
    };
    let password = Password::new(mode, password)
        .ok_or_else(|| JsError::new("not a valid access key or assist code"))?;
    Ok((mode, password))
}

#[wasm_bindgen]
impl Session {
    #[wasm_bindgen(constructor)]
    pub fn new(mode: &str, target: &str, password: &str) -> Result<Session, JsError> {
        let (mode, password) = args(mode, password)?;
        let (start, first) = ViewerStart::new(mode, target, &password);
        Ok(Session {
            first: Some(first),
            state: State::ViewerStart(start),
        })
    }

    /// The agent side, for tests only.
    #[cfg(feature = "test-agent")]
    #[wasm_bindgen(js_name = testAgent)]
    pub fn test_agent(mode: &str, target: &str, password: &str) -> Result<Session, JsError> {
        let (mode, password) = args(mode, password)?;
        Ok(Session {
            first: None,
            state: State::AgentStart(mode, target.into(), password),
        })
    }

    pub fn start(&mut self) -> Result<Vec<u8>, JsError> {
        self.first
            .take()
            .ok_or_else(|| JsError::new("already started"))
    }

    pub fn feed(&mut self, message: &[u8]) -> Result<Option<Vec<u8>>, JsError> {
        let (next, out) = match std::mem::replace(&mut self.state, State::Failed) {
            State::ViewerStart(s) => {
                let (s, out) = s.receive(message)?;
                (State::ViewerConfirm(s), Some(out))
            }
            State::ViewerConfirm(s) => {
                let (sealer, opener) = s.receive(message)?;
                (State::Ready(sealer, opener), None)
            }
            #[cfg(feature = "test-agent")]
            State::AgentStart(mode, target, password) => {
                let (s, out) = crate::AgentConfirm::new(mode, &target, &password, message)?;
                (State::AgentConfirm(s), Some(out))
            }
            #[cfg(feature = "test-agent")]
            State::AgentConfirm(s) => {
                let (sealer, opener, out) = s.receive(message)?;
                (State::Ready(sealer, opener), Some(out))
            }
            State::Ready(..) | State::Failed => {
                return Err(JsError::new("the handshake is not in progress"));
            }
        };
        self.state = next;
        Ok(out)
    }

    #[wasm_bindgen(getter)]
    pub fn ready(&self) -> bool {
        matches!(self.state, State::Ready(..))
    }

    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, JsError> {
        match &mut self.state {
            State::Ready(sealer, _) => Ok(sealer.seal(plaintext)?),
            _ => Err(not_ready()),
        }
    }

    pub fn open(&mut self, record: &[u8]) -> Result<Vec<u8>, JsError> {
        match &mut self.state {
            State::Ready(_, opener) => Ok(opener.open(record)?),
            _ => Err(not_ready()),
        }
    }
}

fn not_ready() -> JsError {
    JsError::new("the session is not ready")
}

/// SHA-256 over data given in pieces, for `file_end`: WebCrypto only hashes a whole buffer.
#[wasm_bindgen]
#[derive(Default)]
pub struct Sha256(sha2::Sha256);

#[wasm_bindgen]
impl Sha256 {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Sha256 {
        Sha256::default()
    }

    pub fn update(&mut self, data: &[u8]) {
        sha2::Digest::update(&mut self.0, data);
    }

    /// The hash in lowercase hex. Resets the hasher.
    #[wasm_bindgen(js_name = finishHex)]
    pub fn finish_hex(&mut self) -> String {
        sha2::Digest::finalize_reset(&mut self.0)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}
