//! Use the window system's own shortcut routing. Neither backend reads
//! key events; only GPUI's normal, focused view can send input.
use super::{Keyboard, shortcuts::Forwarding};
use anyhow::{Context as _, Result, bail, ensure};
use gpui_kit::{Context, Task, Window};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry::WlRegistry, wl_seat, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
    zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1 as Manager,
    zwp_keyboard_shortcuts_inhibitor_v1 as inhibitor,
};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, GrabStatus};
use x11rb::xcb_ffi::XCBConnection;

#[derive(Default)]
pub(super) struct Display(Option<Rc<RefCell<Session>>>);

pub(super) struct Lock(BackendLock);

enum BackendLock {
    X11(Grab),
    Wayland { _task: Task<()>, lease: Inhibition },
}

impl Keyboard {
    pub(super) fn acquire<T: 'static>(
        &mut self,
        window: &Window,
        cx: &Context<T>,
        _: fn(&mut T, &mut Window, &mut Context<T>),
    ) {
        self.forwarding = match self.shortcut_display.acquire(window, cx) {
            Ok(lock) => Forwarding::Active(Lock(lock)),
            Err(error) => {
                tracing::debug!("system shortcuts remain local: {error:#}");
                Forwarding::Unavailable
            }
        };
    }

    pub fn lock_active(&self) -> bool {
        matches!(&self.forwarding, Forwarding::Active(lock) if lock.valid())
    }
}

impl Lock {
    fn valid(&self) -> bool {
        match &self.0 {
            BackendLock::X11(grab) => grab.connection.has_error().is_none(),
            BackendLock::Wayland { lease, .. } => lease.status() != Status::Denied,
        }
    }

    pub(super) fn pending(&self) -> bool {
        matches!(&self.0, BackendLock::Wayland { lease, .. } if lease.status() == Status::Pending)
    }
}

impl Display {
    fn acquire<T: 'static>(&mut self, window: &Window, cx: &Context<T>) -> Result<BackendLock> {
        match (
            HasWindowHandle::window_handle(window)?.as_raw(),
            window.display_handle()?.as_raw(),
        ) {
            (RawWindowHandle::Xcb(w), RawDisplayHandle::Xcb(d)) => {
                ensure!(
                    std::env::var_os("WAYLAND_DISPLAY").is_none(),
                    "XWayland cannot inhibit compositor shortcuts"
                );
                let ptr = d.connection.context("missing XCB connection")?;
                // SAFETY: borrow GPUI's XCB connection without disconnecting
                // it. Like the UI-thread window, it outlives the grab guard.
                let connection =
                    unsafe { XCBConnection::from_raw_xcb_connection(ptr.as_ptr(), false)? };
                Ok(BackendLock::X11(Grab::new(connection, w.window.get())?))
            }
            (RawWindowHandle::Wayland(w), RawDisplayHandle::Wayland(d)) => {
                if self.0.is_none() {
                    self.0 = Some(Rc::new(RefCell::new(Session::new(d)?)));
                }
                let shared = self.0.as_ref().unwrap();
                let lease = Inhibition::new(shared, w, d)?;
                // GPUI reads the display socket. Pump only our own pending
                // events, even on a static desktop. Never wait for a dialog
                // on the UI thread or keep an unconfirmed lease indefinitely.
                let weak = Rc::downgrade(shared);
                let start = Instant::now();
                let task = cx.spawn_in(window, async move |view, cx| {
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(60))
                            .await;
                        let Some(shared) = weak.upgrade() else { break };
                        let (before, after) = {
                            let mut s = shared.borrow_mut();
                            let before = s.state.status;
                            if !s.dispatch()
                                || (before == Status::Pending
                                    && start.elapsed() >= Duration::from_secs(30))
                            {
                                s.state.status = Status::Denied;
                            }
                            (before, s.state.status)
                        };
                        if before != after && view.update_in(cx, |_, _, cx| cx.notify()).is_err() {
                            break;
                        }
                        if after == Status::Denied {
                            break;
                        }
                    }
                });
                Ok(BackendLock::Wayland { _task: task, lease })
            }
            _ => bail!("no supported keyboard backend"),
        }
    }
}

// Grabbing on a separate connection would steal events (including Escape)
// from GPUI. Keep both devices asynchronous; never select keys on the root.
thread_local! { static GRABBED: Cell<bool> = const { Cell::new(false) }; }

struct Grab {
    connection: XCBConnection,
}

impl Grab {
    fn new(connection: XCBConnection, xid: u32) -> Result<Self> {
        ensure!(
            !connection.query_extension(b"XWAYLAND")?.reply()?.present,
            "XWayland does not own compositor shortcuts"
        );
        ensure!(!GRABBED.get(), "another remote window owns the keyboard");
        ensure!(
            connection.get_input_focus()?.reply()?.focus == xid,
            "no X11 focus"
        );
        let reply = connection
            .grab_keyboard(
                false,
                xid,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply()?;
        ensure!(
            reply.status == GrabStatus::SUCCESS,
            "X11 keyboard unavailable"
        );
        GRABBED.set(true);
        let grab = Self { connection };
        ensure!(
            grab.connection.get_input_focus()?.reply()?.focus == xid,
            "X11 focus changed"
        );
        Ok(grab)
    }
}

impl Drop for Grab {
    fn drop(&mut self) {
        let _ = self.connection.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self.connection.flush();
        GRABBED.set(false);
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Pending,
    Active,
    #[default]
    Denied,
}

#[derive(Default)]
struct State {
    keyboard: bool,
    status: Status,
    generation: u64,
}

impl State {
    fn update(&mut self, generation: u64, event: inhibitor::Event) {
        if generation != self.generation || self.status == Status::Denied {
            return;
        }
        self.status = match event {
            inhibitor::Event::Active if self.keyboard => Status::Active,
            _ => Status::Denied,
        };
    }
}

// Reuse the registry/seat across menu opens, but never a capture grant.
struct Session {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    manager: Manager,
    seat: wl_seat::WlSeat,
}

impl Session {
    fn new(display: raw_window_handle::WaylandDisplayHandle) -> Result<Self> {
        // SAFETY: the application owns this display. This private queue
        // cannot disconnect it or consume GPUI's own keyboard events.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<State>(&conn)?;
        let seats = globals
            .contents()
            .with_list(|list| list.iter().filter(|g| g.interface == "wl_seat").count());
        ensure!(seats == 1, "no unambiguous keyboard seat");
        let manager = globals.bind(&queue.handle(), 1..=1, ())?;
        let seat = globals.bind(&queue.handle(), 5..=5, ())?;
        globals.destroy();
        let mut session = Self {
            conn,
            queue,
            manager,
            seat,
            state: State::default(),
        };
        session.queue.roundtrip(&mut session.state)?;
        Ok(session)
    }

    fn dispatch(&mut self) -> bool {
        self.queue.dispatch_pending(&mut self.state).is_ok()
            && self.conn.backend().last_error().is_none()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.seat.release();
        self.manager.destroy();
        let _ = self.conn.flush();
    }
}

struct Inhibition {
    session: Rc<RefCell<Session>>,
    handle: inhibitor::ZwpKeyboardShortcutsInhibitorV1,
}

impl Inhibition {
    fn new(
        shared: &Rc<RefCell<Session>>,
        window: raw_window_handle::WaylandWindowHandle,
        display: raw_window_handle::WaylandDisplayHandle,
    ) -> Result<Self> {
        // Duplicate inhibitors for one seat/surface are a protocol error.
        ensure!(Rc::strong_count(shared) == 1, "inhibitor already held");
        let mut s = shared.borrow_mut();
        ensure!(
            s.conn.backend().display_ptr().cast() == display.display.as_ptr(),
            "Wayland display changed"
        );
        ensure!(s.dispatch() && s.state.keyboard, "no Wayland keyboard");
        // SAFETY: paired handles of this live GPUI window. Borrow, never
        // destroy, commit or change the event queue of its wl_surface.
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast())? };
        let surface = WlSurface::from_id(&s.conn, id)?;
        s.state.generation = s.state.generation.wrapping_add(1);
        s.state.status = Status::Pending;
        let handle =
            s.manager
                .inhibit_shortcuts(&surface, &s.seat, &s.queue.handle(), s.state.generation);
        let _ = s.conn.flush();
        Ok(Self {
            session: shared.clone(),
            handle,
        })
    }

    fn status(&self) -> Status {
        self.session.borrow().state.status
    }
}

impl Drop for Inhibition {
    fn drop(&mut self) {
        self.handle.destroy();
        let s = self.session.borrow();
        let _ = s.conn.flush();
    }
}

delegate_noop!(State: ignore Manager);
impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        s: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            s.keyboard = matches!(capabilities, WEnum::Value(c) if c.contains(wl_seat::Capability::Keyboard));
            if !s.keyboard {
                s.status = Status::Denied;
            }
        }
    }
}

impl Dispatch<inhibitor::ZwpKeyboardShortcutsInhibitorV1, u64> for State {
    fn event(
        s: &mut Self,
        _: &inhibitor::ZwpKeyboardShortcutsInhibitorV1,
        event: inhibitor::Event,
        generation: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        s.update(*generation, event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "only run on a private Xvfb with AIRHAND_TEST_X11=1"]
    fn x11_grab_is_exclusive_and_released_on_drop() -> Result<()> {
        use x11rb::protocol::xproto::{CreateWindowAux, InputFocus, WindowClass};
        ensure!(std::env::var("AIRHAND_TEST_X11").as_deref() == Ok("1"));
        let (owner, screen) = XCBConnection::connect(None)?;
        let (observer, _) = x11rb::connect(None)?;
        let root = owner.setup().roots[screen].root;
        let xid = owner.generate_id()?;
        owner
            .create_window(
                0,
                xid,
                root,
                0,
                0,
                100,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::default(),
            )?
            .check()?;
        owner.map_window(xid)?.check()?;
        owner
            .set_input_focus(InputFocus::PARENT, xid, x11rb::CURRENT_TIME)?
            .check()?;
        // Use a borrowed wrapper just as GPUI does. Dropping it cannot
        // close the application connection or take the focus window down.
        let borrowed = unsafe {
            XCBConnection::from_raw_xcb_connection(owner.get_raw_xcb_connection(), false)?
        };
        let grab = Grab::new(borrowed, xid)?;
        let other = || -> Result<GrabStatus> {
            Ok(observer
                .grab_keyboard(
                    false,
                    xid,
                    x11rb::CURRENT_TIME,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .reply()?
                .status)
        };
        assert_eq!(other()?, GrabStatus::ALREADY_GRABBED);
        drop(grab);
        assert_eq!(owner.get_input_focus()?.reply()?.focus, xid);
        assert_eq!(other()?, GrabStatus::SUCCESS);
        observer.ungrab_keyboard(x11rb::CURRENT_TIME)?.check()?;
        Ok(())
    }

    #[test]
    fn a_wayland_request_is_not_a_grant_and_revocation_is_final() {
        let mut state = State {
            keyboard: true,
            generation: 2,
            status: Status::Pending,
        };
        state.update(1, inhibitor::Event::Active);
        assert_eq!(state.status, Status::Pending);
        state.update(2, inhibitor::Event::Active);
        assert_eq!(state.status, Status::Active);
        state.update(2, inhibitor::Event::Inactive);
        state.update(2, inhibitor::Event::Active);
        assert_eq!(state.status, Status::Denied);
    }
}
