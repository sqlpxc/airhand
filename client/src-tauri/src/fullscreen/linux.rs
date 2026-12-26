//! Linux Wayland 全屏时禁止桌面环境自己的快捷键（Super、Alt+Tab 等），让这些键交给远程画面。
//!
//! 用合成器的 `zwp_keyboard_shortcuts_inhibit_v1` 协议，针对窗口的 wl_surface 和默认 wl_seat
//! 创建一个 inhibitor。GNOME 第一次会弹一个权限框（允许后按应用记住），拒绝则继续本机快捷键。
//! 退出全屏或窗口销毁时销毁 inhibitor，恢复本机快捷键。X11 / XWayland 没有这个协议，保持原样。
//!
//! 直接通过 `libwayland-client` / `libgdk-3` 的 C ABI 操作 GDK 已有的 Wayland 连接：不建立
//! 第二条连接（wl_surface 必须属于同一条连接），也不启用 wayland-client 的 system feature。
//! 协议对象挂在单独的 wl_event_queue 上，避免和 GDK 自己的事件队列互相干扰。

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::OnceLock;

use glib::prelude::ObjectExt as _;
use glib::prelude::ObjectType as _;
use gtk::glib::prelude::Cast as _;
use gtk::prelude::WidgetExt;
use webkit2gtk::WebView;

/// wl_proxy_marshal_flags 的 flags：发完请求后销毁本地代理（destructor）
const WL_MARSHAL_FLAG_DESTROY: u32 = 1;
const WL_DISPLAY_GET_REGISTRY: u32 = 1;
const WL_REGISTRY_BIND: u32 = 0;
const REQUEST_DESTROY: u32 = 0;
const REQUEST_INHIBIT_SHORTCUTS: u32 = 1;

#[repr(C)]
struct WlMessage {
    name: *const c_char,
    signature: *const c_char,
    types: *const *const WlInterface,
}

#[repr(C)]
struct WlInterface {
    name: *const c_char,
    version: libc::c_int,
    method_count: libc::c_int,
    methods: *const WlMessage,
    event_count: libc::c_int,
    events: *const WlMessage,
}

type WlDisplay = c_void;
type WlProxy = c_void;
type WlQueue = c_void;

type MarshalFlags =
    unsafe extern "C" fn(*mut WlProxy, u32, *const WlInterface, u32, u32, ...) -> *mut WlProxy;

struct Api {
    create_queue: unsafe extern "C" fn(*mut WlDisplay) -> *mut WlQueue,
    roundtrip_queue: unsafe extern "C" fn(*mut WlDisplay, *mut WlQueue) -> libc::c_int,
    set_queue: unsafe extern "C" fn(*mut WlProxy, *mut WlQueue),
    add_listener: unsafe extern "C" fn(*mut WlProxy, *const c_void, *mut c_void) -> libc::c_int,
    marshal_flags: MarshalFlags,
    proxy_destroy: unsafe extern "C" fn(*mut WlProxy),
    flush: unsafe extern "C" fn(*mut WlDisplay) -> libc::c_int,
    queue_destroy: unsafe extern "C" fn(*mut WlQueue),
    registry_interface: *const WlInterface,
    surface_interface: *const WlInterface,
    seat_interface: *const WlInterface,
    gdk_wl_display: unsafe extern "C" fn(*mut c_void) -> *mut WlDisplay,
    gdk_wl_surface: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    gdk_wl_seat: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
}

// SAFETY: Api 只保存不可变的函数/接口指针，实际只在主线程使用。
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

unsafe fn symbol(lib: &str, name: &str) -> Option<*mut c_void> {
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
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        
        
        macro_rules! func {
            ($lib:literal, $name:literal, $ty:ty) => {{
                let ptr = unsafe { symbol($lib, $name) }?;
                Some(unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) })
            }};
        }
        macro_rules! data {
            ($lib:literal, $name:literal) => {{
                let ptr = unsafe { symbol($lib, $name) }? as *const WlInterface;
                Some(ptr)
            }};
        }
        Some(Api {
            create_queue: func!("libwayland-client.so.0", "wl_display_create_queue", unsafe extern "C" fn(*mut WlDisplay) -> *mut WlQueue)?,
            roundtrip_queue: func!("libwayland-client.so.0", "wl_display_roundtrip_queue", unsafe extern "C" fn(*mut WlDisplay, *mut WlQueue) -> libc::c_int)?,
            set_queue: func!("libwayland-client.so.0", "wl_proxy_set_queue", unsafe extern "C" fn(*mut WlProxy, *mut WlQueue))?,
            add_listener: func!("libwayland-client.so.0", "wl_proxy_add_listener", unsafe extern "C" fn(*mut WlProxy, *const c_void, *mut c_void) -> libc::c_int)?,
            marshal_flags: func!("libwayland-client.so.0", "wl_proxy_marshal_flags", MarshalFlags)?,
            proxy_destroy: func!("libwayland-client.so.0", "wl_proxy_destroy", unsafe extern "C" fn(*mut WlProxy))?,
            flush: func!("libwayland-client.so.0", "wl_display_flush", unsafe extern "C" fn(*mut WlDisplay) -> libc::c_int)?,
            queue_destroy: func!("libwayland-client.so.0", "wl_event_queue_destroy", unsafe extern "C" fn(*mut WlQueue))?,
            registry_interface: data!("libwayland-client.so.0", "wl_registry_interface")?,
            surface_interface: data!("libwayland-client.so.0", "wl_surface_interface")?,
            seat_interface: data!("libwayland-client.so.0", "wl_seat_interface")?,
            gdk_wl_display: func!("libgdk-3.so.0", "gdk_wayland_display_get_wl_display", unsafe extern "C" fn(*mut c_void) -> *mut c_void)?,
            gdk_wl_surface: func!("libgdk-3.so.0", "gdk_wayland_window_get_wl_surface", unsafe extern "C" fn(*mut c_void) -> *mut c_void)?,
            gdk_wl_seat: func!("libgdk-3.so.0", "gdk_wayland_seat_get_wl_seat", unsafe extern "C" fn(*mut c_void) -> *mut c_void)?,
        })
    })
    .as_ref()
}

/// 拥有接口元数据的各个 Box；OnceLock 里的 Box 内容地址稳定，供 libwayland 长期持有。
struct Protocol {
    _empty: Box<[ *const WlInterface; 0]>,
    _inhibitor_requests: Box<[WlMessage; 1]>,
    _inhibitor_events: Box<[WlMessage; 2]>,
    _types: Box<[*const WlInterface; 3]>,
    _manager_requests: Box<[WlMessage; 2]>,
    inhibitor: Box<WlInterface>,
    manager: Box<WlInterface>,
}

// SAFETY: 协议元数据在初始化后不再修改，地址稳定，只在主线程使用。
unsafe impl Send for Protocol {}
unsafe impl Sync for Protocol {}

impl Protocol {
    fn manager(&self) -> *const WlInterface {
        self.manager.as_ref()
    }

    fn inhibitor(&self) -> *const WlInterface {
        self.inhibitor.as_ref()
    }
}

/// 手工构造协议中两个接口的 wl_interface 元数据（libwayland 序列化请求时要用方法签名）。
fn protocol(api: &Api) -> Option<&'static Protocol> {
    static PROTOCOL: OnceLock<Option<Protocol>> = OnceLock::new();
    PROTOCOL
        .get_or_init(|| {
            let empty = Box::new([]);
            let inhibitor_requests = Box::new([WlMessage {
                name: c"destroy".as_ptr(),
                signature: c"".as_ptr(),
                types: empty.as_ptr(),
            }]);
            let inhibitor_events = Box::new([
                WlMessage {
                    name: c"active".as_ptr(),
                    signature: c"".as_ptr(),
                    types: empty.as_ptr(),
                },
                WlMessage {
                    name: c"inactive".as_ptr(),
                    signature: c"".as_ptr(),
                    types: empty.as_ptr(),
                },
            ]);
            let inhibitor = Box::new(WlInterface {
                name: c"zwp_keyboard_shortcuts_inhibitor_v1".as_ptr(),
                version: 1,
                method_count: 1,
                methods: inhibitor_requests.as_ptr(),
                event_count: 2,
                events: inhibitor_events.as_ptr(),
            });
            let types = Box::new([
                inhibitor.as_ref() as *const WlInterface,
                api.surface_interface,
                api.seat_interface,
            ]);
            let manager_requests = Box::new([
                WlMessage {
                    name: c"destroy".as_ptr(),
                    signature: c"".as_ptr(),
                    types: types.as_ptr(),
                },
                WlMessage {
                    name: c"inhibit_shortcuts".as_ptr(),
                    signature: c"noo".as_ptr(),
                    types: types.as_ptr(),
                },
            ]);
            let manager = Box::new(WlInterface {
                name: c"zwp_keyboard_shortcuts_inhibit_manager_v1".as_ptr(),
                version: 1,
                method_count: 2,
                methods: manager_requests.as_ptr(),
                event_count: 0,
                events: std::ptr::null(),
            });
            Some(Protocol {
                _empty: empty,
                _inhibitor_requests: inhibitor_requests,
                _inhibitor_events: inhibitor_events,
                _types: types,
                _manager_requests: manager_requests,
                inhibitor,
                manager,
            })
        })
        .as_ref()
}

#[repr(C)]
struct WlRegistryListener {
    global: unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *const c_char, u32),
    global_remove: unsafe extern "C" fn(*mut c_void, *mut c_void, u32),
}

unsafe extern "C" fn registry_global(
    data: *mut c_void,
    _registry: *mut c_void,
    name: u32,
    interface: *const c_char,
    version: u32,
) {
    if data.is_null() || interface.is_null() {
        return;
    }
    // SAFETY: data 指向下面 create() 里的 ManagerGlobal，roundtrip 返回前一直有效。
    let found = unsafe { &mut *(data as *mut ManagerGlobal) };
    if found.name != 0 {
        return;
    }
    // SAFETY: Wayland 保证 interface 是以 NUL 结尾的接口名字符串。
    let interface = unsafe { CStr::from_ptr(interface) };
    if interface.to_bytes() == b"zwp_keyboard_shortcuts_inhibit_manager_v1" {
        found.name = name;
        found.version = version;
    }
}

unsafe extern "C" fn registry_remove(_: *mut c_void, _: *mut c_void, _: u32) {}

static REGISTRY_LISTENER: WlRegistryListener = WlRegistryListener {
    global: registry_global,
    global_remove: registry_remove,
};

#[derive(Default)]
struct ManagerGlobal {
    name: u32,
    version: u32,
}

struct Inhibitor {
    display: *mut WlDisplay,
    queue: *mut WlQueue,
    manager: *mut WlProxy,
    inhibitor: *mut WlProxy,
}

impl Inhibitor {
    fn destroy(self) {
        let Some(api) = api() else {
            return;
        };
        unsafe {
            if !self.inhibitor.is_null() {
                (api.marshal_flags)(
                    self.inhibitor,
                    REQUEST_DESTROY,
                    std::ptr::null(),
                    1,
                    WL_MARSHAL_FLAG_DESTROY,
                );
            }
            if !self.manager.is_null() {
                (api.marshal_flags)(
                    self.manager,
                    REQUEST_DESTROY,
                    std::ptr::null(),
                    1,
                    WL_MARSHAL_FLAG_DESTROY,
                );
            }
            if !self.display.is_null() {
                (api.flush)(self.display);
            }
            if !self.queue.is_null() {
                (api.queue_destroy)(self.queue);
            }
        }
    }
}

fn create(display: *mut WlDisplay, surface: *mut c_void, seat: *mut c_void) -> Option<Inhibitor> {
    if display.is_null() || surface.is_null() || seat.is_null() {
        return None;
    }
    let api = api()?;
    let proto = protocol(api)?;
    unsafe {
        let queue = (api.create_queue)(display);
        if queue.is_null() {
            return None;
        }
        let registry = (api.marshal_flags)(
            display as *mut WlProxy,
            WL_DISPLAY_GET_REGISTRY,
            api.registry_interface,
            1,
            0,
            std::ptr::null_mut::<c_void>(),
        );
        if registry.is_null() {
            (api.queue_destroy)(queue);
            return None;
        }
        (api.set_queue)(registry, queue);
        let mut found = ManagerGlobal::default();
        if (api.add_listener)(
            registry,
            &REGISTRY_LISTENER as *const WlRegistryListener as *const c_void,
            &mut found as *mut ManagerGlobal as *mut c_void,
        ) < 0
        {
            (api.proxy_destroy)(registry);
            (api.queue_destroy)(queue);
            return None;
        }
        if (api.roundtrip_queue)(display, queue) < 0 || found.name == 0 {
            (api.proxy_destroy)(registry);
            (api.queue_destroy)(queue);
            return None;
        }
        let version = found.version.min(1) as u32;
        let manager = (api.marshal_flags)(
            registry,
            WL_REGISTRY_BIND,
            proto.manager(),
            version,
            0,
            found.name,
            (*proto.manager()).name,
            version,
            std::ptr::null_mut::<c_void>(),
        );
        if manager.is_null() {
            (api.proxy_destroy)(registry);
            (api.queue_destroy)(queue);
            return None;
        }
        (api.set_queue)(manager, queue);
        let inhibitor = (api.marshal_flags)(
            manager,
            REQUEST_INHIBIT_SHORTCUTS,
            proto.inhibitor(),
            version,
            0,
            std::ptr::null_mut::<c_void>(),
            surface,
            seat,
        );
        if inhibitor.is_null() {
            (api.marshal_flags)(
                manager,
                REQUEST_DESTROY,
                std::ptr::null(),
                version,
                WL_MARSHAL_FLAG_DESTROY,
            );
            (api.flush)(display);
            (api.proxy_destroy)(registry);
            (api.queue_destroy)(queue);
            return None;
        }
        (api.set_queue)(inhibitor, queue);
        (api.flush)(display);
        (api.proxy_destroy)(registry);
        Some(Inhibitor {
            display,
            queue,
            manager,
            inhibitor,
        })
    }
}

/// 窗口在 Wayland 上的 (wl_display, wl_surface, wl_seat)；X11 或取不到时返回 None。
fn targets(view: &WebView) -> Option<(*mut WlDisplay, *mut c_void, *mut c_void)> {
    let top = view.toplevel()?;
    let top = top.downcast::<gtk::Window>().ok()?;
    let gdk_window = top.window()?;
    let display = top.display();
    if display.type_().name() != "GdkWaylandDisplay" {
        return None;
    }
    let seat = display.default_seat()?;
    let api = api()?;
    let display_raw = display.as_ptr() as *mut c_void;
    let window_raw = gdk_window.as_ptr() as *mut c_void;
    let seat_raw = seat.as_ptr() as *mut c_void;
    unsafe {
        let wl_display = (api.gdk_wl_display)(display_raw);
        let wl_surface = (api.gdk_wl_surface)(window_raw);
        let wl_seat = (api.gdk_wl_seat)(seat_raw);
        let valid = !wl_display.is_null() && !wl_surface.is_null() && !wl_seat.is_null();
        valid.then_some((wl_display, wl_surface, wl_seat))
    }
}

thread_local! {
    /// 主线程独占：每个窗口（label）一个 inhibitor。
    static ACTIVE: RefCell<HashMap<String, Inhibitor>> = RefCell::new(HashMap::new());
}

pub(super) fn inhibit(label: &str, view: &WebView) {
    ACTIVE.with(|active| {
        let mut active = active.borrow_mut();
        if active.contains_key(label) {
            return;
        }
        let Some((display, surface, seat)) = targets(view) else {
            return;
        };
        match create(display, surface, seat) {
            Some(inhibitor) => {
                active.insert(label.to_owned(), inhibitor);
                tracing::info!(label, "Wayland fullscreen: keyboard shortcuts inhibited");
            }
            None => {
                tracing::debug!(label, "Wayland fullscreen: keyboard shortcuts inhibit unavailable");
            }
        }
    });
}

pub(super) fn release(label: &str) {
    let inhibitor = ACTIVE.with(|active| active.borrow_mut().remove(label));
    if let Some(inhibitor) = inhibitor {
        inhibitor.destroy();
        tracing::info!(label, "Wayland fullscreen: keyboard shortcuts restored");
    }
}
