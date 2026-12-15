//! Agent signatures, tokens, access keys, assist codes and the handshake password.

use crate::{Mode, random_bytes};
use ed25519_dalek::{Signature, Signer, VerifyingKey};
use zeroize::Zeroizing;

pub use ed25519_dalek::SigningKey;

const AUTH_LABEL: &[u8] = b"farsight-agent-auth-v1";

/// What an agent signs to answer a `challenge`: `"farsight-agent-auth-v1" || 0x00 || nonce || origin`.
/// `origin` is the server origin the agent was configured with, as `scheme://host[:port]`
/// with no trailing slash, for example `https://remote.example.com`. The server checks
/// against its own configured origin, byte for byte.
pub fn auth_input(nonce: &[u8; 32], origin: &str) -> Vec<u8> {
    [AUTH_LABEL, &[0], nonce, origin.as_bytes()].concat()
}

/// Signs [`auth_input`] with the agent's key.
pub fn sign_auth(key: &SigningKey, nonce: &[u8; 32], origin: &str) -> [u8; 64] {
    key.sign(&auth_input(nonce, origin)).to_bytes()
}

/// Checks a signature from [`sign_auth`]. Rejects weak keys and malleable signatures.
pub fn verify_auth(public_key: &[u8; 32], nonce: &[u8; 32], origin: &str, sig: &[u8; 64]) -> bool {
    VerifyingKey::from_bytes(public_key)
        .and_then(|k| k.verify_strict(&auth_input(nonce, origin), &Signature::from_bytes(sig)))
        .is_ok()
}

/// A new agent identity key. Store `key.to_bytes()`; load with `SigningKey::from_bytes`.
pub fn new_signing_key() -> SigningKey {
    SigningKey::from_bytes(&Zeroizing::new(random_bytes()))
}

/// A new random token: 128 bits as 32 lowercase hex characters. Used for machine ids,
/// enrolment tokens and session tokens.
pub fn new_token() -> String {
    random_bytes::<16>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether `s` has the form of [`new_token`].
pub fn is_token(s: &str) -> bool {
    crate::msg::is_hex(s, 32)
}

/// Characters of generated access keys: Crockford's base 32, which has no I, L, O or U.
const KEY_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// Shortest access key an administrator may supply.
pub const MIN_ACCESS_KEY: usize = 20;

/// A new access key: 24 characters (120 bits) in groups of four, for example `7KQ2-...`.
pub fn new_access_key() -> String {
    let chars: Vec<char> = random_bytes::<24>()
        .iter()
        .map(|b| KEY_ALPHABET[usize::from(b & 31)] as char)
        .collect();
    chars
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

fn strip(input: &str) -> String {
    input.chars().filter(|c| *c != ' ' && *c != '-').collect()
}

/// Removes spaces and dashes and upper-cases. `None` unless what is left is at least
/// [`MIN_ACCESS_KEY`] ASCII letters and digits.
pub fn normalize_access_key(input: &str) -> Option<String> {
    let key = strip(input).to_ascii_uppercase();
    (key.len() >= MIN_ACCESS_KEY && key.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(key)
}

/// Six random digits: the part of an assist code that only the agent and the viewer know.
pub fn new_assist_secret() -> String {
    // Rejection sampling keeps every value equally likely.
    loop {
        let n = u32::from_le_bytes(random_bytes());
        if n < 4_294_000_000 {
            return format!("{:06}", n % 1_000_000);
        }
    }
}

/// The assist code shown to the person: routing number and secret, as `1234 567 890`.
pub fn assist_code(number: &str, secret: &str) -> String {
    match secret.split_at_checked(3) {
        Some((a, b)) => format!("{number} {a} {b}"),
        None => format!("{number} {secret}"),
    }
}

/// Splits a typed assist code into the routing number (4 digits) and the secret (6 digits).
/// Spaces and dashes are ignored. `None` unless exactly 10 digits are left.
pub fn split_assist_code(input: &str) -> Option<(String, String)> {
    let code = strip(input);
    (code.len() == 10 && code.bytes().all(|b| b.is_ascii_digit()))
        .then(|| (code[..4].to_string(), code[4..].to_string()))
}

/// The SPAKE2 password: the normalised access key in [`Mode::Unattended`], the 6-digit
/// secret in [`Mode::Assist`]. Wiped on drop; `Debug` does not show it.
pub struct Password(pub(crate) Zeroizing<String>);

impl Password {
    /// Normalises `input` for `mode`. `None` if it is not a valid access key or assist secret.
    pub fn new(mode: Mode, input: &str) -> Option<Password> {
        let mut p = Zeroizing::new(String::with_capacity(input.len()));
        p.extend(
            input
                .chars()
                .filter(|c| *c != ' ' && *c != '-')
                .map(|c| c.to_ascii_uppercase()),
        );
        let ok = match mode {
            Mode::Unattended => {
                p.len() >= MIN_ACCESS_KEY && p.bytes().all(|b| b.is_ascii_alphanumeric())
            }
            Mode::Assist => p.len() == 6 && p.bytes().all(|b| b.is_ascii_digit()),
        };
        ok.then_some(Password(p))
    }
}

impl core::fmt::Debug for Password {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Password(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_signatures_bind_nonce_and_origin() {
        let key = new_signing_key();
        let public = key.verifying_key().to_bytes();
        let nonce = random_bytes();
        let origin = "https://remote.example.com";
        let sig = sign_auth(&key, &nonce, origin);
        assert!(verify_auth(&public, &nonce, origin, &sig));
        assert!(!verify_auth(
            &public,
            &nonce,
            "https://other.example.com",
            &sig
        ));
        assert!(!verify_auth(&public, &random_bytes(), origin, &sig));
        assert!(!verify_auth(
            &new_signing_key().verifying_key().to_bytes(),
            &nonce,
            origin,
            &sig
        ));
        let mut bad = sig;
        bad[0] ^= 1;
        assert!(!verify_auth(&public, &nonce, origin, &bad));
        assert!(!verify_auth(&[0; 32], &nonce, origin, &sig));
        assert_eq!(
            auth_input(&[0xaa; 32], "o"),
            [&b"farsight-agent-auth-v1\0"[..], &[0xaa; 32], b"o"].concat()
        );
    }

    #[test]
    fn tokens() {
        let t = new_token();
        assert!(is_token(&t), "{t}");
        assert_ne!(t, new_token());
        assert!(!is_token(
            &t.to_uppercase().replace(|c: char| c.is_ascii_digit(), "A")
        ));
        assert!(!is_token(&t[1..]));
    }

    #[test]
    fn access_keys() {
        let k = new_access_key();
        assert_eq!(k.len(), 29, "{k}");
        assert_eq!(k.matches('-').count(), 5);
        let n = normalize_access_key(&k).unwrap();
        assert_eq!(n.len(), 24);
        assert!(n.bytes().all(|b| KEY_ALPHABET.contains(&b)));
        assert_eq!(
            normalize_access_key(&format!(" {} ", k.to_lowercase().replace('-', " - "))),
            Some(n)
        );
        assert_eq!(normalize_access_key("abcd-efgh-jkmn-pqrs-tvw"), None);
        assert_eq!(
            normalize_access_key("abcd-efgh-jkmn-pqrs-tvwx").as_deref(),
            Some("ABCDEFGHJKMNPQRSTVWX")
        );
        assert_eq!(normalize_access_key("abcd_efgh_jkmn_pqrs_tvwx"), None);
        assert_eq!(normalize_access_key("abcdéfghjkmnpqrstvwxyz"), None);
    }

    #[test]
    fn assist_codes() {
        let s = new_assist_secret();
        assert!(s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit()), "{s}");
        let code = assist_code("0042", &s);
        assert_eq!(code.len(), 12);
        assert_eq!(split_assist_code(&code), Some(("0042".into(), s.clone())));
        assert_eq!(
            split_assist_code(" 0042-583-920 "),
            Some(("0042".into(), "583920".into()))
        );
        assert_eq!(split_assist_code("0042 583 92"), None);
        assert_eq!(split_assist_code("0042 583 9201"), None);
        assert_eq!(split_assist_code("0042 583 92a"), None);
        assert_eq!(split_assist_code("००४२५८३९२०"), None);
    }

    #[test]
    fn passwords() {
        assert!(Password::new(Mode::Assist, "583 920").is_some());
        assert!(Password::new(Mode::Assist, "58392").is_none());
        assert!(Password::new(Mode::Assist, "0042583920").is_none());
        assert!(Password::new(Mode::Unattended, "583920").is_none());
        let p = Password::new(Mode::Unattended, "abcd-efgh-jkmn-pqrs-tvwx").unwrap();
        assert_eq!(*p.0, "ABCDEFGHJKMNPQRSTVWX");
        assert_eq!(format!("{p:?}"), "Password(..)");
    }
}
