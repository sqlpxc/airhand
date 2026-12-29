//! X11-only texture presentation. The overlay is always attached to our
//! input-transparent child before leaving NULL, never to a sink-owned toplevel.

use super::{Frame, GpuFrame, Pixels, gst};
use anyhow::{Context, Result, bail, ensure};
use gstreamer_app::{AppLeakyType, AppSrc};
use gstreamer_video::{VideoOverlay, prelude::*};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, Rectangle, Window,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;

fn x11_session() -> bool {
    std::env::var_os("DISPLAY").is_some()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var_os("XDG_SESSION_TYPE").is_none_or(|s| s == "x11")
        && std::env::var_os("GST_GL_WINDOW").is_none_or(|s| s == "x11")
}

pub fn available() -> bool {
    if gst::init().is_err() {
        return false;
    }
    x11_session()
        && ["glcolorconvert", "glimagesinkelement"]
            .iter()
            .all(|name| gst::ElementFactory::find(name).is_some())
}

// Even without WAYLAND_DISPLAY, GL may discover a Wayland socket. Never
// let a wl_surface backend interpret an XID as a pointer.
pub(super) fn display(producer: &gst::Element) -> Result<gst::Context> {
    let display = producer
        .context("gst.gl.GLDisplay")
        .context("missing GL display")?;
    let object = display.structure().get::<gst::Object>("gst.gl.GLDisplay")?;
    ensure!(object.type_().name() == "GstGLDisplayX11", "not X11 GL");
    Ok(display)
}

pub struct Presenter {
    sink: Sink,
    drawable: Arc<Drawable>,
}

#[derive(Clone)]
pub struct Sink(Arc<Shared>);

type Rect = (i16, i16, u16, u16);

#[derive(Default)]
struct Layout {
    rect: Option<Rect>,
    mask: crate::overlay::Cutouts,
    dirty: bool,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    // The UI only publishes the newest rectangle. Never hold this lock over
    // GL initialization, the first-frame wait, expose, or teardown to NULL.
    layout: Mutex<Layout>,
    wake: Condvar,
    child: Mutex<Option<Child>>,
}

struct Drawable {
    connection: RustConnection,
    root: Window,
    id: Window,
}

struct Child {
    drawable: Arc<Drawable>,
    shaped: bool,
    size: Option<(u16, u16)>,
    output: Option<Output>,
    source: Option<Weak<crate::Inbox>>,
}

impl Presenter {
    /// # Safety
    /// `parent` must be a live, non-root XID on the default X11 display.
    /// The caller must drop the presenter before destroying that window.
    #[allow(unsafe_code)]
    pub unsafe fn new(parent: isize) -> Result<Self> {
        // The decoder probes GStreamer and the GL factories off the UI thread.
        ensure!(x11_session(), "not an X11 session");
        let parent = Window::try_from(parent)?;
        let (connection, _) = x11rb::connect(None)?;
        let tree = connection.query_tree(parent)?.reply()?;
        ensure!(tree.root != parent, "refusing a root video window");
        let id = connection.generate_id()?;
        connection
            .create_window(
                0,
                id,
                parent,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )?
            .check()?;
        connection
            .shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, id, 0, 0, &[])?
            .check()?;
        let drawable = Arc::new(Drawable {
            connection,
            root: tree.root,
            id,
        });
        let shared = Arc::new(Shared {
            child: Mutex::new(Some(Child {
                drawable: drawable.clone(),
                shaped: false,
                size: None,
                output: None,
                source: None,
            })),
            ..Default::default()
        });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("airhand-x11-layout".into())
            .spawn(move || worker.run())?;
        Ok(Self {
            sink: Sink(shared),
            drawable,
        })
    }

    pub fn sink(&self) -> Sink {
        self.sink.clone()
    }

    pub fn place(&mut self, x: i32, y: i32, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 {
            self.hide();
            return Ok(());
        }
        self.sink.0.place(Some((
            i16::try_from(x)?,
            i16::try_from(y)?,
            u16::try_from(width)?,
            u16::try_from(height)?,
        )))
    }

    pub fn overlay(
        &mut self,
        mask: crate::overlay::Cutouts,
        _notify: Option<crate::overlay::Notify>,
    ) -> Result<()> {
        let shared = &self.sink.0;
        let mut layout = shared.layout.lock().unwrap();
        ensure!(!layout.closed, "X11 presenter closed");
        if layout.mask != mask {
            layout.mask = mask;
            layout.dirty = true;
            shared.wake.notify_one();
        }
        Ok(())
    }

    pub fn hide(&mut self) {
        // Hide even if the layout worker is waiting for the first GL
        // picture. The checked unmap before a CPU handoff is separate.
        if self.sink.0.place(None).is_ok()
            && let Ok(request) = self.drawable.connection.unmap_window(self.drawable.id)
        {
            request.ignore_error();
            let _ = self.drawable.connection.flush();
        }
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        let shared = &self.sink.0;
        shared.close();
        if let Ok(mut guard) = shared.child.try_lock()
            && guard.as_ref().is_none_or(|child| child.output.is_none())
        {
            guard.take();
            return;
        }
        // The parent can be destroyed immediately after this call. If X11
        // refuses the detach, wait for NULL rather than risk a stale XID.
        if let Err(e) = self.drawable.detach() {
            tracing::warn!("synchronously retiring X11 video child: {e:#}");
            shared
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
    }
}

impl Drawable {
    fn detach(&self) -> Result<()> {
        // Keep the drawable alive under a private, never-mapped parent until
        // the GL worker releases it. Both XIDs belong to this connection.
        let parking = self.connection.generate_id()?;
        let hidden = self.connection.create_window(
            0,
            parking,
            self.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )?;
        let unmap = self.connection.unmap_window(self.id)?;
        self.connection
            .reparent_window(self.id, parking, 0, 0)?
            .check()?;
        hidden.check()?;
        unmap.check()?;
        Ok(())
    }
}

impl Drop for Drawable {
    fn drop(&mut self) {
        let _ = self.connection.destroy_window(self.id);
        let _ = self.connection.flush();
    }
}

impl Shared {
    fn place(&self, rect: Option<Rect>) -> Result<()> {
        let mut layout = self.layout.lock().unwrap();
        ensure!(!layout.closed, "X11 presenter closed");
        layout.rect = rect;
        layout.dirty = true;
        self.wake.notify_one();
        Ok(())
    }

    fn close(&self) {
        self.layout.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.wake.notify_one();
    }

    fn closed(&self) -> bool {
        self.layout.lock().unwrap().closed
    }

    fn run(&self) {
        loop {
            let mut layout = self.layout.lock().unwrap();
            while !layout.closed && !layout.dirty {
                layout = self.wake.wait(layout).unwrap();
            }
            // Lock order is always child -> layout. Re-read the latest
            // rectangle after waiting for any in-flight GL operation.
            drop(layout);
            let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
            let Some(child) = guard.as_mut() else { return };
            let mut layout = self.layout.lock().unwrap();
            if layout.closed {
                drop(layout);
                guard.take();
                return;
            }
            let rect = layout.rect;
            let mask = layout.mask;
            layout.dirty = false;
            drop(layout);
            if let Err(e) = child.place(rect, mask, self) {
                tracing::warn!("X11 layout failed: {e:#}");
                let source = child.source.take().and_then(|s| s.upgrade());
                self.close();
                guard.take();
                // A static picture may have been accepted before layout.
                if let Some(source) = source {
                    source.presentation_failed(false);
                }
                return;
            }
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.output.is_some() {
            self.unmap();
            self.output.take();
        }
    }
}

impl Sink {
    /// Called on the decoder thread. Return the *same* frame for readback if
    /// sharing fails, including on the first and possibly only picture.
    pub fn submit(&self, mut frame: Frame) -> Result<(), Frame> {
        if !frame.active() {
            return Err(frame);
        }
        // Serialize fallback with a layout failure's checked unmap, even if
        // the worker has already marked the sink closed.
        let mut guard = self.0.child.lock().unwrap();
        if let Some(child) = guard.as_mut()
            && !self.0.closed()
        {
            if let Pixels::Gpu(texture) = &frame.pixels {
                match child.present(texture, &self.0) {
                    Ok(()) if self.0.closed() => return Err(frame),
                    Ok(()) => {
                        child.source = frame.ticket.as_deref().map(crate::Ticket::source);
                        if let Some(ticket) = frame.ticket.take() {
                            ticket.queued();
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        tracing::warn!("X11 GL presentation failed: {e:#}");
                        self.0.close();
                        guard.take();
                        return Err(frame);
                    }
                }
            }
            if child.output.is_some() {
                child.unmap();
                child.output.take();
                child.source = None;
            }
        }
        Err(frame)
    }
}

// Horizontal bands approximate the rounded hole in backing pixels. Center
// the request's origin so even a large unsigned X11 size fits signed offsets.
fn visible_bands(mask: crate::overlay::Overlay, width: u16, height: u16) -> Vec<Rectangle> {
    let [x, y, w, h] = mask.rect.map(i64::from);
    let (vw, vh) = (i64::from(width), i64::from(height));
    let r = i64::from(mask.radius).max(0).min(w.min(h).max(0) / 2);
    let mut bands = Vec::new();
    let mut emit = |left: i64, top: i64, right: i64, bottom: i64| {
        if left < right && top < bottom {
            bands.push(Rectangle {
                x: (left - vw / 2) as i16,
                y: (top - vh / 2) as i16,
                width: (right - left) as u16,
                height: (bottom - top) as u16,
            });
        }
    };
    let top = y.clamp(0, vh);
    let bottom = (y + h).clamp(top, vh);
    emit(0, 0, vw, top);
    let mut start = top;
    let mut previous = None;
    for row in top..bottom {
        let edge = (row - y).min(y + h - 1 - row);
        let inset = if edge < r {
            let dy = (r - edge) as f64 - 0.5;
            (r as f64 - ((r * r) as f64 - dy * dy).sqrt()).round() as i64
        } else {
            0
        };
        let span = ((x + inset).clamp(0, vw), (x + w - inset).clamp(0, vw));
        if let Some((left, right)) = previous
            && span != (left, right)
        {
            emit(0, start, left, row);
            emit(right, start, vw, row);
            start = row;
        }
        previous = Some(span);
    }
    if let Some((left, right)) = previous {
        emit(0, start, left, bottom);
        emit(right, start, vw, bottom);
    }
    emit(0, bottom, vw, vh);
    bands
}

impl Child {
    fn place(
        &mut self,
        rect: Option<Rect>,
        mask: crate::overlay::Cutouts,
        shared: &Shared,
    ) -> Result<()> {
        let Some((x, y, w, h)) = rect else {
            self.size = None;
            return Ok(());
        };
        let config = ConfigureWindowAux::new()
            .x(i32::from(x))
            .y(i32::from(y))
            .width(u32::from(w))
            .height(u32::from(h));
        self.drawable
            .connection
            .configure_window(self.drawable.id, &config)?
            .check()?;
        let connection = &self.drawable.connection;
        let id = self.drawable.id;
        let mut shaped = false;
        for cutout in mask
            .iter()
            .filter(|m| m.view == [i32::from(w), i32::from(h)])
        {
            connection
                .shape_rectangles(
                    if shaped { SO::INTERSECT } else { SO::SET },
                    SK::BOUNDING,
                    ClipOrdering::UNSORTED,
                    id,
                    (w / 2) as i16,
                    (h / 2) as i16,
                    &visible_bands(cutout, w, h),
                )?
                .check()?;
            shaped = true;
        }
        if !shaped && self.shaped {
            connection
                .shape_mask(SO::SET, SK::BOUNDING, id, 0, 0, x11rb::NONE)?
                .check()?;
        }
        self.shaped = shaped;
        self.size = Some((w, h));
        self.show(shared)
    }

    fn unmap(&self) {
        // GPUI uses a different X connection. A flush alone does not order
        // its first fallback paint after this unmap.
        if let Ok(request) = self.drawable.connection.unmap_window(self.drawable.id) {
            let _ = request.check();
        }
    }

    fn show(&self, shared: &Shared) -> Result<()> {
        if let (Some((w, h)), Some(output)) = (self.size, &self.output) {
            let overlay = output.sink.dynamic_cast_ref::<VideoOverlay>().unwrap();
            overlay.set_render_rectangle(0, 0, w.into(), h.into())?;
            // Order the map request with hide/drop on the same connection,
            // but never wait for a server reply with the UI mutex held.
            let layout = shared.layout.lock().unwrap();
            if layout.closed || layout.dirty {
                return Ok(());
            }
            let map = self.drawable.connection.map_window(self.drawable.id)?;
            drop(layout);
            map.check()?;
            overlay.expose();
        }
        Ok(())
    }

    fn present(&mut self, frame: &GpuFrame, shared: &Shared) -> Result<()> {
        if let Some(output) = &self.output
            && output.producer == frame.producer
        {
            return output.push(frame, false);
        }
        self.unmap();
        self.output.take();
        let output = Output::open(self.drawable.id, &frame.producer)?;
        output.push(frame, true)?;
        self.output = Some(output);
        self.show(shared)
    }
}

struct Output {
    pipeline: gst::Pipeline,
    producer: gst::Element,
    src: AppSrc,
    sink: gst::Element,
}

impl Output {
    fn open(id: Window, producer: &gst::Element) -> Result<Self> {
        let producer_display = display(producer)?;
        let value = producer.property_value("context");
        let mut shared = gst::Context::new("gst.gl.app_context", true);
        shared.get_mut().unwrap().structure_mut().set_value(
            "context",
            value
                .try_into_send_value::<gst::Object>()
                .map_err(|_| anyhow::anyhow!("invalid GL context"))?,
        );
        let src = AppSrc::builder()
            .format(gst::Format::Time)
            .is_live(true)
            .max_buffers(1)
            .leaky_type(AppLeakyType::Downstream)
            .build();
        let sink = gst::ElementFactory::make("glimagesinkelement")
            .property("sync", false)
            .property("async", false)
            .property("handle-events", false)
            .property("force-aspect-ratio", false)
            .build()?;
        let pipeline = gst::Pipeline::new();
        pipeline.add_many([src.upcast_ref(), &sink])?;
        src.link(&sink)?;
        pipeline.set_context(&producer_display);
        pipeline.set_context(&shared);
        // Fail closed if the sink did not inherit the X11 display context.
        display(&sink)?;
        let overlay = sink
            .dynamic_cast_ref::<VideoOverlay>()
            .context("GL sink has no video overlay")?;
        // SAFETY: confirmed X11 display, nonzero child created on this
        // display. Child access is serialized through teardown to NULL.
        #[allow(unsafe_code)]
        unsafe {
            overlay.set_window_handle(id as usize);
        }
        let output = Self {
            pipeline,
            producer: producer.clone(),
            src,
            sink,
        };
        output.pipeline.set_state(gst::State::Playing)?;
        Ok(output)
    }

    fn push(&self, frame: &GpuFrame, first: bool) -> Result<()> {
        self.src.push_sample(&frame.sample)?;
        let bus = self.pipeline.bus().context("missing GL sink bus")?;
        let start = Instant::now();
        loop {
            while let Some(msg) = bus.pop() {
                match msg.view() {
                    gst::MessageView::Error(e) => bail!("GL sink: {} ({:?})", e.error(), e.debug()),
                    gst::MessageView::Eos(_) => bail!("GL sink reached EOS"),
                    _ => (),
                }
            }
            if !first
                || self
                    .sink
                    .property::<gst::Structure>("stats")
                    .get::<u64>("rendered")?
                    > 0
            {
                return Ok(());
            }
            ensure!(
                start.elapsed() < Duration::from_millis(500),
                "GL sink timeout"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer_app::AppSink;
    use x11rb::protocol::xproto::{ImageFormat, MapState};

    #[test]
    fn layout_coalesces_and_closes_while_gl_is_busy() -> Result<()> {
        let shared = Arc::new(Shared::default());
        let gl = shared.child.lock().unwrap();
        let (done, completed) = std::sync::mpsc::channel();
        let ui = shared.clone();
        let thread = std::thread::spawn(move || {
            ui.place(Some((0, 0, 320, 240))).unwrap();
            ui.place(None).unwrap();
            ui.place(Some((1, 2, 160, 120))).unwrap();
            ui.close();
            let _ = done.send(());
        });
        let result = completed.recv_timeout(Duration::from_secs(2));
        drop(gl);
        thread.join().unwrap();
        result?;
        assert!(shared.place(None).is_err());
        let layout = shared.layout.lock().unwrap();
        assert!(layout.closed && layout.dirty);
        assert_eq!(layout.rect, Some((1, 2, 160, 120)));
        Ok(())
    }

    fn wait_for(mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
        let start = Instant::now();
        while !ready()? {
            ensure!(start.elapsed() < Duration::from_secs(2), "X11 timeout");
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    #[test]
    fn reject_cpu_memory_labeled_as_gl_and_non_x11_displays() {
        gst::init().unwrap();
        let producer = gst::Pipeline::new();
        let mut caps = super::super::gl_caps("RGBA");
        let fields = caps.get_mut().unwrap().structure_mut(0).unwrap();
        fields.set("width", 2i32);
        fields.set("height", 2i32);
        let cpu = gst::Buffer::from_mut_slice(vec![0u8; 16]);
        let sample = gst::Sample::builder().caps(&caps).buffer(&cpu).build();
        assert!(GpuFrame::wrap(sample, producer.upcast_ref(), 2, 2).is_err());
        let mut display_context = gst::Context::new("gst.gl.GLDisplay", true);
        display_context
            .get_mut()
            .unwrap()
            .structure_mut()
            .set("gst.gl.GLDisplay", gst::Pipeline::new());
        producer.set_context(&display_context);
        assert!(display(producer.upcast_ref()).is_err());
    }

    #[test]
    #[ignore = "run under isolated Xvfb with GST_GL_WINDOW=x11, AIRHAND_TEST_X11=1"]
    #[allow(unsafe_code)]
    fn gl_texture_embeds_and_falls_back() -> Result<()> {
        ensure!(std::env::var("AIRHAND_TEST_X11").as_deref() == Ok("1"));
        gst::init()?;
        let (x, screen) = x11rb::connect(None)?;
        let root = x.setup().roots[screen].root;
        let parent = x.generate_id()?;
        x.create_window(
            0,
            parent,
            root,
            0,
            0,
            640,
            480,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )?
        .check()?;
        x.map_window(parent)?.check()?;
        // SAFETY: isolated test-owned parent outlives the presenter.
        let mut presenter = unsafe { Presenter::new(parent as isize)? };
        let sink = presenter.sink();
        let id = x.query_tree(parent)?.reply()?.children[0];
        let shape = x.shape_get_rectangles(id, SK::INPUT)?.reply()?;
        assert!(shape.rectangles.is_empty());
        let producer = gst::parse::launch(
            "gltestsrc pattern=red num-buffers=1 ! video/x-raw(memory:GLMemory),width=320,height=240 \
             ! glcolorconvert ! video/x-raw(memory:GLMemory),format=NV12 \
             ! glcolorconvert name=convert ! video/x-raw(memory:GLMemory),format=RGBA,texture-target=2D \
             ! appsink name=sink sync=false async=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let gl = producer.by_name("convert").unwrap();
        let source = producer
            .by_name("sink")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        producer.set_state(gst::State::Playing)?;
        let sample = source
            .try_pull_sample(gst::ClockTime::from_seconds(2))
            .unwrap();
        let make = || GpuFrame::wrap(sample.clone(), &gl, 320, 240);
        assert!(sink.submit(make()?).is_ok());
        assert_eq!(
            x.get_window_attributes(id)?.reply()?.map_state,
            MapState::UNMAPPED
        );
        presenter.place(12, 24, 320, 240)?;
        let visible = || -> Result<bool> {
            Ok(x.get_window_attributes(id)?.reply()?.map_state == MapState::VIEWABLE)
        };
        wait_for(visible)?;
        wait_for(|| {
            let pixel = x
                .get_image(ImageFormat::Z_PIXMAP, id, 140, 100, 1, 1, u32::MAX)?
                .reply()?;
            Ok(pixel.data[2] > 220 && pixel.data[0] < 30)
        })?;
        for window in x.query_tree(root)?.reply()?.children {
            if window != parent {
                assert_ne!(
                    x.get_window_attributes(window)?.reply()?.map_state,
                    MapState::VIEWABLE
                );
            }
        }
        presenter.place(20, 30, 160, 120)?;
        assert!(sink.submit(make()?).is_ok());
        wait_for(|| {
            let geometry = x.get_geometry(id)?.reply()?;
            Ok((geometry.width, geometry.height) == (160, 120))
        })?;
        presenter.hide();
        wait_for(|| Ok(!visible()?))?;
        presenter.place(0, 0, 160, 120)?;
        wait_for(visible)?;
        assert!(sink.submit(Frame::rgba(1, 1, vec![0; 4])).is_err());
        assert_eq!(
            x.get_window_attributes(id)?.reply()?.map_state,
            MapState::UNMAPPED
        );
        assert!(sink.submit(make()?).is_ok());
        wait_for(visible)?;
        drop(presenter);
        wait_for(|| Ok(!x.query_tree(parent)?.reply()?.children.contains(&id)))?;
        x.destroy_window(parent)?.check()?;
        let fallback = sink.submit(make()?).unwrap_err();
        producer.set_state(gst::State::Null)?;
        assert!(fallback.into_rgba()?[0] > 220);
        Ok(())
    }
}
