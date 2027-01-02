//! Borrow GPUI's wl_display, but never its queue, pointer or enter serial.
//! GPUI reads the socket. We dispatch just our own proxies on the UI thread.
use crate::gaming::Motion;
use airhand_proto::session::InputEvent;
use anyhow::{Context, Result, ensure};
use raw_window_handle::{WaylandDisplayHandle, WaylandWindowHandle};
use std::cell::RefCell;
use std::rc::Rc;
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_compositor::WlCompositor, wl_pointer, wl_registry::WlRegistry, wl_seat, wl_shm::WlShm,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_cursor::{CursorImageBuffer, CursorTheme};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::{
    zwp_locked_pointer_v1 as locked,
    zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
};
use wayland_protocols::wp::relative_pointer::zv1::client::{
    zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
    zwp_relative_pointer_v1 as relative,
};

// Keep the global bindings for this session. In particular, old compositors
// cannot free a server-side wl_registry on every automatic lock/unlock.
#[derive(Default)]
pub struct Display(Option<Rc<RefCell<Session>>>);

struct Session {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    seat: wl_seat::WlSeat,
    constraints: ZwpPointerConstraintsV1,
    relative: ZwpRelativePointerManagerV1,
    cursor: Cursor,
}

#[derive(Default)]
struct State {
    pointer_capable: bool,
    target: u32,
    serial: Option<u32>,
    position: [f64; 2],
    locked: bool,
    cancelled: bool,
    motion: Motion,
}

impl State {
    fn constraint(&mut self, event: locked::Event) {
        match event {
            locked::Event::Locked if !self.cancelled => self.locked = true,
            locked::Event::Unlocked => self.cancel(),
            _ => {}
        }
    }

    fn cancel(&mut self) {
        self.cancelled = true;
        self.locked = false;
        self.motion = Motion::default();
    }
}

impl Session {
    fn new(display: WaylandDisplayHandle) -> Result<Self> {
        // SAFETY: the display belongs to GPUI's application, which outlives
        // the window's Tools and its non-Send guards. The foreign backend
        // creates a private event queue and never disconnects that display.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();
        let seats = globals
            .contents()
            .with_list(|list| list.iter().filter(|g| g.interface == "wl_seat").count());
        ensure!(seats == 1, "no unambiguous Wayland pointer seat");
        let seat = globals.bind(&qh, 5..=5, ())?;
        let constraints = globals.bind(&qh, 1..=1, ())?;
        let relative = globals.bind(&qh, 1..=1, ())?;
        let cursor = Cursor::new(&conn, &globals, &qh)?;
        globals.destroy();
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        Ok(Self {
            conn,
            queue,
            state,
            seat,
            constraints,
            relative,
            cursor,
        })
    }

    fn dispatch(&mut self) -> Result<()> {
        self.queue.dispatch_pending(&mut self.state)?;
        ensure!(
            self.conn.backend().last_error().is_none(),
            "Wayland disconnected"
        );
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.seat.release();
        self.constraints.destroy();
        self.relative.destroy();
        match &self.cursor {
            Cursor::Shape(manager) => manager.destroy(),
            Cursor::Image(surface, _) => surface.destroy(),
        }
        let _ = self.conn.flush();
    }
}

// GPUI caches its last cursor style. Explicitly restore an arrow when the
// user releases capture without moving, including on pre-cursor-shape compositors.
enum Cursor {
    Shape(WpCursorShapeManagerV1),
    Image(WlSurface, CursorImageBuffer),
}

impl Cursor {
    fn new(conn: &Connection, globals: &GlobalList, qh: &QueueHandle<State>) -> Result<Self> {
        if let Ok(manager) = globals.bind(qh, 1..=1, ()) {
            return Ok(Self::Shape(manager));
        }
        let compositor: WlCompositor = globals.bind(qh, 1..=1, ())?;
        let shm: WlShm = globals.bind(qh, 1..=1, ())?;
        let mut theme = CursorTheme::load(conn, shm, 24)?;
        let image = ["default", "left_ptr"]
            .into_iter()
            .find_map(|name| {
                let cursor = theme.get_cursor(name)?;
                (cursor.image_count() > 0).then(|| cursor[0].clone())
            })
            .context("no Wayland cursor to restore")?;
        Ok(Self::Image(compositor.create_surface(qh, ()), image))
    }

    fn restore(&self, pointer: &wl_pointer::WlPointer, serial: u32, qh: &QueueHandle<State>) {
        match self {
            Self::Shape(manager) => {
                let device = manager.get_pointer(pointer, qh, ());
                device.set_shape(serial, Shape::Default);
                device.destroy();
            }
            Self::Image(surface, image) => {
                let (x, y) = image.hotspot();
                let (w, h) = image.dimensions();
                pointer.set_cursor(serial, Some(surface), x as i32, y as i32);
                surface.attach(Some(image), 0, 0);
                surface.damage(0, 0, w as i32, h as i32);
                surface.commit();
            }
        }
    }
}

pub(super) struct Lock {
    session: Rc<RefCell<Session>>,
    pointer: wl_pointer::WlPointer,
    relative: relative::ZwpRelativePointerV1,
    constraint: locked::ZwpLockedPointerV1,
    hidden: bool,
}

impl Display {
    pub(super) fn lock(
        &mut self,
        window: WaylandWindowHandle,
        display: WaylandDisplayHandle,
        scale: f32,
    ) -> Result<(Lock, [i32; 2])> {
        if self.0.is_none() {
            self.0 = Some(Rc::new(RefCell::new(Session::new(display)?)));
        }
        let session = self.0.as_ref().unwrap();
        // The protocol treats two simultaneous constraints on one surface
        // as a fatal client error. The guard is the only other strong owner.
        ensure!(
            Rc::strong_count(session) == 1,
            "Wayland lock already in use"
        );
        let mut lock = {
            let mut s = session.borrow_mut();
            ensure!(
                s.conn.backend().display_ptr().cast() == display.display.as_ptr(),
                "Wayland display changed"
            );
            s.dispatch()?;
            ensure!(s.state.pointer_capable, "seat has no pointer");
            // SAFETY: these are the paired display and surface handles of the
            // current live GPUI window. Only borrow the proxy for lock_pointer.
            let id = unsafe {
                ObjectId::from_ptr(WlSurface::interface(), window.surface.as_ptr().cast())?
            };
            let surface = WlSurface::from_id(&s.conn, id)?;
            s.state = State {
                pointer_capable: true,
                target: surface.id().protocol_id(),
                ..Default::default()
            };
            let qh = s.queue.handle();
            let pointer = s.seat.get_pointer(&qh, ());
            let relative = s.relative.get_relative_pointer(&pointer, &qh, ());
            let constraint =
                s.constraints
                    .lock_pointer(&surface, &pointer, None, Lifetime::Oneshot, &qh, ());
            Lock {
                session: session.clone(),
                pointer,
                relative,
                constraint,
                hidden: false,
            }
        };
        let point = {
            let mut s = session.borrow_mut();
            s.sync()?;
            // Request creation is NOT a lock. Never leave an unacknowledged
            // constraint behind: the compositor might activate it much later.
            ensure!(
                s.state.locked && !s.state.cancelled,
                "Wayland lock not granted"
            );
            let serial = s.state.serial.context("no enter on the game surface")?;
            lock.pointer.set_cursor(serial, None, 0, 0);
            lock.hidden = true;
            s.conn.flush()?;
            s.state
                .position
                .map(|n| (n * f64::from(scale)).floor() as i32)
        };
        Ok((lock, point))
    }
}

impl Lock {
    pub(super) fn active(&self) -> bool {
        self.session.borrow().state.locked
    }

    pub(super) fn poll(&mut self) -> Result<Vec<InputEvent>> {
        let mut s = self.session.borrow_mut();
        s.dispatch()?;
        ensure!(s.state.locked, "Wayland released the mouse");
        Ok(s.state.motion.take().into_iter().collect())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let mut s = self.session.borrow_mut();
        self.constraint.destroy();
        self.relative.destroy();
        if self.hidden
            && let Some(serial) = s.state.serial
        {
            s.cursor.restore(&self.pointer, serial, &s.queue.handle());
        }
        self.pointer.release();
        s.state.cancel();
        let _ = s.conn.flush();
    }
}

delegate_noop!(State: ignore ZwpPointerConstraintsV1);
delegate_noop!(State: ignore ZwpRelativePointerManagerV1);
delegate_noop!(State: ignore WpCursorShapeManagerV1);
delegate_noop!(State: ignore WpCursorShapeDeviceV1);
delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlSurface);

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities } = event {
            state.pointer_capable = matches!(capabilities, WEnum::Value(c)
                if c.contains(wl_seat::Capability::Pointer));
            if !state.pointer_capable {
                state.serial = None;
                state.cancel();
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                serial,
                surface_x,
                surface_y,
            } if surface.id().protocol_id() == state.target => {
                state.serial = Some(serial);
                state.position = [surface_x, surface_y];
            }
            wl_pointer::Event::Enter { .. } | wl_pointer::Event::Leave { .. } => {
                state.serial = None;
                state.cancel();
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.position = [surface_x, surface_y];
            }
            _ => {} // GPUI still receives buttons and wheel.
        }
    }
}

impl Dispatch<locked::ZwpLockedPointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &locked::ZwpLockedPointerV1,
        event: locked::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.constraint(event);
    }
}

impl Dispatch<relative::ZwpRelativePointerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &relative::ZwpRelativePointerV1,
        event: relative::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.locked
            && let relative::Event::RelativeMotion {
                dx_unaccel,
                dy_unaccel,
                ..
            } = event
        {
            state.motion.add(dx_unaccel, dy_unaccel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_requires_ack_and_drops_queued_motion_on_revocation() {
        let mut state = State::default();
        assert!(!state.locked);
        state.constraint(locked::Event::Locked);
        assert!(state.locked);
        state.motion.add(100., 12.);
        state.constraint(locked::Event::Unlocked);
        assert_eq!(state.motion.take(), None);
        state.constraint(locked::Event::Locked);
        assert!(!state.locked);
    }
}
