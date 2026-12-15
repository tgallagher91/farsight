//! What an installed agent remembers. The file holds the access key and the identity
//! key, so only SYSTEM and Administrators may read it.

use farsight_proto::keys::{self, SigningKey};
use farsight_proto::msg::Scope;

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Config {
    /// Server origin, `scheme://host[:port]` with no trailing slash.
    pub server: String,
    /// Machine id the server gave this agent at enrolment.
    pub machine: String,
    /// The name it enrolled with, sent again on every connection.
    pub name: String,
    /// Ed25519 identity key, 32 bytes in base64.
    pub identity: String,
    /// Normalised access key.
    pub access_key: String,
    /// The most any operator may do here.
    pub scope: Scope,
}

impl Config {
    /// Reads and checks a configuration file.
    pub fn load(path: &std::path::Path) -> Result<Config, String> {
        let text = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let c: Config = serde_json::from_slice(&text).map_err(|e| format!("bad config: {e}"))?;
        if crate::net::parse_origin(&c.server).as_deref() != Ok(c.server.as_str()) {
            return Err("bad config: server is not a normalised origin".into());
        }
        if !keys::is_token(&c.machine) {
            return Err("bad config: machine".into());
        }
        if c.name.len() > farsight_proto::MAX_FIELD {
            return Err("bad config: name".into());
        }
        if keys::normalize_access_key(&c.access_key).as_deref() != Some(c.access_key.as_str()) {
            return Err("bad config: access key".into());
        }
        c.signing_key()?;
        Ok(c)
    }

    pub fn signing_key(&self) -> Result<SigningKey, String> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let bytes: [u8; 32] = STANDARD
            .decode(&self.identity)
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or("bad config: identity")?;
        Ok(SigningKey::from_bytes(&bytes))
    }
}
