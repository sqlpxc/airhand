//! One cursor per connection, shared by all of its display tiles. The link
//! layer has already resolved cross-lane ordering and slot generations.
use super::*;
use airhand_proto::media::{Kind, payload};
use airhand_proto::session::{CURSOR_SLOTS, CursorVisibility};
use image::{RgbaImage, imageops};
use std::rc::Rc;

#[cfg_attr(windows, path = "cursor/windows.rs")]
#[cfg_attr(target_os = "macos", path = "cursor/macos.rs")]
#[cfg_attr(target_os = "linux", path = "cursor/linux.rs")]
mod native;

const VISIBLE: u8 = 1;
const IMAGE: u8 = 2;
const CACHED: u8 = 4;
const IN_FRAME: u8 = 8;
// All three desktop hosts cap their capture at 256 pixels per side.
const LIMIT: u32 = 256;

pub(super) fn contains(tiles: &[Option<VideoRect>], scale: f32, [x, y]: [i32; 2]) -> bool {
    tiles.iter().flatten().any(|r| {
        let [l, t, w, h] = r.pixels(scale);
        (l..l + w).contains(&x) && (t..t + h).contains(&y)
    })
}

struct Bitmap {
    // Premultiply before filtering so transparent pixels cannot bleed color.
    pixels: RgbaImage,
    hot: [u16; 2],
}

impl Bitmap {
    fn decode(packet: &[u8], rgba: &[u8]) -> Option<Self> {
        let field = |n: usize| u16::from_le_bytes([packet[n], packet[n + 1]]);
        let (w, h) = (u32::from(field(8)), u32::from(field(10)));
        if !(1..=LIMIT).contains(&w)
            || !(1..=LIMIT).contains(&h)
            || rgba.len() != (w * h * 4) as usize
        {
            return None;
        }
        let mut pixels = RgbaImage::from_raw(w, h, rgba.to_vec())?;
        for pixel in pixels.pixels_mut() {
            let a = u16::from(pixel[3]);
            for c in &mut pixel.0[..3] {
                *c = ((u16::from(*c) * a + 127) / 255) as u8;
            }
        }
        Some(Self {
            pixels,
            hot: [field(12).min(w as u16 - 1), field(14).min(h as u16 - 1)],
        })
    }

    fn dimensions(&self, scale: f32) -> [u32; 2] {
        let (w, h) = self.pixels.dimensions();
        let scale = scale.clamp(0.35, 2.).min(LIMIT as f32 / w.max(h) as f32);
        [w, h].map(|n| ((n as f32 * scale).round() as u32).max(1))
    }

    fn resize(&self, [w, h]: [u32; 2]) -> Self {
        let hotspot = |value: u16, from: u32, to: u32| {
            ((u32::from(value) * to + from / 2) / from).min(to - 1) as u16
        };
        Self {
            pixels: imageops::resize(&self.pixels, w, h, imageops::FilterType::Triangle),
            hot: [
                hotspot(self.hot[0], self.pixels.width(), w),
                hotspot(self.hot[1], self.pixels.height(), h),
            ],
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn bgra(&self) -> Vec<u8> {
        let mut bytes = self.pixels.as_raw().clone();
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        bytes
    }
}

struct Slot {
    original: Rc<Bitmap>,
    // Retain only the last raster size, even across continuous window resizes.
    cached: Option<([u32; 2], f32, Option<native::Icon>)>,
}

impl Slot {
    fn new(original: Bitmap) -> Self {
        Self {
            original: Rc::new(original),
            cached: None,
        }
    }

    fn icon(
        &mut self,
        scale: f32,
        window: &Window,
        pointer: &mut native::Pointer,
    ) -> Option<&native::Icon> {
        let size = self.original.dimensions(scale);
        let dpi = window.scale_factor();
        if self
            .cached
            .as_ref()
            .is_none_or(|(s, d, _)| *s != size || *d != dpi)
        {
            let resized;
            let bitmap = if self.original.pixels.dimensions() == (size[0], size[1]) {
                self.original.as_ref()
            } else {
                resized = self.original.resize(size);
                &resized
            };
            self.cached = Some((size, dpi, pointer.make(window, bitmap)));
        }
        self.cached.as_ref()?.2.as_ref()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Output {
    #[default]
    System,
    Shape,
    Video,
}

#[derive(Default)]
pub(super) struct Cursor {
    pointer: native::Pointer,
    #[cfg(windows)]
    pub(super) exclusion: [Option<VideoRect>; 2],
    slots: [Option<Slot>; CURSOR_SLOTS as usize],
    selected: Option<usize>,
    transparent: Option<Slot>,
    visibility: Option<CursorVisibility>,
    #[cfg(not(windows))]
    pub(super) hovered: bool,
}

impl Cursor {
    /// Share only the pixels. A popout can have a different DPI, X11
    /// connection and focus state, and must own its native pointer.
    pub(super) fn follow(&mut self, source: &Self) {
        self.selected = source.selected;
        if let Some(i) = self.selected
            && let Some(slot) = &source.slots[i]
            && self.slots[i]
                .as_ref()
                .is_none_or(|s| !Rc::ptr_eq(&s.original, &slot.original))
        {
            self.slots[i] = Some(Slot {
                original: slot.original.clone(),
                cached: None,
            });
        }
    }

    fn receive(&mut self, packet: &[u8]) -> Option<()> {
        if Kind::of(packet)? != Kind::Cursor {
            return None;
        }
        let flags = packet[1];
        let data = payload(packet)?;
        let slot = usize::from(packet[2]);
        match flags & (IMAGE | CACHED) {
            IMAGE => {
                let entry = self.slots.get_mut(slot)?;
                *entry = Some(Slot::new(Bitmap::decode(packet, data)?));
                self.selected = Some(slot);
            }
            CACHED if data.is_empty() => {
                if self.slots.get(slot)?.is_some() {
                    self.selected = Some(slot);
                }
            }
            0 if data.is_empty() => {}
            _ => return None,
        }
        self.visibility = Some(if flags & IN_FRAME != 0 {
            CursorVisibility::InFrame
        } else if flags & VISIBLE != 0 {
            CursorVisibility::Shown
        } else {
            CursorVisibility::Hidden
        });
        Some(())
    }

    pub(super) fn hidden(&self) -> bool {
        self.visibility == Some(CursorVisibility::Hidden)
    }

    pub(super) fn cancel(&mut self) {
        // Keep slots: the host will not resend their pixels on focus changes.
        self.pointer.clear();
    }

    fn output(&self, local_only: bool, drawn: bool) -> Output {
        if local_only {
            Output::System
        } else if drawn || self.visibility == Some(CursorVisibility::InFrame) {
            Output::Video
        } else if self.hidden() {
            // An actual lock hides the pointer natively. Until then, and
            // after a pause, a remote hide is not permission to remove it.
            Output::System
        } else {
            Output::Shape
        }
    }

    pub(super) fn display(
        &mut self,
        w: &Window,
        tiles: &[Option<VideoRect>],
        scale: f32,
        output: Output,
    ) {
        #[cfg(not(windows))]
        if !self.hovered || !w.is_window_hovered() || hit_test(tiles, w.mouse_position()).is_none()
        {
            self.pointer.clear();
            return;
        }
        let slot = match output {
            Output::System => None,
            Output::Video => Some(self.transparent.get_or_insert_with(|| {
                Slot::new(Bitmap {
                    pixels: RgbaImage::new(1, 1),
                    hot: [0, 0],
                })
            })),
            Output::Shape => self.selected.and_then(|i| self.slots[i].as_mut()),
        };
        if let Some(icon) = slot.and_then(|s| s.icon(scale, w, &mut self.pointer)) {
            #[cfg(windows)]
            self.pointer.set(w, tiles, icon, self.exclusion);
            #[cfg(not(windows))]
            self.pointer.set(w, tiles, icon);
        } else {
            self.pointer.clear();
        }
    }
}

impl Remote {
    pub(super) fn cursor_packet(
        &mut self,
        packet: Vec<u8>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.cursor.receive(&packet).is_none() || !self.selected {
            return;
        }
        self.sync_mouse(false, w, cx);
        self.refresh_cursor(w, cx);
    }

    pub(super) fn cursor_output(&self) -> Output {
        self.cursor.output(
            self.platform == Some(Platform::Android) || self.mouse.local_only(),
            self.cursor_in_video() || self.launch.mode == ConnectionMode::Extend,
        )
    }

    pub(super) fn refresh_cursor(&mut self, w: &Window, cx: &mut Context<Self>) {
        // GPUI sets its stock cursor after dispatch/paint. AppKit and X11
        // must apply ours after that; Win32 handles WM_SETCURSOR directly.
        #[cfg(not(windows))]
        cx.defer_in(w, |this, w, _| this.update_pointer(w));
        #[cfg(windows)]
        {
            let _ = cx;
            self.update_pointer(w);
        }
    }

    fn update_pointer(&mut self, w: &Window) {
        let output = self.cursor_output();
        if !w.is_window_active()
            || !w.is_visible()
            || !self.focus.is_focused(w)
            || !self.interactive()
            || self.dock.dragging()
            || self.dock.quality.adjusting()
            || self.settings.video_paused
            || self.locked()
            || self.mouse.paused()
            || output == Output::System
        {
            self.cursor.pointer.clear();
            return;
        }
        // Stitched tiles share one desktop scale. Do not use the encoded
        // resolution here: the host may have downsampled just the video.
        let Some((i, tile)) = self
            .tiles
            .iter()
            .enumerate()
            .find_map(|(i, t)| t.map(|r| (i, r)))
        else {
            self.cursor.pointer.clear();
            return;
        };
        let scale = self
            .screens
            .shown
            .get(i)
            .filter(|d| d.width > 0)
            .map_or(1., |d| tile.width * w.scale_factor() / d.width as f32);
        #[cfg(windows)]
        {
            self.cursor.exclusion = self.dock.bounds();
        }
        let visible = self.visible_tiles(w);
        self.cursor.display(w, &visible, scale, output);
    }
}

#[cfg(test)]
mod tests;
