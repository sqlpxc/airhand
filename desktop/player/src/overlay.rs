//! Geometry shared by native video cutouts and the small color field behind
//! an overlaid control. A control can straddle two streams or the letterbox.
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overlay {
    /// x, y, width, height in backing pixels relative to the video child.
    pub rect: [i32; 4],
    pub view: [i32; 2],
    pub radius: i32,
    /// Resolution of the *entire* control's color field, not just this tile.
    pub grid: [u32; 2],
}

/// Keep the cutouts separate: their enclosing rectangle would also
/// punch a hole through the video beside the menu and between the controls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cutouts {
    pub bar: Option<Overlay>,
    pub panel: Option<Overlay>,
    /// Actual-size video may slide under the title bar. Clip only; never sample.
    pub caption: Option<Overlay>,
}

impl Cutouts {
    pub fn masks(self) -> [Option<Overlay>; 2] {
        [self.bar, self.panel]
    }

    pub fn iter(self) -> impl Iterator<Item = Overlay> {
        self.masks().into_iter().flatten().chain(self.caption)
    }

    /// Preserve the slot even if only the flyout overlaps this video.
    pub fn samples(self) -> [Option<Overlay>; 2] {
        self.masks().map(|m| m.filter(|m| !m.grid.contains(&0)))
    }
}

pub type Notify = Arc<dyn Fn(Overlay, Vec<u8>) + Send + Sync>;

impl Overlay {
    /// Smallest source rectangle containing every sample. Round outwards
    /// and clip before conversion, including on fractional-DPI boundaries.
    pub fn source(self, width: u32, height: u32) -> Option<[u32; 4]> {
        fn span(start: i32, len: i32, view: i32, source: u32) -> Option<(u32, u32)> {
            if view <= 0 || source == 0 || len <= 0 {
                return None;
            }
            let a = start.max(0);
            let b = start.saturating_add(len).min(view);
            if a >= b {
                return None;
            }
            let lo = (a as u64 * u64::from(source) / view as u64) as u32;
            let hi = (b as u64 * u64::from(source)).div_ceil(view as u64) as u32;
            Some((lo, hi - lo))
        }
        let [x, y, w, h] = self.rect;
        let (x, w) = span(x, w, self.view[0], width)?;
        let (y, h) = span(y, h, self.view[1], height)?;
        Some([x, y, w, h])
    }

    /// Average a fixed number of points per cell. The cost is independent
    /// of the stream resolution; no full-size intermediate image is needed.
    pub fn sample(
        self,
        width: u32,
        height: u32,
        mut pixel: impl FnMut(u32, u32) -> [u8; 3],
    ) -> Vec<u8> {
        let [cols, rows] = self.grid;
        let Some([left, top, w, h]) = self.source(width, height) else {
            return Vec::new();
        };
        if cols == 0 || rows == 0 || cols > 256 || rows > 256 {
            return Vec::new();
        }
        let mut rgba = vec![0; (cols * rows * 4) as usize];
        let [x, y, bw, bh] = self.rect;
        let dx = bw as f64 / cols as f64;
        let dy = bh as f64 / rows as f64;
        let sx = width as f64 / self.view[0] as f64;
        let sy = height as f64 / self.view[1] as f64;
        for row in 0..rows {
            let cy = y as f64 + dy * (row as f64 + 0.5);
            if !(0.0..self.view[1] as f64).contains(&cy) {
                continue;
            }
            for col in 0..cols {
                let cx = x as f64 + dx * (col as f64 + 0.5);
                if !(0.0..self.view[0] as f64).contains(&cx) {
                    continue;
                }
                let mut sum = [0u16; 3];
                for j in [-0.375, -0.125, 0.125, 0.375] {
                    let v = (((cy + j * dy) * sy) as u32).clamp(top, top + h - 1);
                    for i in [-0.375, -0.125, 0.125, 0.375] {
                        let u = (((cx + i * dx) * sx) as u32).clamp(left, left + w - 1);
                        let rgb = pixel(u, v);
                        for c in 0..3 {
                            sum[c] += u16::from(rgb[c]);
                        }
                    }
                }
                let offset = ((row * cols + col) * 4) as usize;
                rgba[offset..offset + 3].copy_from_slice(&sum.map(|v| (v / 16) as u8));
                rgba[offset + 3] = 255;
            }
        }
        rgba
    }
}

#[cfg(not(windows))]
impl crate::Frame {
    pub fn overlay_colors(&self, overlay: Overlay) -> Option<Vec<u8>> {
        let (w, h) = (self.width, self.height);
        if !self.active() || !crate::valid_size(w, h) {
            return None;
        }
        overlay.source(w, h)?;
        match &self.pixels {
            crate::Pixels::Cpu(rgba) if rgba.len() == (w * h * 4) as usize => {
                Some(overlay.sample(w, h, |x, y| {
                    let i = ((y * w + x) * 4) as usize;
                    [rgba[i], rgba[i + 1], rgba[i + 2]]
                }))
            }
            crate::Pixels::Cpu(_) => None,
            crate::Pixels::Gpu(frame) => frame.overlay_colors(overlay),
            #[cfg(target_os = "macos")]
            crate::Pixels::Desktop(d) => {
                use crate::riv::Overlay as Window;
                if (w as usize, h as usize) != (d.size.width(), d.size.height()) {
                    return None;
                }
                let rgb = |rgba: &[u8], stride: u32, x: u32, y: u32| {
                    let i = ((y * stride + x) * 4) as usize;
                    [rgba[i], rgba[i + 1], rgba[i + 2]]
                };
                let desktop = |x, y| rgb(&d.background, w, x, y);
                let Some((r, window)) = &d.video else {
                    return Some(overlay.sample(w, h, desktop));
                };
                let sample = |pixel: &dyn Fn(u32, u32) -> [u8; 3]| {
                    overlay.sample(w, h, |x, y| {
                        if (r.left..r.right).contains(&(x as usize))
                            && (r.top..r.bottom).contains(&(y as usize))
                        {
                            pixel(x - r.left as u32, y - r.top as u32)
                        } else {
                            desktop(x, y)
                        }
                    })
                };
                match window {
                    Window::Rgba(bytes) => {
                        Some(sample(&|x, y| rgb(bytes, (r.right - r.left) as u32, x, y)))
                    }
                    Window::Surface(frame) => frame.sample(sample),
                    Window::Full => None,
                }
            }
            // Never map a decoder surface just for decorative blur.
            #[cfg(target_os = "linux")]
            crate::Pixels::Dma(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_slots_do_not_shift_when_only_the_panel_overlaps() {
        let panel = Overlay {
            view: [900, 600],
            rect: [200, 120, 340, 250],
            grid: [57, 42],
            radius: 18,
        };
        let mut cutouts = Cutouts {
            bar: None,
            panel: Some(panel),
            caption: None,
        };
        assert_eq!(cutouts.samples(), [None, Some(panel)]);
        cutouts.bar = Some(Overlay {
            grid: [0; 2],
            rect: [0, 12, 750, 50],
            ..panel
        });
        assert_eq!(cutouts.samples(), [None, Some(panel)]);
        cutouts.panel.as_mut().unwrap().grid = [0; 2];
        assert_eq!(cutouts.samples(), [None, None]);
        assert_eq!(cutouts.iter().count(), 2);
    }

    #[test]
    fn sample_only_the_intersection_and_leave_other_tiles_transparent() {
        let bar = Overlay {
            view: [900, 600],
            rect: [-100, 20, 200, 40],
            grid: [20, 4],
            radius: 16,
        };
        assert_eq!(bar.source(1366, 768), Some([0, 25, 152, 52]));
        let rgba = bar.sample(1366, 768, |x, y| {
            assert!(x < 152 && (25..77).contains(&y));
            [200, 120, 60]
        });
        for row in rgba.as_chunks::<80>().0 {
            assert_eq!(row[..40], [0; 40]);
            assert_eq!(row[40..], [200, 120, 60, 255].repeat(10));
        }
        assert_eq!(
            Overlay {
                rect: [900, 0, 9, 9],
                ..bar
            }
            .source(1366, 768),
            None
        );
        assert_eq!(bar.source(0, 768), None);
    }
}
