//! What an installed agent remembers. The file holds the access key and the identity
//! key, so only SYSTEM and Administrators may read it.

use farsight_proto::msg::Scope;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Config {
    /// Server origin, `scheme://host[:port]` with no trailing slash.
    pub server: String,
    /// Machine id the server gave this agent at enrolment.
    pub machine: String,
    /// Ed25519 identity key, 32 bytes in base64.
    pub identity: String,
    /// Normalised access key.
    pub access_key: String,
    /// The most any operator may do here.
    pub scope: Scope,
}
