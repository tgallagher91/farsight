//! Video pacing: how many frames may be unacknowledged, when the next frame may be
//! encoded, the bitrate, keyframe requests and refinement frames. No clock of its own.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const MIN_KBPS: u32 = 300;
pub const MAX_KBPS: u32 = 20_000;
/// 30 frames a second.
const FRAME: Duration = Duration::from_micros(33_334);
/// Refinement frames are spaced out so the encoder has bits to spend on them.
const REFINE_GAP: Duration = Duration::from_millis(100);
const REFINE_FRAMES: u32 = 3;
const MIN_CAP: usize = 2;
const MAX_CAP: usize = 10;
/// How long a round trip stays "recent" for the best-round-trip baseline.
const RTT_WINDOW: Duration = Duration::from_secs(10);
/// An ack this much later than the best recent round trip (or twice it) is late.
const LATE_SLACK: Duration = Duration::from_millis(50);
const UP_AFTER_DOWN: Duration = Duration::from_secs(3);
const UP_EVERY: Duration = Duration::from_secs(1);
const KEY_EVERY: Duration = Duration::from_secs(1);

pub struct Pacer {
    /// Frame id, when it was sent, and whether it was a keyframe.
    unacked: VecDeque<(u32, Instant, bool)>,
    rtts: VecDeque<(Instant, Duration)>,
    srtt: Option<Duration>,
    /// Smoothed time the link spends on one frame. About the frame interval while the
    /// link keeps up.
    per_frame: Option<Duration>,
    /// When the last ack came, and when its frame was sent.
    last_ack: Option<(Instant, Instant)>,
    kbps: u32,
    last_down: Option<Instant>,
    last_up: Option<Instant>,
    last_frame: Option<Instant>,
    refine: u32,
    key_wanted: bool,
    last_key: Option<Instant>,
}

/// A start bitrate that suits the resolution: about 2 Mbit/s at 720p, 7 at 1440p.
pub fn start_kbps(width: u32, height: u32) -> u32 {
    (u64::from(width) * u64::from(height) / 500).clamp(MIN_KBPS.into(), MAX_KBPS.into()) as u32
}

impl Pacer {
    pub fn new(width: u32, height: u32) -> Self {
        Pacer {
            unacked: VecDeque::new(),
            rtts: VecDeque::new(),
            srtt: None,
            per_frame: None,
            last_ack: None,
            kbps: start_kbps(width, height),
            last_down: None,
            last_up: None,
            last_frame: None,
            refine: 0,
            key_wanted: false,
            last_key: None,
        }
    }

    pub fn kbps(&self) -> u32 {
        self.kbps
    }

    /// Most frames that may be unacknowledged: those that fit in one round trip, plus one.
    /// When the link takes longer to carry a frame than the frame interval, every extra
    /// frame only waits in a queue and lengthens the round trip, which would raise this
    /// cap in turn; then the minimum keeps one frame on the link and one waiting.
    // ponytail: the minimum idles a slow link while an ack travels back, so a slow link
    // with a long round trip carries fewer frames than it could (7.3 down to 5.7 a
    // second at 2 Mbit/s plus 100 ms); size the cap from a delivery rate to fix that.
    pub fn cap(&self) -> usize {
        if self.link_bound() {
            return MIN_CAP;
        }
        self.srtt.map_or(MIN_CAP, |r| {
            (r.as_micros().div_ceil(FRAME.as_micros()) as usize + 1).clamp(MIN_CAP, MAX_CAP)
        })
    }

    /// The link carries fewer frames than are captured.
    fn link_bound(&self) -> bool {
        self.per_frame.is_some_and(|d| d > FRAME * 3 / 2)
    }

    /// Over the cap the caller skips captures until an ack arrives.
    pub fn over_cap(&self) -> bool {
        self.unacked.len() >= self.cap()
    }

    /// How long until the next frame may be encoded; `None` if it may be now.
    pub fn wait(&self, now: Instant, refining: bool) -> Option<Duration> {
        let gap = if refining { REFINE_GAP } else { FRAME };
        let since = self.last_frame.map_or(gap, |t| now.duration_since(t));
        (since < gap).then(|| gap - since)
    }

    /// The screen changed: refinement starts over once it stops.
    pub fn changed(&mut self) {
        self.refine = REFINE_FRAMES;
    }

    /// Whether another refinement frame of the unchanged image is due; uses it up.
    pub fn take_refine(&mut self) -> bool {
        let due = self.refine > 0;
        self.refine = self.refine.saturating_sub(1);
        due
    }

    pub fn refining(&self) -> bool {
        self.refine > 0
    }

    pub fn request_key(&mut self) {
        self.key_wanted = true;
    }

    /// Whether the next frame must be a keyframe, rate limited to one a second.
    pub fn key_due(&self, now: Instant) -> bool {
        self.key_wanted
            && self
                .last_key
                .is_none_or(|t| now.duration_since(t) >= KEY_EVERY)
    }

    pub fn sent(&mut self, frame: u32, key: bool, now: Instant) {
        self.unacked.push_back((frame, now, key));
        self.last_frame = Some(now);
        if key {
            self.key_wanted = false;
            self.last_key = Some(now);
        }
    }

    /// The viewer decoded `frame`. Frames sent before it count as acknowledged too.
    pub fn acked(&mut self, frame: u32, now: Instant) {
        let Some(pos) = self.unacked.iter().position(|f| f.0 == frame) else {
            return;
        };
        let (_, at, key) = self.unacked[pos];
        self.unacked.drain(..=pos);
        let rtt = now.duration_since(at);
        self.rtts.push_back((now, rtt));
        while self
            .rtts
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > RTT_WINDOW)
        {
            self.rtts.pop_front();
        }
        let best = self.rtts.iter().map(|r| r.1).min().unwrap_or(rtt);
        let srtt = self.srtt.map_or(rtt, |s| (s * 7 + rtt) / 8);
        self.srtt = Some(srtt);
        // Two frames sent one interval apart, the second before the first was acked: the
        // gap between their acks is the time the link spent on the second.
        if let Some((prev, prev_sent)) = self.last_ack
            && !key
            && prev > at
            && at.duration_since(prev_sent) <= FRAME * 3 / 2
        {
            let d = now.duration_since(prev);
            self.per_frame = Some(self.per_frame.map_or(d, |s| (s * 7 + d) / 8));
        }
        self.last_ack = Some((now, at));

        // A keyframe is large, so its ack is late by nature. A link that cannot carry
        // every frame is full even when the small cap keeps its acks on time.
        let late = !key && (rtt > (best * 2).max(best + LATE_SLACK) || self.link_bound());
        if late {
            if self
                .last_down
                .is_none_or(|t| now.duration_since(t) >= srtt.max(Duration::from_millis(250)))
            {
                self.kbps = (self.kbps * 7 / 10).max(MIN_KBPS);
                self.last_down = Some(now);
            }
        } else if self
            .last_down
            .is_none_or(|t| now.duration_since(t) >= UP_AFTER_DOWN)
            && self
                .last_up
                .is_none_or(|t| now.duration_since(t) >= UP_EVERY)
        {
            // ponytail: rises while the screen is idle too; add app-limited detection if
            // bursts after idle periods prove too large.
            self.kbps = (self.kbps + self.kbps / 12).min(MAX_KBPS);
            self.last_up = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Pending = VecDeque<(Instant, u32)>;

    /// Sends frames as fast as the pacer allows for `secs` seconds, each acked after `rtt`.
    fn run(
        p: &mut Pacer,
        t: &mut Instant,
        frame: &mut u32,
        secs: u64,
        rtt: Duration,
        pending: &mut Pending,
    ) {
        let end = *t + Duration::from_secs(secs);
        while *t < end {
            while pending.front().is_some_and(|(at, _)| *at <= *t) {
                let (at, f) = pending.pop_front().unwrap();
                p.acked(f, at);
            }
            if !p.over_cap() && p.wait(*t, false).is_none() {
                p.sent(*frame, false, *t);
                pending.push_back((*t + rtt, *frame));
                *frame += 1;
            }
            *t += Duration::from_millis(1);
        }
    }

    #[test]
    fn good_link_rises_slowly_with_a_small_cap() {
        let mut p = Pacer::new(1280, 720);
        assert_eq!(p.kbps(), 1843);
        let (mut t, mut f, mut q) = (Instant::now(), 0, Pending::new());
        run(
            &mut p,
            &mut t,
            &mut f,
            10,
            Duration::from_millis(20),
            &mut q,
        );
        assert_eq!(p.cap(), 2);
        // About 8% a second.
        assert!((3500..5000).contains(&p.kbps()), "{}", p.kbps());
        // At most 30 frames a second.
        assert!((295..=301).contains(&f), "{f} frames");
    }

    #[test]
    fn slow_link_falls_to_the_floor_and_recovers() {
        let mut p = Pacer::new(2560, 1440);
        let (mut t, mut f, mut q) = (Instant::now(), 0, Pending::new());
        run(&mut p, &mut t, &mut f, 2, Duration::from_millis(20), &mut q);
        let before = p.kbps();
        // Acks arrive 300 ms after sending: late against the 20 ms baseline.
        run(
            &mut p,
            &mut t,
            &mut f,
            1,
            Duration::from_millis(300),
            &mut q,
        );
        assert!(p.kbps() <= before * 7 / 10, "{} from {before}", p.kbps());
        run(
            &mut p,
            &mut t,
            &mut f,
            9,
            Duration::from_millis(300),
            &mut q,
        );
        assert_eq!(p.kbps(), MIN_KBPS);
        assert_eq!(p.cap(), 10);
        // Recovery: fast acks again rise after the pause, and the cap shrinks.
        run(
            &mut p,
            &mut t,
            &mut f,
            10,
            Duration::from_millis(20),
            &mut q,
        );
        assert!(p.kbps() > MIN_KBPS * 3 / 2, "{}", p.kbps());
        assert_eq!(p.cap(), 2);
    }

    #[test]
    fn large_frames_on_a_slow_link_keep_the_queue_short() {
        // Every frame takes 100 ms on the link, one after another, plus 20 ms back.
        let mut p = Pacer::new(1280, 720);
        let (mut t, mut frame) = (Instant::now(), 0);
        let (mut link_free, mut worst, mut sent) = (t, Duration::ZERO, 0);
        let mut pending: VecDeque<(Instant, u32, Instant)> = VecDeque::new();
        let end = t + Duration::from_secs(20);
        while t < end {
            while pending.front().is_some_and(|(at, ..)| *at <= t) {
                let (at, f, sent_at) = pending.pop_front().unwrap();
                p.acked(f, at);
                if at > end - Duration::from_secs(10) {
                    worst = worst.max(at - sent_at);
                }
            }
            if !p.over_cap() && p.wait(t, false).is_none() {
                p.sent(frame, false, t);
                link_free = link_free.max(t) + Duration::from_millis(100);
                pending.push_back((link_free + Duration::from_millis(20), frame, t));
                frame += 1;
                sent += 1;
            }
            t += Duration::from_millis(1);
        }
        // The link carries 10 frames a second; the delay stays near two frames, and the
        // bitrate falls, since smaller frames are the only way to more of them.
        assert!((190..=205).contains(&sent), "{sent} frames");
        assert!(worst <= Duration::from_millis(400), "{worst:?}");
        assert_eq!(p.kbps(), MIN_KBPS);
    }

    #[test]
    fn acks_in_pairs_on_a_long_round_trip_keep_full_speed() {
        // A fast link 100 ms away, and a viewer that acks two frames at a time.
        let mut p = Pacer::new(1280, 720);
        let (mut t, mut frame, mut sent) = (Instant::now(), 0, 0);
        let mut pending: VecDeque<(Instant, u32)> = VecDeque::new();
        let end = t + Duration::from_secs(10);
        while t < end {
            while pending.front().is_some_and(|(at, _)| *at <= t) {
                let (at, f) = pending.pop_front().unwrap();
                p.acked(f, at);
            }
            if !p.over_cap() && p.wait(t, false).is_none() {
                p.sent(frame, false, t);
                // Odd frames are acked together with the next one.
                let back = t + Duration::from_millis(if frame % 2 == 0 { 133 } else { 100 });
                pending.push_back((back, frame));
                pending.make_contiguous().sort();
                frame += 1;
                sent += 1;
            }
            t += Duration::from_millis(1);
        }
        assert!(sent >= 285, "{sent} frames");
    }

    #[test]
    fn captures_stop_at_the_cap_until_an_ack() {
        let t = Instant::now();
        let mut p = Pacer::new(640, 480);
        p.sent(0, true, t);
        p.sent(1, false, t + FRAME);
        assert!(p.over_cap());
        // Acking frame 1 acknowledges frame 0 too.
        p.acked(1, t + FRAME * 2);
        assert!(!p.over_cap());
    }

    #[test]
    fn keyframes_are_rate_limited_and_refinement_ends() {
        let t = Instant::now();
        let mut p = Pacer::new(640, 480);
        p.request_key();
        assert!(p.key_due(t));
        p.sent(0, true, t);
        p.request_key();
        assert!(!p.key_due(t + Duration::from_millis(500)));
        assert!(p.key_due(t + Duration::from_secs(1)));

        p.changed();
        assert!(p.refining());
        assert!(p.wait(t + Duration::from_millis(50), true).is_some());
        let n = std::iter::from_fn(|| p.take_refine().then_some(())).count();
        assert_eq!(n as u32, REFINE_FRAMES);
        assert!(!p.refining());
    }
}
