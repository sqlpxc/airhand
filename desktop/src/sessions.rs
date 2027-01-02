//! The hub may be closed while sessions keep running. Keep weak references
//! at app scope, and reserve the target *before* waiting on GPUI to open it.
use crate::{launch::ConnectionMode, remote::Remote};
use airhand_profile::Device;
use gpui_kit::{App, Entity, Global, WeakEntity};
use std::rc::Rc;

#[derive(PartialEq, Eq)]
struct Target {
    server: String,
    code: String,
    host_key: Option<String>,
    mode: ConnectionMode,
}

impl Target {
    fn matches(&self, d: &Device, mode: ConnectionMode, pending: bool) -> bool {
        !matches!(mode, ConnectionMode::Application | ConnectionMode::Terminal)
            // Only a pending window has no live mode yet. An established
            // desktop may have switched between viewing and controlling.
            && (!pending || (self.mode == mode && self.host_key == d.host_key))
            && d.matches_target(&self.server, &self.code)
    }
}

struct Entry {
    target: Rc<Target>,
    view: Option<WeakEntity<Remote>>,
}

#[derive(Default)]
struct Sessions(Vec<Entry>);
impl Global for Sessions {}

pub(super) fn init(cx: &mut App) {
    cx.set_global(Sessions::default());
    crate::remote::tabs::init(cx);
}

pub(super) struct Ticket(Rc<Target>);

pub(super) fn open(device: &Device, mode: ConnectionMode, cx: &mut App) -> Option<Ticket> {
    // The same connection may have outlived several native windows.
    cx.global_mut::<Sessions>()
        .0
        .retain(|entry| entry.view.as_ref().is_none_or(|v| v.upgrade().is_some()));
    let mut found = None;
    for entry in &cx.global::<Sessions>().0 {
        if !entry.target.matches(device, mode, entry.view.is_none()) {
            continue;
        }
        // Pending: ignore a second click rather than race a second handshake.
        let weak = entry.view.as_ref()?;
        if let Some(view) = weak.upgrade()
            && view.read(cx).reusable(device, mode)
        {
            found = Some(view);
            break;
        }
    }
    if let Some(view) = found
        && Remote::activate(&view, cx)
    {
        return None;
    }
    let target = Rc::new(Target {
        server: device.server.clone(),
        code: device.code.clone(),
        host_key: device.host_key.clone(),
        mode,
    });
    cx.global_mut::<Sessions>().0.push(Entry {
        target: target.clone(),
        view: None,
    });
    Some(Ticket(target))
}

impl Ticket {
    pub(super) fn finish(self, opened: Option<&Entity<Remote>>, cx: &mut App) {
        cx.global_mut::<Sessions>().0.retain_mut(|entry| {
            if !Rc::ptr_eq(&entry.target, &self.0) {
                return true;
            }
            entry.view = opened.map(Entity::downgrade);
            entry.view.is_some()
        });
    }
}

#[test]
fn sessions_do_not_cross_role_or_relay_boundaries() {
    let mut device = Device {
        server: "a:4433".into(),
        code: "123456".into(),
        ..Default::default()
    };
    let mut t = Target {
        server: device.server.clone(),
        code: device.code.clone(),
        host_key: None,
        mode: ConnectionMode::Control,
    };
    assert!(t.matches(&device, ConnectionMode::Control, true));
    assert!(!t.matches(&device, ConnectionMode::Watch, true));
    assert!(t.matches(&device, ConnectionMode::Watch, false));
    device.host_key = Some("ab".repeat(32));
    assert!(!t.matches(&device, ConnectionMode::Control, true));
    t.host_key.clone_from(&device.host_key);
    assert!(t.matches(&device, ConnectionMode::Control, true));
    t.mode = ConnectionMode::Watch;
    assert!(t.matches(&device, ConnectionMode::Control, false));
    assert!(!t.matches(&device, ConnectionMode::Control, true));
    for mode in [ConnectionMode::Application, ConnectionMode::Terminal] {
        t.mode = mode;
        assert!(!t.matches(&device, mode, true));
        assert!(!t.matches(&device, mode, false));
    }
    t.mode = ConnectionMode::Extend;
    device.server = "b:4433".into();
    assert!(!t.matches(&device, ConnectionMode::Extend, false));
}
