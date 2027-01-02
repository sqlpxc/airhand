//! UI-thread ownership. All sources of activation (menu, second process,
//! LaunchServices) use one serialized open-or-focus path.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use airhand_host::management::Action;
use async_channel::{Receiver, Sender};
use gpui_kit::{AnyWindowHandle, App, AppContext, AsyncApp, ClipboardItem, Entity, WeakEntity};
use tracing::{error, warn};

use crate::{
    hub::{Destination, Hub},
    shell::{self, Request, Shell},
    startup::Startup,
    tray::{self, Event},
    ui,
    workspace::Workspace,
};

pub fn run(start: Startup, events: Sender<Event>, rx: Receiver<Event>, cx: &mut App) {
    let Startup { mode, instance } = start;
    crate::sessions::init(cx);
    cx.bind_keys(crate::terminal::input_bindings());
    #[cfg(windows)]
    crate::components::init(mode, events.clone(), cx);
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    shell::watch_exit(mode, tx.clone());
    if let Some(guard) = &instance {
        let activate = events.clone();
        guard.on_activate(move || {
            let _ = activate.try_send(Event::Open);
        });
    }
    let show = !mode.background;
    let shell = mode.share.then(|| Shell::start(mode, tx.clone()));
    #[cfg(all(test, windows, debug_assertions))]
    let shell =
        shell.or_else(|| (mode.resident && mode.isolated).then(|| Shell::preview(tx.clone())));
    #[cfg(windows)]
    if !mode.isolated {
        cx.background_spawn(async { airhand_clipboard::clipfiles::receive::recover() })
            .detach();
    }
    #[cfg(target_os = "macos")]
    if !mode.isolated {
        let hub = shell.as_ref().map(|s| s.hub.clone());
        airhand_clipboard::clipfiles::macos::init_desktop(
            crate::startup::paths(),
            airhand_host::i18n::is_zh,
            move || {
                if let Some(hub) = &hub {
                    hub.send_modify(|_| {});
                }
            },
        );
    }
    let tray = Rc::new(RefCell::new(None));
    if let Some(shell) = &shell {
        cx.set_global(shell.clone());
        if mode.resident {
            // Subscribe before taking the snapshot, and release both watches
            // before constructing a native menu (which can dispatch events).
            let mut states = shell.hub.subscribe();
            let mut updates = shell.updates.subscribe();
            let state = states.borrow_and_update().clone();
            let update = updates.borrow_and_update().clone();
            match tray::create(events.clone(), &state, &update) {
                Ok(icon) => {
                    tray.replace(Some(icon));
                    let tray = tray.clone();
                    cx.spawn(async move |_| {
                        loop {
                            let changed = tokio::select! {
                                r = states.changed() => r,
                                r = updates.changed() => r,
                            };
                            if changed.is_err() {
                                break;
                            }
                            let state = states.borrow_and_update().clone();
                            let update = updates.borrow_and_update().clone();
                            let mut tray = tray.borrow_mut();
                            let Some(icon) = tray.as_mut() else { break };
                            icon.refresh(&state, &update);
                        }
                    })
                    .detach();
                }
                Err(e) => warn!("no system tray; keeping Airhand accessible in a window: {e:#}"),
            }
        }
    }
    if show || tray.borrow().is_none() {
        let _ = events.try_send(Event::Open);
    }
    let main_id = Rc::new(Cell::new(None));
    {
        let tray = tray.clone();
        let events = events.clone();
        let main = main_id.clone();
        cx.on_window_closed(move |cx, id| {
            let closed_main = main.get() == Some(id);
            if closed_main {
                main.set(None);
            }
            // --host remains an explicitly foreground sharing mode. A missing
            // tray must never leave an inaccessible background process.
            if tray.borrow().is_none() && (cx.windows().is_empty() || (closed_main && mode.share)) {
                let _ = events.try_send(Event::Quit);
            }
        })
        .detach();
    }
    {
        let events = events.clone();
        let tray = tray.clone();
        let mut instance = instance;
        cx.on_app_quit(move |cx| {
            events.close();
            let shutdown = Shell::get(cx).map(|shell| shell.shutdown());
            tray.borrow_mut().take();
            instance.take();
            #[cfg(windows)]
            airhand_clipboard::clipfiles::receive::shutdown();
            if !mode.isolated {
                #[cfg(target_os = "macos")]
                if let Err(e) = airhand_clipboard::clipfiles::macos::shutdown() {
                    warn!("file clipboard shutdown: {e:#}");
                }
                #[cfg(target_os = "linux")]
                airhand_clipboard::clipfiles::linux::shutdown();
            }
            async move {
                if let Some(shutdown) = shutdown {
                    shutdown.await;
                }
            }
        })
        .detach();
    }
    // Do not block installer or shutdown signals behind a pending open.
    #[cfg(windows)]
    let reopen = events.clone();
    #[cfg(target_os = "macos")]
    let uninstall_tray = tray.clone();
    cx.spawn(async move |cx| {
        let _keep_alive = tx;
        // A cancelled uninstall or failed service stop keeps the shell live.
        #[cfg_attr(not(target_os = "macos"), allow(clippy::never_loop))]
        while let Some(request) = requests.recv().await {
            match request {
                Request::Exit => {}
                #[cfg(windows)]
                Request::StopFailed => {
                    let _ = reopen.try_send(Event::Open);
                    continue;
                }
                #[cfg(windows)]
                Request::StepAside => STEP_ASIDE.store(true, std::sync::atomic::Ordering::Release),
                #[cfg(target_os = "macos")]
                Request::Uninstall => {
                    if !airhand_host::management::confirm_uninstall() {
                        continue;
                    }
                    // AppKit can terminate without returning from run(). Tear
                    // down here and show the result while the UI is still alive.
                    let shutdown = cx.update(|cx| {
                        let shutdown = Shell::get(cx).map(|shell| shell.shutdown());
                        uninstall_tray.borrow_mut().take();
                        for handle in cx.windows() {
                            let _ = handle.update(cx, |_, w, _| w.remove_window());
                        }
                        shutdown
                    });
                    if let Some(shutdown) = shutdown {
                        shutdown.await;
                    }
                    airhand_host::management::uninstall();
                }
            }
            cx.update(|cx| cx.quit());
            break;
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        let mut main = Desktop::default();
        while let Ok(event) = rx.recv().await {
            match event {
                Event::Open | Event::Navigate(_) | Event::Unavailable => {
                    let navigate = match event {
                        Event::Unavailable => {
                            tray.borrow_mut().take();
                            None
                        }
                        Event::Navigate(target) => Some(target),
                        _ => None,
                    };
                    if let Err(e) = main.show(navigate, cx).await {
                        error!("cannot open Airhand: {e:#}");
                        if tray.borrow().is_none() {
                            cx.update(|cx| cx.quit());
                        }
                        continue;
                    }
                    if let Some((handle, _)) = main.window {
                        main_id.set(Some(handle.window_id()));
                    }
                }
                Event::Quit => match &shell {
                    Some(shell) => shell.action(Action::Quit),
                    None => cx.update(|cx| cx.quit()),
                },
                Event::Action(action) => {
                    if let Some(shell) = &shell {
                        shell.action(action)
                    }
                }
                Event::Install { expected, manual } => {
                    if let Some(updater) = shell.as_ref().and_then(|s| s.updater.as_ref()) {
                        if manual {
                            updater.open_page(Some(&expected));
                        } else {
                            updater.install(expected);
                        }
                    }
                }
                Event::CopyCode(target) => {
                    // Re-check *current* state, never use cached menu text.
                    if let Some(code) = shell.as_ref().and_then(|s| target.current(&s.hub.borrow()))
                    {
                        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(code)));
                    }
                }
                #[cfg(target_os = "macos")]
                Event::ReceiveFiles => {
                    airhand_clipboard::clipfiles::macos::choose(None);
                }
                #[cfg(target_os = "macos")]
                Event::CancelReceive => airhand_clipboard::clipfiles::macos::cancel(),
            }
        }
    })
    .detach();
}

// Run follow-up UI only after the tray, session windows and single-instance
// guard have gone away. Never let it race an installation replacement.
#[cfg(windows)]
static STEP_ASIDE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn after_exit() {
    #[cfg(windows)]
    if STEP_ASIDE.load(std::sync::atomic::Ordering::Acquire) {
        // GPUI's quit-future budget may have expired on a slow filesystem.
        airhand_host::config::freeze();
        airhand_host::winsvc::user::step_aside();
    }
}

#[derive(Default)]
struct Desktop {
    window: Option<(AnyWindowHandle, Option<WeakEntity<Hub>>)>,
    // The event loop, not the current main window, owns the controller.
    workspace: Option<Entity<Workspace>>,
}

impl Desktop {
    async fn show(
        &mut self,
        navigate: Option<Destination>,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<()> {
        if let Some((handle, view)) = &self.window
            && handle
                .update(cx, |_, w, cx| {
                    cx.activate(true);
                    w.activate_window();
                    if let (Some(target), Some(view)) = (navigate, view) {
                        let _ = view.update(cx, |hub, cx| hub.navigate(target, w, cx));
                    }
                })
                .is_ok()
        {
            return Ok(());
        }
        self.window = None;
        // Never let a damaged controller profile disable hosting, the tray
        // or a user's ability to stop sharing. Retry on the next open.
        let loaded = match &self.workspace {
            Some(workspace) => workspace
                .update(cx, |state, cx| {
                    state.edit(cx, airhand_profile::Profile::refresh)
                })
                .await
                .map(|_| workspace.clone()),
            None => tokio::task::spawn_blocking(crate::load_profile)
                .await?
                .map(|profile| {
                    let workspace = cx.update(|cx| cx.new(|cx| Workspace::new(profile, cx)));
                    self.workspace = Some(workspace.clone());
                    workspace
                }),
        };
        let options = cx.update(ui::main_window);
        self.window = Some(match loaded {
            Ok(workspace) => {
                let task = cx.update(|cx| {
                    ui::open_glass(options, cx, move |w, cx| {
                        cx.activate(true);
                        cx.new(|cx| {
                            ui::track_size(w, cx);
                            let mut hub = Hub::new(workspace, w, cx);
                            if let Some(target) = navigate {
                                hub.navigate(target, w, cx);
                            }
                            hub
                        })
                    })
                });
                let (handle, view) = task.await?;
                (handle, Some(view.downgrade()))
            }
            Err(e) => {
                let (handle, _) = cx
                    .update(|cx| {
                        ui::open_glass(options, cx, move |w, cx| {
                            cx.new(|cx| crate::LoadError {
                                message: format!("{e:#}"),
                                local: crate::local::Local::attach(w, cx),
                            })
                        })
                    })
                    .await?;
                (handle, None)
            }
        });
        Ok(())
    }
}

#[cfg(all(test, windows, debug_assertions))]
mod tests;
