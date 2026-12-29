//! One desynchronized, input-transparent video child underneath the GPUI
//! window. Only GPUI commits the parent. A sink cannot keep the connection
//! alive after the window has retired its presenter.
use crate::{Frame, Pixels, linux::DmaFrame};
use anyhow::{Context, Result, bail, ensure};
use gstreamer_allocators::DmaBufMemory;
use raw_window_handle::{WaylandDisplayHandle, WaylandWindowHandle};
use rustix::fs::{MemfdFlags, memfd_create};
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_callback,
    wl_compositor::WlCompositor,
    wl_region::WlRegion,
    wl_registry,
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1 as params, zwp_linux_dmabuf_v1 as dmabuf,
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

const NV12: u32 = u32::from_le_bytes(*b"NV12");
const MAX_BUFFERS: usize = 3;

pub(crate) struct Plane {
    fd: RawFd,
    offset: u32,
    stride: u32,
}

fn plane_span(start: usize, stride: i32, width: u32, rows: u32) -> Result<std::ops::Range<usize>> {
    let stride = u32::try_from(stride)?;
    ensure!(stride >= width, "short NV12 stride");
    let bytes = stride.checked_mul(rows).context("plane overflow")?;
    Ok(start
        ..start
            .checked_add(bytes as usize)
            .context("plane overflow")?)
}

// Only full, linear, even-sized NV12 images. Resolve each plane within a
// single GstMemory: an offset in a multi-fd GstBuffer is not an fd offset.
pub(crate) fn planes(frame: &DmaFrame) -> Result<[Plane; 2]> {
    let buffer = frame.sample.buffer().context("missing DMA-BUF")?;
    let meta = buffer
        .meta::<gstreamer_video::VideoMeta>()
        .context("missing VideoMeta")?;
    let (w, h) = (meta.width(), meta.height());
    ensure!(
        w.is_multiple_of(2) && h.is_multiple_of(2) && crate::valid_size(w, h),
        "invalid NV12 size"
    );
    let plane = |i: usize, rows: u32| -> Result<Plane> {
        let span = plane_span(meta.offset()[i], meta.stride()[i], w, rows)?;
        let bytes = u32::try_from(span.len())?;
        let (range, skip) = buffer.find_memory(span).context("short NV12 plane")?;
        ensure!(range.len() == 1, "split NV12 plane");
        let memory = buffer.peek_memory(range.start);
        let fd = memory
            .downcast_memory_ref::<DmaBufMemory>()
            .context("not a DMA-BUF")?
            .fd();
        let offset = u32::try_from(
            memory
                .offset()
                .checked_add(skip)
                .context("offset overflow")?,
        )?;
        ensure!(
            fd >= 0 && offset.checked_add(bytes).is_some(),
            "invalid plane"
        );
        Ok(Plane {
            fd,
            offset,
            stride: meta.stride()[i] as u32,
        })
    };
    Ok([plane(0, h)?, plane(1, h / 2)?])
}

#[derive(Default)]
struct State {
    linear_nv12: bool,
    xbgr: bool,
    request: Option<params::ZwpLinuxBufferParamsV1>,
    imported: Option<Option<WlBuffer>>,
    layout: u64,
    applied: u64,
    busy: Vec<Buffer>,
    free: Vec<Buffer>,
}

impl State {
    // The UI can retire a surface while the decoder waits outside the
    // mutex. Own both ends of the import here, not on the worker's stack.
    fn cancel_import(&mut self) {
        if let Some(request) = self.request.take() {
            request.destroy();
        }
        if let Some(Some(buffer)) = self.imported.take() {
            buffer.destroy();
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel_import();
    }
}

struct Buffer {
    proxy: WlBuffer,
    storage: Storage,
}

enum Storage {
    // Keep the decoder's pool lease until wl_buffer.release, not just
    // until wl_surface.commit. An fd alone cannot prevent pool reuse.
    Dma { _lease: DmaFrame },
    Shm { file: File, size: (u32, u32) },
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

impl Dispatch<WlBuffer, ()> for State {
    fn event(
        s: &mut Self,
        b: &WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(i) = s.busy.iter().position(|item| item.proxy == *b) {
            let item = s.busy.swap_remove(i);
            if matches!(item.storage, Storage::Shm { .. }) {
                s.free.push(item);
            }
        }
    }
}

impl Dispatch<WlShm, ()> for State {
    fn event(
        s: &mut Self,
        _: &WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format {
            format: WEnum::Value(wl_shm::Format::Xbgr8888),
        } = event
        {
            s.xbgr = true;
        }
    }
}

impl Dispatch<dmabuf::ZwpLinuxDmabufV1, ()> for State {
    fn event(
        s: &mut Self,
        _: &dmabuf::ZwpLinuxDmabufV1,
        event: dmabuf::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let dmabuf::Event::Modifier {
            format: NV12,
            modifier_hi: 0,
            modifier_lo: 0,
        } = event
        {
            s.linear_nv12 = true;
        }
    }
}

impl Dispatch<params::ZwpLinuxBufferParamsV1, ()> for State {
    fn event(
        s: &mut Self,
        request: &params::ZwpLinuxBufferParamsV1,
        event: params::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if s.request.as_ref() != Some(request) {
            if let params::Event::Created { buffer } = event {
                buffer.destroy();
            }
            return;
        }
        s.request.take();
        request.destroy();
        s.imported = Some(match event {
            params::Event::Created { buffer } => Some(buffer),
            _ => None,
        });
    }
    event_created_child!(State, params::ZwpLinuxBufferParamsV1, [
        params::EVT_CREATED_OPCODE => (WlBuffer, ())
    ]);
}

impl Dispatch<wl_callback::WlCallback, u64> for State {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        layout: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if s.layout == *layout {
            s.applied = *layout;
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore WlSubcompositor);
delegate_noop!(State: ignore WlSubsurface);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);
delegate_noop!(State: ignore WlShmPool);

struct Layer {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    shm: WlShm,
    dma: Option<dmabuf::ZwpLinuxDmabufV1>,
    parent: WlSurface,
    surface: WlSurface,
    child: WlSubsurface,
    viewport: WpViewport,
    rect: Option<[i32; 4]>,
    first: Option<Buffer>,
    synced: bool,
    retired: bool,
    import_failed: bool,
}

impl Layer {
    fn import(&mut self, frame: &DmaFrame, w: u32, h: u32) -> Result<()> {
        ensure!(
            self.state.request.is_none() && self.state.imported.is_none(),
            "import busy"
        );
        let dma = self.dma.as_ref().context("no DMA-BUF importer")?;
        let layout = planes(frame)?;
        let params = dma.create_params(&self.queue.handle(), ());
        for (i, plane) in layout.into_iter().enumerate() {
            // SAFETY: the validated memory and its fd belong to the sample
            // borrowed throughout this call. libwayland duplicates the fd.
            let fd = unsafe { BorrowedFd::borrow_raw(plane.fd) };
            params.add(fd, i as u32, plane.offset, plane.stride, 0, 0);
        }
        // Never create_immed: rejection must not disconnect GPUI's display.
        params.create(w as i32, h as i32, NV12, params::Flags::empty());
        self.state.request = Some(params);
        let _ = self.conn.flush();
        Ok(())
    }

    fn upload(&mut self, rgba: &[u8], w: u32, h: u32) -> Result<Buffer> {
        ensure!(
            crate::valid_size(w, h) && rgba.len() == (w * h * 4) as usize,
            "invalid RGBA"
        );
        self.state
            .free
            .retain(|item| matches!(item.storage, Storage::Shm {size, ..} if size == (w,h)));
        let item = if let Some(item) = self.state.free.pop() {
            item
        } else {
            let bytes = i32::try_from(rgba.len())?;
            let file = File::from(memfd_create("airhand-video", MemfdFlags::CLOEXEC)?);
            file.set_len(bytes as u64)?;
            let qh = self.queue.handle();
            let pool = self.shm.create_pool(file.as_fd(), bytes, &qh, ());
            let format = if self.state.xbgr {
                wl_shm::Format::Xbgr8888
            } else {
                wl_shm::Format::Xrgb8888
            };
            let proxy = pool.create_buffer(0, w as i32, h as i32, (w * 4) as i32, format, &qh, ());
            pool.destroy();
            Buffer {
                proxy,
                storage: Storage::Shm { file, size: (w, h) },
            }
        };
        let Storage::Shm { file, .. } = &item.storage else {
            unreachable!()
        };
        if self.state.xbgr {
            file.write_all_at(rgba, 0)?;
        } else {
            let mut bgra = rgba.to_vec();
            for px in bgra.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
            file.write_all_at(&bgra, 0)?;
        }
        Ok(item)
    }

    fn dispatch(&mut self) -> Result<()> {
        self.queue.dispatch_pending(&mut self.state)?;
        ensure!(
            self.conn.backend().last_error().is_none(),
            "Wayland disconnected"
        );
        if !self.retired && self.synced && self.state.applied == self.state.layout {
            self.child.set_desync();
            self.synced = false;
            let _ = self.conn.flush();
        }
        Ok(())
    }

    fn attach(&mut self, buffer: Buffer) {
        if self.rect.is_none() {
            // No unscaled or misplaced first frame may escape the window.
            self.first = Some(buffer);
            return;
        }
        self.surface.attach(Some(&buffer.proxy), 0, 0);
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
        self.state.busy.push(buffer);
        let _ = self.conn.flush();
    }

    fn retire(&mut self) {
        self.retired = true;
        self.state.cancel_import();
        self.first = None;
        self.viewport.destroy();
        self.child.destroy();
        self.surface.destroy();
        // The compositor can still be scanning out the last buffer. A
        // decoder may immediately reuse the surface if we drop its sample.
        self.state
            .busy
            .retain(|b| matches!(b.storage, Storage::Dma { .. }));
        self.state.free.clear();
        if let Some(dma) = &self.dma {
            dma.destroy();
        }
        let _ = self.conn.flush();
    }
}

pub struct Presenter {
    layer: Arc<Mutex<Option<Layer>>>,
    pub dma: bool,
    driven: bool,
}

#[derive(Clone)]
pub struct Sink(Arc<Mutex<Option<Layer>>>);

/// Run on the application thread. No render/GPUI entity update is needed.
/// A retired layer keeps only the queue and outstanding DMA leases until
/// release. A sink alone can never retain a live foreign display.
pub struct Driver(Arc<Mutex<Option<Layer>>>);

impl Driver {
    pub fn tick(&self) -> Option<Duration> {
        let mut guard = self.0.lock().unwrap();
        let layer = guard.as_mut()?;
        if layer.dispatch().is_err() || (layer.retired && layer.state.busy.is_empty()) {
            guard.take();
            return None;
        }
        Some(Duration::from_millis(if layer.synced {
            8
        } else if layer.dma.is_some() {
            30
        } else {
            250
        }))
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(mut layer) = self.0.lock().unwrap().take()
            && !layer.retired
        {
            layer.retire();
        }
    }
}

impl Presenter {
    /// # Safety
    /// Both handles must come from one live GPUI window. The presenter
    /// must be dropped before its display is disconnected.
    pub unsafe fn new(display: WaylandDisplayHandle, window: WaylandWindowHandle) -> Result<Self> {
        ensure!(cfg!(target_endian = "little"), "unsupported byte order");
        // SAFETY: the caller guarantees the lifetime and pairing. This
        // connection uses its own queue and never commits the parent.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast())? };
        let parent = WlSurface::from_id(&conn, id)?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let sub: WlSubcompositor = globals.bind(&qh, 1..=1, ())?;
        let scaler: WpViewporter = globals.bind(&qh, 1..=1, ())?;
        let compositor: WlCompositor = globals.bind(&qh, 4..=4, ())?;
        let shm = globals.bind(&qh, 1..=1, ())?;
        let dma = globals.bind(&qh, 3..=3, ()).ok();
        globals.destroy();
        let surface = compositor.create_surface(&qh, ());
        let empty = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&empty));
        empty.destroy();
        let child = sub.get_subsurface(&surface, &parent, &qh, ());
        child.place_below(&parent);
        let viewport = scaler.get_viewport(&surface, &qh, ());
        scaler.destroy();
        sub.destroy();
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        let supported = state.linear_nv12;
        let layer = Layer {
            conn,
            queue,
            state,
            shm,
            dma,
            parent,
            surface,
            child,
            viewport,
            rect: None,
            first: None,
            synced: false,
            retired: false,
            import_failed: false,
        };
        Ok(Self {
            layer: Arc::new(Mutex::new(Some(layer))),
            dma: supported,
            driven: false,
        })
    }

    pub fn sink(&self) -> Sink {
        Sink(self.layer.clone())
    }

    pub fn take_driver(&mut self) -> Option<Driver> {
        (!std::mem::replace(&mut self.driven, true)).then(|| Driver(self.layer.clone()))
    }

    pub fn place(&mut self, rect: [i32; 4]) -> bool {
        let mut guard = self.layer.lock().unwrap();
        let Some(layer) = guard.as_mut() else {
            return false;
        };
        if layer.rect != Some(rect) {
            let [x, y, w, h] = rect;
            if w <= 0 || h <= 0 {
                return false;
            }
            // Order stacking, position, viewport and contents against the
            // next GPUI parent commit. Only then resume independent commits.
            layer.child.set_sync();
            layer.synced = true;
            layer.state.layout = layer.state.layout.wrapping_add(1);
            layer
                .parent
                .frame(&layer.queue.handle(), layer.state.layout);
            layer.child.set_position(x, y);
            layer.viewport.set_destination(w, h);
            layer.rect = Some(rect);
            if let Some(buffer) = layer.first.take() {
                layer.attach(buffer);
            } else {
                layer.surface.commit();
                let _ = layer.conn.flush();
            }
        }
        true
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        let mut guard = self.layer.lock().unwrap();
        if let Some(layer) = guard.as_mut() {
            layer.retire();
            if !self.driven || layer.state.busy.is_empty() {
                guard.take();
            }
        }
    }
}

impl Sink {
    fn try_submit(&self, frame: &Frame) -> Result<()> {
        let mut guard = self.0.lock().unwrap();
        let layer = guard.as_mut().context("retired")?;
        ensure!(!layer.retired, "retired");
        layer.dispatch()?;
        // Backpressure is transient. Pass this very frame to GPUI and
        // try native output again when a slot is released.
        ensure!(layer.state.busy.len() < MAX_BUFFERS, "compositor busy");
        let (w, h) = (frame.width, frame.height);
        match &frame.pixels {
            Pixels::Cpu(rgba) => {
                let buffer = layer.upload(rgba, w, h)?;
                layer.attach(buffer);
            }
            Pixels::Gpu(_) => bail!("unexpected GL texture on Wayland"),
            Pixels::Dma(dma) => {
                ensure!(!layer.import_failed, "import disabled");
                layer.import(dma, w, h)?;
                drop(guard);
                // Only one picture is submitted at a time on the decoder
                // worker. Never hold the layout lock across a compositor
                // reply, read GPUI events, or wait for another video frame.
                let until = Instant::now() + Duration::from_millis(40);
                loop {
                    let mut guard = self.0.lock().unwrap();
                    let layer = guard
                        .as_mut()
                        .filter(|s| !s.retired)
                        .context("retired during import")?;
                    layer.dispatch()?;
                    if let Some(reply) = layer.state.imported.take() {
                        let Some(proxy) = reply else {
                            layer.import_failed = true;
                            bail!("compositor rejected NV12");
                        };
                        layer.attach(Buffer {
                            proxy,
                            storage: Storage::Dma {
                                _lease: dma.clone(),
                            },
                        });
                        break;
                    }
                    if Instant::now() >= until {
                        layer.import_failed = true;
                        layer.state.cancel_import();
                        bail!("no DMA-BUF import reply");
                    }
                    drop(guard);
                    std::thread::sleep(Duration::from_micros(250));
                }
            }
        }
        Ok(())
    }

    pub fn submit(&self, mut frame: Frame) -> Result<(), Frame> {
        if !frame.active() || self.try_submit(&frame).is_err() {
            return Err(frame);
        }
        if let Some(ticket) = frame.ticket.take() {
            ticket.queued();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_plane_span_includes_padding_and_rejects_overflow() {
        assert_eq!(plane_span(4, 8, 6, 2).unwrap(), 4..20);
        assert!(plane_span(0, -4, 4, 2).is_err());
        assert!(plane_span(0, 2, 4, 2).is_err());
        assert!(plane_span(usize::MAX - 4, 4, 4, 2).is_err());
        assert!(plane_span(0, i32::MAX, 4, 3).is_err());
    }

    #[test]
    fn retired_sink_returns_the_exact_first_frame_for_readback() {
        let sink = Sink(Arc::new(Mutex::new(None)));
        let rgba = vec![11u8; 16];
        let ptr = rgba.as_ptr();
        let frame = Frame::from_rgba(2, 2, rgba).unwrap();
        let pixels = sink.submit(frame).unwrap_err().into_rgba().unwrap();
        assert_eq!(ptr, pixels.as_ptr());
    }
}
