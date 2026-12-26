//! Linux 控制端原生画面：GStreamer VA-API 硬解，Wayland 下由 gtkwaylandsink 把 DMABuf
//! 直接挂到 Wayland 子表面（compositor 零拷贝缩放合成），X11 回退到 gtkglsink 画进 GTK 叠层。
//!
//! 和 macOS 的 `surface.rs` 是同一层接口：WebView 保持在上层接收输入，页面在原生画面区域
//! 透明（见 `src/styles.css` 的 `.metal-ready` 规则），下面垫一层 `GtkOverlay`：
//! 主 child 是黑底的 `GtkFixed`，sink 的 GtkWidget 按 `VideoRect` 摆在里面；
//! WebView 作为 overlay child 盖在上面。所有 GTK 操作都在主线程；解码线程只管向 appsrc
//! 推数据，显示线程只等帧到达 sink 并统计。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

use airhand_proto::session::Codec;
use glib::translate::FromGlibPtrNone;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gst::prelude::*;
use gtk::glib::prelude::Cast as _;
use gtk::prelude::{
    BoxExt, ContainerExt, CssProviderExt, EventBoxExt, FixedExt, OverlayExt, StyleContextExt,
    WidgetExt,
};
use tauri::{AppHandle, Manager};
use webkit2gtk::WebViewExt as _;

use super::sample;
use super::{Config, Decoder as NativeDecoder, Picture, Renderer, VideoRect};

/// PTS 的步长（纳秒）：每帧递增 1ms，把帧序号编进 PTS，sink pad probe 靠它配对推入时间。
const PTS_STEP_NS: u64 = 1_000_000;
const BACKDROP_CLASS: &str = "airhand-native-backdrop";

static GST_READY: LazyLock<bool> = LazyLock::new(|| gst::init().is_ok());

fn ensure_gst() -> bool {
    *GST_READY
}

/// gtkwaylandsink 创建的是挂在 GTK 顶层表面之上的 Wayland 子表面，会把所有和视频矩形
/// 重叠的 DOM 浮层（顶部工具栏的画质/音频/设置菜单等）压在下面。这里在 GStreamer
/// 创建窗口子表面后调用 `wl_subsurface.place_below(subsurface, parent)`，把它放到
/// GTK 表面下面；页面把视频矩形留透明，菜单/光标等 DOM 浮层就画在视频上面。
/// `place_below` 是父表面的双缓冲状态，父表面下一次 commit 生效（页面进入 metal-ready
/// 时会重绘提交；管线就绪后也主动 queue_draw 一次）。
mod wayland_below {
    use std::ffi::{CString, c_void};
    use std::sync::OnceLock;

    type NewInSurface = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type GetSubsurface = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
    type MarshalFlags =
        unsafe extern "C" fn(*mut c_void, u32, *const c_void, u32, u32, ...) -> *mut c_void;

    struct Api {
        new_in_surface: NewInSurface,
        get_subsurface: GetSubsurface,
        marshal_flags: MarshalFlags,
    }

    static API: OnceLock<Option<Api>> = OnceLock::new();

    fn symbol(lib: &str, name: &str) -> Option<*mut c_void> {
        let lib = CString::new(lib).ok()?;
        let name = CString::new(name).ok()?;
        unsafe {
            let mut handle = libc::dlopen(lib.as_ptr(), libc::RTLD_LAZY | libc::RTLD_NOLOAD);
            if handle.is_null() {
                handle = libc::dlopen(lib.as_ptr(), libc::RTLD_LAZY);
            }
            if handle.is_null() {
                return None;
            }
            let ptr = libc::dlsym(handle, name.as_ptr());
            (!ptr.is_null()).then_some(ptr)
        }
    }

    fn api() -> Option<&'static Api> {
        API.get_or_init(|| {
            let new_in_surface = symbol("libgstwayland-1.0.so.0", "gst_wl_window_new_in_surface")?;
            let get_subsurface = symbol("libgstwayland-1.0.so.0", "gst_wl_window_get_subsurface")?;
            let marshal_flags = symbol("libwayland-client.so.0", "wl_proxy_marshal_flags")?;
            Some(unsafe {
                Api {
                    new_in_surface: std::mem::transmute::<*mut c_void, NewInSurface>(new_in_surface),
                    get_subsurface: std::mem::transmute::<*mut c_void, GetSubsurface>(get_subsurface),
                    marshal_flags: std::mem::transmute::<*mut c_void, MarshalFlags>(marshal_flags),
                }
            })
        })
        .as_ref()
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn gst_wl_window_new_in_surface(
        display: *mut c_void,
        parent: *mut c_void,
    ) -> *mut c_void {
        let Some(api) = api() else {
            return std::ptr::null_mut();
        };
        let window = unsafe { (api.new_in_surface)(display, parent) };
        if !window.is_null() && !parent.is_null() {
            let subsurface = unsafe { (api.get_subsurface)(window) };
            if !subsurface.is_null() {
                // wl_subsurface.place_below opcode = 3，version = 1。
                unsafe {
                    (api.marshal_flags)(subsurface, 3, std::ptr::null(), 1, 0, parent);
                }
            }
        }
        window
    }
}

/// Wayland 会话优先用 gtkwaylandsink（DMABuf 零拷贝，视频更新不会触发 GTK/WebKit 重绘）；
/// X11/XWayland 或插件缺失时回退到 gtkglsink。
/// 只读环境变量和 GStreamer 注册表，不在非主线程调用 GDK。
pub(super) fn wayland_sink() -> bool {
    prefer_wayland_sink()
}

fn prefer_wayland_sink() -> bool {
    if !ensure_gst() {
        return false;
    }
    if gst::ElementFactory::find("gtkwaylandsink").is_none() {
        return false;
    }
    let forced_x11 = std::env::var("GDK_BACKEND")
        .map(|v| v.split(',').any(|b| b.trim() == "x11"))
        .unwrap_or(false);
    if forced_x11 {
        return false;
    }
    let wayland_display = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let wayland_session = std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v.eq_ignore_ascii_case("wayland"));
    wayland_display || wayland_session
}

pub(super) fn codecs() -> Vec<&'static str> {
    if !ensure_gst() {
        return Vec::new();
    }
    let has = |names: &[&str]| names.iter().all(|n| gst::ElementFactory::find(n).is_some());
    let wayland = prefer_wayland_sink();
    let base: &[&str] = if wayland {
        &["gtkwaylandsink"]
    } else {
        &["glupload", "glcolorconvert", "gtkglsink"]
    };
    let mut out = Vec::new();
    if has(base) && has(&["h264parse", "vah264dec"]) {
        out.push("h264");
    }
    if has(base) && has(&["h265parse", "vah265dec"]) {
        out.push("h265");
    }
    out
}

struct Layer {
    webview_ptr: usize,
    fixed: gtk::Fixed,
    widget: Option<gtk::Widget>,
    generation: Option<u64>,
    rect: Option<VideoRect>,
}

thread_local! {
    /// 主线程独占：GtkOverlay 包装和无边框 WebView 的层级只在主线程碰。
    static LAYER: RefCell<Option<Layer>> = const { RefCell::new(None) };
}

fn widget_ptr<O: glib::prelude::ObjectType>(obj: &O) -> usize {
    obj.as_ptr() as usize
}

/// 把主窗口的 WebView 包进 GtkOverlay。Wayland 下原生视频子表面放到 GTK 表面下面
/// （见 `wayland_below`），页面把视频矩形留透明、四周画底色；X11 回退时仍在下面垫黑底 + gtkglsink。
pub(super) fn attach(window: &tauri::WebviewWindow) {
    if prefer_wayland_sink() {
        // 窗口本身也要透明，WebView 没画东西的地方才能露出下面的视频子表面。
        let _ = window.set_background_color(Some(tauri::window::Color(0, 0, 0, 0)));
    }
    let _ = window.with_webview(|wv| {
        let view = wv.inner();
        ensure_layer(&view);
    });
}

fn ensure_layer(view: &webkit2gtk::WebView) {
    // WebView 背景透明，页面里没画东西的地方露出下面的原生层。
    view.set_background_color(&gtk::gdk::RGBA::new(0.0, 0.0, 0.0, 0.0));
    let ptr = widget_ptr(view);
    let wayland = prefer_wayland_sink();
    let mut newly = None;
    LAYER.with(|cell| {
        let mut borrowed = cell.borrow_mut();
        if borrowed.as_ref().is_some_and(|l| l.webview_ptr == ptr) {
            return;
        }
        *borrowed = None;
        let Some(parent) = view.parent() else {
            return;
        };
        let Some(container) = parent.downcast::<gtk::Container>().ok() else {
            return;
        };
        let Ok(vbox) = container.clone().downcast::<gtk::Box>() else {
            return;
        };
        vbox.remove(view);
        let overlay = gtk::Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);

        let backdrop = gtk::EventBox::new();
        backdrop.set_hexpand(true);
        backdrop.set_vexpand(true);
        let fixed = gtk::Fixed::new();
        fixed.set_hexpand(true);
        fixed.set_vexpand(true);
        if wayland {
            // 视频在 GTK 窗口表面下面，窗口/容器不能画不透明底色；空白区域由页面的 matte 层补。
            backdrop.set_visible_window(false);
            overlay.style_context().add_class("airhand-native-clear");
            backdrop.style_context().add_class("airhand-native-clear");
            fixed.style_context().add_class("airhand-native-clear");
            if let Some(top) = view.toplevel() {
                top.style_context().add_class("airhand-native-window");
                if let Ok(window) = top.clone().downcast::<gtk::Window>() {
                    window.set_app_paintable(true);
                }
            }
            if let Some(screen) = view.screen() {
                let provider = gtk::CssProvider::new();
                let _ = provider.load_from_data(
                    b".airhand-native-window, .airhand-native-window box, .airhand-native-window overlay, .airhand-native-window eventbox, .airhand-native-clear { background-color: transparent; background-image: none; }",
                );
                gtk::StyleContext::add_provider_for_screen(
                    &screen,
                    &provider,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
                );
            }
        } else {
            backdrop.style_context().add_class(BACKDROP_CLASS);
            let provider = gtk::CssProvider::new();
            let _ = provider.load_from_data(
                format!(".{BACKDROP_CLASS} {{ background-color: #000000; }}").as_bytes(),
            );
            backdrop
                .style_context()
                .add_provider(&provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        backdrop.add(&fixed);
        overlay.add(&backdrop);

        view.set_hexpand(true);
        view.set_vexpand(true);
        view.set_halign(gtk::Align::Fill);
        view.set_valign(gtk::Align::Fill);
        overlay.add_overlay(view);
        overlay.set_overlay_pass_through(view, false);
        vbox.pack_start(&overlay, true, true, 0);

        fixed.connect_size_allocate(|fixed, _| {
            LAYER.with(|cell| {
                let borrowed = cell.borrow();
                if let Some(layer) = borrowed.as_ref()
                    && let (Some(widget), Some(rect)) = (layer.widget.as_ref(), layer.rect)
                {
                    apply_rect(fixed, widget, rect);
                }
            });
        });
        *borrowed = Some(Layer {
            webview_ptr: ptr,
            fixed,
            widget: None,
            generation: None,
            rect: None,
        });
        newly = Some(overlay);
    });
    if let Some(overlay) = newly {
        overlay.show_all();
        view.grab_focus();
    }
}

fn apply_rect(fixed: &gtk::Fixed, widget: &gtk::Widget, rect: VideoRect) {
    let allocation = fixed.allocation();
    let width = allocation.width();
    let height = allocation.height();
    if width <= 0 || height <= 0 {
        widget.hide();
        return;
    }
    let x = (rect.x * width as f64).round() as i32;
    let y = (rect.y * height as f64).round() as i32;
    let w = ((rect.w * width as f64).round() as i32).max(1);
    let h = ((rect.h * height as f64).round() as i32).max(1);
    widget.set_size_request(w, h);
    fixed.move_(widget, x, y);
    widget.show();
}

fn reposition(generation: u64, rect: VideoRect) {
    LAYER.with(|cell| {
        let mut borrowed = cell.borrow_mut();
        if let Some(layer) = borrowed.as_mut()
            && layer.generation == Some(generation)
        {
            layer.rect = Some(rect);
            if let Some(widget) = layer.widget.as_ref() {
                apply_rect(&layer.fixed, widget, rect);
            }
        }
    });
}

fn clear_layer_widget(generation: u64) {
    LAYER.with(|cell| {
        let mut borrowed = cell.borrow_mut();
        if let Some(layer) = borrowed.as_mut()
            && layer.generation == Some(generation)
        {
            if let Some(widget) = layer.widget.take() {
                layer.fixed.remove(&widget);
            }
            layer.generation = None;
            layer.rect = None;
        }
    });
}

struct PipelineHandle {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    /// 显示管线的入口：Wayland 是 gtkwaylandsink，GL 回退时是 glupload。
    downstream: gst::Element,
    parser: gst::Element,
    decoder: gst::Element,
}

struct Shared {
    app: AppHandle,
    generation: u64,
    rect: Mutex<VideoRect>,
    handle: Mutex<Option<PipelineHandle>>,
    /// 已到达 gtkglsink sink pad 的最大帧序号（解码线程推帧时从 1 递增）
    last_seq: Mutex<u64>,
    wake: Condvar,
    presented: AtomicU64,
    first_frame: AtomicBool,
    error: AtomicBool,
    /// (帧序号, 推入 appsrc 的时刻)，sink pad probe 用 PTS 里的序号配对算解码耗时
    inflight: Mutex<VecDeque<(u64, Instant)>>,
    latency_ms: Mutex<Option<f32>>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        let handle = self.handle.lock().unwrap().take();
        let generation = self.generation;
        let app = self.app.clone();
        // gtkglsink 的 GtkWidget 和管线必须在主线程释放：先停掉并放掉管线，再摘掉控件
        let _ = app.run_on_main_thread(move || {
            if let Some(handle) = handle {
                let _ = handle.pipeline.set_state(gst::State::Null);
                drop(handle);
            }
            clear_layer_widget(generation);
        });
    }
}

pub(super) struct Decoder {
    shared: Arc<Shared>,
    next_seq: u64,
    parameters: sample::Parameters,
}

pub(super) struct RendererState {
    shared: Arc<Shared>,
    last_seq: Option<u64>,
    extra_presented: u64,
}

pub(super) struct Frame {
    seq: u64,
}

impl Decoder {
    fn build_access_unit(&self, bytes: &[u8], key: bool) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(bytes.len() + 128);
        if key {
            for parameter in &self.parameters {
                if !parameter.is_empty() {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(parameter);
                }
            }
        }
        let mut pos = 0usize;
        while pos < bytes.len() {
            let len_bytes: [u8; 4] = bytes.get(pos..pos + 4)?.try_into().ok()?;
            let len = u32::from_be_bytes(len_bytes) as usize;
            pos += 4;
            let nal = bytes.get(pos..pos + len)?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            pos += len;
        }
        (!out.is_empty()).then_some(out)
    }
}

impl NativeDecoder for Decoder {
    type Image = Frame;

    fn configure(&mut self, config: &Config) -> bool {
        if !matches!(config.codec, Codec::H264 | Codec::H265) || !ensure_gst() {
            return false;
        }
        let Some(window) = self.shared.app.get_webview_window(crate::CONSOLE) else {
            return false;
        };
        let old_handle = self.shared.handle.lock().unwrap().take();
        let shared = self.shared.clone();
        let generation = self.shared.generation;
        let codec = config.codec;
        let parameters = config.parameters.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        if window
            .with_webview(move |wv| {
                let view = wv.inner();
                let built = build_on_main(&view, &shared, generation, codec, old_handle);
                let _ = tx.send(built);
            })
            .is_err()
        {
            return false;
        }
        let Some(handle) = rx.recv_timeout(Duration::from_secs(3)).ok().flatten() else {
            tracing::warn!("native video: cannot create the GStreamer pipeline");
            return false;
        };
        *self.shared.handle.lock().unwrap() = Some(handle);
        self.parameters = parameters;
        tracing::info!("native video: Linux GStreamer pipeline ready ({:?})", config.codec);
        true
    }

    fn decode(&mut self, bytes: &[u8], _pts: u64, key: bool) -> Option<Frame> {
        let appsrc = self.shared.handle.lock().unwrap().as_ref()?.appsrc.clone();
        let access_unit = self.build_access_unit(bytes, key)?;
        let seq = self.next_seq + 1;
        self.next_seq = seq;
        let mut buffer = gst::Buffer::from_mut_slice(access_unit);
        {
            let buffer = buffer.get_mut()?;
            buffer.set_pts(gst::ClockTime::from_nseconds(seq * PTS_STEP_NS));
        }
        self.shared
            .inflight
            .lock()
            .unwrap()
            .push_back((seq, Instant::now()));
        if let Err(e) = appsrc.push_buffer(buffer) {
            tracing::warn!("native video: appsrc push failed: {e:?}");
            self.shared.error.store(true, Ordering::Release);
            return None;
        }
        Some(Frame { seq })
    }

    fn latency_ms(&self) -> Option<f32> {
        *self.shared.latency_ms.lock().unwrap()
    }
}

impl Renderer<Frame> for RendererState {
    fn layout(&mut self, rect: VideoRect) {
        *self.shared.rect.lock().unwrap() = rect;
        let generation = self.shared.generation;
        let app = self.shared.app.clone();
        let _ = app.run_on_main_thread(move || reposition(generation, rect));
    }

    fn draw(&mut self, picture: &Picture<Frame>) -> bool {
        if pipeline_failed(&self.shared) {
            return false;
        }
        let seq = picture.image.seq;
        if self.last_seq == Some(seq) {
            // 只是布局变化重画上一帧：让呈现计数变化，避免被误判为 2 秒没有新画面
            self.extra_presented += 1;
            return true;
        }
        self.last_seq = Some(seq);
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut last = self.shared.last_seq.lock().unwrap();
        loop {
            if *last >= seq {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let slice = (deadline - now).min(Duration::from_millis(250));
            let (guard, timeout) = self.shared.wake.wait_timeout(last, slice).unwrap();
            last = guard;
            if timeout.timed_out() && *last < seq {
                drop(last);
                if pipeline_failed(&self.shared) || Instant::now() >= deadline {
                    return false;
                }
                last = self.shared.last_seq.lock().unwrap();
            }
        }
    }

    fn presented(&self) -> Option<u64> {
        if pipeline_failed(&self.shared) {
            return None;
        }
        Some(self.shared.presented.load(Ordering::Relaxed) + self.extra_presented)
    }
}

fn pipeline_failed(shared: &Shared) -> bool {
    if shared.error.load(Ordering::Acquire) {
        return true;
    }
    if let Some(handle) = shared.handle.lock().unwrap().as_ref()
        && let Some(bus) = handle.pipeline.bus()
        && bus
            .pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])
            .is_some()
    {
        tracing::warn!("native video: GStreamer pipeline stopped");
        shared.error.store(true, Ordering::Release);
        shared.wake.notify_all();
        return true;
    }
    false
}

/// 建前端压缩码流那一段：appsrc ! parse ! vadec。gtkglsink 所在的显示管线常驻，
/// 换编码时只换这一段，不销毁重建 GL 控件（重建会让 GtkGstGLWidget 的 EGL 上下文失效）。
fn make_front_chain(
    pipeline: &gst::Pipeline,
    downstream: &gst::Element,
    codec: Codec,
) -> Option<(gst_app::AppSrc, gst::Element, gst::Element)> {
    let caps = match codec {
        Codec::H264 => gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build(),
        Codec::H265 => gst::Caps::builder("video/x-h265")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build(),
        _ => return None,
    };
    let parser_name = if codec == Codec::H265 { "h265parse" } else { "h264parse" };
    let decoder_name = if codec == Codec::H265 { "vah265dec" } else { "vah264dec" };
    let make = |name: &str| gst::ElementFactory::make(name).build().ok();
    let parser = make(parser_name)?;
    let decoder = make(decoder_name)?;
    let appsrc = gst_app::AppSrc::builder()
        .format(gst::Format::Time)
        .is_live(true)
        .block(false)
        .max_bytes(64 * 1024 * 1024)
        .caps(&caps)
        .build();
    pipeline
        .add_many([appsrc.upcast_ref::<gst::Element>(), &parser, &decoder])
        .ok()?;
    gst::Element::link_many([
        appsrc.upcast_ref::<gst::Element>(),
        &parser,
        &decoder,
        downstream,
    ])
    .ok()?;
    Some((appsrc, parser, decoder))
}

fn build_on_main(
    view: &webkit2gtk::WebView,
    shared: &Arc<Shared>,
    generation: u64,
    codec: Codec,
    old_handle: Option<PipelineHandle>,
) -> Option<PipelineHandle> {
    ensure_layer(view);
    if let Some(old) = old_handle {
        let PipelineHandle {
            pipeline,
            appsrc,
            downstream,
            parser,
            decoder,
        } = old;
        let has_widget = LAYER.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|l| l.generation == Some(generation) && l.widget.is_some())
        });
        if !has_widget {
            let _ = pipeline.set_state(gst::State::Null);
            return None;
        }
        let _ = pipeline.set_state(gst::State::Null);
        let _ = pipeline.remove(&appsrc);
        let _ = pipeline.remove(&parser);
        let _ = pipeline.remove(&decoder);
        drop(appsrc);
        drop(parser);
        drop(decoder);
        shared.inflight.lock().unwrap().clear();
        let (appsrc, parser, decoder) = make_front_chain(&pipeline, &downstream, codec)?;
        if pipeline.set_state(gst::State::Playing).is_err() {
            clear_layer_widget(generation);
            return None;
        }
        view.queue_draw();
        return Some(PipelineHandle {
            pipeline,
            appsrc,
            downstream,
            parser,
            decoder,
        });
    }

    let rect = *shared.rect.lock().unwrap();
    let fixed = LAYER.with(|cell| {
        let mut borrowed = cell.borrow_mut();
        let layer = borrowed.as_mut()?;
        if let Some(widget) = layer.widget.take() {
            layer.fixed.remove(&widget);
        }
        layer.generation = Some(generation);
        layer.rect = Some(rect);
        Some(layer.fixed.clone())
    })?;
    let result = (|| -> Option<PipelineHandle> {
        let make = |name: &str| gst::ElementFactory::make(name).build().ok();
        let pipeline = gst::Pipeline::new();
        let (sink, downstream) = if prefer_wayland_sink() {
            let sink = make("gtkwaylandsink")?;
            sink.set_property("sync", false);
            pipeline.add_many([&sink]).ok()?;
            (sink.clone(), sink)
        } else {
            let upload = make("glupload")?;
            let convert = make("glcolorconvert")?;
            let sink = make("gtkglsink")?;
            sink.set_property("sync", false);
            pipeline.add_many([&upload, &convert, &sink]).ok()?;
            gst::Element::link_many([&upload, &convert, &sink]).ok()?;
            (sink, upload)
        };

        let widget = sink_widget(&sink)?;
        widget.set_can_focus(false);
        fixed.put(&widget, 0, 0);
        LAYER.with(|cell| {
            if let Some(layer) = cell.borrow_mut().as_mut()
                && layer.generation == Some(generation)
            {
                layer.widget = Some(widget.clone());
                layer.rect = Some(rect);
            }
        });
        widget.show_all();
        apply_rect(&fixed, &widget, rect);

        let sink_pad = sink.static_pad("sink")?;
        let stats = shared.clone();
        let probe = sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                if let Some(pts) = buffer.pts() {
                    let seq = pts.nseconds() / PTS_STEP_NS;
                    if seq > 0 {
                        if !stats.first_frame.swap(true, Ordering::AcqRel) {
                            tracing::info!("native video: first frame presented");
                        }
                        let measured = {
                            let mut inflight = stats.inflight.lock().unwrap();
                            let mut measured = None;
                            while let Some((pushed_seq, pushed_at)) = inflight.pop_front() {
                                if pushed_seq == seq {
                                    measured = Some(pushed_at.elapsed().as_secs_f32() * 1000.0);
                                    break;
                                }
                                if pushed_seq > seq {
                                    inflight.push_front((pushed_seq, pushed_at));
                                    break;
                                }
                            }
                            measured
                        };
                        if let Some(ms) = measured {
                            *stats.latency_ms.lock().unwrap() = Some(ms);
                        }
                        {
                            let mut last = stats.last_seq.lock().unwrap();
                            if seq > *last {
                                *last = seq;
                            }
                        }
                        stats.wake.notify_all();
                    }
                }
                stats.presented.fetch_add(1, Ordering::Relaxed);
            }
            gst::PadProbeReturn::Ok
        });
        if probe.is_none() {
            return None;
        }
        let (appsrc, parser, decoder) = make_front_chain(&pipeline, &downstream, codec)?;
        if pipeline.set_state(gst::State::Playing).is_err() {
            return None;
        }
        view.queue_draw();
        Some(PipelineHandle {
            pipeline,
            appsrc,
            downstream,
            parser,
            decoder,
        })
    })();
    if result.is_none() {
        clear_layer_widget(generation);
    }
    result
}

/// 从 GStreamer 的 `gtkwaylandsink` / `gtkglsink` 元素取 GTK 控件。GStreamer 0.23 用 glib 0.20，
/// Tauri 用 glib 0.18；两边的 GObject 是同一个 C 对象，这里借原始指针跨版本取属性（只在主线程调用）。
fn sink_widget(sink: &gst::Element) -> Option<gtk::Widget> {
    let raw = sink.as_ptr() as *mut glib::gobject_ffi::GObject;
    if raw.is_null() {
        return None;
    }
    // SAFETY: 主线程上调用；sink 在函数调用期间有效，取到的引用由 from_glib_none 增加引用计数。
    let object: glib::Object = unsafe { glib::Object::from_glib_none(raw) };
    let widget: Option<gtk::Widget> =
        glib::prelude::ObjectExt::property(&object, "widget");
    widget
}

pub(super) fn open(app: &AppHandle, rect: VideoRect) -> Option<(Decoder, RendererState)> {
    if !ensure_gst() || app.get_webview_window(crate::CONSOLE).is_none() {
        return None;
    }
    static NEXT_GENERATION: AtomicU64 = AtomicU64::new(0);
    let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let shared = Arc::new(Shared {
        app: app.clone(),
        generation,
        rect: Mutex::new(rect),
        handle: Mutex::new(None),
        last_seq: Mutex::new(0),
        wake: Condvar::new(),
        presented: AtomicU64::new(0),
        first_frame: AtomicBool::new(false),
        error: AtomicBool::new(false),
        inflight: Mutex::new(VecDeque::new()),
        latency_ms: Mutex::new(None),
    });
    let decoder = Decoder {
        shared: shared.clone(),
        next_seq: 0,
        parameters: Default::default(),
    };
    let renderer = RendererState {
        shared,
        last_seq: None,
        extra_presented: 0,
    };
    Some((decoder, renderer))
}
