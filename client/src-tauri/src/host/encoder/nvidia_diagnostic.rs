//! Local encoding checks. No relay connection, input injection, or saved screen images.
use super::{Encoder, VideoEncoder, mf::MfEncoder};
use crate::host::capture;
use airhand_proto::session::{Codec, QualitySettings};
use anyhow::{Result, bail, ensure};
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub fn nvidia_self_test(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let result = run(dir);
    if let Err(e) = &result {
        std::fs::write(dir.join("result.txt"), format!("FAIL\r\n{e:#}\r\n"))?;
    }
    result
}

fn run(dir: &Path) -> Result<()> {
    // Match normal host startup: apply the capture workaround BEFORE any DXGI/MFT use.
    capture::ignore_gpu_preference();
    let mut reports = Vec::new();
    // Synthetic moving colors only: these files never contain the user's screen.
    let (w, h) = (1920, 1080);
    for (codec, label, extension) in [(Codec::H264, "H264", "h264"), (Codec::H265, "HEVC", "hevc")]
    {
        let mut encoder = MfEncoder::new(codec, w, h, 60, 12000, None)?;
        ensure!(
            encoder.info().name.to_ascii_lowercase().contains("nvidia"),
            "{label}: selected {} instead of NVIDIA",
            encoder.info().name
        );
        let mut pixels = vec![255u8; (w * h * 4) as usize];
        let mut stream = Vec::new();
        let mut count = 0;
        let started = Instant::now();
        for i in 0..60 {
            for row in pixels.chunks_exact_mut((w * 4) as usize) {
                row[..256].fill((i * 4) as u8);
            }
            if let Some(frame) = encoder.encode(&pixels, i == 0)? {
                ensure!(!frame.data.is_empty(), "empty encoded frame");
                if i == 0 {
                    ensure!(frame.key, "first frame is not a keyframe");
                }
                stream.extend_from_slice(&frame.data);
                count += 1;
            }
        }
        ensure!(count == 60, "{label}: only {count}/60 output frames");
        std::fs::write(dir.join(format!("synthetic.{extension}")), &stream)?;
        reports.push(
            serde_json::json!({"test":"synthetic-memory-input", "codec":label,
            "encoder":encoder.info().name,"width":w,"height":h,"requested_fps":60,
            "frames":count,"total_ms":started.elapsed().as_millis(),"bytes":stream.len()}),
        );
    }
    // Exercise the actual desktop capture -> scaler -> encoder used by remote sessions.
    // Encoded desktop bytes are discarded; only encoder names and dimensions are reported.
    let displays = capture::displays();
    let display = displays
        .iter()
        .find(|d| d.primary)
        .or(displays.first())
        .ok_or_else(|| anyhow::anyhow!("no desktop display available"))?;
    let subscription = capture::subscribe(display.index, 60, 1080, false);
    let deadline = Instant::now() + Duration::from_secs(12);
    let frame = loop {
        if let Some((_, frame)) = subscription.slot().try_newer(0, false) {
            break frame;
        }
        if Instant::now() >= deadline {
            bail!(
                "screen capture timed out: {:?}",
                subscription.slot().error()
            );
        }
        subscription
            .slot()
            .wait_change(0, 0, Duration::from_millis(100), false);
    };
    for (codec, label) in [(Codec::H264, "H264"), (Codec::H265, "HEVC")] {
        let settings = QualitySettings {
            codec,
            fps: 60,
            max_short: 1080,
            ..Default::default()
        };
        let mut encoder = Encoder::new(&frame, &settings, 12000, true, true)?;
        ensure!(
            encoder.info().name.to_ascii_lowercase().contains("nvidia"),
            "desktop {label}: selected {} instead of NVIDIA",
            encoder.info().name
        );
        let output = encoder
            .encode(&frame, true)?
            .ok_or_else(|| anyhow::anyhow!("no desktop output"))?;
        ensure!(
            output.key && !output.data.is_empty(),
            "invalid desktop keyframe"
        );
        reports.push(serde_json::json!({"test":"actual-desktop-capture", "codec":label,
            "encoder":encoder.info().name,"width":encoder.info().width,"height":encoder.info().height,
            "gpu_zero_copy":encoder.uses_gpu(),"frames":1,"keyframe_bytes":output.data.len()}));
    }
    // This is an encoding smoke test, not an end-to-end network/tablet benchmark.
    std::fs::write(
        dir.join("report.json"),
        serde_json::to_vec_pretty(&reports)?,
    )?;
    std::fs::write(
        dir.join("result.txt"),
        "PASS\r\nNVIDIA H264 + HEVC: 60 synthetic frames each; real desktop capture and keyframe encoding passed.\r\nSee report.json. Network and tablet playback are not measured.\r\n",
    )?;
    Ok(())
}

/// Unpaced host throughput, not a promise of end-to-end fps. No screen content is saved.
pub fn nvidia_performance_test(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    capture::ignore_gpu_preference();
    let mut reports = Vec::new();
    for (w, h, kbps) in [
        (1920, 1080, 28000),
        (2560, 1440, 48000),
        (2880, 1920, 80000),
        (3840, 2160, 80000),
    ] {
        for (codec, label, ext) in [(Codec::H264, "H264", "h264"), (Codec::H265, "HEVC", "hevc")] {
            let case = (|| -> Result<serde_json::Value> {
                let settings = QualitySettings {
                    codec,
                    fps: 120,
                    max_short: 0,
                    ..Default::default()
                };
                let initial = capture::Frame::from_pixels(
                    w,
                    h,
                    vec![0; (w * h * 4) as usize],
                    Instant::now(),
                );
                let mut encoder = Encoder::new(&initial, &settings, kbps, true, true)?;
                ensure!(
                    encoder.info().name.to_ascii_lowercase().contains("nvidia"),
                    "not NVIDIA"
                );
                // A patterned background and moving bars. Generation is excluded from encode timing.
                let mut pixels = vec![255u8; (w * h * 4) as usize];
                for y in 0..h {
                    for x in 0..w {
                        let i = ((y * w + x) * 4) as usize;
                        pixels[i] = (x % 256) as u8;
                        pixels[i + 1] = (y % 256) as u8;
                        pixels[i + 2] = ((x / 16 + y / 16) % 2 * 180) as u8;
                    }
                }
                let mut times = Vec::new();
                let mut stream = Vec::new();
                let mut outputs = 0;
                for i in 0..132u32 {
                    let x = (i * 13) % (w - 64);
                    for row in pixels.chunks_exact_mut(w as usize * 4) {
                        row[x as usize * 4..(x as usize + 64) * 4].fill((i * 7) as u8);
                    }
                    let frame = capture::Frame::from_pixels(w, h, pixels.clone(), Instant::now());
                    let start = Instant::now();
                    let output = encoder.encode(&frame, i == 0)?;
                    let ms = start.elapsed().as_secs_f64() * 1000.;
                    if i >= 12 {
                        times.push(ms);
                    }
                    if let Some(frame) = output {
                        stream.extend_from_slice(&frame.data);
                        outputs += 1;
                    }
                }
                ensure!(outputs == 132, "only {outputs}/132 frames");
                std::fs::write(dir.join(format!("synthetic-{w}x{h}-120.{ext}")), &stream)?;
                let average = times.iter().sum::<f64>() / times.len() as f64;
                times.sort_by(f64::total_cmp);
                Ok(
                    serde_json::json!({"test":"synthetic-memory-input-120", "codec":label,
                    "gpu_upload":encoder.uses_gpu_upload(), "gpu_zero_copy":encoder.uses_gpu(),
                    "encoder":encoder.info().name,"width":w,"height":h,"requested_fps":120,
                    "bitrate_kbps":kbps,"outputs":outputs,"timed_frames":times.len(),
                    "mean_encode_ms":average,"p95_encode_ms":times[times.len()*95/100],
                    "encode_only_fps":1000./average,"bytes":stream.len(),"status":"PASS"}),
                )
            })();
            match case {
                Ok(report) => reports.push(report),
                Err(e) => reports.push(serde_json::json!({"test":"synthetic-memory-input-120",
                    "codec":label,"width":w,"height":h,"status":"FAIL","error":format!("{e:#}")})),
            }
            std::fs::write(
                dir.join("performance.json"),
                serde_json::to_vec_pretty(&reports)?,
            )?;
        }
    }
    // Actual capture readback + resize + encoder cost, repeatedly on the same desktop snapshot.
    // Excludes acquisition cadence and network; uncached() includes GPU readback on every iteration.
    let displays = capture::displays();
    let d = displays
        .iter()
        .find(|d| d.primary)
        .or(displays.first())
        .ok_or_else(|| anyhow::anyhow!("no display"))?;
    let subscription = capture::subscribe(d.index, 120, 0, false);
    let deadline = Instant::now() + Duration::from_secs(12);
    let frame = loop {
        if let Some((_, frame)) = subscription.slot().try_newer(0, false) {
            break frame;
        }
        ensure!(Instant::now() < deadline, "capture timed out");
        subscription
            .slot()
            .wait_change(0, 0, Duration::from_millis(100), false);
    };
    for reuse_buffers in [false, true] {
        for short in [1080, 1440, 0] {
            for (codec, label) in [(Codec::H264, "H264"), (Codec::H265, "HEVC")] {
                let q = QualitySettings {
                    fps: 120,
                    codec,
                    max_short: short,
                    ..Default::default()
                };
                let kbps = match short {
                    1080 => 28000,
                    1440 => 48000,
                    _ => 80000,
                };
                let case = (|| -> Result<serde_json::Value> {
                    let mut encoder = Encoder::new(&frame, &q, kbps, true, true)?;
                    ensure!(
                        encoder.info().name.to_ascii_lowercase().contains("nvidia"),
                        "not NVIDIA"
                    );
                    let mut times = Vec::new();
                    let mut readback_times = Vec::new();
                    let mut pool = capture::FramePool::default();
                    let mut outputs = 0;
                    for i in 0..66 {
                        let fresh = if reuse_buffers && frame.gpu.is_some() {
                            let mut f = pool.checkout_with(frame.width, frame.height, |_| true);
                            std::sync::Arc::get_mut(&mut f).unwrap().gpu = frame.gpu.clone();
                            f
                        } else {
                            std::sync::Arc::new(frame.uncached())
                        };
                        let start = Instant::now();
                        if encoder.uses_gpu_upload() {
                            fresh.pixels()?;
                        }
                        let readback = start.elapsed().as_secs_f64() * 1000.;
                        if encoder.encode(&fresh, i == 0)?.is_some() {
                            outputs += 1;
                        }
                        if i >= 6 {
                            times.push(start.elapsed().as_secs_f64() * 1000.);
                            readback_times.push(readback);
                        }
                        if reuse_buffers {
                            pool.keep(&fresh);
                        }
                    }
                    ensure!(outputs == 66, "only {outputs}/66 frames");
                    let average = times.iter().sum::<f64>() / times.len() as f64;
                    times.sort_by(f64::total_cmp);
                    Ok(
                        serde_json::json!({"test":"desktop-snapshot-readback-scale-encode-120", "codec":label,
                    "source_width":frame.width,"source_height":frame.height,
                    "reused_readback_buffer":reuse_buffers,
                    "mean_readback_ms":readback_times.iter().sum::<f64>()/readback_times.len() as f64,
                    "encoder":encoder.info().name,"width":encoder.info().width,"height":encoder.info().height,
                    "gpu_zero_copy":encoder.uses_gpu(),"gpu_upload":encoder.uses_gpu_upload(),"gpu_nv12_readback":encoder.uses_gpu_nv12_readback(),"gpu_shader_readback":encoder.uses_gpu_shader_readback(),"mean_processing_ms":average,
                    "p95_processing_ms":times[times.len()*95/100],"processing_only_fps":1000./average,
                    "requested_fps":120,"outputs":outputs,"status":"PASS"}),
                    )
                })();
                match case {
                Ok(report) => reports.push(report),
                Err(e) => reports.push(
                    serde_json::json!({"test":"desktop-snapshot-readback-scale-encode-120",
                    "codec":label,"max_short":short,"reused_readback_buffer":reuse_buffers,"status":"FAIL","error":format!("{e:#}")}),
                ),
            }
                std::fs::write(
                    dir.join("performance.json"),
                    serde_json::to_vec_pretty(&reports)?,
                )?;
            }
        }
    }
    std::fs::write(
        dir.join("performance-notes.txt"),
        "Unpaced host throughput only. Synthetic patterns and repeated desktop snapshot.\r\nNot an end-to-end benchmark; source refresh, real motion complexity, network, tablet decode and presentation also limit fps.\r\nNo desktop images or desktop video saved.\r\n",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires NVIDIA hardware; local diagnostic only"]
    fn nvidia_120_benchmark() {
        let directory = std::env::var_os("AIRHAND_BENCH_DIR").expect("set AIRHAND_BENCH_DIR");
        super::nvidia_performance_test(std::path::Path::new(&directory)).unwrap();
    }
}
