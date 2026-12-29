//! One window per Video, not per process, window handle, or stream number.
//! Counters belong to the interval in which each stage actually completes.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Inbox, VideoHeader};

/// Times are milliseconds. `presented` and `fps` measure successful native
/// presents, not decoder outputs, GPUI submissions, or display scan-out.
/// An unobservable stage has no latency sample, not a zero-duration sample.
/// Means use the full interval; p95 uses its latest 4096 observations.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlaybackStats {
    pub fps: f64,
    pub submitted: u64,
    pub decoded: u64,
    pub presented: u64,
    /// Rejected packets, discarded prediction chains and skipped render slots.
    pub dropped: u64,
    /// Subset of dropped: a decoded picture over budget with a newer one queued.
    pub late: u64,
    pub errors: u64,
    /// Throttled keyframe requests, not the number of packets waiting for one.
    pub recovery: u64,
    pub keyframes: u64,
    /// Successful handoffs to the application's software presentation path.
    pub fallback: u64,
    /// GStreamer accepted this many frames; its compositor runs asynchronously.
    pub queued: u64,
    pub arrival_mean_ms: Option<f64>,
    pub arrival_p95_ms: Option<f64>,
    pub capture_mean_ms: Option<f64>,
    pub capture_p95_ms: Option<f64>,
    /// Arrival to start of decode.
    pub queue_ms: Option<f64>,
    pub queue_p95_ms: Option<f64>,
    pub decode_ms: Option<f64>,
    /// Render start through native present return, excluding mailbox dwell.
    pub present_ms: Option<f64>,
}

#[derive(Default)]
struct Mean {
    sum_ms: f64,
    count: u64,
}

impl Mean {
    fn add(&mut self, elapsed: Duration) {
        self.sum_ms += elapsed.as_secs_f64() * 1000.;
        self.count += 1;
    }

    fn mean(&self) -> Option<f64> {
        (self.count != 0).then(|| self.sum_ms / self.count as f64)
    }
}

const MAX_TIMES: usize = 4096;

#[derive(Default)]
struct Latency {
    all: Mean,
    recent: Vec<Duration>,
}

impl Latency {
    fn add(&mut self, elapsed: Duration) {
        if self.recent.len() == MAX_TIMES {
            self.recent[self.all.count as usize % MAX_TIMES] = elapsed;
        } else {
            self.recent.push(elapsed);
        }
        self.all.add(elapsed);
    }

    fn p95(&mut self) -> Option<f64> {
        let index = (self.recent.len() * 95).div_ceil(100).checked_sub(1)?;
        Some(self.recent.select_nth_unstable(index).1.as_secs_f64() * 1000.)
    }
}

pub(super) struct Window {
    start: Instant,
    pub totals: PlaybackStats,
    arrival: Latency,
    capture: Latency,
    queue: Latency,
    decode: Mean,
    present: Mean,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            totals: Default::default(),
            arrival: Default::default(),
            capture: Default::default(),
            queue: Default::default(),
            decode: Default::default(),
            present: Default::default(),
        }
    }
}

impl Window {
    pub fn restart(&mut self) -> (Self, Instant) {
        let old = std::mem::take(self);
        (old, self.start)
    }

    pub fn decode(&mut self, arrived: Instant, start: Instant, end: Instant) {
        if let Some(wait) = start.checked_duration_since(arrived) {
            self.queue.add(wait);
        }
        self.decode.add(end.duration_since(start));
    }

    #[cfg(any(windows, target_os = "macos", test))]
    fn present(&mut self, time: &Timing, start: Instant, end: Instant) {
        self.totals.presented += 1;
        self.present.add(end.duration_since(start));
        if let Some(elapsed) = end.checked_duration_since(time.arrived) {
            self.arrival.add(elapsed);
            // Don't convert a missing/implausible clock mapping to a local
            // arrival timestamp, or report a capture after packet arrival.
            if let Some(capture) = time.captured.filter(|&t| t <= time.arrived) {
                self.capture.add(end.duration_since(capture));
            }
        }
    }

    pub fn finish(mut self, now: Instant) -> PlaybackStats {
        let seconds = now.duration_since(self.start).as_secs_f64();
        let s = &mut self.totals;
        if seconds > 0. {
            s.fps = s.presented as f64 / seconds;
        }
        s.arrival_mean_ms = self.arrival.all.mean();
        s.arrival_p95_ms = self.arrival.p95();
        s.capture_mean_ms = self.capture.all.mean();
        s.capture_p95_ms = self.capture.p95();
        s.queue_ms = self.queue.all.mean();
        s.queue_p95_ms = self.queue.p95();
        s.decode_ms = self.decode.mean();
        s.present_ms = self.present.mean();
        self.totals
    }
}

#[derive(Clone, Copy)]
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(super) struct Timing {
    pub header: VideoHeader,
    pub arrived: Instant,
    pub captured: Option<Instant>,
    pub decoding: Instant,
    pub decoded: Instant,
}

/// Moves with the actual output, including through a latest-only mailbox.
/// Discarding a ticket without an explicit outcome counts exactly one drop.
pub(super) struct Ticket {
    inbox: Option<Arc<Inbox>>,
    #[cfg(any(windows, target_os = "macos"))]
    time: Timing,
}

impl Ticket {
    pub fn new(inbox: &Arc<Inbox>, _time: Timing) -> Self {
        Self {
            inbox: Some(inbox.clone()),
            #[cfg(any(windows, target_os = "macos"))]
            time: _time,
        }
    }

    pub fn active(&self) -> bool {
        !self.inbox.as_ref().unwrap().queue.lock().unwrap().closed
    }

    #[cfg(any(target_os = "macos", target_os = "linux", test))]
    pub fn source(&self) -> std::sync::Weak<Inbox> {
        Arc::downgrade(self.inbox.as_ref().unwrap())
    }

    pub fn fallback(mut self) {
        let inbox = self.inbox.take().unwrap();
        inbox.queue.lock().unwrap().stats.totals.fallback += 1;
    }

    #[cfg(target_os = "linux")]
    pub fn queued(mut self) {
        // A successful push to a leaky GStreamer appsrc is not proof of
        // display. Don't invent a Present time, or mark it as a known drop.
        let inbox = self.inbox.take().unwrap();
        inbox.queue.lock().unwrap().stats.totals.queued += 1;
    }

    pub fn failed(mut self) {
        self.inbox.take().unwrap().presentation_failed(true);
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub fn presented(mut self, start: Instant, submitted: Instant, end: Instant, gpu: bool) {
        let inbox = self.inbox.take().unwrap();
        let mut q = inbox.queue.lock().unwrap();
        if q.closed {
            return;
        }
        q.stats.present(&self.time, start, end);
        drop(q);
        trace(&self.time, start, submitted, end, gpu);
    }
}

impl Inbox {
    pub(super) fn presentation_failed(&self, dropped: bool) {
        let mut q = self.queue.lock().unwrap();
        if q.closed {
            return;
        }
        // Redrawing an already-presented static picture consumes no new ticket.
        q.stats.totals.dropped += u64::from(dropped);
        q.stats.totals.errors += 1;
        // A static desktop may never send another picture. Ask for a refresh
        // once the sink is closed so that it reaches the software path.
        q.force_readback = true;
        if q.packets.front().is_none_or(|p| !p.header.key) {
            q.reset();
            q.retry = true;
        }
        drop(q);
        self.wake.notify_one();
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if let Some(inbox) = &self.inbox {
            inbox.queue.lock().unwrap().stats.totals.dropped += 1;
        }
    }
}

#[cfg(windows)]
fn monotonic_us() -> Option<u64> {
    use std::sync::OnceLock;
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

    static FREQUENCY: OnceLock<Option<i64>> = OnceLock::new();
    let freq = (*FREQUENCY.get_or_init(|| {
        let mut freq = 0;
        unsafe { QueryPerformanceFrequency(&mut freq) }.ok()?;
        (freq > 0).then_some(freq)
    }))?;
    let mut ticks = 0;
    unsafe { QueryPerformanceCounter(&mut ticks) }.ok()?;
    (i128::from(ticks) * 1_000_000 / i128::from(freq))
        .try_into()
        .ok()
}

#[cfg(target_os = "macos")]
fn monotonic_us() -> Option<u64> {
    unsafe extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    // Darwin CLOCK_UPTIME_RAW, same monotonic time base as Instant.
    Some(unsafe { clock_gettime_nsec_np(8) } / 1000)
}

#[cfg(any(windows, target_os = "macos"))]
fn trace(time: &Timing, start: Instant, submitted: Instant, end: Instant, gpu: bool) {
    static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("AIRHAND_FRAME_TRACE").as_deref() == Some("1".as_ref())
    });
    if !*ENABLED {
        return;
    }
    // Map both Instants against one local uptime reading. Trace only numeric
    // frame metadata; capture_us is the sender's original clock, not ours.
    let Some(now_us) = monotonic_us() else { return };
    let now = Instant::now();
    let uptime =
        |at| now_us.checked_sub(u64::try_from(now.checked_duration_since(at)?.as_micros()).ok()?);
    let (Some(arrival_us), Some(presented_us)) = (uptime(time.arrived), uptime(end)) else {
        return;
    };
    let VideoHeader {
        stream,
        seq,
        capture_us,
        ..
    } = time.header;
    tracing::info!(
        target: "airhand_frames", stream, seq, capture_us, arrival_us, presented_us, gpu,
        queue_us = time.decoding.duration_since(time.arrived).as_micros() as u64,
        decode_us = time.decoded.duration_since(time.decoding).as_micros() as u64,
        render_queue_us = start.duration_since(time.decoded).as_micros() as u64,
        prepare_us = submitted.duration_since(start).as_micros() as u64,
        swap_us = end.duration_since(submitted).as_micros() as u64,
        present_us = end.duration_since(start).as_micros() as u64,
        "present"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_means_nearest_rank_and_missing_remote_clock() {
        let mut window = Window::default();
        let ms = Duration::from_millis;
        let base = window.start;
        for delay in (1..=20).rev() {
            let time = Timing {
                header: VideoHeader::default(),
                arrived: base + ms(100),
                captured: match delay {
                    1..=10 => Some(base + ms(95)),
                    11 => Some(base + ms(101)), // clock estimate after arrival
                    _ => None,
                },
                decoding: base + ms(101),
                decoded: base + ms(104),
            };
            window.decode(time.arrived, time.decoding, time.decoded);
            let render = time.decoded + ms(delay);
            window.present(&time, render, render + ms(1));
        }
        let s = window.finish(base + ms(2000));
        assert_eq!(s.presented, 20);
        assert_eq!(s.fps, 10.);
        assert_eq!(s.arrival_mean_ms, Some(15.5));
        assert_eq!(s.arrival_p95_ms, Some(24.));
        assert_eq!(s.capture_mean_ms, Some(15.5));
        assert_eq!(s.capture_p95_ms, Some(20.));
        assert_eq!(s.queue_p95_ms, Some(1.));
        assert_eq!(
            (s.queue_ms, s.decode_ms, s.present_ms),
            (Some(1.), Some(3.), Some(1.))
        );

        let mut local = Window::default();
        let time = Timing {
            header: VideoHeader::default(),
            arrived: base,
            captured: None,
            decoding: base,
            decoded: base,
        };
        local.present(&time, base, base + ms(1));
        let local = local.finish(base + ms(2000));
        assert_eq!(local.arrival_mean_ms, Some(1.));
        assert_eq!((local.capture_mean_ms, local.capture_p95_ms), (None, None));
    }

    #[test]
    fn forgotten_windows_stay_bounded_but_keep_the_total_mean() {
        let mut latency = Latency::default();
        for millis in [100, 1] {
            for _ in 0..MAX_TIMES {
                latency.add(Duration::from_millis(millis));
            }
        }
        assert_eq!(latency.recent.len(), MAX_TIMES);
        assert_eq!(latency.all.mean(), Some(50.5));
        assert_eq!(latency.p95(), Some(1.));
    }

    #[cfg(windows)]
    #[test]
    fn trace_clock_is_monotonic_uptime_in_microseconds() {
        let first = monotonic_us().unwrap();
        let at = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        let delta = monotonic_us().unwrap() - first;
        assert!(first > 0 && delta > 0);
        assert!(delta.abs_diff(at.elapsed().as_micros() as u64) < 20_000);
    }
}
