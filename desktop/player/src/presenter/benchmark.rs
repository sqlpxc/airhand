//! Hardware-only A/B. Encode once, then alternate the order of the same two
//! runs. Each timed sample includes GPU completion, not just command enqueue.
//! No network, window compositor, vsync, encoder or disk I/O in the timings.
use super::blit::Renderer;
use crate::windows::device;
use airhand_proto::media::VideoHeader;
use airhand_proto::session::Codec;
use anyhow::{Context, Result, ensure};
use std::process::Command;
use std::time::Instant;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetProcessTimes, WaitForSingleObject,
};
use windows::core::Interface;

const WARM: usize = 16;
const COUNT: usize = 120;

pub(super) fn stream(codec: Codec, w: u16, h: u16) -> Result<Vec<Vec<u8>>> {
    let (encoder, mux) = match codec {
        Codec::H264 => ("h264_nvenc", "h264"),
        Codec::H265 => ("hevc_nvenc", "hevc"),
        Codec::AV1 => ("av1_nvenc", "ivf"),
        _ => unreachable!(),
    };
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        &format!("testsrc2=size={w}x{h}:rate=60"),
        "-frames:v",
        &(COUNT + WARM).to_string(),
        "-c:v",
        encoder,
        "-preset",
        "p3",
        "-tune",
        "ull",
        "-zerolatency",
        "1",
        "-bf",
        "0",
        "-g",
        "300",
        "-colorspace",
        "bt709",
        "-b:v",
        if w > 1920 { "40M" } else { "16M" },
    ]);
    if codec != Codec::AV1 {
        cmd.args(["-aud", "1"]);
    }
    let output = cmd.args(["-f", mux, "pipe:1"]).output()?;
    ensure!(
        output.status.success(),
        "FFmpeg: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = output.stdout;
    let mut packets = Vec::new();
    if codec == Codec::AV1 {
        ensure!(bytes.starts_with(b"DKIF"), "invalid IVF");
        let mut rest = &bytes[32..];
        while !rest.is_empty() {
            let len = u32::from_le_bytes(rest[..4].try_into()?) as usize;
            packets.push(rest[12..12 + len].to_vec());
            rest = &rest[12 + len..];
        }
    } else {
        let mut start = 0;
        for (offset, nalu) in bytes.windows(4).enumerate() {
            if nalu[..3] != [0, 0, 1] {
                continue;
            }
            let delimiter = if codec == Codec::H264 {
                nalu[3] & 31 == 9
            } else {
                nalu[3] >> 1 & 63 == 35
            };
            if delimiter {
                let at = if offset > 0 && bytes[offset - 1] == 0 {
                    offset - 1
                } else {
                    offset
                };
                if at > start {
                    packets.push(bytes[start..at].to_vec());
                }
                start = at;
            }
        }
        packets.push(bytes[start..].to_vec());
    }
    ensure!(
        packets.len() == COUNT + WARM,
        "expected one AU per input, got {}",
        packets.len()
    );
    Ok(packets)
}

fn cpu_ms() -> Result<f64> {
    let mut times = [FILETIME::default(); 4];
    let [create, exit, kernel, user] = &mut times;
    unsafe { GetProcessTimes(GetCurrentProcess(), create, exit, kernel, user)? };
    let ticks = |t: &FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok((ticks(kernel) + ticks(user)) as f64 / 10_000.)
}

struct Target {
    context: ID3D11DeviceContext4,
    texture: ID3D11Texture2D,
    fence: ID3D11Fence,
    event: HANDLE,
    seq: u64,
}

impl Target {
    fn new(device: &ID3D11Device, w: u16, h: u16) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w.into(),
            Height: h.into(),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        unsafe {
            let mut texture = None;
            device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let mut fence = None;
            device
                .cast::<ID3D11Device5>()?
                .CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence)?;
            Ok(Self {
                context: device.GetImmediateContext()?.cast()?,
                texture: texture.unwrap(),
                fence: fence.unwrap(),
                event: CreateEventW(None, false, false, None)?,
                seq: 0,
            })
        }
    }

    fn wait(&mut self) -> Result<()> {
        self.seq += 1;
        unsafe {
            self.context.Signal(&self.fence, self.seq)?;
            self.fence.SetEventOnCompletion(self.seq, self.event)?;
            self.context.Flush();
            ensure!(
                WaitForSingleObject(self.event, 5000) == WAIT_OBJECT_0,
                "GPU timeout"
            );
        }
        Ok(())
    }

    // Read *only* the final result, outside the measured interval. Check both
    // color and spatial agreement (e.g. wrong DXVA array slice or aperture).
    fn pixels(&self) -> Result<Vec<u8>> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.texture.GetDesc(&mut desc);
            desc.BindFlags = 0;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            self.texture
                .GetDevice()?
                .CreateTexture2D(&desc, None, Some(&mut staging))?;
            let staging = staging.unwrap();
            self.context.CopyResource(&staging, &self.texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let mut bytes = Vec::with_capacity((desc.Width * desc.Height * 4) as usize);
            for y in 0..desc.Height {
                let ptr = map.pData.cast::<u8>().add((map.RowPitch * y) as usize);
                bytes.extend_from_slice(std::slice::from_raw_parts(ptr, desc.Width as usize * 4));
            }
            self.context.Unmap(&staging, 0);
            Ok(bytes)
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

#[derive(Default)]
struct Stats {
    times: Vec<f64>,
    cpu: f64,
}

impl Stats {
    fn report(&mut self, path: &str) -> f64 {
        self.times.sort_by(f64::total_cmp);
        let n = self.times.len();
        let avg = self.times.iter().sum::<f64>() / n as f64;
        println!(
            "{path:<10} n={n} mean={avg:.3} ms p50={:.3} ms p95={:.3} ms cpu={:.3} ms/frame serial={:.1} fps",
            self.times[n / 2],
            self.times[n * 95 / 100],
            self.cpu / n as f64,
            1000. / avg
        );
        avg
    }
}

#[test]
#[ignore = "requires D3D11.4 and FFmpeg NVENC"]
fn h264_gpu_vs_readback() -> Result<()> {
    measure_video(Codec::H264)
}

#[test]
#[ignore = "requires D3D11.4, MF HEVC and FFmpeg NVENC"]
fn hevc_gpu_vs_readback() -> Result<()> {
    measure_video(Codec::H265)
}

#[test]
#[ignore = "requires D3D11.4, MF AV1 and FFmpeg NVENC"]
fn av1_gpu_vs_readback() -> Result<()> {
    measure_video(Codec::AV1)
}

#[test]
#[ignore = "requires D3D11.4, MF AV1 and FFmpeg NVENC"]
fn av1_low_latency_preserves_every_timestamp() -> Result<()> {
    let device = device()?;
    let (w, h) = (1920, 1080);
    let packets = stream(Codec::AV1, w, h)?;
    let mut target = Target::new(&device, w, h)?;
    let mut delimiters = 0;
    for round in 0..36 {
        let mut renderer = Renderer::new(&device)?;
        let mut decoder = crate::windows::Decoder::new(Codec::AV1, w, h, true)?;
        for (i, data) in packets.iter().enumerate() {
            let frame = decoder
                .decode(data, i as u64 * 16_667)?
                .with_context(|| format!("missing AV1 frame {i}, round {round}"))?;
            assert_eq!(decoder.output_pts, Some(i as i64 * 166_670));
            ensure!(renderer.draw(frame, &target.texture)?);
            target.wait()?;
        }
        delimiters += decoder.delimiters;
    }
    println!(
        "{} AV1 frames, {delimiters} explicit temporal boundaries",
        36 * packets.len()
    );
    Ok(())
}

fn measure_video(codec: Codec) -> Result<()> {
    let device = device()?;
    let desc = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
    println!(
        "GPU: {}",
        String::from_utf16_lossy(&desc.Description).trim_end_matches('\0')
    );
    for (w, h) in [(1920, 1080), (3840, 2160)] {
        measure(&device, codec, w, h, &stream(codec, w, h)?)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires D3D11.4; 4K lossless scrolling, including GPU completion"]
fn riv_scroll_bench() -> Result<()> {
    use riv_hybrid::{Budget, NoVideo, Sender, Session, Size};
    let device = device()?;
    let (w, h) = (3840, 2160);
    let size = Size::new(w, h)?;
    let mut tx = Sender::new(Session::new(1, size, 60, None)?);
    let mut rgb = vec![0; size.bytes()];
    let document: Vec<u8> = (0..3 * w * (h + 256))
        .map(|i| (((i / 9 + 13 * (i / (w * 3))) ^ (i / 1531)) % 241) as u8)
        .collect();
    let room = Budget::from_link(20_000, 60, 200, 0);
    let mut packets = Vec::new();
    for i in 0..WARM + COUNT {
        let top = (32 - (i % 64).abs_diff(32)) * 8;
        for y in 48..h {
            let src = (y + top) * w * 3;
            let dst = y * w * 3;
            rgb[dst..dst + (w - 12) * 3].copy_from_slice(&document[src..src + (w - 12) * 3]);
        }
        // Not a pure translation. One unsampled pixel prevents reuse of
        // its row, and a fixed toolbar and scrollbar must survive reversals.
        rgb[(83 * w + 1831) * 3] ^= 1;
        packets.push(tx.submit_framed(&rgb, room, false, &mut NoVideo)?.unwrap());
    }
    let mut renderer = Renderer::new(&device)?;
    let mut target = Target::new(&device, w as u16, h as u16)?;
    let mut decoder = crate::Pipeline::new(true);
    let mut times = Vec::new();
    let mut decode = Vec::new();
    let mut displayed = None;
    let mut moves = 0;
    for (i, packet) in packets.iter().enumerate() {
        let header = VideoHeader {
            width: w as u16,
            height: h as u16,
            codec: Codec::Riv,
            key: packet.key,
            ..Default::default()
        };
        let start = Instant::now();
        let frame = decoder.decode(header, &packet.data)?.unwrap();
        let decoded = start.elapsed();
        // Skip a mailbox entry at each turn, but not the prediction update.
        if i % 32 == 0 && i != 0 {
            continue;
        }
        let crate::Pixels::Desktop(d) = &frame.pixels else {
            panic!("not a desktop")
        };
        if let Some(prev) = displayed.replace(d.revision.clone()) {
            let moved = d.revision.scroll(&prev).is_some();
            if i > 1 && i % 32 == 1 {
                assert!(!moved, "cannot scroll from a skipped revision");
            }
            moves += usize::from(moved);
        }
        let check = (i % 32 < 3).then(|| d.background.clone());
        renderer.draw(frame, &target.texture)?;
        target.wait()?;
        if i >= WARM {
            times.push(start.elapsed().as_secs_f64() * 1e3);
            decode.push(decoded.as_secs_f64() * 1e3);
        }
        if let Some(expected) = check {
            assert!(
                target.pixels()? == *expected,
                "wrong GPU pixels on turn {i}"
            );
        }
    }
    assert!(moves > COUNT / 2, "scroll optimization not exercised");
    let rgba = target.pixels()?;
    assert!(
        rgba.as_chunks::<4>()
            .0
            .iter()
            .zip(rgb.as_chunks::<3>().0)
            .all(|(p, r)| p[..3] == *r && p[3] == 255)
    );
    times.sort_by(f64::total_cmp);
    decode.sort_by(f64::total_cmp);
    println!(
        "RIV scroll 4K n={} decode={:.2} ms through GPU p50={:.2} p95={:.2} ms",
        times.len(),
        decode[decode.len() / 2],
        times[times.len() / 2],
        times[times.len() * 95 / 100]
    );
    Ok(())
}

#[test]
#[ignore = "requires D3D11.4"]
fn riv_texture_survives_sparse_edits_missed_frames_and_refresh() -> Result<()> {
    use riv_hybrid::{Budget, NoVideo, Sender, Session, Size};

    let (w, h) = (640, 480);
    let device = device()?;
    let mut renderer = Renderer::new(&device)?;
    let mut target = Target::new(&device, w, h)?;
    let mut decoder = crate::Pipeline::new(true);
    let size = Size::new(w.into(), h.into())?;
    let session = Session::new(1, size, 60, None)?;
    let mut sender = Sender::new(session);
    let mut rgb = vec![27; size.bytes()];
    let mut first = None;
    for i in 0..7 {
        // The refresh deliberately reuses both the session and tick numbers.
        if i == 5 {
            sender = Sender::new(session);
            rgb.fill(120);
        }
        let start = (size.width() * (11 + i * 64) + 32 + i) * 3;
        for row in 0..13 {
            let offset = start + row * size.width() * 3;
            rgb[offset..offset + 21].fill(200 + i as u8);
        }
        let packet = sender
            .submit_framed(
                &rgb,
                Budget {
                    refresh: 2_000_000,
                    delta: 1_000_000,
                },
                false,
                &mut NoVideo,
            )?
            .context("missing screen update")?;
        let header = VideoHeader {
            width: w,
            height: h,
            codec: Codec::Riv,
            key: packet.key,
            ..Default::default()
        };
        let frame = decoder.decode(header, &packet.data)?.unwrap();
        if i == 2 {
            // Simulate a mailbox replacement. The next upload must include
            // both revisions even though we discard this picture.
            continue;
        }
        assert!(!renderer.draw(frame, &target.texture)?);
        let cached = renderer.cached_texture().context("missing RIV texture")?;
        assert_eq!(cached, first.get_or_insert_with(|| cached.clone()));
        target.wait()?;
        let rgba = target.pixels()?;
        for (pixel, expected) in rgba.as_chunks::<4>().0.iter().zip(rgb.as_chunks::<3>().0) {
            assert_eq!(&pixel[..3], expected, "RIV frame {i}");
            assert_eq!(pixel[3], 255);
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires Windows D3D11.4 + FFmpeg NVENC"]
fn riv_window_gpu_vs_readback() -> Result<()> {
    use riv_hybrid::{
        AccessUnit, Budget, Partition, Region, Sender, Session, Size, Video, VideoEncoder,
    };
    // Real bitstreams in a fixed window on a lossless desktop. There are
    // three desktop changes, including two after timing starts.
    struct Unit(AccessUnit);
    impl VideoEncoder for Unit {
        fn supports_regions(&self) -> bool {
            true
        }
        fn encode(&mut self, _: &[u8], _: bool) -> std::io::Result<AccessUnit> {
            unreachable!("only the region changes")
        }
        fn encode_region(&mut self, _: &[u8], _: Region, _: bool) -> std::io::Result<AccessUnit> {
            Ok(AccessUnit {
                key: self.0.key,
                bytes: std::mem::take(&mut self.0.bytes),
            })
        }
    }
    let device = device()?;
    let session = Session::new(1, Size::new(1920, 1080)?, 60, Some(Video::H264))?;
    let mut tx = Sender::new(session);
    tx.set_partition(Partition::Fixed(Region {
        left: 320,
        top: 180,
        right: 1600,
        bottom: 900,
    }))?;
    let budget = Budget {
        refresh: 10_000_000,
        delta: 10_000_000,
    };
    let mut rgb = vec![72; session.size().bytes()];
    let mut packets = Vec::new();
    for (i, bytes) in stream(Codec::H264, 1280, 720)?.into_iter().enumerate() {
        let mut unit = Unit(AccessUnit { bytes, key: i == 0 });
        rgb[(180 * 1920 + 320) * 3] = i as u8;
        rgb[0] = (i / 50) as u8;
        let packet = tx
            .submit_framed(&rgb, budget, false, &mut unit)?
            .context("missing RIV update")?;
        ensure!(
            packet.key == (i == 0) && unit.0.bytes.is_empty(),
            "invalid spatial record"
        );
        packets.push(packet.data);
    }
    measure(&device, Codec::Riv, 1920, 1080, &packets)
}

fn measure(device: &ID3D11Device, codec: Codec, w: u16, h: u16, packets: &[Vec<u8>]) -> Result<()> {
    println!("{codec:?} {w}x{h}");
    let mut target = Target::new(device, w, h)?;
    let mut stats = [Stats::default(), Stats::default()];
    let mut reference: Option<Vec<u8>> = None;
    for gpu in [false, true, true, false, false, true, true, false] {
        let mut decoder = crate::Pipeline::new(gpu);
        let mut renderer = Renderer::new(device)?;
        let mut cpu = 0.;
        for (i, data) in packets.iter().enumerate() {
            if i == WARM {
                cpu = cpu_ms()?;
            }
            let header = VideoHeader {
                width: w,
                height: h,
                codec,
                key: i == 0,
                capture_us: i as u64 * 16_667,
                ..Default::default()
            };
            let start = Instant::now();
            let frame = decoder
                .decode(header, data)
                .with_context(|| format!("{codec:?} gpu={gpu}, frame {i}, {} bytes", data.len()))?
                .with_context(|| format!("delayed {codec:?} frame {i}"))?;
            ensure!(
                (frame.width, frame.height) == (w.into(), h.into()),
                "unexpected dimensions {}x{}",
                frame.width,
                frame.height
            );
            ensure!(
                frame.is_gpu() == gpu,
                "{codec:?} did not return a DXGI surface"
            );
            ensure!(
                renderer.draw(frame, &target.texture)? == gpu,
                "unexpected CPU fallback"
            );
            target.wait()?;
            if i >= WARM {
                stats[gpu as usize]
                    .times
                    .push(start.elapsed().as_secs_f64() * 1000.);
            }
        }
        stats[gpu as usize].cpu += cpu_ms()? - cpu;
        ensure!(
            codec == Codec::Riv || decoder.video.native.is_some(),
            "unintended software decoding"
        );
        let actual = target.pixels()?;
        if codec == Codec::Riv {
            ensure!(
                actual[..4] == [2, 72, 72, 255],
                "RIV desktop lost: {:?}",
                &actual[..4]
            );
        }
        if let Some(expected) = &reference {
            let mae = expected
                .iter()
                .zip(&actual)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum::<u64>() as f64
                / actual.len() as f64;
            ensure!(
                mae < 4.,
                "GPU output changed: mean absolute channel error {mae:.3}"
            );
        } else {
            reference = Some(actual);
        }
    }
    let old = stats[0].report("readback");
    let new = stats[1].report("GPU");
    println!(
        "reduction={:.1}% speedup={:.2}x",
        (1. - new / old) * 100.,
        old / new
    );
    ensure!(new <= old, "zero-copy path slower than readback");
    Ok(())
}
