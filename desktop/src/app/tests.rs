use super::*;
use crate::startup::{Installation, StartupMode};
use std::{cell::Cell, time::Duration};

fn with_preferences(ready: impl FnOnce(&mut App) + 'static) -> impl FnOnce(&mut App) {
    move |cx| {
        gpui_kit::init(cx);
        crate::preferences::Worker::start(crate::startup::paths().clone()).init(cx, ready);
    }
}

/// Run in a dedicated process on a Windows graphical desktop. The caller must
/// supply a fresh isolated profile and a loopback endpoint. No system service,
/// auto-start changes, capture devices, clipboard reads or injected input.
#[test]
#[ignore = "creates only test-owned windows and a temporary tray icon"]
fn native_tray_lifecycle() {
    let path = std::path::PathBuf::from(std::env::var_os("AIRHAND_TEST_PROFILE").unwrap());
    assert!(path.is_absolute() && !path.exists());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    // This test creates the tray directly, bypassing CLI argument parsing.
    crate::startup::select_storage(StartupMode {
        install: Installation::Portable,
        share: false,
        background: false,
        resident: false,
        isolated: true,
    })
    .unwrap();
    let done = Rc::new(Cell::new(false));
    let completed = done.clone();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .run(with_preferences(move |cx| {
            let (tx, rx) = async_channel::unbounded();
            let mode = StartupMode {
                install: Installation::Portable,
                share: false,
                background: true,
                resident: true,
                isolated: true,
            };
            run(
                Startup {
                    mode,
                    instance: None,
                },
                tx.clone(),
                rx,
                cx,
            );
            let shell = Shell::get(cx).unwrap();
            cx.spawn(async move |cx| {
                let delay = Duration::from_millis(400);
                cx.background_executor().timer(delay).await;
                assert!(
                    cx.update(|cx| cx.windows().is_empty()),
                    "background startup opened a window"
                );
                for round in 0..3 {
                    for action in [
                        Event::Open,
                        Event::Open,
                        Event::Navigate(Destination::Settings),
                        Event::Navigate(Destination::ManageRelays),
                        Event::Navigate(Destination::LocalTerminals),
                        Event::Navigate(Destination::Local),
                        Event::Navigate(Destination::Components),
                    ] {
                        tx.send(action).await.unwrap();
                        cx.background_executor().timer(delay).await;
                        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
                    }
                    shell.hub.send_modify(|s| {
                        // Reopen General and Components with and without host-only controls.
                        s.user_autostart = (round == 0).then_some(true);
                        s.host.virtual_display_gpu = (round == 0).then(String::new);
                        // Next visit exercises both attached and background rows
                        // without starting a PTY or asking for its output.
                        s.host.terminals = vec![airhand_link::host::terminal::LocalTerm {
                            number: 4,
                            name: "Preview".into(),
                            relay: airhand_link::lan::NAMESPACE.into(),
                            attached: round == 0,
                        }];
                        s.host.relays.reverse();
                        for relay in &mut s.host.relays {
                            relay.paired = round;
                        }
                    });
                    cx.update(|cx| {
                        let window = cx.windows()[0];
                        window
                            .update(cx, |_, window, _| window.remove_window())
                            .unwrap();
                    });
                    cx.background_executor().timer(delay).await;
                    assert!(cx.update(|cx| cx.windows().is_empty()));
                }
                completed.set(true);
                cx.update(|cx| cx.quit());
            })
            .detach();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(25))
                    .await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        }));
    assert!(done.get(), "test app quit prematurely");
}
