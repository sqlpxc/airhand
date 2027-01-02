//! `cargo test --locked --profile perf --manifest-path desktop/Cargo.toml
//! -p airhand-host --lib windows_riv_bench -- --ignored --nocapture`
//! Preloaded D3D11 captures; no real desktop pixels, pacing or network.

use super::*;
use std::time::Instant;

// Repeated glyphs, varying line lengths and a fixed toolbar. Scroll and drag
// reverse direction without a discontinuous jump at the end of the clip.
fn page(x: usize, y: usize) -> [u8; 4] {
    let line = y / 22;
    let col = x / 11;
    let glyph = (line * 177 + col * 31 + col * line) % 89;
    let ink = (3..18).contains(&(y % 22))
        && x % 11 < 8
        && col % 100 < 55 + (line * 71) % 45
        && (glyph.rotate_left((y % 5) as u32) >> (x % 8)) & 1 != 0;
    if ink { [31, 45, 60, 255] } else { [248; 4] }
}

fn scene(name: &str, w: usize, h: usize, t: usize) -> Vec<u8> {
    let mut pixels = vec![0; w * h * 4];
    let (left, top) = (w / 8 + t * 9, h / 8 + t * 4);
    for (i, p) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i % w, i / w);
        *p = match name {
            "edit" | "mixed" if (36..54).contains(&y) && (16..24 + t * 10).contains(&x) => {
                [90, 120, 255, 255]
            }
            "drag" if (left..left + w / 2).contains(&x) && (top..top + h / 2).contains(&y) => {
                page(x - left, y - top)
            }
            "drag" => [80, 70, 50, 255],
            "movie" | "window" | "mixed"
                if t != 0
                    && (name == "movie"
                        || ((w / 4..3 * w / 4).contains(&x)
                            && (h / 4..3 * h / 4).contains(&y))) =>
            {
                [
                    (x + t * 5) as u8,
                    (y + t * 3) as u8,
                    ((x ^ y) + t * 7) as u8,
                    255,
                ]
            }
            _ if y < 64 => [64, 48, 32, 255],
            "scroll" => page(x, y + 8 * t),
            _ => page(x, y),
        };
    }
    pixels
}

#[test]
#[ignore = "synthetic D3D11 captures; requires NVIDIA NVENC"]
fn windows_riv_bench() -> Result<()> {
    use crate::runtime::capture::Frame;

    let filter = std::env::var("RIV_BENCH").unwrap_or_default();
    let mut device = None;
    let mut measured = 0;
    for (w, h, kbps) in [(1920, 1080, 8000), (3840, 2160, 20000)] {
        let settings = QualitySettings {
            codec: Codec::Riv,
            riv_video_mask: VideoSet::AV1.bits(),
            max_short: 0,
            fps: 60,
            ..Default::default()
        };
        for name in ["idle", "edit", "scroll", "drag", "window", "mixed", "movie"] {
            let select = |path: &str| format!("{h}/{name}/{path}").contains(&filter);
            let paths = ["gpu", "readback", "memory"];
            if !paths.iter().any(|p| select(p)) {
                continue;
            }
            let upload = select("gpu") || select("readback");
            if upload && device.is_none() {
                device = Some(source()?);
            }
            let mut frames = Vec::new();
            for t in 0..=16 {
                let pixels = scene(name, w as usize, h as usize, t);
                let texture = if let Some(src) = device.as_ref().filter(|_| upload) {
                    let texture = GpuFrame::new(src.clone(), w, h, Rotation::None)?;
                    unsafe {
                        src.context().UpdateSubresource(
                            texture.texture(),
                            0,
                            None,
                            pixels.as_ptr().cast(),
                            w * 4,
                            0,
                        );
                    }
                    Some(texture)
                } else {
                    None
                };
                frames.push((texture, Frame::from_pixels(w, h, pixels, Instant::now())));
            }
            if upload {
                // Drain the asynchronous uploads before measuring startup.
                // Use a separate wrapper so none of the timed CPU captures
                // inherit cached pixels.
                let mut last = FramePool::default().checkout(w, h);
                let (texture, input) = frames.last().unwrap();
                Arc::get_mut(&mut last).unwrap().gpu = texture.clone();
                assert!(last.pixels()? == input.pixels()?);
            }
            for path in paths.into_iter().filter(|p| select(p)) {
                // Recycle the CPU staging buffer, but never an already read
                // frame: readback measures the full fallback from DXGI.
                let mut pool = FramePool::default();
                let capture = |pool: &mut FramePool, index: usize| {
                    let mut f = pool.checkout(w, h);
                    Arc::get_mut(&mut f).unwrap().gpu = frames[index].0.clone();
                    pool.keep(&f);
                    f
                };
                let first = capture(&mut pool, 0);
                let input = if path == "memory" {
                    &frames[0].1
                } else {
                    &first
                };
                let start = Instant::now();
                let mut enc = Encoder::new(input, &settings, kbps, true, path == "gpu")?;
                assert_eq!(enc.uses_gpu(), path == "gpu", "{}", enc.info().name);
                let open_ms = start.elapsed().as_secs_f64() * 1e3;
                let start = Instant::now();
                let first = enc.encode(input, true)?.unwrap();
                let key_ms = start.elapsed().as_secs_f64() * 1e3;
                let session = Session::parse(&first.data[..HEADER])?;
                ensure!(
                    session.video() == Some(Video::Av1),
                    "AV1 unavailable for {path}"
                );
                measured += 1;
                let mut outputs = vec![(0, Some(first))];
                let mut times = Vec::new();
                let mut modes = [0; 4];
                let mut bytes = 0;
                for i in 0..100 {
                    let index = 16 - (i % 30_usize).abs_diff(15);
                    let f = capture(&mut pool, index);
                    let input = if path == "memory" {
                        &frames[index].1
                    } else {
                        &f
                    };
                    let start = Instant::now();
                    let packet = enc.encode(input, false)?;
                    let ms = start.elapsed().as_secs_f64() * 1e3;
                    if i >= 10 {
                        times.push(ms);
                        match &packet {
                            None => modes[0] += 1,
                            Some(p) => {
                                bytes += p.data.len();
                                modes[match session.inspect(&p.data)?.mode {
                                    Mode::Screen => 1,
                                    Mode::Spatial(_) => 2,
                                    Mode::Video(_) => 3,
                                }] += 1;
                            }
                        }
                    }
                    outputs.push((index, packet));
                }
                times.sort_by(f64::total_cmp);
                println!(
                    "{h}/{name}/{path} {} open={open_ms:.1} key={key_ms:.1} p50={:.3} p95={:.3} ms bytes={bytes} hold/screen/crop/video={modes:?}",
                    enc.info().name,
                    times[times.len() / 2],
                    times[times.len() * 95 / 100]
                );
                // Replay outside the timed section. Check every visible lossless
                // pixel through both motion reversals. No video decoding here.
                let mut rx = SurfaceReceiver::<()>::new(session);
                let mut expected = vec![0; session.size().bytes()];
                for (index, packet) in outputs {
                    if let Some(p) = packet {
                        rx.apply_sized(&p.data[if p.key { HEADER } else { 0 }..], |_, _, s| {
                            Ok((s, ()))
                        })?;
                    }
                    let Some(screen) = rx.screen_update(None) else {
                        continue;
                    };
                    yuvutils_rs::bgra_to_rgb(
                        frames[index].1.pixels()?,
                        w * 4,
                        &mut expected,
                        w * 3,
                        w,
                        h,
                    )?;
                    if let Some(r) = rx.video_region() {
                        for y in r.top..r.bottom {
                            let row = (y * w as usize + r.left) * 3..(y * w as usize + r.right) * 3;
                            expected[row.clone()].copy_from_slice(&screen.rgb[row]);
                        }
                    }
                    assert!(expected == screen.rgb, "{h}/{name}/{path} frame {index}");
                }
            }
        }
    }
    ensure!(measured > 0, "no RIV_BENCH match: {filter}");
    Ok(())
}
