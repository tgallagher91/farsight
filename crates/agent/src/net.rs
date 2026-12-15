//! The connection to the server: enrolment, the control connection and relays.

use crate::config::Config;
use crate::platform::UiLink;
use farsight_proto::keys::SigningKey;

/// Checks and normalises a server address typed by a person: adds `https://`, drops a
/// path or trailing slash, and allows `http://` only for this machine itself.
pub fn parse_origin(_input: &str) -> Result<String, String> {
    todo!()
}

/// Enrols this machine and returns its machine id. Called by `install`.
pub async fn enroll(
    _server: &str,
    _token: &str,
    _key: &SigningKey,
    _name: &str,
) -> Result<String, String> {
    todo!()
}

/// Serves sessions for an installed agent. Reconnects for ever.
pub async fn run_unattended(_config: Config) {
    todo!()
}

/// Serves assist sessions until the UI goes away.
pub async fn run_assist(_server: String, _ui: UiLink) {
    todo!()
}
