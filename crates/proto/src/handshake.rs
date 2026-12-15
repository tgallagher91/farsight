//! The handshake and the encrypted record layer. No I/O: each step takes the peer's
//! message and returns the next state and the message to send.
//!
//! The viewer is SPAKE2 side A and the agent side B, with identities `farsight viewer`
//! and `farsight agent`. Binary messages:
//!
//! 1. viewer to agent, [`ViewerStart::new`]: `VERSION || pake_a`, 34 bytes
//! 2. agent to viewer, [`AgentConfirm::new`]: `VERSION || pake_b`, 34 bytes
//! 3. viewer to agent, [`ViewerStart::receive`]: `confirm_a`, 32 bytes
//! 4. agent to viewer, [`AgentConfirm::receive`]: `confirm_b`, 32 bytes, only if `confirm_a` was right
//!
//! `pake_a` and `pake_b` are the spake2 crate's messages: a side byte (`A` or `B`) and an
//! Edwards25519 point. Then:
//!
//! - `th = SHA-256("farsight-handshake-v1" || version || mode || u64le(len(target)) || target || pake_a || pake_b)`
//! - HKDF-SHA256 with salt `th`, the SPAKE2 key as input and info `farsight-keys-v1` gives 128 bytes:
//!   the viewer-to-agent key, the agent-to-viewer key, the viewer's and the agent's confirmation keys.
//! - `confirm_a = HMAC-SHA256(viewer confirmation key, th)`; `confirm_b` likewise with the agent's.
//! - Records are ChaCha20-Poly1305 with no associated data and nonce `0u32 || u64le(counter)`.
//!   Each direction counts from 0 and the counter is never sent.

use crate::{Error, MAX_MESSAGE, Password};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, aead::Aead};
use curve25519_dalek::edwards::CompressedEdwardsY;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Spake2};
use zeroize::Zeroizing;

/// Handshake version, the first byte of messages 1 and 2.
pub const VERSION: u8 = 1;
const PAKE: usize = 33;
const CONFIRM: usize = 32;
const TAG: usize = 16;

/// What the password is, and what `target` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Password: the access key. Target: the machine id.
    Unattended = 1,
    /// Password: the 6-digit secret. Target: the 4-digit routing number.
    Assist = 2,
}

/// Viewer, after sending message 1.
pub struct ViewerStart {
    pake: Spake2<Ed25519Group>,
    own: Vec<u8>,
    th: Sha256,
}

/// Viewer, after sending `confirm_a`.
pub struct ViewerConfirm {
    keys: Keys,
}

/// Agent, after sending message 2.
pub struct AgentConfirm {
    keys: Keys,
}

impl ViewerStart {
    /// Starts the handshake. Returns message 1.
    pub fn new(mode: Mode, target: &str, password: &Password) -> (ViewerStart, Vec<u8>) {
        let (pake, own) = start(password, true);
        let mut th = transcript(mode, target);
        th.update(&own);
        let msg = [&[VERSION][..], &own].concat();
        (ViewerStart { pake, own, th }, msg)
    }

    /// Takes message 2. Returns `confirm_a`.
    pub fn receive(self, msg: &[u8]) -> Result<(ViewerConfirm, Vec<u8>), Error> {
        let peer = pake_message(msg, &self.own)?;
        let key = Zeroizing::new(self.pake.finish(peer).map_err(|_| Error::Pake)?);
        let mut th = self.th;
        th.update(peer);
        let keys = Keys::new(&key, th.finalize().into());
        let confirm = keys.confirm(false).finalize().into_bytes().to_vec();
        Ok((ViewerConfirm { keys }, confirm))
    }
}

impl ViewerConfirm {
    /// Takes `confirm_b`. Returns the viewer's record layer.
    pub fn receive(self, confirm: &[u8]) -> Result<(Sealer, Opener), Error> {
        self.keys.verify(true, confirm)?;
        Ok(self.keys.records(true))
    }
}

impl AgentConfirm {
    /// Takes message 1. Returns message 2.
    pub fn new(
        mode: Mode,
        target: &str,
        password: &Password,
        msg: &[u8],
    ) -> Result<(AgentConfirm, Vec<u8>), Error> {
        let (pake, own) = start(password, false);
        let peer = pake_message(msg, &own)?;
        let mut th = transcript(mode, target);
        th.update(peer);
        th.update(&own);
        let key = Zeroizing::new(pake.finish(peer).map_err(|_| Error::Pake)?);
        let keys = Keys::new(&key, th.finalize().into());
        Ok((AgentConfirm { keys }, [&[VERSION][..], &own].concat()))
    }

    /// Takes `confirm_a`. Only if it is right, returns the agent's record layer and `confirm_b`.
    pub fn receive(self, confirm: &[u8]) -> Result<(Sealer, Opener, Vec<u8>), Error> {
        self.keys.verify(false, confirm)?;
        let reply = self.keys.confirm(true).finalize().into_bytes().to_vec();
        let (sealer, opener) = self.keys.records(false);
        Ok((sealer, opener, reply))
    }
}

fn start(password: &Password, viewer: bool) -> (Spake2<Ed25519Group>, Vec<u8>) {
    // ponytail: the spake2 crate keeps unwiped copies of the password and scalar; wiping them needs a fork.
    let pw = spake2::Password::new(password.0.as_bytes());
    let (a, b) = (
        Identity::new(b"farsight viewer"),
        Identity::new(b"farsight agent"),
    );
    if viewer {
        Spake2::start_a(&pw, &a, &b)
    } else {
        Spake2::start_b(&pw, &a, &b)
    }
}

fn transcript(mode: Mode, target: &str) -> Sha256 {
    let mut th = Sha256::new();
    th.update(b"farsight-handshake-v1");
    th.update([VERSION, mode as u8]);
    th.update((target.len() as u64).to_le_bytes());
    th.update(target.as_bytes());
    th
}

/// Checks message 1 or 2 and returns its PAKE part. The spake2 crate checks the side byte
/// but accepts any point, so small-order points and our own point are rejected here.
fn pake_message<'a>(msg: &'a [u8], own: &[u8]) -> Result<&'a [u8], Error> {
    match msg.first() {
        None => return Err(Error::Length),
        Some(&VERSION) => {}
        Some(_) => return Err(Error::Version),
    }
    let peer = msg
        .get(1..)
        .filter(|p| p.len() == PAKE)
        .ok_or(Error::Length)?;
    let point: [u8; 32] = peer[1..].try_into().map_err(|_| Error::Length)?;
    if point[..] == own[1..] {
        return Err(Error::Pake);
    }
    match CompressedEdwardsY(point).decompress() {
        Some(p) if !p.is_small_order() => Ok(peer),
        _ => Err(Error::Pake),
    }
}

struct Keys {
    okm: Zeroizing<[u8; 128]>,
    th: [u8; 32],
}

impl Keys {
    fn new(spake_key: &[u8], th: [u8; 32]) -> Keys {
        let mut okm = Zeroizing::new([0u8; 128]);
        Hkdf::<Sha256>::new(Some(&th), spake_key)
            .expand(b"farsight-keys-v1", &mut okm[..])
            .expect("128 bytes is a valid HKDF-SHA256 length");
        Keys { okm, th }
    }

    fn confirm(&self, agent: bool) -> Hmac<Sha256> {
        let key = if agent {
            &self.okm[96..]
        } else {
            &self.okm[64..96]
        };
        let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
        mac.update(&self.th);
        mac
    }

    /// Constant-time check of the peer's confirmation.
    fn verify(&self, agent: bool, confirm: &[u8]) -> Result<(), Error> {
        if confirm.len() != CONFIRM {
            return Err(Error::Length);
        }
        self.confirm(agent)
            .verify_slice(confirm)
            .map_err(|_| Error::Confirm)
    }

    fn records(&self, viewer: bool) -> (Sealer, Opener) {
        let (to_agent, to_viewer) = (&self.okm[..32], &self.okm[32..64]);
        let (seal, open) = if viewer {
            (to_agent, to_viewer)
        } else {
            (to_viewer, to_agent)
        };
        (Sealer(Counter::new(seal)), Opener(Counter::new(open)))
    }
}

struct Counter {
    aead: ChaCha20Poly1305,
    next: u64,
}

impl Counter {
    fn new(key: &[u8]) -> Counter {
        Counter {
            aead: ChaCha20Poly1305::new_from_slice(key).expect("32-byte key"),
            next: 0,
        }
    }

    fn nonce(&mut self) -> Result<chacha20poly1305::Nonce, Error> {
        if self.next == u64::MAX {
            return Err(Error::Exhausted);
        }
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&self.next.to_le_bytes());
        Ok(n.into())
    }
}

/// Encrypts records in one direction.
pub struct Sealer(Counter);

/// Decrypts records in the other direction.
pub struct Opener(Counter);

impl Sealer {
    /// Encrypts one record. If the result would exceed [`MAX_MESSAGE`] it fails with
    /// [`Error::Length`], uses no counter value, and the session can go on.
    pub fn seal(&mut self, plain: &[u8]) -> Result<Vec<u8>, Error> {
        if plain.len() > MAX_MESSAGE - TAG {
            return Err(Error::Length);
        }
        let nonce = self.0.nonce()?;
        let record = self
            .0
            .aead
            .encrypt(&nonce, plain)
            .map_err(|_| Error::Length)?;
        self.0.next += 1;
        Ok(record)
    }
}

impl Opener {
    /// Decrypts the next record. Any error means the connection must close.
    pub fn open(&mut self, record: &[u8]) -> Result<Vec<u8>, Error> {
        if record.len() > MAX_MESSAGE {
            return Err(Error::Length);
        }
        let nonce = self.0.nonce()?;
        let plain = self
            .0
            .aead
            .decrypt(&nonce, record)
            .map_err(|_| Error::Open)?;
        self.0.next += 1;
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use curve25519_dalek::constants::EIGHT_TORSION;

    const KEY: &str = "ABCD-EFGH-JKMN-PQRS-TVWX-YZ01";
    const MACHINE: &str = "0123456789abcdef0123456789abcdef";

    type Ends = (Sealer, Opener);

    fn pw(mode: Mode, s: &str) -> Password {
        Password::new(mode, s).unwrap()
    }

    /// Runs a handshake; the viewer uses (mode, target, password) `v`, the agent `a`.
    fn run(v: (Mode, &str, &str), a: (Mode, &str, &str)) -> Result<(Ends, Ends), Error> {
        let (viewer, m1) = ViewerStart::new(v.0, v.1, &pw(v.0, v.2));
        let (agent, m2) = AgentConfirm::new(a.0, a.1, &pw(a.0, a.2), &m1)?;
        let (viewer, confirm_a) = viewer.receive(&m2)?;
        assert_eq!((m1.len(), m2.len(), confirm_a.len()), (34, 34, 32));
        let (s, o, confirm_b) = agent.receive(&confirm_a)?;
        assert_eq!(confirm_b.len(), 32);
        Ok((viewer.receive(&confirm_b)?, (s, o)))
    }

    fn ok() -> (Ends, Ends) {
        run(
            (Mode::Unattended, MACHINE, KEY),
            (Mode::Unattended, MACHINE, &KEY.to_lowercase()),
        )
        .unwrap()
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The key schedule against values computed independently with Python's standard
    /// library: `hashlib.sha256` for `th`, and HKDF written out from RFC 5869 and the
    /// confirmations with `hmac`. SPAKE2 output: bytes 1 to 32. `pake_a`: `A` and 32 bytes
    /// of 0x11. `pake_b`: `B` and 32 bytes of 0x22. Unattended mode, target `MACHINE`.
    #[test]
    fn key_schedule_known_answer() {
        const TH: &str = "6d03523d5f6f73ee46be54f17da3c8f0af4dbd383c00db0ba38212ea96afbcd4";
        const TO_AGENT: &str = "a072fc3aaf5b3371119baa2d2a986cdd87e25ca50957a3222f0333b089d5fd65";
        const TO_VIEWER: &str = "1c186802d6dc751212a95f138230f497f25d89a2afc1ff563522b0950f1d4fe1";
        const CONFIRM_A: &str = "12f18836c9084b3e4f596c9024bcd63c3d186702c16105e8171fe6f8ed086be1";
        const CONFIRM_B: &str = "d6086280f40b7982a54616b33787e8fef9b9a1091e29e5dc0b317c7e0f05b7ca";
        let spake: Vec<u8> = (1..=32).collect();
        let mut th = transcript(Mode::Unattended, MACHINE);
        th.update([&b"A"[..], &[0x11; 32]].concat());
        th.update([&b"B"[..], &[0x22; 32]].concat());
        let th: [u8; 32] = th.finalize().into();
        assert_eq!(th.to_vec(), unhex(TH));
        let keys = Keys::new(&spake, th);
        let confirm = |agent| keys.confirm(agent).finalize().into_bytes().to_vec();
        assert_eq!(confirm(false), unhex(CONFIRM_A));
        assert_eq!(confirm(true), unhex(CONFIRM_B));
        // The record layer uses exactly these keys, with nonce 0 first.
        let (mut seal, mut open) = keys.records(true);
        let nonce = [0u8; 12].into();
        let to_agent = ChaCha20Poly1305::new_from_slice(&unhex(TO_AGENT)).unwrap();
        let sealed = seal.seal(b"to agent").unwrap();
        assert_eq!(to_agent.decrypt(&nonce, &sealed[..]).unwrap(), b"to agent");
        let to_viewer = ChaCha20Poly1305::new_from_slice(&unhex(TO_VIEWER)).unwrap();
        let sealed = to_viewer.encrypt(&nonce, &b"to viewer"[..]).unwrap();
        assert_eq!(open.open(&sealed).unwrap(), b"to viewer");
    }

    #[test]
    fn record_keys_depend_on_the_spake2_secret() {
        let th = [7u8; 32];
        let (a, b) = (Keys::new(&[1; 32], th), Keys::new(&[2; 32], th));
        for r in [0..32, 32..64, 64..96, 96..128] {
            assert_ne!(a.okm[r.clone()], b.okm[r]);
        }
        let ((mut seal, _), (_, mut open)) = (a.records(true), b.records(false));
        assert_eq!(open.open(&seal.seal(b"x").unwrap()), Err(Error::Open));
    }

    #[test]
    fn right_password_connects_both_ways() {
        let ((mut vs, mut vo), (mut as_, mut ao)) = ok();
        for i in 0..3u8 {
            assert_eq!(ao.open(&vs.seal(&[i; 10]).unwrap()).unwrap(), [i; 10]);
            assert_eq!(vo.open(&as_.seal(&[i; 1000]).unwrap()).unwrap(), [i; 1000]);
        }
        let ((mut vs, _), (_, mut ao)) = run(
            (Mode::Assist, "0042", "583920"),
            (Mode::Assist, "0042", "583 920"),
        )
        .unwrap();
        assert_eq!(ao.open(&vs.seal(b"").unwrap()).unwrap(), b"");
    }

    #[test]
    fn wrong_password_fails_at_agent_before_confirm_b() {
        let (viewer, m1) = ViewerStart::new(Mode::Assist, "0042", &pw(Mode::Assist, "111111"));
        let (agent, m2) =
            AgentConfirm::new(Mode::Assist, "0042", &pw(Mode::Assist, "111112"), &m1).unwrap();
        let (_, confirm_a) = viewer.receive(&m2).unwrap();
        assert_eq!(agent.receive(&confirm_a).err(), Some(Error::Confirm));
    }

    #[test]
    fn mode_or_target_mismatch_fails() {
        let other = "fedcba9876543210fedcba9876543210";
        assert_eq!(
            run(
                (Mode::Unattended, MACHINE, KEY),
                (Mode::Unattended, other, KEY)
            )
            .err(),
            Some(Error::Confirm)
        );
        assert_eq!(
            run(
                (Mode::Assist, "0042", "583920"),
                (Mode::Assist, "0043", "583920")
            )
            .err(),
            Some(Error::Confirm)
        );
        // Password::new never accepts the same text in both modes, so build one directly.
        let (viewer, m1) = ViewerStart::new(Mode::Assist, "0042", &pw(Mode::Assist, "583920"));
        let same = Password(Zeroizing::new("583920".into()));
        let (agent, m2) = AgentConfirm::new(Mode::Unattended, "0042", &same, &m1).unwrap();
        let (_, confirm_a) = viewer.receive(&m2).unwrap();
        assert_eq!(agent.receive(&confirm_a).err(), Some(Error::Confirm));
    }

    #[test]
    fn reflected_messages_fail() {
        let p = pw(Mode::Unattended, KEY);
        let (viewer, m1) = ViewerStart::new(Mode::Unattended, MACHINE, &p);
        let mut flipped = m1.clone();
        flipped[1] = b'B';
        assert_eq!(
            ViewerStart::new(Mode::Unattended, MACHINE, &p)
                .0
                .receive(&m1)
                .err(),
            Some(Error::Pake)
        );
        assert_eq!(viewer.receive(&flipped).err(), Some(Error::Pake));

        let (viewer, m1) = ViewerStart::new(Mode::Unattended, MACHINE, &p);
        let (agent, m2) = AgentConfirm::new(Mode::Unattended, MACHINE, &p, &m1).unwrap();
        assert_eq!(
            AgentConfirm::new(Mode::Unattended, MACHINE, &p, &m2).err(),
            Some(Error::Pake)
        );
        let (viewer, confirm_a) = viewer.receive(&m2).unwrap();
        let (_, _, confirm_b) = agent.receive(&confirm_a).unwrap();
        assert_ne!(confirm_a, confirm_b);
        assert_eq!(viewer.receive(&confirm_a).err(), Some(Error::Confirm));
    }

    #[test]
    fn bad_handshake_messages_fail() {
        let p = pw(Mode::Unattended, KEY);
        let agent = |m: &[u8]| AgentConfirm::new(Mode::Unattended, MACHINE, &p, m).err();
        let (_, m1) = ViewerStart::new(Mode::Unattended, MACHINE, &p);
        let with = |version: u8, point: [u8; 32]| [&[version, b'A'][..], &point].concat();
        assert_eq!(agent(&[]), Some(Error::Length));
        assert_eq!(agent(&m1[..33]), Some(Error::Length));
        assert_eq!(agent(&[&m1[..], &[0]].concat()), Some(Error::Length));
        assert_eq!(agent(&[&[2], &m1[1..]].concat()), Some(Error::Version));
        assert_eq!(agent(&[&[0], &m1[1..]].concat()), Some(Error::Version));
        let mut identity = [0u8; 32];
        identity[0] = 1;
        assert_eq!(agent(&with(VERSION, identity)), Some(Error::Pake));
        assert_eq!(agent(&with(VERSION, [0; 32])), Some(Error::Pake));
        for t in EIGHT_TORSION {
            assert_eq!(
                agent(&with(VERSION, t.compress().to_bytes())),
                Some(Error::Pake)
            );
        }
        assert_eq!(
            agent(&[&[VERSION, b'B'][..], &m1[2..]].concat()),
            Some(Error::Pake)
        );

        let (viewer, m1) = ViewerStart::new(Mode::Unattended, MACHINE, &p);
        let (agent, m2) = AgentConfirm::new(Mode::Unattended, MACHINE, &p, &m1).unwrap();
        let (_, confirm_a) = viewer.receive(&m2).unwrap();
        assert_eq!(agent.receive(&confirm_a[..31]).err(), Some(Error::Length));
    }

    #[test]
    fn handshake_and_records_survive_junk() {
        let mut junk = crate::msg::tests::Junk(0x2545_f491_4f6c_dd1d);
        let p = pw(Mode::Unattended, KEY);
        let (_, m1) = ViewerStart::new(Mode::Unattended, MACHINE, &p);
        let (_, m2) = AgentConfirm::new(Mode::Unattended, MACHINE, &p, &m1).unwrap();
        let mut inputs: Vec<Vec<u8>> = (0..30).map(|_| junk.bytes(80)).collect();
        for good in [&m1, &m2] {
            inputs.extend((0..good.len()).map(|cut| good[..cut].to_vec()));
            inputs.extend((0..15).map(|_| {
                let mut b = good.clone();
                let i = junk.next() as usize % b.len();
                b[i] = junk.next() as u8;
                b
            }));
        }
        let ((_, mut opener), _) = ok();
        for b in &inputs {
            // A changed point can still be a valid point, so these only must not panic.
            let _ = AgentConfirm::new(Mode::Unattended, MACHINE, &p, b);
            let _ = ViewerStart::new(Mode::Unattended, MACHINE, &p).0.receive(b);
            assert_eq!(opener.open(b), Err(Error::Open));
        }
        for b in inputs.iter().take(30) {
            let (viewer, _) = ViewerStart::new(Mode::Unattended, MACHINE, &p);
            let (confirm, _) = viewer.receive(&m2).unwrap();
            assert!(confirm.receive(b).is_err());
            let (agent, _) = AgentConfirm::new(Mode::Unattended, MACHINE, &p, &m1).unwrap();
            assert!(agent.receive(b).is_err());
        }
    }

    #[test]
    fn bad_records_fail() {
        let ((mut vs, _), (_, mut ao)) = ok();
        let r0 = vs.seal(b"zero").unwrap();
        let r1 = vs.seal(b"one").unwrap();
        let r2 = vs.seal(b"two").unwrap();

        let mut tampered = r0.clone();
        tampered[0] ^= 1;
        assert_eq!(ao.open(&tampered), Err(Error::Open));
        assert_eq!(ao.open(&r0[..r0.len() - 1]), Err(Error::Open));
        assert_eq!(ao.open(&r0[..3]), Err(Error::Open));
        assert_eq!(ao.open(&[]), Err(Error::Open));
        assert_eq!(ao.open(&r1), Err(Error::Open), "reordered");
        assert_eq!(ao.open(&r0).unwrap(), b"zero");
        assert_eq!(ao.open(&r0), Err(Error::Open), "replayed");
        assert_eq!(ao.open(&r1).unwrap(), b"one");
        assert_eq!(ao.open(&r2).unwrap(), b"two");

        let ((_, mut vo), (mut as_, _)) = ok();
        let ((mut other, _), _) = ok();
        assert_eq!(
            vo.open(&other.seal(b"x").unwrap()),
            Err(Error::Open),
            "other session"
        );
        let mine = as_.seal(b"x").unwrap();
        let ((_, _), (_, mut ao)) = ok();
        assert_eq!(ao.open(&mine), Err(Error::Open), "wrong direction");
    }

    #[test]
    fn record_size_limit() {
        let ((mut vs, _), (_, mut ao)) = ok();
        assert_eq!(vs.seal(&vec![0; MAX_MESSAGE - TAG + 1]), Err(Error::Length));
        let r = vs.seal(&vec![0; MAX_MESSAGE - TAG]).unwrap();
        assert_eq!(r.len(), MAX_MESSAGE);
        assert_eq!(ao.open(&r).unwrap().len(), MAX_MESSAGE - TAG);
        assert_eq!(ao.open(&vec![0; MAX_MESSAGE + 1]), Err(Error::Length));
    }

    #[test]
    fn counter_exhaustion_is_an_error() {
        let ((mut vs, _), (_, mut ao)) = ok();
        vs.0.next = u64::MAX - 1;
        ao.0.next = u64::MAX - 1;
        assert_eq!(ao.open(&vs.seal(b"last").unwrap()).unwrap(), b"last");
        assert_eq!(vs.seal(b"more"), Err(Error::Exhausted));
        assert_eq!(ao.open(&[0; 20]), Err(Error::Exhausted));
    }
}
