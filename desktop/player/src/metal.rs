//! AppKit owns layout; a single Metal worker consumes the latest decoded frame.

use crate::{
    Frame, Pixels,
    macos::GpuFrame,
    redisplay::Inbox,
    riv::{Desktop, Overlay, Revision},
};
use anyhow::{Context, Result};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::time::Instant;

unsafe extern "C" {
    fn ah_player_metal_open(parent: *mut c_void) -> *mut c_void;
    fn ah_player_metal_retain(surface: *mut c_void) -> *mut c_void;
    fn ah_player_metal_place(surface: *mut c_void, x: i32, y: i32, width: u32, height: u32) -> u64;
    fn ah_player_metal_overlay(surface: *mut c_void, rects: *const i32, count: usize) -> bool;
    fn ah_player_metal_hide(surface: *mut c_void);
    fn ah_player_metal_prepare(surface: *mut c_void, shader: *const u8, len: usize) -> bool;
    fn ah_player_metal_draw(
        surface: *mut c_void,
        generation: u64,
        base: *const Layer,
        window: *const Layer,
        patches: *const [u32; 4],
        count: usize,
    ) -> bool;
    fn ah_player_metal_close(surface: *mut c_void);
}

// AHLayer in metal.m. Only the render thread borrows the frame's storage.
#[repr(C)]
struct Layer {
    rect: [u32; 4],
    rgba: *const u8,
    nv12: *const GpuFrame,
}

fn valid_desktop(d: &Desktop, w: u32, h: u32) -> bool {
    if (w as usize, h as usize) != (d.size.width(), d.size.height())
        || d.background.len() != (w * h * 4) as usize
    {
        return false;
    }
    let Some((r, window)) = &d.video else {
        return true;
    };
    if r.left >= r.right || r.top >= r.bottom || r.right > w as usize || r.bottom > h as usize {
        return false;
    }
    match window {
        Overlay::Surface(image) => {
            image.size() == ((r.right - r.left) as u32, (r.bottom - r.top) as u32)
        }
        Overlay::Rgba(bytes) => bytes.len() == r.pixels() * 4,
        Overlay::Full => false,
    }
}

/// A decoder-side handle. Clones never retain the view or the Metal resources.
#[derive(Clone)]
pub struct Sink(Arc<Inbox>);

impl Sink {
    /// Replace any waiting frame, or give the original frame back to the UI
    /// fallback. In particular, layout needs the first picture's dimensions
    /// before it can place the layer, even if Metal is already prepared.
    pub fn submit(&self, frame: Frame) -> Result<(), Frame> {
        let (width, height) = (frame.width, frame.height);
        if !frame.active() || !crate::valid_size(width, height) {
            return Err(frame);
        }
        let valid = match &frame.pixels {
            Pixels::Cpu(bytes) => bytes.len() == (width * height * 4) as usize,
            Pixels::Gpu(image) => image.size() == (width, height),
            Pixels::Desktop(d) => valid_desktop(d, width, height),
        };
        if !valid {
            return Err(frame);
        }
        self.0.submit(frame)
    }
}

/// The non-Send view attachment, owned and dropped on the AppKit main thread.
pub struct Presenter {
    surface: NonNull<c_void>,
    inbox: Arc<Inbox>,
}

impl Presenter {
    /// # Safety
    /// Call on the AppKit main thread with a live, layer-backed NSView pointer.
    /// The native attachment keeps only a weak reference to the view.
    pub unsafe fn new(parent: isize) -> Result<Self> {
        // SAFETY: The caller supplies the NSView; open returns a retained handle.
        let surface = NonNull::new(unsafe { ah_player_metal_open(parent as *mut c_void) })
            .context("cannot attach Metal to the content view")?;
        let presenter = Self {
            surface,
            inbox: Arc::default(),
        };
        // SAFETY: The worker needs its own +1 until any in-flight draw finishes.
        let worker = Worker {
            surface: NonNull::new(unsafe { ah_player_metal_retain(surface.as_ptr()) })
                .context("cannot retain Metal surface")?,
            inbox: presenter.inbox.clone(),
        };
        std::thread::Builder::new()
            .name("airhand-metal".into())
            .spawn(move || worker.run())?;
        Ok(presenter)
    }

    /// Set the video rectangle in backing pixels from the view's top-left.
    pub fn place(&mut self, x: i32, y: i32, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 {
            self.hide();
            return Ok(());
        }
        // SAFETY: Presenter holds the main-thread reference for this call.
        let generation =
            unsafe { ah_player_metal_place(self.surface.as_ptr(), x, y, width, height) };
        if !self.inbox.set_generation(generation) {
            self.hide();
            anyhow::bail!("Metal surface unavailable");
        }
        Ok(())
    }

    pub fn overlay(
        &mut self,
        mask: crate::overlay::Cutouts,
        _notify: Option<crate::overlay::Notify>,
    ) -> Result<()> {
        let mut rects = [[0i32; 5]; 3];
        let mut count = 0;
        for m in mask.iter() {
            let [x, y, w, h] = m.rect;
            rects[count] = [x, y, w, h, m.radius];
            count += 1;
        }
        // SAFETY: a synchronous main-thread call; each rect has five i32s.
        if !unsafe { ah_player_metal_overlay(self.surface.as_ptr(), rects.as_ptr().cast(), count) }
        {
            anyhow::bail!("Metal overlay surface unavailable");
        }
        Ok(())
    }

    pub fn hide(&mut self) {
        self.inbox.set_generation(0);
        // SAFETY: Only the main-thread owner changes the layer hierarchy.
        unsafe { ah_player_metal_hide(self.surface.as_ptr()) };
    }

    pub fn sink(&self) -> Sink {
        Sink(self.inbox.clone())
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.inbox.close();
        // SAFETY: Detach synchronously, without joining a potentially blocked GPU.
        unsafe { ah_player_metal_close(self.surface.as_ptr()) };
    }
}

struct Worker {
    surface: NonNull<c_void>,
    inbox: Arc<Inbox>,
}

#[derive(Default)]
struct Upload {
    // Unlike the mailbox, this tracks what actually reached the texture.
    // Never keep a second RGBA canvas alive just for cache identity.
    revision: Option<Arc<Revision>>,
    patches: Vec<[u32; 4]>,
}

impl Upload {
    fn draw(&mut self, surface: NonNull<c_void>, generation: u64, frame: &Frame) -> bool {
        let full = [0, 0, frame.width, frame.height];
        let mut base = Layer {
            rect: full,
            rgba: ptr::null(),
            nv12: ptr::null(),
        };
        let mut window = None;
        self.patches.clear();
        match &frame.pixels {
            Pixels::Gpu(image) => base.nv12 = image,
            Pixels::Cpu(bytes) => {
                base.rgba = bytes.as_ptr();
                self.patches.push(full);
            }
            Pixels::Desktop(d) => {
                base.rgba = d.background.as_ptr();
                match self
                    .revision
                    .as_ref()
                    .and_then(|cached| d.revision.patches(cached))
                {
                    None => self.patches.push(full),
                    Some(regions) => self.patches.extend(regions.iter().map(|r| {
                        [
                            r.left as u32,
                            r.top as u32,
                            (r.right - r.left) as u32,
                            (r.bottom - r.top) as u32,
                        ]
                    })),
                }
                if let Some((r, overlay)) = &d.video {
                    let (rgba, nv12) = match overlay {
                        Overlay::Surface(image) => (ptr::null(), ptr::from_ref(image)),
                        Overlay::Rgba(bytes) => (bytes.as_ptr(), ptr::null()),
                        Overlay::Full => return false,
                    };
                    window = Some(Layer {
                        rect: [
                            r.left as u32,
                            r.top as u32,
                            (r.right - r.left) as u32,
                            (r.bottom - r.top) as u32,
                        ],
                        rgba,
                        nv12,
                    });
                }
            }
        };
        // SAFETY: submit validated both layers. The bridge checks patch
        // bounds and waits for completion before releasing the Metal views.
        let drawn = unsafe {
            ah_player_metal_draw(
                surface.as_ptr(),
                generation,
                &base,
                window.as_ref().map_or(ptr::null(), ptr::from_ref),
                self.patches.as_ptr(),
                self.patches.len(),
            )
        };
        if drawn {
            match &frame.pixels {
                Pixels::Desktop(d) => self.revision = Some(d.revision.clone()),
                Pixels::Cpu(_) => self.revision = None,
                Pixels::Gpu(_) => {} // NV12 does not replace the upload texture.
            }
        }
        drawn
    }
}

// SAFETY: Only this worker uses the queue, pipelines and texture cache. The
// bridge confines NSView and layer-tree changes to the main thread.
unsafe impl Send for Worker {}

impl Worker {
    fn run(self) {
        let shader = include_bytes!("metal/video.metal");
        let surface = self.surface.as_ptr();
        // SAFETY: The worker holds a +1 reference and shader is static.
        if !unsafe { ah_player_metal_prepare(surface, shader.as_ptr(), shader.len()) } {
            return;
        }
        self.inbox.ready();
        let mut upload = Upload::default();
        while let Some((generation, mut picture)) = self.inbox.recv() {
            if !picture.active() {
                continue;
            }
            let frame = &mut picture.frame;
            let start = Instant::now();
            let drawn = upload.draw(self.surface, generation, frame);
            let end = Instant::now();
            if !drawn {
                self.inbox.close();
                picture.failed();
                break;
            }
            if let Some(ticket) = frame.ticket.take() {
                ticket.presented(start, start, end, frame.is_gpu());
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // On rendering failure, expose the UI fallback even without another layout.
        self.inbox.close();
        // SAFETY: Consume the worker's reference; detach is dispatched to AppKit.
        unsafe { ah_player_metal_close(self.surface.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(red: u8) -> Frame {
        Frame::rgba(1, 1, vec![red, 0, 0, 255])
    }

    #[test]
    fn first_picture_bootstraps_layout_even_if_metal_is_already_ready() {
        fn check_sink<T: Send + Sync + Clone>() {}
        check_sink::<Sink>();
        let sink = Sink(Arc::default());
        sink.0.ready();
        let first = sink.submit(frame(1)).unwrap_err();
        assert_eq!((first.width, first.height), (1, 1));
        assert_eq!(first.into_rgba().unwrap(), [1, 0, 0, 255]);
        assert!(sink.0.set_generation(1));
        assert!(sink.submit(frame(2)).is_ok());
    }

    #[test]
    fn malformed_frames_never_reach_metal() {
        let sink = Sink(Arc::default());
        sink.0.ready();
        assert!(sink.0.set_generation(1));
        assert!(sink.submit(Frame::rgba(1, 1, vec![1, 0, 0])).is_err());
        let mut oversized = frame(2);
        oversized.width = u32::MAX;
        oversized.height = u32::MAX;
        assert!(sink.submit(oversized).is_err());
    }
}
