//! Rate adaptation for the video stream.
//!
//! Every video frame and lossless patch gets an id; the viewer acknowledges
//! each one when it has read it. From that the host knows, without any
//! timer:
//!
//! - the bytes in flight (sent, not yet acknowledged),
//! - the time each frame took from send to acknowledgement (frame RTT),
//! - the base RTT (the smallest frame RTT of the last 10 s, which is the
//!   path without queueing), and
//! - the delivery rate (acknowledged bytes per second).
//!
//! The controller is delay based: while frame RTTs stay near the base RTT
//! the target bitrate grows a little each round trip; when they grow (a
//! queue is building somewhere on the path, typical for mobile broadband)
//! it falls back multiplicatively, never below what was actually delivered
//! minus the excess. A new frame may only be sent while the bytes in flight
//! are within about one bandwidth-delay product, so the network queue, and
//! therefore input latency, stays short even at 1 s RTT. Frames that cannot
//! be sent are not queued: the capture keeps collecting damage and the next
//! frame carries the newest picture.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const MIN_BPS: u32 = 120_000;
pub const MAX_BPS: u32 = 40_000_000;
pub const START_BPS: u32 = 2_000_000;
const BASE_WINDOW: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
struct InFlight {
    id: u32,
    bytes: u32,
    sent: Instant,
}

#[derive(Debug)]
pub struct Controller {
    target_bps: f64,
    max_bps: f64,
    in_flight: VecDeque<InFlight>,
    in_flight_bytes: u64,
    /// (time, rtt) samples for the windowed minimum.
    rtt_samples: VecDeque<(Instant, Duration)>,
    srtt: Option<Duration>,
    last_change: Option<Instant>,
    /// (time, bytes) of acknowledgements in the last second.
    delivered: VecDeque<(Instant, u32)>,
    delivered_bytes: u64,
    /// Set when the encoder used most of its budget (wants more).
    window_limited: bool,
    /// Set when a send was refused because the window was full.
    blocked: bool,
    /// Moving average of sent frame sizes in bits.
    frame_bits: f64,
    pub fps_max: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    pub target_bps: u32,
    pub fps: u32,
    pub rtt_ms: u32,
    pub base_rtt_ms: u32,
    pub delivered_bps: u32,
    pub in_flight_bytes: u64,
    pub window_bytes: u64,
}

impl Controller {
    pub fn new(max_bps: u32, fps_max: u32) -> Controller {
        Controller {
            target_bps: START_BPS.min(max_bps) as f64,
            max_bps: max_bps.clamp(MIN_BPS, MAX_BPS) as f64,
            in_flight: VecDeque::new(),
            in_flight_bytes: 0,
            rtt_samples: VecDeque::new(),
            srtt: None,
            last_change: None,
            delivered: VecDeque::new(),
            delivered_bytes: 0,
            window_limited: false,
            blocked: false,
            frame_bits: 40_000.0,
            fps_max: fps_max.clamp(1, 120),
        }
    }

    pub fn base_rtt(&self) -> Option<Duration> {
        self.rtt_samples.iter().map(|(_, rtt)| *rtt).min()
    }

    /// The frame rate that suits the current bitrate: fewer, better frames
    /// on a thin link. Screen content needs roughly 40 kbit per frame to
    /// stay readable while it moves; when frames turn out much smaller (a
    /// window moving over a plain background) the rate allows more of them.
    pub fn fps(&self) -> u32 {
        let by_rate = self.target_bps / 40_000.0;
        let by_size = self.target_bps / (self.frame_bits.max(1_000.0) * 2.0);
        (by_rate.max(by_size) as u32).clamp(4, self.fps_max)
    }

    pub fn frame_interval(&self) -> Duration {
        Duration::from_micros(1_000_000 / self.fps() as u64)
    }

    pub fn target_bps(&self) -> u32 {
        self.target_bps as u32
    }

    /// Bytes allowed in flight: the bandwidth-delay product with headroom,
    /// at least one typical frame.
    pub fn window_bytes(&self) -> u64 {
        let rtt = self
            .base_rtt()
            .unwrap_or(Duration::from_millis(100))
            .max(Duration::from_millis(30));
        let bdp = self.target_bps / 8.0 * rtt.as_secs_f64();
        let one_frame = self.target_bps / 8.0 / self.fps() as f64;
        (bdp * 1.2 + one_frame * 1.5).max(16_384.0) as u64
    }

    /// May a frame be sent now? A frame is always allowed when nothing is
    /// in flight, so a stalled estimate can never freeze the picture.
    pub fn can_send(&mut self) -> bool {
        let ok = self.in_flight.is_empty() || self.in_flight_bytes < self.window_bytes();
        if !ok {
            self.window_limited = true;
            self.blocked = true;
        }
        ok
    }

    pub fn in_flight_bytes(&self) -> u64 {
        self.in_flight_bytes
    }

    pub fn on_sent(&mut self, id: u32, bytes: usize, now: Instant) {
        self.track(id, bytes, now);
        self.frame_bits = self.frame_bits * 0.9 + bytes as f64 * 8.0 * 0.1;
        // A frame that used most of its budget means the encoder's rate
        // control is what limits quality: there is demand for more.
        let budget = self.target_bps / 8.0 / self.fps() as f64;
        if bytes as f64 >= budget * 0.7 {
            self.window_limited = true;
        }
    }

    /// A lossless refinement was sent: in flight like a frame, but it says
    /// nothing about the encoder's demand or frame sizes.
    pub fn on_sent_refine(&mut self, id: u32, bytes: usize, now: Instant) {
        self.track(id, bytes, now);
    }

    fn track(&mut self, id: u32, bytes: usize, now: Instant) {
        self.in_flight.push_back(InFlight {
            id,
            bytes: bytes as u32,
            sent: now,
        });
        self.in_flight_bytes += bytes as u64;
    }

    /// An acknowledgement arrived. Frames before `id` that were never
    /// acknowledged count as delivered too (acknowledgements are in order).
    pub fn on_ack(&mut self, id: u32, now: Instant) {
        let mut acked: Option<InFlight> = None;
        while let Some(front) = self.in_flight.front() {
            // Wrapping comparison: front <= id.
            if (id.wrapping_sub(front.id) as i32) < 0 {
                break;
            }
            let entry = self.in_flight.pop_front().unwrap();
            self.in_flight_bytes -= entry.bytes as u64;
            self.delivered.push_back((now, entry.bytes));
            self.delivered_bytes += entry.bytes as u64;
            acked = Some(entry);
        }
        let Some(entry) = acked else {
            return;
        };
        while let Some((time, bytes)) = self.delivered.front() {
            if now.duration_since(*time) <= Duration::from_secs(1) {
                break;
            }
            self.delivered_bytes -= *bytes as u64;
            self.delivered.pop_front();
        }
        let rtt = now.duration_since(entry.sent);
        self.add_rtt(rtt, now);
        self.adjust(rtt, entry.bytes, now);
    }

    /// A control ping/pong round trip (sent when no video flows).
    pub fn on_ping_rtt(&mut self, rtt: Duration, now: Instant) {
        self.add_rtt(rtt, now);
    }

    fn add_rtt(&mut self, rtt: Duration, now: Instant) {
        self.rtt_samples.push_back((now, rtt));
        while let Some((time, _)) = self.rtt_samples.front() {
            if now.duration_since(*time) <= BASE_WINDOW || self.rtt_samples.len() <= 4 {
                break;
            }
            self.rtt_samples.pop_front();
        }
        self.srtt = Some(match self.srtt {
            None => rtt,
            Some(srtt) => (srtt * 7 + rtt) / 8,
        });
    }

    fn adjust(&mut self, rtt: Duration, frame_bytes: u32, now: Instant) {
        let base = self.base_rtt().unwrap_or(rtt);
        // Time to serialize this frame at the target rate is expected delay,
        // not queueing.
        let serialize =
            Duration::from_secs_f64(frame_bytes as f64 * 8.0 / self.target_bps.max(1.0));
        let allowance = base.mul_f64(0.15) + Duration::from_millis(30) + serialize;
        let queueing = rtt.saturating_sub(base);
        // Decisions at most every 250 ms (or one round trip if longer), so
        // the target moves by at most ~20 % per second upwards.
        let round = base.max(Duration::from_millis(250));
        let since = self
            .last_change
            .map(|time| now.duration_since(time))
            .unwrap_or(Duration::MAX);
        if queueing > allowance {
            if since >= round {
                let delivered = self.delivered_bps() as f64;
                let mut next = self.target_bps * 0.85;
                // Only a full window makes the delivery rate a measure of
                // the link; an application-limited stream delivers little
                // because it has little to send.
                if self.blocked
                    && delivered > 0.0
                    && self.delivered_span() >= Duration::from_millis(500)
                {
                    next = next.min(delivered * 0.9);
                }
                self.target_bps = next.max(MIN_BPS as f64);
                self.last_change = Some(now);
            }
        } else if since >= round && self.window_limited {
            let delivered = self.delivered_bps() as f64;
            let measured = self.delivered_span() >= Duration::from_millis(500);
            if self.blocked && measured && delivered < self.target_bps * 0.85 {
                // The window is full and the link delivers less than the
                // target: the link is the limit. Settle just under it.
                self.target_bps = (delivered * 0.95).max(MIN_BPS as f64);
            } else {
                // Only grow when we actually wanted to send more.
                self.target_bps = (self.target_bps * 1.05 + 10_000.0).min(self.max_bps);
            }
            self.last_change = Some(now);
            self.window_limited = false;
            self.blocked = false;
        }
    }

    fn delivered_span(&self) -> Duration {
        match (self.delivered.front(), self.delivered.back()) {
            (Some((first, _)), Some((last, _))) => last.duration_since(*first),
            _ => Duration::ZERO,
        }
    }

    /// Note that the encoder had more to send than the target allowed (its
    /// output was clipped by rate control). Treated like a full window.
    pub fn note_demand(&mut self) {
        self.window_limited = true;
    }

    pub fn delivered_bps(&self) -> u32 {
        let Some((first, _)) = self.delivered.front() else {
            return 0;
        };
        let Some((last, _)) = self.delivered.back() else {
            return 0;
        };
        let span = last
            .duration_since(*first)
            .max(Duration::from_millis(250))
            .as_secs_f64();
        (self.delivered_bytes as f64 * 8.0 / span) as u32
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            target_bps: self.target_bps(),
            fps: self.fps(),
            rtt_ms: self.srtt.map(|rtt| rtt.as_millis() as u32).unwrap_or(0),
            base_rtt_ms: self
                .base_rtt()
                .map(|rtt| rtt.as_millis() as u32)
                .unwrap_or(0),
            delivered_bps: self.delivered_bps(),
            in_flight_bytes: self.in_flight_bytes,
            window_bytes: self.window_bytes(),
        }
    }

    /// Forget everything in flight (after a key frame request or a reset).
    pub fn reset_in_flight(&mut self) {
        self.in_flight.clear();
        self.in_flight_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-queue link: serialization at `bps`, then `rtt` of propagation
    /// for the frame plus its acknowledgement.
    struct Link {
        bps: f64,
        rtt: Duration,
        busy_until: Instant,
    }

    impl Link {
        fn deliver(&mut self, bytes: usize, now: Instant) -> Instant {
            let start = self.busy_until.max(now);
            let done = start + Duration::from_secs_f64(bytes as f64 * 8.0 / self.bps);
            self.busy_until = done;
            done + self.rtt
        }
    }

    /// Run a sender that always has something to send (a moving window)
    /// for `seconds`, the encoder producing target/fps bytes per frame.
    /// Returns (controller, worst frame RTT in the last half).
    fn simulate(bps: f64, rtt_ms: u64, seconds: u64) -> (Controller, Duration) {
        let start = Instant::now();
        let mut link = Link {
            bps,
            rtt: Duration::from_millis(rtt_ms),
            busy_until: start,
        };
        let mut controller = Controller::new(20_000_000, 30);
        let mut now = start;
        let mut next_frame = start;
        let mut acks: Vec<(Instant, u32)> = Vec::new();
        let mut id = 0u32;
        let mut worst = Duration::ZERO;
        let end = start + Duration::from_secs(seconds);
        let step = Duration::from_millis(1);
        while now < end {
            acks.sort_by_key(|(time, _)| *time);
            while let Some((time, ack_id)) = acks.first().copied() {
                if time > now {
                    break;
                }
                acks.remove(0);
                controller.on_ack(ack_id, now);
            }
            if now >= next_frame && controller.can_send() {
                let bytes =
                    (controller.target_bps() as f64 / 8.0 / controller.fps() as f64) as usize;
                id += 1;
                controller.on_sent(id, bytes, now);
                let acked = link.deliver(bytes, now);
                if now > start + Duration::from_secs(seconds / 2) {
                    worst = worst.max(acked - now);
                }
                acks.push((acked, id));
                next_frame = now + controller.frame_interval();
            }
            if std::env::var("ADAPT_TRACE").is_ok() && (now - start).as_millis() % 1000 == 0 {
                let snap = controller.snapshot();
                eprintln!(
                    "t={} target={} deliv={} base={} rtt={} infl={} win={}",
                    (now - start).as_secs(),
                    snap.target_bps,
                    snap.delivered_bps,
                    snap.base_rtt_ms,
                    snap.rtt_ms,
                    snap.in_flight_bytes,
                    snap.window_bytes
                );
            }
            now += step;
        }
        (controller, worst)
    }

    #[test]
    fn converges_below_a_fast_lan() {
        let (controller, worst) = simulate(10_000_000.0, 2, 40);
        let target = controller.target_bps();
        assert!(target > 3_000_000, "target {target}");
        assert!(target < 11_500_000, "target {target}");
        assert!(worst < Duration::from_millis(250), "worst {worst:?}");
    }

    #[test]
    fn mobile_link_keeps_latency_bounded() {
        // 1.5 Mbit/s with 600 ms base RTT, like othala's mobile broadband.
        let (controller, worst) = simulate(1_500_000.0, 600, 60);
        let target = controller.target_bps();
        assert!(target <= 1_750_000, "target {target}");
        assert!(target >= 300_000, "target {target}");
        assert!(worst < Duration::from_millis(1250), "worst {worst:?}");
        assert!(controller.fps() >= 4);
    }

    #[test]
    fn thin_link_drops_frame_rate_not_responsiveness() {
        let (controller, worst) = simulate(400_000.0, 300, 60);
        assert!(controller.target_bps() <= 450_000);
        assert!(controller.fps() < 15);
        assert!(worst < Duration::from_millis(1500), "worst {worst:?}");
    }

    #[test]
    fn first_frame_is_always_allowed() {
        let mut controller = Controller::new(1_000_000, 30);
        assert!(controller.can_send());
        let now = Instant::now();
        controller.on_sent(1, 10_000_000, now);
        assert!(!controller.can_send());
        controller.on_ack(1, now + Duration::from_millis(5));
        assert!(controller.can_send());
        assert_eq!(controller.in_flight_bytes(), 0);
    }

    #[test]
    fn acks_are_cumulative_and_wrap() {
        let mut controller = Controller::new(1_000_000, 30);
        let now = Instant::now();
        controller.on_sent(u32::MAX - 1, 100, now);
        controller.on_sent(u32::MAX, 100, now);
        controller.on_sent(0, 100, now);
        controller.on_sent(1, 100, now);
        controller.on_ack(0, now + Duration::from_millis(10));
        assert_eq!(controller.in_flight_bytes(), 100);
        // A stale ack changes nothing.
        controller.on_ack(u32::MAX - 1, now + Duration::from_millis(11));
        assert_eq!(controller.in_flight_bytes(), 100);
    }

    #[test]
    fn idle_does_not_grow_the_target() {
        let mut controller = Controller::new(20_000_000, 30);
        let now = Instant::now();
        // Small frames, never window limited: the target stays put.
        for index in 0..100u32 {
            let time = now + Duration::from_millis(index as u64 * 100);
            controller.on_sent(index, 500, time);
            controller.on_ack(index, time + Duration::from_millis(20));
        }
        assert_eq!(controller.target_bps(), START_BPS);
    }
}
