//! Dedicated Windows GUI process, isolated profile and offline loopback
//! relay. Dispatch events inside GPUI, never inject system pointer input.
use super::{Groups, Remote};
use crate::{
    controller::Controller,
    launch::{ConnectionMode, SessionLaunch},
    startup::{self, Installation, StartupMode},
    workspace::Workspace,
};
use gpui_kit::{
    App, AppContext, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    PlatformInput, Point, ScrollDelta, ScrollEvent, Window, point, px,
};
use std::{cell::Cell, rc::Rc, time::Duration};

fn lift(w: &mut Window, start: Point<Pixels>, end: Point<Pixels>, cx: &mut App) {
    let button = MouseButton::Left;
    w.dispatch_event(
        PlatformInput::MouseDown(MouseDownEvent {
            position: start,
            button,
            click_count: 1,
            ..Default::default()
        }),
        cx,
    );
    w.dispatch_event(
        PlatformInput::MouseMove(MouseMoveEvent {
            position: end,
            pressed_button: Some(button),
            ..Default::default()
        }),
        cx,
    );
}

fn release(w: &mut Window, end: Point<Pixels>, cx: &mut App) {
    w.dispatch_event(
        PlatformInput::MouseUp(MouseUpEvent {
            position: end,
            button: MouseButton::Left,
            click_count: 1,
            ..Default::default()
        }),
        cx,
    );
}

fn click(w: &mut Window, position: Point<Pixels>, cx: &mut App) {
    lift(w, position, position, cx);
    release(w, position, cx);
}

async fn move_first_tab_by_menu(group: &super::Group, cx: &mut gpui_kit::AsyncApp) {
    group
        .window
        .update(cx, |_, w, cx| {
            let tabs = group.tabs.upgrade().unwrap();
            let scroll = &tabs.read(cx).strip.scroll;
            let position = scroll.bounds_for_item(0).unwrap().center() + scroll.offset();
            let button = MouseButton::Right;
            w.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    position,
                    button,
                    click_count: 1,
                    ..Default::default()
                }),
                cx,
            );
            w.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    position,
                    button,
                    click_count: 1,
                    ..Default::default()
                }),
                cx,
            );
        })
        .unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(250))
        .await;
    group
        .window
        .update(cx, |_, w, cx| {
            for key in ["down", "enter"] {
                w.dispatch_event(
                    PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
                        keystroke: gpui_kit::Keystroke::parse(key).unwrap(),
                        is_held: false,
                        prefer_character_input: false,
                    }),
                    cx,
                );
            }
        })
        .unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(450))
        .await;
}

#[test]
#[ignore = "opens isolated GPUI windows; run in a dedicated process with AIRHAND_TEST_PROFILE"]
fn native_session_tabs() {
    airhand_host::enable_dpi_awareness();
    assert_eq!(std::env::var("AIRHAND_SERVER").unwrap(), "127.0.0.1:9");
    let path = std::path::PathBuf::from(std::env::var_os("AIRHAND_TEST_PROFILE").unwrap());
    assert!(path.is_absolute() && !path.exists());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    startup::select_storage(StartupMode {
        install: Installation::Portable,
        isolated: true,
        resident: false,
        background: false,
        share: false,
    })
    .unwrap();
    let done = Rc::new(Cell::new(false));
    let completed = done.clone();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            crate::preferences::Worker::start(startup::paths().clone()).init(cx, move |cx| {
                crate::sessions::init(cx);
                let profile = crate::load_profile().unwrap();
                let controller = Controller::relay(&profile, &profile.server).unwrap();
                let workspace = cx.new(|cx| Workspace::new(profile.clone(), cx));
                let launch = move |index, cx: &mut App| {
                    Remote::open(
                        SessionLaunch {
                            device: airhand_profile::Device {
                                code: format!("{:06}", 100000 + index),
                                server: profile.server.clone(),
                                ..Default::default()
                            },
                            mode: if index == 1 {
                                ConnectionMode::Control
                            } else {
                                ConnectionMode::Watch
                            },
                            view: Vec::new(),
                            extension_override: None,
                            session: profile.session_defaults,
                            route: profile.route,
                        },
                        controller.clone(),
                        workspace.clone(),
                        cx,
                    )
                };
                let first = launch(1, cx);
                let second = launch(2, cx);
                cx.spawn(async move |cx| {
                    let a = first.await.unwrap();
                    let b = second.await.unwrap();
                    let delay = Duration::from_millis(450);
                    cx.background_executor().timer(delay).await;
                    let main = cx.update(|cx| {
                        assert_eq!(cx.windows().len(), 1);
                        cx.global::<Groups>().windows[0].clone()
                    });
                    let tabs = main.tabs.upgrade().unwrap();
                    let second_slot = main
                        .window
                        .update(cx, |_, w, cx| {
                            let scroll = tabs.read(cx).strip.scroll.clone();
                            let start = scroll.bounds_for_item(0).unwrap().center();
                            assert!(b.read(cx).selected && !a.read(cx).selected);
                            click(w, start, cx);
                            assert!(a.read(cx).selected && !b.read(cx).selected);
                            let end = scroll.bounds_for_item(1).unwrap().center();
                            lift(w, start, end, cx);
                            end
                        })
                        .unwrap();
                    // Keep the button down across real layout/animation frames.
                    cx.background_executor().timer(delay).await;
                    main.window
                        .update(cx, |_, w, cx| {
                            assert_eq!(tabs.read(cx).views[0], a);
                            release(w, second_slot, cx);
                            assert_eq!(tabs.read(cx).views[1], a);
                        })
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    let detach_at = second_slot + point(px(80.), px(120.));
                    main.window
                        .update(cx, |_, w, cx| lift(w, second_slot, detach_at, cx))
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    main.window
                        .update(cx, |_, w, cx| release(w, detach_at, cx))
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    let detached = cx.update(|cx| {
                        assert_eq!(cx.windows().len(), 2);
                        assert!(b.read(cx).selected && a.read(cx).selected);
                        assert_ne!(a.read(cx).window, main.window);
                        cx.global::<Groups>().windows[1].clone()
                    });
                    for i in 3..=10 {
                        cx.update(|cx| launch(i, cx)).await.unwrap();
                    }
                    cx.background_executor().timer(delay).await;
                    main.window
                        .update(cx, |_, w, cx| {
                            assert_eq!(tabs.read(cx).views.len(), 9);
                            let scroll = tabs.read(cx).strip.scroll.clone();
                            assert!(scroll.max_offset().x > px(0.));
                            let right = scroll.offset();
                            let slot = scroll.bounds_for_item(7).unwrap();
                            let label = slot.center() + right;
                            let wheel = |position, lines| {
                                PlatformInput::Scroll(ScrollEvent {
                                    position,
                                    delta: ScrollDelta::Lines(point(0., lines)),
                                    ..Default::default()
                                })
                            };
                            // A wheel turn, even with the wheel pressed, must
                            // scroll the strip without closing or selecting a tab.
                            w.dispatch_event(
                                PlatformInput::MouseDown(MouseDownEvent {
                                    button: MouseButton::Middle,
                                    position: label,
                                    ..Default::default()
                                }),
                                cx,
                            );
                            w.dispatch_event(wheel(label, 3.), cx);
                            w.dispatch_event(
                                PlatformInput::MouseUp(MouseUpEvent {
                                    button: MouseButton::Middle,
                                    position: label,
                                    ..Default::default()
                                }),
                                cx,
                            );
                            assert!(scroll.offset().x > right.x);
                            assert_eq!(tabs.read(cx).views.len(), 9);
                            let close =
                                point(slot.right() - px(16.), slot.center().y) + scroll.offset();
                            w.dispatch_event(wheel(close, -3.), cx);
                            assert_eq!(scroll.offset(), right);
                            assert_eq!(tabs.read(cx).current(), tabs.read(cx).views.last());
                            let overview = point(scroll.bounds().left() - px(30.), px(16.));
                            click(w, overview, cx);
                        })
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    main.window
                        .update(cx, |_, w, cx| {
                            assert!(tabs.read(cx).views.iter().all(|v| !v.read(cx).selected));
                            let (count, overflow, _) = tabs
                                .read(cx)
                                .overview
                                .as_ref()
                                .unwrap()
                                .read(cx)
                                .layout_info();
                            assert_eq!(count, 10);
                            assert!(overflow > px(0.));
                            w.dispatch_event(
                                PlatformInput::Scroll(ScrollEvent {
                                    position: point(px(180.), px(200.)),
                                    delta: ScrollDelta::Lines(point(0., -10.)),
                                    ..Default::default()
                                }),
                                cx,
                            );
                            w.activate_window();
                        })
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    cx.update(|cx| {
                        let grid = tabs.read(cx).overview.as_ref().unwrap().read(cx);
                        assert!(grid.layout_info().2 < px(0.));
                    });
                    detached
                        .window
                        .update(cx, |_, w, _| w.activate_window())
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    let drop_at = main
                        .window
                        .update(cx, |_, w, _| {
                            let client = super::drag::Client::new(w).unwrap();
                            // Drop on an exposed part of the target, not through
                            // an overlapping window or an unrelated overlay.
                            (1..10)
                                .map(|i| point(w.viewport_size().width * (i as f32 / 10.), px(16.)))
                                .find(|p| client.tab_target(client.screen(*p)).is_some())
                                .map(|p| w.bounds().origin + p)
                                .expect("the two test windows must both be visible")
                        })
                        .unwrap();
                    let drop_at = detached
                        .window
                        .update(cx, |_, w, cx| {
                            let group = detached.tabs.upgrade().unwrap();
                            let start = group
                                .read(cx)
                                .strip
                                .scroll
                                .bounds_for_item(0)
                                .unwrap()
                                .center();
                            let local = drop_at - w.bounds().origin;
                            lift(w, start, local, cx);
                            local
                        })
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    let slot = detached
                        .window
                        .update(cx, |_, w, cx| {
                            let target = cx.global::<Groups>().drop_target.as_ref().unwrap();
                            assert_eq!(target.window, main.window.window_id());
                            let index = target.index;
                            release(w, drop_at, cx);
                            index
                        })
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    main.window
                        .update(cx, |_, w, cx| {
                            assert_eq!(cx.windows().len(), 1);
                            assert!(a.read(cx).selected);
                            assert_eq!(a.read(cx).window, main.window);
                            assert_eq!(tabs.read(cx).views[slot], a);
                            assert!(tabs.read(cx).overview.is_none());
                            a.update(cx, |remote, cx| remote.disconnect(w, cx));
                        })
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    main.window
                        .update(cx, |_, w, cx| {
                            tabs.update(cx, |t, cx| {
                                assert_eq!(t.views.len(), 9);
                                assert!(t.current().unwrap().read(cx).selected);
                                t.toggle_overview(w, cx);
                            });
                        })
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    main.window
                        .update(cx, |_, w, cx| {
                            let grid = tabs.read(cx).overview.as_ref().unwrap().read(cx);
                            assert_eq!(grid.layout_info(), (9, px(0.), px(0.)));
                            let tile = point(px(120.), px(100.));
                            click(w, tile, cx);
                        })
                        .unwrap();
                    cx.background_executor().timer(delay).await;
                    cx.update(|cx| {
                        assert!(b.read(cx).selected);
                        assert!(tabs.read(cx).overview.is_none());
                    });
                    move_first_tab_by_menu(&main, cx).await;
                    let detached = cx.update(|cx| {
                        assert_ne!(b.read(cx).window, main.window);
                        cx.global::<Groups>().windows[1].clone()
                    });
                    move_first_tab_by_menu(&detached, cx).await;
                    main.window
                        .update(cx, |_, w, cx| {
                            assert_eq!(b.read(cx).window, main.window);
                            assert_eq!(cx.windows().len(), 1);
                            w.remove_window();
                        })
                        .unwrap();
                    completed.set(true);
                    cx.update(|cx| cx.quit());
                })
                .detach();
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(20))
                        .await;
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        });
    assert!(done.get());
}
