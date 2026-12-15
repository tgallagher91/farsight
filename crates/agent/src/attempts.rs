//! Limits on wrong handshakes. A handshake counts as failed from the moment the agent
//! sends message 2 until `confirm_a` verifies: call `fail` before sending it and
//! `succeeded` after the check. Handshakes run one at a time, so the last failure is
//! always the pending one.

use crate::platform::CodeState;
use farsight_proto::keys;
use std::time::{Duration, Instant};

const KEY_WINDOW: Duration = Duration::from_secs(60);
const KEY_MAX_FAILS: usize = 5;
const KEY_PAUSE: Duration = Duration::from_secs(60);
const CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);
const CODE_MAX_FAILS: u32 = 3;
const CODES_MAX_FAILS: u32 = 9;

/// Access keys: 5 failed handshakes in a minute pause new attempts for a minute.
#[derive(Default)]
pub struct KeyLimit {
    fails: Vec<Instant>,
}

impl KeyLimit {
    pub fn allowed(&self, now: Instant) -> bool {
        !self.fails.windows(KEY_MAX_FAILS).any(|w| {
            let last = w[KEY_MAX_FAILS - 1];
            last.duration_since(w[0]) < KEY_WINDOW && now < last + KEY_PAUSE
        })
    }

    pub fn fail(&mut self, now: Instant) {
        // Older failures can no longer start or extend a pause.
        self.fails
            .retain(|t| now.duration_since(*t) < KEY_WINDOW + KEY_PAUSE);
        self.fails.push(now);
    }

    /// Ends the pending attempt; a success undoes its failure.
    pub fn finish(&mut self, ok: bool) {
        if ok {
            self.fails.pop();
        }
    }
}

/// Assist codes: single use, 10 minutes, 3 failures discard one, 9 failures with no
/// session in between stop codes until the person asks for a new one.
pub struct CodeLimit {
    secret: Option<(String, Instant)>,
    code_fails: u32,
    fails: u32,
}

impl CodeLimit {
    pub fn new(now: Instant) -> Self {
        let mut c = CodeLimit {
            secret: None,
            code_fails: 0,
            fails: 0,
        };
        c.renew(now);
        c
    }

    fn renew(&mut self, now: Instant) {
        self.secret = Some((keys::new_assist_secret(), now));
        self.code_fails = 0;
    }

    /// The secret in force, replacing an expired one. `None` after too many failures.
    pub fn secret(&mut self, now: Instant) -> Option<&str> {
        if self
            .secret
            .as_ref()
            .is_some_and(|(_, at)| now.duration_since(*at) >= CODE_LIFETIME)
        {
            self.renew(now);
        }
        self.secret.as_ref().map(|(s, _)| s.as_str())
    }

    /// What the UI shows for routing number `number`.
    pub fn state(&mut self, number: &str, now: Instant) -> CodeState {
        match self.secret(now) {
            Some(s) => CodeState::Ready(keys::assist_code(number, s)),
            None => CodeState::TooManyAttempts,
        }
    }

    /// When the current code expires, if there is one.
    pub fn expires(&self) -> Option<Instant> {
        self.secret.as_ref().map(|(_, at)| *at + CODE_LIFETIME)
    }

    pub fn fail(&mut self, now: Instant) {
        self.code_fails += 1;
        self.fails += 1;
        if self.fails >= CODES_MAX_FAILS {
            self.secret = None;
        } else if self.code_fails >= CODE_MAX_FAILS {
            self.renew(now);
        }
    }

    /// Ends the pending attempt. A success uses the code up and clears the count.
    pub fn finish(&mut self, ok: bool, now: Instant) {
        if ok {
            self.fails = 0;
            self.renew(now);
        }
    }

    /// The person asked for a new code.
    pub fn new_code(&mut self, now: Instant) {
        self.fails = 0;
        self.renew(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_key_failures_in_a_minute_pause_for_a_minute() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut k = KeyLimit::default();
        for i in 0..4 {
            k.fail(t0 + s(i * 10));
            k.finish(false);
        }
        // A success in between does not count.
        k.fail(t0 + s(45));
        k.finish(true);
        assert!(k.allowed(t0 + s(45)));
        // The first failure has left the window, so this is the 4th in a minute.
        k.fail(t0 + s(65));
        k.finish(false);
        assert!(k.allowed(t0 + s(65)));
        k.fail(t0 + s(66));
        k.finish(false);
        assert!(!k.allowed(t0 + s(66)));
        assert!(!k.allowed(t0 + s(125)));
        assert!(k.allowed(t0 + s(126)));
        k.fail(t0 + s(126));
        k.finish(false);
        assert!(k.allowed(t0 + s(126)), "the pause cleared the count");
    }

    #[test]
    fn assist_codes_are_single_use_and_limited() {
        let t0 = Instant::now();
        let at = |n: u64| t0 + Duration::from_secs(n);
        let mut c = CodeLimit::new(at(0));
        let fail = |c: &mut CodeLimit, n| {
            c.fail(at(n));
            c.finish(false, at(n));
        };
        // A new code shows as a new expiry time.
        let issued = |c: &CodeLimit| c.expires().map(|e| e - CODE_LIFETIME);
        // Single use.
        c.fail(at(1));
        c.finish(true, at(1));
        assert_eq!(issued(&c), Some(at(1)));
        // Three failures discard the code.
        fail(&mut c, 2);
        fail(&mut c, 3);
        assert_eq!(issued(&c), Some(at(1)));
        fail(&mut c, 4);
        assert_eq!(issued(&c), Some(at(4)));
        // Nine failures with no session in between stop codes until a new one is asked for.
        for n in 5..10 {
            fail(&mut c, n);
            assert!(c.secret(at(n)).is_some());
        }
        fail(&mut c, 10);
        assert_eq!(c.secret(at(10)), None);
        assert!(c.state("0042", at(11)) == CodeState::TooManyAttempts);
        c.new_code(at(12));
        assert!(matches!(c.state("0042", at(12)), CodeState::Ready(s) if s.starts_with("0042 ")));
        // Ten minutes.
        let end = at(12) + CODE_LIFETIME;
        c.secret(end - Duration::from_secs(1));
        assert_eq!(issued(&c), Some(at(12)));
        c.secret(end);
        assert_eq!(issued(&c), Some(end));
    }
}
