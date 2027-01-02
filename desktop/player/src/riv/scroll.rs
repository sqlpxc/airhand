//! A motion vector is only a hint. Verify a large, contiguous interior
//! against the actual preceding RGB before reusing a GPU texture.
use riv_hybrid::{Region, ScreenUpdate};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Scroll {
    pub dst: Region,
    pub source_y: usize,
}

impl Scroll {
    pub fn detect(screen: &ScreenUpdate<'_>) -> Option<Self> {
        let ((0, dy), old) = screen.motion? else {
            return None;
        };
        let (w, h) = (screen.size.width(), screen.size.height());
        let area = screen.regions.iter().map(|r| r.pixels()).sum::<usize>();
        if w * h < 1_000_000 || area * 4 < w * h * 3 || dy == 0 {
            return None;
        }
        // Leave gutters for fixed scrollbars. A caret, toolbar or an
        // unrelated edit breaks the run, even if just one channel changed.
        let margin = w / 32;
        let len = 3 * (w - margin * 2);
        let dy = isize::from(dy);
        let first = (-dy).max(0) as usize;
        let mut start = first;
        let mut best = 0..0;
        for y in first..h.saturating_sub(dy.max(0) as usize) {
            let p = (y * w + margin) * 3;
            let q = (y.checked_add_signed(dy)? * w + margin) * 3;
            if screen.rgb[p..p + len] != old[q..q + len] {
                start = y + 1;
            } else if y + 1 - start > best.len() {
                best = start..y + 1;
            }
        }
        if best.len() * 2 < h {
            return None;
        }
        Some(Self {
            source_y: best.start.checked_add_signed(dy)?,
            dst: Region {
                left: margin,
                right: w - margin,
                top: best.start,
                bottom: best.end,
            },
        })
    }

    pub fn borders(self, w: usize, h: usize) -> impl Iterator<Item = Region> {
        let r = self.dst;
        [
            Region {
                left: 0,
                right: w,
                top: 0,
                bottom: r.top,
            },
            Region {
                left: 0,
                right: r.left,
                ..r
            },
            Region {
                left: r.right,
                right: w,
                ..r
            },
            Region {
                left: 0,
                right: w,
                top: r.bottom,
                bottom: h,
            },
        ]
        .into_iter()
        .filter(|r| r.pixels() != 0)
    }
}
