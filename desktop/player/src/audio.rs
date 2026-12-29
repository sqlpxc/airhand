//! Native audio playback. The session never waits on the decoder, and the
//! device callback only consumes already-decoded, bounded PCM.

mod adaptive;
mod recovery;

use recovery::Health;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use airhand_proto::media::{self, AUDIO_CHANNELS, AUDIO_FRAME_MS, AUDIO_SAMPLE_RATE, AudioHeader};
use anyhow::{Context, Result, bail, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};

const FRAMES: usize = (AUDIO_SAMPLE_RATE * AUDIO_FRAME_MS / 1000) as usize;
type Stereo = [f32; AUDIO_CHANNELS as usize];
type Block = [Stereo; FRAMES];
const TARGET: usize = 3; // 60 ms covers the two redundant packets in a datagram.
const LIMIT: usize = 6;
const MAX_AGE: Duration = Duration::from_millis(LIMIT as u64 * AUDIO_FRAME_MS as u64);

struct Packet {
    at: Instant,
    data: Vec<u8>,
}

impl Packet {
    fn current(&self, opened: Instant, now: Instant) -> bool {
        // Never replay packets queued before an output device was reopened.
        self.at >= opened && now.duration_since(self.at) <= MAX_AGE
    }
}

/// One audio stream per session. All device resources stay on the audio thread.
pub struct Audio {
    packets: mpsc::SyncSender<Packet>,
    stopped: Arc<AtomicBool>,
}

impl Audio {
    /// Call off the UI thread: initial device errors are returned
    /// to the caller. Only unrecoverable *runtime* loss calls `failed`, once on
    /// the audio thread. Keep that callback short.
    pub fn new(failed: impl Fn() + Send + 'static) -> Result<Self> {
        let (packets, rx) = mpsc::sync_channel(LIMIT);
        let (ready, init) = mpsc::sync_channel(1);
        let audio = Self {
            packets,
            stopped: Arc::new(AtomicBool::new(false)),
        };
        let stop = audio.stopped.clone();
        thread::Builder::new()
            .name("airhand-audio".into())
            .spawn(move || {
                recovery::run(
                    &stop,
                    ready,
                    failed,
                    || open(stop.clone()),
                    |output| output.play(&rx),
                    |delay| {
                        // Drain rather than accumulating audio during backoff.
                        // Closing the sender interrupts even the longest wait.
                        let until = Instant::now() + delay;
                        while let Some(left) = until.checked_duration_since(Instant::now()) {
                            if rx.recv_timeout(left).is_err() {
                                break;
                            }
                        }
                    },
                );
            })
            .context("starting audio thread")?;
        init.recv_timeout(Duration::from_secs(5))
            .context("audio thread did not start")??;
        Ok(audio)
    }

    /// A complete, ordered Airhand media packet (header + Opus).
    pub fn submit(&self, packet: Vec<u8>) {
        if packet.len() <= media::MAX_AUDIO_PACKET && !self.stopped.load(Ordering::Acquire) {
            let _ = self.packets.try_send(Packet {
                at: Instant::now(),
                data: packet,
            });
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        // Silence the callback and abandon queued packets. Closing the sole sender
        // then wakes the owner to drop CPAL off the UI thread.
        self.stopped.store(true, Ordering::Release);
    }
}

struct Decoded {
    at: Instant,
    samples: Block,
    start: bool,
}

struct Decoder {
    opus: opus::Decoder,
    last: Option<u32>,
    pcm: mpsc::SyncSender<Decoded>,
}

impl Decoder {
    fn new(pcm: mpsc::SyncSender<Decoded>) -> Result<Self> {
        Ok(Self {
            opus: opus::Decoder::new(AUDIO_SAMPLE_RATE, opus::Channels::Stereo)?,
            last: None,
            pcm,
        })
    }

    fn push(&mut self, packet: &[u8], at: Instant) {
        let (Some(h), Some(data)) = (AudioHeader::decode(packet), media::payload(packet)) else {
            return;
        };
        // Empty input means packet-loss concealment to libopus, not a valid packet.
        if data.is_empty() || self.opus.get_nb_samples(data).ok() != Some(FRAMES) {
            return;
        }
        // The link already removes duplicates and orders packets. Conceal only
        // short gaps; never manufacture a backlog after a long interruption.
        let lost = self
            .last
            .map_or(0, |n| h.seq.wrapping_sub(n.wrapping_add(1)));
        let start = h.start || lost > 2;
        if start {
            let _ = self.opus.reset_state();
        } else {
            for _ in 0..lost {
                self.decode(&[], false, at);
            }
        }
        self.decode(data, start, at);
        self.last = Some(h.seq);
    }

    fn decode(&mut self, data: &[u8], start: bool, at: Instant) {
        let mut samples = [[0.0; 2]; FRAMES];
        let decoded = self
            .opus
            .decode_float(data, samples.as_flattened_mut(), false);
        if matches!(decoded, Ok(FRAMES)) {
            let _ = self.pcm.try_send(Decoded { at, samples, start });
        }
    }
}

struct Output {
    decoder: Decoder,
    _stream: cpal::Stream,
    health: Arc<Health>,
    opened: Instant,
}

impl Output {
    /// Consume the device so CPAL and both PCM buffers are gone before retry.
    fn play(mut self, rx: &mpsc::Receiver<Packet>) -> Option<Duration> {
        let mut last_callback = self.opened;
        while !self.health.stopped() {
            if let Some(error) = self.health.check(&mut last_callback, Instant::now()) {
                tracing::warn!(%error, "audio output lost");
                return Some(last_callback.duration_since(self.opened));
            }
            // Poll device health even when the host isn't sending audio.
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(packet) => {
                    if packet.current(self.opened, Instant::now()) {
                        self.decoder.push(&packet.data, packet.at);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        None
    }
}

fn open(stopped: Arc<AtomicBool>) -> Result<Output> {
    let (pcm, rx) = mpsc::sync_channel(LIMIT);
    let decoder = Decoder::new(pcm)?;
    let device = cpal::default_host()
        .default_output_device()
        .context("no default audio output device")?;
    let supported = device
        .default_output_config()
        .context("audio output format")?;
    let config = supported.config();
    ensure!(
        config.channels > 0 && config.sample_rate.0 > 0,
        "invalid audio output format"
    );
    let build = match supported.sample_format() {
        SampleFormat::F32 => stream::<f32>,
        SampleFormat::F64 => stream::<f64>,
        SampleFormat::I8 => stream::<i8>,
        SampleFormat::I16 => stream::<i16>,
        SampleFormat::I24 => stream::<cpal::I24>,
        SampleFormat::I32 => stream::<i32>,
        SampleFormat::I64 => stream::<i64>,
        SampleFormat::U8 => stream::<u8>,
        SampleFormat::U16 => stream::<u16>,
        SampleFormat::U32 => stream::<u32>,
        SampleFormat::U64 => stream::<u64>,
        other => bail!("unsupported audio output format: {other}"),
    };
    let health = Arc::new(Health::new(stopped));
    let stream = build(&device, &config, rx, health.clone()).context("opening audio output")?;
    stream.play().context("starting audio output")?;
    ensure!(health.active(), "audio device lost during startup");
    Ok(Output {
        decoder,
        _stream: stream,
        health,
        opened: Instant::now(),
    })
}

fn stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    rx: mpsc::Receiver<Decoded>,
    health: Arc<Health>,
) -> Result<cpal::Stream, cpal::BuildStreamError> {
    let channels = config.channels as usize;
    let mut jitter = Jitter::new(config.sample_rate.0);
    let status = health.clone();
    device.build_output_stream(
        config,
        move |out: &mut [T], _| {
            out.fill(T::EQUILIBRIUM);
            if !status.active() {
                return;
            }
            status.pulse();
            jitter.receive(&rx, Instant::now());
            jitter.write(out, channels);
            if !status.active() {
                out.fill(T::EQUILIBRIUM);
            }
        },
        move |error| health.fail(error),
        None,
    )
}

/// Callback-owned, preallocated ring. Positions are in 48 kHz stereo frames.
struct Jitter {
    frames: VecDeque<Stereo>,
    latest: Instant,
    rate: u64,
    phase: u64,
    playing: bool,
    waited: u64,
    timing: adaptive::Timing,
}

impl Jitter {
    fn new(rate: u32) -> Self {
        Self {
            frames: VecDeque::with_capacity(LIMIT * FRAMES),
            latest: Instant::now(),
            rate: rate.into(),
            phase: 0,
            playing: false,
            waited: 0,
            timing: adaptive::Timing::default(),
        }
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.playing = false;
        self.waited = 0;
        self.phase = 0;
        self.timing.reset();
    }

    // A suspended device can leave even a bounded queue full of stale audio.
    fn receive(&mut self, rx: &mpsc::Receiver<Decoded>, now: Instant) {
        if !self.frames.is_empty() && now.duration_since(self.latest) > MAX_AGE {
            self.clear();
        }
        for block in rx.try_iter().take(LIMIT) {
            if now.duration_since(block.at) <= MAX_AGE {
                self.push(block);
            }
        }
    }

    fn push(&mut self, block: Decoded) {
        if block.start {
            self.clear();
        }
        if self.frames.len() + FRAMES > LIMIT * FRAMES {
            let skip = self.frames.len() - (TARGET - 1) * FRAMES;
            self.frames.drain(..skip);
            self.phase = 0;
            self.timing.reset();
        } else if self.playing {
            self.timing.observe(
                block.at.saturating_duration_since(self.latest),
                self.frames.len() + FRAMES,
            );
        }
        self.latest = block.at;
        self.frames.extend(&block.samples);
    }

    /// Output is prefilled with silence, including unused surround channels.
    fn write<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T], channels: usize) {
        self.timing.callback(out.len() / channels, self.rate);
        if self.frames.is_empty() {
            return;
        }
        // Short sounds may never reach the target. Start as soon as the
        // prebuffer timeout expires, even partway through a callback.
        let frames = out.chunks_exact_mut(channels);
        let mut silence = 0;
        if !self.playing && self.frames.len() < TARGET * FRAMES {
            let max_wait = self.rate * (TARGET - 1) as u64 * AUDIO_FRAME_MS as u64 / 1000;
            silence = (max_wait - self.waited).min(frames.len() as u64);
            self.waited += silence;
        }
        if silence == frames.len() as u64 {
            return;
        }
        self.playing = true;
        self.waited = 0;
        let step = self.timing.step();
        for frame in frames.skip(silence as usize) {
            let Some(&[mut l, mut r]) = self.frames.front() else {
                break;
            };
            // An integer phase keeps 48 kHz -> 44.1 kHz exact across callbacks.
            if self.phase != 0
                && let Some(&[nl, nr]) = self.frames.get(1)
            {
                let t = self.phase as f32 / self.rate as f32;
                l += (nl - l) * t;
                r += (nr - r) * t;
            }
            // dasp's integer conversions (notably I24) require [-1, 1).
            let sample = |v: f32| T::from_sample(v.clamp(-1.0, 1.0 - f32::EPSILON));
            if channels == 1 {
                frame[0] = sample((l + r) * 0.5);
            } else {
                frame[0] = sample(l);
                frame[1] = sample(r);
            }
            self.phase += step;
            while self.phase >= self.rate {
                self.phase -= self.rate;
                self.frames.pop_front();
                if self.frames.is_empty() {
                    self.clear();
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(seq: u32, start: bool, opus: &[u8]) -> Vec<u8> {
        let mut bytes = AudioHeader {
            seq,
            start,
            capture_us: 100_000,
        }
        .encode()
        .to_vec();
        bytes[3] += 2;
        bytes.extend_from_slice(&[0xff, 0]); // unknown header extension
        bytes.extend_from_slice(opus);
        bytes
    }

    #[test]
    fn submission_is_bounded_and_stops_on_drop() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Audio>();
        let (packets, rx) = mpsc::sync_channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let audio = Audio {
            packets,
            stopped: stopped.clone(),
        };
        audio.submit(vec![0; media::MAX_AUDIO_PACKET + 1]);
        audio.submit(vec![1]);
        audio.submit(vec![2]);
        let queued = rx.try_recv().unwrap();
        assert_eq!(queued.data, [1]);
        assert!(rx.try_recv().is_err());
        let reopened = queued.at + Duration::from_millis(1);
        assert!(queued.current(queued.at, reopened));
        assert!(!queued.current(reopened, reopened));
        assert!(!queued.current(queued.at, reopened + MAX_AGE));
        drop(audio);
        assert!(stopped.load(Ordering::Relaxed));
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn decodes_extended_headers_and_conceals_only_short_gaps() {
        let mut encoder = opus::Encoder::new(
            AUDIO_SAMPLE_RATE,
            opus::Channels::Stereo,
            opus::Application::Audio,
        )
        .unwrap();
        let data = encoder
            .encode_vec_float(&[0.25; FRAMES * 2], media::MAX_OPUS_PACKET)
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(LIMIT);
        let mut decoder = Decoder::new(tx).unwrap();
        let at = Instant::now();
        decoder.push(&[], at);
        decoder.push(&packet(0, false, &[]), at);
        decoder.push(&packet(0, false, &[0xff]), at);
        let mut wrong_kind = packet(0, false, &data);
        wrong_kind[0] = 0;
        decoder.push(&wrong_kind, at);
        assert!(rx.try_recv().is_err());

        decoder.push(&packet(u32::MAX, true, &data), at);
        let first = rx.try_recv().unwrap();
        assert!(first.start);
        assert!(first.samples.iter().any(|[l, _]| l.abs() > 0.01));
        decoder.push(&packet(2, false, &data), at); // missing packets 0 and 1
        assert_eq!(
            rx.try_iter().map(|b| b.start).collect::<Vec<_>>(),
            [false, false, false]
        );
        decoder.push(&packet(100, false, &data), at);
        decoder.push(&packet(102, true, &data), at);
        assert_eq!(
            rx.try_iter().map(|b| b.start).collect::<Vec<_>>(),
            [true, true]
        );
    }

    fn block(sample: Stereo) -> Decoded {
        Decoded {
            at: Instant::now(),
            samples: [sample; FRAMES],
            start: false,
        }
    }

    #[test]
    fn resume_drops_stale_audio_from_both_buffers() {
        let (tx, rx) = mpsc::sync_channel(LIMIT);
        let mut jitter = Jitter::new(AUDIO_SAMPLE_RATE);
        jitter.push(block([0.25; 2]));
        tx.try_send(block([0.5; 2])).unwrap();
        let now = Instant::now() + MAX_AGE + Duration::from_millis(1);
        tx.try_send(Decoded {
            at: now,
            ..block([0.75; 2])
        })
        .unwrap();
        jitter.receive(&rx, now);
        assert_eq!(jitter.frames.len(), FRAMES);
        assert_eq!(jitter.frames[0], [0.75; 2]);
    }

    #[test]
    fn start_packet_flushes_prebuffer_and_queued_pcm() {
        let (tx, rx) = mpsc::sync_channel(LIMIT);
        let mut jitter = Jitter::new(AUDIO_SAMPLE_RATE);
        jitter.push(block([0.25; 2]));
        jitter.write(&mut [0.0f32; FRAMES], 1);
        assert_eq!(jitter.waited, FRAMES as u64);
        tx.try_send(block([0.5; 2])).unwrap();
        tx.try_send(Decoded {
            start: true,
            ..block([0.75; 2])
        })
        .unwrap();
        jitter.receive(&rx, Instant::now());
        assert_eq!(jitter.waited, 0);
        assert_eq!(jitter.frames.len(), FRAMES);
        assert_eq!(jitter.frames[0], [0.75; 2]);
    }

    #[test]
    fn exact_rate_and_channel_order_across_uneven_callbacks() {
        for rate in [48_000, 44_100] {
            let mut jitter = Jitter::new(rate);
            for _ in 0..TARGET {
                jitter.push(block([0.25, -0.5]));
            }
            let frames = rate as usize * TARGET * AUDIO_FRAME_MS as usize / 1000;
            let mut out = vec![[0.0f32; 2]; frames + 1];
            for chunk in out.chunks_mut(127) {
                jitter.write(chunk.as_flattened_mut(), 2);
            }
            assert!(out[..frames].iter().all(|&s| s == [0.25, -0.5]));
            assert_eq!(out[frames], [0.0; 2]);
            assert!(jitter.frames.is_empty() && !jitter.playing);
        }
    }

    #[test]
    fn fractional_position_interpolates_both_channels_and_leaves_surround_silent() {
        let mut jitter = Jitter::new(44_100);
        let mut first = block([0.0; 2]);
        first.samples[2] = [0.5, -0.5];
        jitter.push(first);
        for _ in 1..TARGET {
            jitter.push(block([0.0; 2]));
        }
        let mut out = [0.0f32; 8];
        jitter.write(&mut out, 4);
        let expected = 0.5 * (48_000.0f32 / 44_100.0 - 1.0);
        assert!((out[4] - expected).abs() < 1e-6);
        assert!((out[5] + expected).abs() < 1e-6);
        assert_eq!(out[6..], [0.0; 2]);
    }

    #[test]
    fn underrun_rebuffers_but_short_sounds_still_play() {
        let mut jitter = Jitter::new(AUDIO_SAMPLE_RATE);
        for _ in 0..2 {
            jitter.push(block([0.25, 0.75]));
            let mut silence = vec![0i16; FRAMES];
            jitter.write(&mut silence, 1);
            assert!(silence.iter().all(|&v| v == 0));
            let mut mono = vec![0i16; 2 * FRAMES];
            jitter.write(&mut mono, 1);
            assert!(mono[..FRAMES].iter().all(|&v| v == 0));
            assert!(mono[FRAMES..].iter().all(|&v| v == 16384));
            assert!(jitter.frames.is_empty() && !jitter.playing);
        }
    }

    #[test]
    fn excess_latency_skips_to_target() {
        let mut jitter = Jitter::new(44_100);
        for n in 0..=LIMIT {
            jitter.push(block([n as f32; 2]));
        }
        assert_eq!(jitter.frames.len(), TARGET * FRAMES);
        assert_eq!(jitter.frames[0], [(LIMIT + 1 - TARGET) as f32; 2]);
    }
}
