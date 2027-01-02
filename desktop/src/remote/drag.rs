//! An absolute drag stays captured by the window that sent the down. Only
//! positions outside its client area need a trip through desktop coordinates.
use super::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Refresh on move, DPI, size and visibility changes, not on video frames
/// or mouse reports. The viewport clips panned tiles, not their coordinates.
#[derive(Clone, Copy)]
pub(super) struct Client {
    origin: Point<Pixels>,
    scale: f32,
    viewport: VideoRect,
    #[cfg(not(target_os = "linux"))]
    id: isize,
}

impl Client {
    pub(super) fn new(w: &Window) -> Option<Self> {
        if !w.is_visible() {
            return None;
        }
        let handle = HasWindowHandle::window_handle(w).ok()?;
        let viewport = VideoRect::below_header(w.viewport_size(), caption_height(w));
        #[cfg(windows)]
        {
            use windows::Win32::{
                Foundation::{HWND, POINT},
                Graphics::Gdi::ClientToScreen,
            };
            let RawWindowHandle::Win32(win) = handle.as_raw() else {
                return None;
            };
            let id = win.hwnd.get();
            let mut origin = POINT::default();
            if !unsafe { ClientToScreen(HWND(id as _), &mut origin) }.as_bool() {
                return None;
            }
            Some(Self {
                origin: point(px(origin.x as f32), px(origin.y as f32)),
                scale: w.scale_factor(),
                viewport,
                id,
            })
        }
        #[cfg(target_os = "macos")]
        {
            let RawWindowHandle::AppKit(view) = handle.as_raw() else {
                return None;
            };
            let mut origin = [0.; 2];
            // Borrow the GPUI view only for this call on the main thread.
            let id = unsafe { ah_drag_origin(view.ns_view.as_ptr(), origin.as_mut_ptr()) };
            (id > 0).then_some(Self {
                origin: point(px(origin[0]), px(origin[1])),
                scale: 1., // AppKit screen coordinates are points, even across Retina displays.
                viewport,
                id,
            })
        }
        #[cfg(target_os = "linux")]
        {
            // Wayland does not expose a shared desktop origin for top-levels.
            if !matches!(
                handle.as_raw(),
                RawWindowHandle::Xcb(_) | RawWindowHandle::Xlib(_)
            ) {
                return None;
            }
            let scale = w.scale_factor();
            Some(Self {
                origin: w.bounds().origin * scale,
                scale,
                viewport,
            })
        }
    }

    pub(super) fn screen(self, position: Point<Pixels>) -> Point<Pixels> {
        let p = self.origin + position * self.scale;
        // Undo GPUI's conversion of a physical pixel to fractional DIPs.
        #[cfg(not(target_os = "macos"))]
        let p = point(p.x.round(), p.y.round());
        p
    }

    /// A desktop tab can be dropped on the title bar as well as the picture.
    /// Keep that larger hit area separate from remote input coordinates.
    pub(super) fn tab_target(mut self, screen: Point<Pixels>) -> Option<Point<Pixels>> {
        self.viewport.height += self.viewport.top;
        self.viewport.top = 0.;
        self.local(screen)
    }

    fn project(self, screen: Point<Pixels>) -> Option<Point<Pixels>> {
        let p = (screen - self.origin) / self.scale;
        self.viewport.contains(p).then_some(p)
    }

    pub(super) fn local(self, screen: Point<Pixels>) -> Option<Point<Pixels>> {
        let p = self.project(screen)?;
        // A window behind another app is not a destination. Use the event's
        // position, not the possibly newer system cursor (especially on up).
        #[cfg(windows)]
        {
            use windows::Win32::{
                Foundation::POINT,
                UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint},
            };
            let at = POINT {
                x: screen.x.as_f32() as i32,
                y: screen.y.as_f32() as i32,
            };
            // The native video presenter can be a child of the session HWND.
            if unsafe { GetAncestor(WindowFromPoint(at), GA_ROOT) }.0 as isize != self.id {
                return None;
            }
        }
        #[cfg(target_os = "macos")]
        if unsafe { ah_drag_window(screen.x.as_f32(), screen.y.as_f32()) } != self.id {
            return None;
        }
        Some(p)
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn ah_drag_origin(view: *mut std::ffi::c_void, point: *mut f32) -> isize;
    fn ah_drag_window(x: f32, y: f32) -> isize;
}

pub(super) fn outside(position: Point<Pixels>, w: &Window) -> bool {
    !VideoRect::below_header(w.viewport_size(), 0.).contains(position)
}

// A div's on_mouse_move only runs while hovered. OS capture still delivers
// the events to the window; filter before entering the view on normal moves.
pub(super) fn outside_moves(
    listener: impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, w, _| {
            w.on_mouse_event(move |event: &MouseMoveEvent, phase, w, cx| {
                if phase == DispatchPhase::Capture && outside(event.position, w) {
                    listener(event, w, cx);
                }
            });
        },
    )
    .absolute()
    .size_0()
}

#[cfg(test)]
mod tests {
    use super::{Client, InputEvent, VideoRect, hit_test, point, px, size};

    fn client(x: f32, y: f32, scale: f32, header: f32) -> Client {
        Client {
            origin: point(px(x), px(y)),
            scale,
            viewport: VideoRect::below_header(size(px(1280.), px(720. + header)), header),
            #[cfg(not(target_os = "linux"))]
            id: 0,
        }
    }

    #[test]
    fn adjacent_mixed_dpi_clients_share_one_edge_and_round_trip_in_both_directions() {
        let left = client(-1920., -180., 1.5, 0.);
        let right = client(0., 0., 1.25, 0.);
        let edge = left.screen(point(px(1280.), px(360.)));
        assert_eq!(left.project(edge), None);
        assert_eq!(right.project(edge), Some(point(px(0.), px(288.))));
        let p = right.screen(point(px(-768.), px(288.)));
        assert_eq!(left.project(p), Some(point(px(640.), px(360.))));
        assert_eq!(right.project(p), None);
        assert_eq!(left.screen(left.project(p).unwrap()), p);
    }

    #[test]
    fn a_panned_tile_uses_unclipped_coordinates_but_cannot_receive_above_the_video() {
        let from = client(0., 0., 1., 0.);
        let to = client(100., 800., 1., 34.);
        let at = |y| to.project(from.screen(point(px(420.), px(y))));
        assert!(at(799.).is_none());
        assert!(at(833.).is_none());
        assert!(at(1554.).is_none());
        let tile = VideoRect {
            left: -320.,
            top: 34.,
            width: 2560.,
            height: 720.,
        };
        assert_eq!(
            hit_test(&[None, Some(tile)], at(1194.).unwrap()),
            Some(InputEvent::MouseMove {
                stream: 1,
                x: 0.25,
                y: 0.5,
            })
        );
    }
}
