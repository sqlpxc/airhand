//! Give QUIC full use of a healthy link. On queue growth or loss, temporarily
//! pace only manager file writes. Control messages and other lanes never wait
//! here, and their existing QUIC scheduling priorities remain unchanged.
use std::time::{Duration, Instant};

use quinn::{Connection, ConnectionStats};

const SAMPLE: Duration = Duration::from_millis(250);
const IDLE: Duration = Duration::from_secs(3);
// Even at the floor, a full frame takes at most a second to admit.
const FLOOR: u64 = airhand_proto::files::CHUNK as u64;

#[derive(Default)]
pub(super) struct Pacer {
    sample: Option<(usize, Instant, ConnectionStats)>,
    submitted: u64,
    cap: Option<u64>,
    clear: u8,
    next: Option<Instant>,
    reported: Option<(Instant, Option<u64>)>,
}

impl Pacer {
    pub(super) fn rate_limit(&self) -> Option<u64> {
        let (_, at, _) = self.sample.as_ref()?;
        if at.elapsed() >= IDLE { None } else { self.cap }
    }

    pub(super) fn reserve(
        &mut self,
        conn: &Connection,
        pending: usize,
    ) -> (usize, Duration, Option<Option<u64>>) {
        let now = Instant::now();
        // While pacing, budget ~10 ms at a time. Sleeping once for a whole
        // frame can still produce a 256 KiB burst on every wakeup.
        let bytes = self
            .cap
            .map_or(pending, |cap| pending.min((cap / 100).max(4096) as usize));
        let delay = self.schedule(conn.stable_id(), now, bytes, || conn.stats());
        (bytes, delay, self.report(now))
    }

    // Some(None) tells the receiver to clear a previously displayed cap.
    pub(super) fn report(&mut self, now: Instant) -> Option<Option<u64>> {
        if self
            .reported
            .is_some_and(|(at, _)| now.duration_since(at) < Duration::from_secs(1))
            || self.reported.and_then(|(_, rate)| rate) == self.cap
        {
            return None;
        }
        self.reported = Some((now, self.cap));
        Some(self.cap)
    }

    fn schedule(
        &mut self,
        path: usize,
        now: Instant,
        bytes: usize,
        stats: impl FnOnce() -> ConnectionStats,
    ) -> Duration {
        if self
            .sample
            .as_ref()
            .is_none_or(|(id, at, _)| *id != path || now.saturating_duration_since(*at) >= SAMPLE)
        {
            let stats = stats();
            let previous = self.sample.replace((path, now, stats));
            if let Some((id, at, before)) = previous
                && id == path
                && now.duration_since(at) < IDLE
            {
                self.adjust(&before, &stats, now.duration_since(at));
            } else {
                // Don't carry a relay's backlog into a new direct route.
                self.cap = None;
                self.clear = 0;
            }
            self.submitted = 0;
        }
        self.submitted += bytes as u64;
        let Some(rate) = self.cap else {
            self.next = None;
            return Duration::ZERO;
        };
        let start = self.next.unwrap_or(now).max(now);
        self.next = Some(start + Duration::from_secs_f64(bytes as f64 / rate as f64));
        start - now
    }

    fn adjust(&mut self, before: &ConnectionStats, after: &ConnectionStats, elapsed: Duration) {
        let path = after.path;
        let lost = path.lost_packets.saturating_sub(before.path.lost_packets);
        let sent = path.sent_packets.saturating_sub(before.path.sent_packets);
        let queueing = path.rtt.saturating_sub(path.min_rtt)
            > (path.min_rtt / 3).max(Duration::from_millis(10));
        if queueing
            || path.congestion_events > before.path.congestion_events
            || (lost >= 2 && lost.saturating_mul(50) >= sent)
        {
            let wire = after.udp_tx.bytes.saturating_sub(before.udp_tx.bytes);
            let measured = (wire.min(self.submitted) as f64 / elapsed.as_secs_f64()) as u64;
            let baseline = self.cap.map_or(measured, |cap| cap.min(measured));
            self.cap = Some((baseline.saturating_mul(4) / 5).max(FLOOR));
            self.clear = 0;
        } else if let Some(cap) = self.cap {
            // Gradually probe for capacity, then let QUIC take over again.
            self.clear += 1;
            self.cap = (self.clear < 6).then_some(cap.saturating_add((cap / 4).max(FLOOR)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(pacer: &mut Pacer, path: usize, at: Instant, stats: ConnectionStats) -> Duration {
        let mut delay = Duration::ZERO;
        for _ in 0..4 {
            delay = pacer.schedule(path, at, FLOOR as usize, || stats);
        }
        delay
    }

    #[test]
    fn congestion_signals_reduce_only_file_rate_then_release_it() {
        for signal in 0..3 {
            let mut pacer = Pacer::default();
            let start = Instant::now();
            let mut stats = ConnectionStats::default();
            stats.path.min_rtt = Duration::from_millis(20);
            stats.path.rtt = stats.path.min_rtt;
            assert!(sample(&mut pacer, 1, start, stats).is_zero());
            assert!(pacer.rate_limit().is_none());
            assert!(pacer.report(start).is_none());
            match signal {
                0 => stats.path.rtt = Duration::from_millis(45),
                1 => stats.path.lost_packets += 3,
                _ => stats.path.congestion_events += 1,
            }
            stats.path.sent_packets += 100;
            stats.udp_tx.bytes += 4 * FLOOR;
            assert!(!sample(&mut pacer, 1, start + SAMPLE, stats).is_zero());
            let cap = pacer.rate_limit().unwrap();
            assert_eq!(cap, 4 * FLOOR * 4 * 4 / 5);
            assert_eq!(pacer.report(start + SAMPLE), Some(Some(cap)));
            stats.path.rtt = stats.path.min_rtt;
            sample(&mut pacer, 1, start + SAMPLE * 2, stats);
            assert!(pacer.rate_limit().unwrap() > cap);
            assert!(pacer.report(start + SAMPLE * 2).is_none());
            for i in 3..=7 {
                sample(&mut pacer, 1, start + SAMPLE * i, stats);
            }
            assert!(pacer.rate_limit().is_none());
            assert_eq!(pacer.report(start + SAMPLE * 7), Some(None));
        }
    }

    #[test]
    fn low_rate_is_bounded_and_old_route_or_idle_debt_is_discarded() {
        let mut pacer = Pacer::default();
        let start = Instant::now();
        let mut stats = ConnectionStats::default();
        stats.path.rtt = Duration::from_millis(60);
        sample(&mut pacer, 1, start, stats);
        assert_eq!(
            sample(&mut pacer, 1, start + SAMPLE, stats),
            Duration::from_secs(3)
        );
        assert_eq!(pacer.rate_limit(), Some(FLOOR));
        assert!(sample(&mut pacer, 2, start + SAMPLE, stats).is_zero());
        assert!(pacer.rate_limit().is_none());
        sample(&mut pacer, 2, start + SAMPLE * 2, stats);
        assert!(sample(&mut pacer, 2, start + SAMPLE * 2 + IDLE, stats).is_zero());
        assert!(pacer.rate_limit().is_none());
    }
}
