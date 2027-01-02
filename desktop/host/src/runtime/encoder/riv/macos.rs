//! ScreenCaptureKit already gives us the final-sized NV12 picture. Feed
//! Hybrid observations, not a new RGB copy of every video frame. Only a
//! lossless trial or a window detection probe needs RGB.

use std::{ffi::c_void, io, ptr::NonNull};

use anyhow::{Context, Result, ensure};
use riv_hybrid::{AccessUnit, Damage, Features, Mode, Observation, RegionStatus, STRIP, Surface};

use super::{
    EncodedFrame, GpuFrame, Region, RivEncoder, Session, Size, VideoEncoder, access_unit, codec,
    region_kbps,
};
use crate::runtime::{capture::Nv12, encoder::vt::VtEncoder};

#[derive(Default)]
pub(super) struct Native {
    // HOLD (and frames skipped upstream) must not advance this reference.
    snapshots: Option<Snapshots>,
    // When we skip the blit, retain the published SCK surface instead.
    // Only read it back if the next frame exits the fast path.
    movie: Option<GpuFrame>,
    base: u32,
    samples: Samples,
    uv: Vec<u8>,
    video: Option<VtEncoder>,
}

fn packed(size: Size, bytes: &[u8]) -> Nv12<'_> {
    let w = size.width();
    let (y, uv) = bytes.split_at(w * size.height());
    Nv12 {
        y: (y, w),
        uv: (uv, w),
    }
}

unsafe extern "C" {
    fn ah_riv_snapshots_new(w: u32, h: u32) -> *mut c_void;
    fn ah_riv_snapshots_close(ptr: *mut c_void);
    fn ah_riv_snapshot(ptr: *mut c_void, image: *const c_void, slot: u32) -> *const u8;
}

struct Snapshots {
    ptr: NonNull<c_void>,
    size: Size,
    slot: usize,
    data: [Option<NonNull<u8>>; 2],
}

impl Snapshots {
    fn new(size: Size) -> Result<Self> {
        // The bridge allocates two cacheable, packed NV12 buffers at this size.
        let ptr = NonNull::new(unsafe {
            ah_riv_snapshots_new(size.width() as u32, size.height() as u32)
        })
        .context("cannot create Metal RIV buffers")?;
        Ok(Self {
            ptr,
            size,
            slot: 0,
            data: [None; 2],
        })
    }

    fn capture(&mut self, frame: &GpuFrame, slot: usize) -> Result<()> {
        // The callback is synchronous. The exclusive borrow rules out
        // outstanding CPU reads while Metal writes this slot.
        let image = std::ptr::from_ref(frame.pixel_buffer()).cast();
        let data = unsafe { ah_riv_snapshot(self.ptr.as_ptr(), image, slot as u32) };
        self.data[slot] = Some(NonNull::new(data.cast_mut()).context("cannot blit RIV snapshot")?);
        Ok(())
    }

    fn get(&self, slot: usize) -> Nv12<'_> {
        let ptr = self.data[slot].unwrap();
        // Only successful, completed blits install a pointer. Both buffers
        // remain allocated until Drop, and writes require &mut self.
        packed(self.size, unsafe {
            std::slice::from_raw_parts(ptr.as_ptr(), self.size.bytes() / 2)
        })
    }
}

impl Drop for Snapshots {
    fn drop(&mut self) {
        unsafe { ah_riv_snapshots_close(self.ptr.as_ptr()) };
    }
}

impl RivEncoder {
    pub(super) fn submit_native(
        &mut self,
        frame: &GpuFrame,
        force: bool,
    ) -> Result<Option<EncodedFrame>> {
        let size = self.session.size();
        ensure!(
            frame.size() == (self.info.width, self.info.height),
            "wrong RIV capture size"
        );
        let state = self
            .native
            .as_mut()
            .context("expected a native RIV encoder")?;
        if force && state.base != 0 {
            self.sender.request_refresh();
            state.samples.frozen.clear();
            state.samples.last.clear();
        }
        // Only a published Screen (never the masked desktop of a Spatial
        // record) leaves both our RGB scratch and Core on the same source.
        let active = self.sender.video_region();
        let screen = active.is_none()
            && self
                .sender
                .screen_reference()
                .is_some_and(|(id, _)| id == state.base);
        let in_video = !force && state.base != 0 && active.is_none() && !screen;
        let mut obs = Observation {
            size,
            base: state.base,
            identical: false,
            features: Features::default(),
        };
        let mut damage = None;
        let mut region = None;
        let cache = match &mut state.snapshots {
            Some(cache) => cache,
            slot => slot.insert(Snapshots::new(size)?),
        };
        let mut direct = false;
        if in_video {
            // Don't search translated rows on uncached IOSurface memory.
            // Skip the window probe for continuous natural video or dense
            // changes covering even a letterboxed movie. A sample *match*
            // still requires an exact comparison.
            let f = frame.with_nv12(|now| Ok(state.samples.analyze(size, now, None)))?;
            direct = f.changed > 0
                && (f.flat < 180 || (f.changed > 710 && f.flat < 550))
                && f.frozen_match < 980;
            obs.features = f;
        }
        let (now, previous) = if direct {
            (None, None)
        } else {
            if let Some(prev) = state.movie.as_ref().filter(|_| !force) {
                cache.capture(prev, 1 - cache.slot)?;
                state.movie = None;
            }
            cache.capture(frame, cache.slot)?;
            let now = cache.get(cache.slot);
            let previous = (state.base != 0 && !force).then(|| cache.get(1 - cache.slot));
            if let Some(prev) = previous {
                if let Some(rect) = active {
                    let window = region_status(size, rect, now, prev);
                    obs.identical = window.status.unchanged && window.status.desktop_unchanged;
                    region = Some(window);
                } else if screen {
                    let strips = changes(Region::full(size), now, prev);
                    obs.identical = strips == 0;
                    damage = Some((state.base, Damage { strips, dy: 0 }));
                } else {
                    obs.identical = same(now, prev, Region::full(size));
                }
            }
            if self.session.video().is_some() && !obs.identical {
                let scroll = previous.filter(|_| active.is_none());
                obs.features = state.samples.analyze(size, now, scroll);
            }
            (Some(now), previous)
        };

        let mut input = Input {
            frame,
            now,
            previous,
            session: self.session,
            kbps: self.kbps,
            video: &mut state.video,
            rgb: &mut self.rgb,
            uv: &mut state.uv,
            damage,
            region,
            read: false,
        };
        let decision = self.sender.submit_surface(
            obs,
            self.output.budget(self.kbps, self.session),
            &mut input,
        )?;
        if decision.packet.is_some() {
            if self.session.video().is_some() {
                state.samples.publish(decision.mode, obs.identical);
            }
            state.movie = if direct && matches!(decision.mode, Mode::Video(_)) {
                Some(frame.clone())
            } else {
                if direct {
                    cache.capture(frame, cache.slot)?;
                }
                cache.slot ^= 1;
                None
            };
            state.base = decision.tick;
        }
        Ok(self.output.finish(decision.into_framed()))
    }
}

struct Input<'a> {
    frame: &'a GpuFrame,
    now: Option<Nv12<'a>>,
    previous: Option<Nv12<'a>>,
    session: Session,
    kbps: u32,
    video: &'a mut Option<VtEncoder>,
    rgb: &'a mut [u8],
    uv: &'a mut Vec<u8>,
    damage: Option<(u32, Damage)>,
    region: Option<Window>,
    read: bool,
}

impl Surface for Input<'_> {
    fn rgb(&mut self) -> io::Result<&[u8]> {
        if !self.read {
            let size = self.frame.size();
            match (self.now, self.damage) {
                (Some(p), Some((_, d))) => read_strips(p, size, self.rgb, self.uv, d.strips),
                (Some(p), None) => p.read_rgb(size, self.rgb, self.uv),
                (None, _) => self
                    .frame
                    .with_nv12(|p| p.read_rgb(size, self.rgb, self.uv)),
            }
            .map_err(io::Error::other)?;
            self.read = true;
        }
        Ok(self.rgb)
    }

    fn screen_damage(&self) -> Option<(u32, Damage)> {
        self.damage
    }

    fn desktop_damage(&self, rect: Region) -> Option<u32> {
        // Reuse the visible NV12 comparison made for this exact crop.
        self.region
            .as_ref()
            .filter(|window| window.rect == rect)
            .map(|window| window.desktop_strips)
    }

    fn desktop(&mut self, rect: Region) -> io::Result<&[u8]> {
        // The first split reads a complete RGB frame. While the rectangle
        // stays put, the scratch is exact *outside* it. A caret beside a
        // movie needs just the edited strips, not the whole canvas. Leave
        // `read` false: rgb() on a reveal must also restore the hidden area.
        if !self.read
            && let (Some(strips), Some(now)) = (self.desktop_damage(rect), self.now)
        {
            read_strips(now, self.frame.size(), self.rgb, self.uv, strips)
                .map_err(io::Error::other)?;
            return Ok(self.rgb);
        }
        self.rgb()
    }

    fn previous_capture(&mut self) -> io::Result<Option<Vec<u8>>> {
        let Some(prev) = self.previous else {
            return Ok(None);
        };
        let mut rgb = vec![0; self.rgb.len()];
        prev.read_rgb(self.frame.size(), &mut rgb, self.uv)
            .map_err(io::Error::other)?;
        Ok(Some(rgb))
    }

    fn supports_regions(&self) -> bool {
        self.now.is_some()
    }

    fn region_status(&self, rect: Region) -> Option<RegionStatus> {
        self.region
            .as_ref()
            .filter(|w| w.rect == rect)
            .map(|w| w.status)
    }

    fn video(&mut self, key: bool) -> io::Result<AccessUnit> {
        self.video_region(Region::full(self.session.size()), key)
    }

    fn video_region(&mut self, rect: Region, key: bool) -> io::Result<AccessUnit> {
        let layer = self.session.video().ok_or(io::ErrorKind::Unsupported)?;
        let size = (
            (rect.right - rect.left) as u32,
            (rect.bottom - rect.top) as u32,
        );
        let kbps = region_kbps(self.kbps, self.session.size(), rect);
        let open = || {
            VtEncoder::for_riv(
                codec(layer),
                size,
                self.session.fps() as u8,
                kbps,
                self.frame,
            )
            .map_err(io::Error::other)
        };
        let enc = match &mut *self.video {
            Some(enc) if (enc.info().width, enc.info().height) == size => enc,
            slot => slot.insert(open()?),
        };
        enc.set_bitrate(kbps);
        let mut picture = enc
            .encode_region(self.frame, self.now, rect, key)
            .map_err(io::Error::other)?;
        if picture.is_none() {
            // VT can still drop pictures under load. RIV must publish one
            // access unit here, not silently break the chain.
            // Retry once on a fresh session, with an independent IDR.
            tracing::debug!("VT dropped RIV picture, restarting the video layer");
            *enc = open()?;
            picture = enc
                .encode_region(self.frame, self.now, rect, true)
                .map_err(io::Error::other)?;
        }
        access_unit(layer, picture)
    }
}

// Only skip conversion on strips verified against the published RGB base.
fn read_strips(
    p: Nv12<'_>,
    (w, h): (u32, u32),
    rgb: &mut [u8],
    scratch: &mut Vec<u8>,
    strips: u32,
) -> Result<()> {
    let ((y, ys), (uv, us)) = (p.y, p.uv);
    for (i, dst) in rgb.chunks_mut(w as usize * 3 * STRIP).enumerate() {
        if strips & (1 << i) == 0 {
            continue;
        }
        let top = i * STRIP;
        let end = (top + STRIP).min(h as usize);
        Nv12 {
            y: (&y[top * ys..end * ys], ys),
            uv: (&uv[top / 2 * us..end / 2 * us], us),
        }
        .read_rgb((w, (end - top) as u32), dst, scratch)?;
    }
    Ok(())
}

// Exact, stride-aware comparisons. All rectangles (including strip
// boundaries) are chroma aligned. Padding is neither compared nor encoded.
fn same(a: Nv12<'_>, b: Nv12<'_>, r: Region) -> bool {
    if r.left == r.right || r.top == r.bottom {
        return true;
    }
    for ((a, sa), (b, sb), scale) in [(a.y, b.y, 1), (a.uv, b.uv, 2)] {
        let (top, end) = (r.top / scale, r.bottom / scale);
        if r.left == 0 && r.right == sa && sa == sb {
            if a[top * sa..end * sa] != b[top * sb..end * sb] {
                return false;
            }
        } else {
            for y in top..end {
                if a[y * sa + r.left..y * sa + r.right] != b[y * sb + r.left..y * sb + r.right] {
                    return false;
                }
            }
        }
    }
    true
}

fn changes(area: Region, now: Nv12<'_>, prev: Nv12<'_>) -> u32 {
    let mut strips = 0;
    for i in area.top / STRIP..area.bottom.div_ceil(STRIP) {
        let r = Region {
            top: (i * STRIP).max(area.top),
            bottom: ((i + 1) * STRIP).min(area.bottom),
            ..area
        };
        if !same(now, prev, r) {
            strips |= 1 << i;
        }
    }
    strips
}

struct Window {
    rect: Region,
    status: RegionStatus,
    desktop_strips: u32,
}

fn region_status(size: Size, r: Region, now: Nv12<'_>, prev: Nv12<'_>) -> Window {
    let all = Region::full(size);
    let outside = [
        Region {
            bottom: r.top,
            ..all
        },
        Region {
            top: r.bottom,
            ..all
        },
        Region {
            left: 0,
            right: r.left,
            ..r
        },
        Region {
            left: r.right,
            right: all.right,
            ..r
        },
    ];
    let mut count = 0;
    let mut flat = 0;
    for y in (r.top..r.bottom).step_by((r.bottom - r.top).div_ceil(20)) {
        for x in (r.left..r.right.saturating_sub(3)).step_by((r.right - r.left).div_ceil(32)) {
            count += 1;
            flat += usize::from(run(now, x & !1, y).flat());
        }
    }
    let desktop_strips = outside
        .into_iter()
        .fold(0, |mask, part| mask | changes(part, now, prev));
    Window {
        rect: r,
        status: RegionStatus {
            unchanged: same(now, prev, r),
            desktop_unchanged: desktop_strips == 0,
            desktop_like: count > 0 && flat * 100 >= count * 55,
        },
        desktop_strips,
    }
}

// Hybrid's routing hints in the source color space. A run contains four
// adjacent luma samples and both chroma pairs. Samples never prove HOLD.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Run([u8; 4], [u8; 4]);

impl Run {
    fn flat(self) -> bool {
        self.0 == [self.0[0]; 4] && self.1[..2] == self.1[2..]
    }
}

fn run(p: Nv12<'_>, x: usize, y: usize) -> Run {
    let ((luma, ys), (uv, us)) = (p.y, p.uv);
    Run(
        *luma[y * ys + x..].first_chunk().unwrap(),
        *uv[y / 2 * us + x..].first_chunk().unwrap(),
    )
}

#[derive(Default)]
struct Samples {
    current: Vec<Run>,
    last: Vec<Run>,
    frozen: Vec<Run>,
}

impl Samples {
    fn publish(&mut self, mode: Mode, identical: bool) {
        if !identical {
            std::mem::swap(&mut self.last, &mut self.current);
        }
        match mode {
            Mode::Screen => self.frozen.clone_from(&self.last),
            Mode::Spatial(_) => self.frozen.clear(),
            _ => {}
        }
    }

    fn analyze(&mut self, size: Size, now: Nv12<'_>, scroll: Option<Nv12<'_>>) -> Features {
        let probes = &mut self.current;
        probes.clear();
        let (w, h) = (size.width(), size.height());
        let (mut flat, mut changed, mut novel, mut matches) = (0, 0, 0, 0);
        for y in (0..h).step_by(h.div_ceil(36)) {
            for col in (0..w - 3).step_by((w - 3).div_ceil(64)) {
                let x = ((col + 17 * y) % (w - 3)) & !1;
                let p = run(now, x, y);
                flat += usize::from(p.flat());
                let i = probes.len();
                matches += usize::from(self.frozen.get(i) == Some(&p));
                probes.push(p);
                if self.last.get(i).is_some_and(|&prev| prev != p) {
                    changed += 1;
                    // A vertical scroll is usually an exact copy, not a movie.
                    let copied = scroll.is_some_and(|prev| {
                        (y.saturating_sub(24)..=(y + 24).min(h - 1)).any(|sy| run(prev, x, sy) == p)
                    });
                    novel += usize::from(!copied);
                }
            }
        }
        let fraction = |n: usize| (n * 1000 / probes.len()) as u16;
        Features {
            flat: fraction(flat),
            changed: fraction(changed),
            novel: fraction(novel),
            frozen_match: fraction(matches),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::formats::YUVSource;
    use riv_hybrid::{HEADER, Partition, SurfaceReceiver, Video};

    #[test]
    fn chroma_only_edits_and_pitch_padding_do_not_confuse_hold_or_damage() -> Result<()> {
        let size = Size::new(322, 262)?;
        let (w, h) = (size.width(), size.height());
        let base = vec![128; size.bytes() / 2];
        let prev = packed(size, &base);
        const YS: usize = 384;
        const US: usize = 352;
        let mut y = vec![128; h * YS];
        let mut uv = vec![128; h / 2 * US];
        y[w] = 80;
        uv[w] = 160;
        fn view<'a>(y: &'a [u8], uv: &'a [u8]) -> Nv12<'a> {
            Nv12 {
                y: (y, YS),
                uv: (uv, US),
            }
        }
        let full = Region::full(size);
        assert_eq!(changes(full, view(&y, &uv), prev), 0);
        let r = Region {
            left: 50,
            top: 60,
            right: 250,
            bottom: 240,
        };
        // A chroma change at the very corner of a window; nothing outside.
        let inside = (r.bottom / 2 - 1) * US + r.right - 1;
        let outside = (h / 2 - 1) * US + w - 1;
        uv[inside] = 220;
        let status = region_status(size, r, view(&y, &uv), prev).status;
        assert!(!status.unchanged && status.desktop_unchanged);
        assert_eq!(changes(full, view(&y, &uv), prev), 2);
        uv[outside] = 50;
        let window = region_status(size, r, view(&y, &uv), prev);
        assert!(!window.status.unchanged && !window.status.desktop_unchanged);
        assert_eq!(window.desktop_strips, 4);
        let left = r.top / 2 * US + r.left - 1;
        uv[left] = 190;
        assert_eq!(
            region_status(size, r, view(&y, &uv), prev).desktop_strips,
            5
        );
        uv[left] = 128;
        uv[inside] = 128;
        let status = region_status(size, r, view(&y, &uv), prev).status;
        assert!(status.unchanged && !status.desktop_unchanged);
        let mask = changes(full, view(&y, &uv), prev);
        assert_eq!(mask, 4);
        let mut scratch = Vec::new();
        let mut full = vec![0; size.bytes()];
        let mut patched = full.clone();
        let dims = (w as u32, h as u32);
        prev.read_rgb(dims, &mut patched, &mut scratch)?;
        read_strips(view(&y, &uv), dims, &mut patched, &mut scratch, mask)?;
        view(&y, &uv).read_rgb(dims, &mut full, &mut scratch)?;
        assert!(full == patched);
        Ok(())
    }

    #[test]
    #[ignore = "requires Metal and VideoToolbox H.264, synthetic NV12 only"]
    fn mac_riv_native_roundtrip() -> Result<()> {
        let (w, h) = (642, 370);
        let mut src = VtEncoder::new(airhand_proto::session::Codec::H264, w, h, 60, 8000, None)?;
        let mut bgra = vec![0; (w * h * 4) as usize];
        let black = src.synthetic(&bgra)?;
        let mut enc = RivEncoder::portable((w, h), 60, 8000, Some(Video::H264), true)?;
        enc.native = Some(Native::default());
        let s = enc.session;
        let first = enc.encode_gpu(&black, true)?.unwrap();
        assert_eq!(Session::parse(&first.data[..HEADER])?, s);
        let mut rx = SurfaceReceiver::<()>::new(s);
        rx.apply_with(&first.data[HEADER..], |_, _| unreachable!())?;
        assert!(enc.encode_gpu(&src.synthetic(&bgra)?, false)?.is_none());
        let r = Region {
            left: 34,
            top: 22,
            right: 354,
            bottom: 202,
        };
        enc.sender.set_partition(Partition::Fixed(r))?;
        for y in r.top..r.bottom {
            let start = (y * w as usize + r.left) * 4;
            bgra[start..start + 320 * 4].fill(255);
        }
        let video = src.synthetic(&bgra)?;
        let window = enc.encode_gpu(&video, false)?.unwrap();
        let mut decoder = openh264::decoder::Decoder::new()?;
        rx.apply_sized(&window.data, |bytes, reset, coded| {
            assert!(reset);
            let v = decoder.decode(bytes).unwrap().unwrap();
            assert_eq!(v.dimensions(), (320, 180));
            assert!(v.y()[0] > 200 && v.y()[179 * v.strides().0 + 319] > 200);
            Ok((coded, ()))
        })?;
        assert!(enc.encode_gpu(&video, false)?.is_none());
        let last = bgra.len() - 4;
        bgra[last..].fill(255);
        let edit = enc.encode_gpu(&src.synthetic(&bgra)?, false)?.unwrap();
        assert!(s.inspect(&edit.data)?.overlay.unwrap().data.is_empty());
        rx.apply_with(&edit.data, |_, _| unreachable!())?;
        enc.sender.set_partition(Partition::Whole)?;
        let reveal = enc.encode_gpu(&black, false)?.unwrap();
        rx.apply_with(&reveal.data, |_, _| unreachable!())?;
        assert!(rx.screen_update(None).unwrap().rgb.iter().all(|&v| v == 0));
        // A partial last strip after a reveal and a HOLD must be compared
        // with the freshly published exact screen, not the masked substrate.
        bgra[..last].fill(0);
        let corner = src.synthetic(&bgra)?;
        let edit = enc.encode_gpu(&corner, false)?.unwrap();
        rx.apply_with(&edit.data, |_, _| unreachable!())?;
        let mut expected = vec![0; s.size().bytes()];
        corner.with_nv12(|p| p.read_rgb((w, h), &mut expected, &mut Vec::new()))?;
        assert!(rx.screen_update(None).unwrap().rgb == expected);
        let key = enc.encode_gpu(&corner, true)?.unwrap();
        assert!(key.key);
        let mut fresh = SurfaceReceiver::<()>::new(s);
        fresh.apply_with(&key.data[HEADER..], |_, _| unreachable!())?;
        assert!(fresh.screen_update(None).unwrap().rgb == expected);

        // Enter full video, stay there without blits, then change a single
        // unsampled pixel. Matching probes must not suppress this packet.
        let mut movie = |shift: u32| -> Result<_> {
            for (i, p) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (x, y) = (i as u32 % w, i as u32 / w);
                *p = [
                    (x + shift) as u8,
                    (y + shift) as u8,
                    ((x ^ y) + shift) as u8,
                    255,
                ];
            }
            src.synthetic(&bgra)
        };
        let a = movie(0)?;
        let b = movie(42)?;
        for frame in [&a, &b] {
            let video = enc.encode_gpu(frame, false)?.unwrap();
            assert_eq!(s.inspect(&video.data)?.mode, Mode::Video(Video::H264));
            fresh.apply_sized(&video.data, |_, _, coded| Ok((coded, ())))?;
        }
        assert!(enc.native.as_ref().unwrap().movie.is_some());
        bgra[last..].fill(255);
        let changed = src.synthetic(&bgra)?;
        let patch = enc.encode_gpu(&changed, false)?.unwrap();
        fresh.apply_sized(&patch.data, |_, _, coded| Ok((coded, ())))?;
        assert!(enc.encode_gpu(&changed, false)?.is_none());
        // An independent video refresh must not require the old desktop.
        enc.encode_gpu(&a, false)?;
        let restart = enc.encode_gpu(&a, true)?.unwrap();
        assert!(restart.key);
        let mut receiver = SurfaceReceiver::<()>::new(s);
        receiver.apply_sized(&restart.data[HEADER..], |_, reset, coded| {
            assert!(reset);
            Ok((coded, ()))
        })?;
        let cut = enc.encode_gpu(&black, false)?.unwrap();
        receiver.apply_sized(&cut.data, |_, _, coded| Ok((coded, ())))?;
        assert!(enc.request_refinement());
        let exact = enc.encode_gpu(&black, false)?.unwrap();
        receiver.apply_with(&exact.data, |_, _| unreachable!())?;
        assert!(
            receiver
                .screen_update(None)
                .unwrap()
                .rgb
                .iter()
                .all(|&p| p == 0)
        );
        assert!(enc.encode_gpu(&black, false)?.is_none());
        Ok(())
    }
}
