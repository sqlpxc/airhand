//! 私有 D-Bus 上的简化门户。检查实际发出的 a{sv}，不需要桌面、PipeWire 或真实授权。

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender};

use super::*;
use crate::config;

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn connect(address: &str) -> DBusConnection {
    DBusConnection::for_address_sync(
        address,
        DBusConnectionFlags::AUTHENTICATION_CLIENT | DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None,
        gio::Cancellable::NONE,
    )
    .unwrap()
}

type EisReply = Result<UnixStream, &'static str>;

fn with_portal(
    devices: u32,
    test: impl FnOnce(&DBusConnection, Receiver<(String, Dict)>, Sender<EisReply>),
) {
    with_sources(devices, MONITOR, MONITOR, test);
}

fn with_sources(
    devices: u32,
    available: u32,
    returned: u32,
    test: impl FnOnce(&DBusConnection, Receiver<(String, Dict)>, Sender<EisReply>),
) {
    let mut daemon = Daemon(
        Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let address = BufReader::new(daemon.0.stdout.take().unwrap())
        .lines()
        .next()
        .unwrap()
        .unwrap();
    let bus = connect(&address);
    let (ready, started) = std::sync::mpsc::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (sent, calls) = std::sync::mpsc::channel();
    let (respond, replies) = std::sync::mpsc::channel::<EisReply>();
    let worker = std::thread::spawn(move || {
        glib::MainContext::new().block_on(async {
        let service = connect(&address);
        service.call_sync(
            Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", "org.freedesktop.DBus",
            "RequestName", Some(&(BUS, 0u32).to_variant()), None, DBusCallFlags::NONE,
            1000, gio::Cancellable::NONE,
        ).unwrap();
        let replies = Arc::new(Mutex::new(replies));
        for (interface, select) in [(CAST, "SelectSources"), (DESKTOP, "SelectDevices")] {
            let info = gio::DBusNodeInfo::for_xml(&format!(r#"<node><interface name="{interface}">
                <property name="version" type="u" access="read"/>
                <property name="AvailableDeviceTypes" type="u" access="read"/>
                <property name="AvailableCursorModes" type="u" access="read"/>
                <property name="AvailableSourceTypes" type="u" access="read"/>
                <method name="CreateSession"><arg type="a{{sv}}"/><arg direction="out" type="o"/></method>
                <method name="{select}"><arg type="o"/><arg type="a{{sv}}"/><arg direction="out" type="o"/></method>
                <method name="Start"><arg type="o"/><arg type="s"/><arg type="a{{sv}}"/><arg direction="out" type="o"/></method>
                <method name="OpenPipeWireRemote"><arg type="o"/><arg type="a{{sv}}"/><arg direction="out" type="h"/></method>
                <method name="ConnectToEIS"><arg type="o"/><arg type="a{{sv}}"/><arg direction="out" type="h"/></method>
                <method name="NotifyPointerMotion"><arg type="o"/><arg type="a{{sv}}"/><arg type="d"/><arg type="d"/></method>
            </interface></node>"#)).unwrap().lookup_interface(interface).unwrap();
            let sent = sent.clone();
            let replies = replies.clone();
            let seq = AtomicU32::new(0);
            service.register_object(PATH, &info)
            .method_call(move |bus, sender, _, _, method, args, invocation| {
                let mut result = Dict::new();
                match method {
                    "CreateSession" => {
                        result.insert("session_handle".into(), "/test/session".to_variant());
                    }
                    "Start" => {
                        let n = seq.fetch_add(1, Ordering::Relaxed);
                        let props = Dict::from([
                            ("source_type".into(), returned.to_variant()),
                            ("mapping_id".into(), "right".to_variant()),
                            ("size".into(), (2304, 1440).to_variant()),
                        ]);
                        result.insert("streams".into(), vec![(47u32, props)].to_variant());
                        result.insert("devices".into(), devices.to_variant());
                        result.insert("restore_token".into(), format!("{interface}_{n}").to_variant());
                    }
                    "OpenPipeWireRemote" => {
                        // 有句柄但没有随消息传递文件描述符。
                        invocation.return_value(Some(&(Handle(0),).to_variant()));
                        return;
                    }
                    "ConnectToEIS" => {
                        let handle = args.child_get::<ObjectPath>(0);
                        let options = args.child_get::<Dict>(1);
                        let _ = sent.send((format!("{interface}.{method}:{}", handle.as_str()), options));
                        match replies.lock().unwrap().try_recv().unwrap_or(Err("org.freedesktop.DBus.Error.Failed")) {
                            Ok(socket) => {
                                // 故意不放在第 0 个位置，验证使用 h 指定的 fd。
                                let (other, _) = UnixStream::pair().unwrap();
                                let fds = gio::UnixFDList::from_array([other, socket]);
                                invocation.return_value_with_unix_fd_list(
                                    Some(&(Handle(1),).to_variant()), Some(&fds));
                            }
                            Err(name) => invocation.return_dbus_error(name, "test"),
                        }
                        return;
                    }
                    "NotifyPointerMotion" => {
                        let _ = sent.send((method.to_owned(), args.child_get::<Dict>(1)));
                        invocation.return_value(None);
                        return;
                    }
                    _ => {
                        let options = args.child_get::<Dict>(1);
                        let _ = sent.send((method.to_owned(), options));
                    }
                }
                let path = ObjectPath::try_from("/test/request").unwrap();
                invocation.return_value(Some(&(&path,).to_variant()));
                let _ = bus.emit_signal(sender, &path, "org.freedesktop.portal.Request",
                    "Response", Some(&(0u32, result).to_variant()));
            })
            .property(move |_, _, _, _, name| {
                match name {
                    "version" => 4u32,
                    "AvailableSourceTypes" => available,
                    _ => KEYBOARD | POINTER,
                }.to_variant()
            })
            .build().unwrap();
        }
        ready.send(()).unwrap();
        let _ = stopped.await;
        let _ = service.close_sync(gio::Cancellable::NONE);
    })
    });
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    test(&bus, calls, respond);
    let _ = stop.send(());
    worker.join().unwrap();
}

#[test]
#[ignore = "requires dbus-daemon"]
fn portal_remote_requires_an_fd_list() {
    with_portal(0, |bus, _, _| {
        let (closed, _rx) = mpsc::unbounded_channel();
        let started = glib::MainContext::new()
            .block_on(share(
                bus,
                closed,
                true,
                None,
                &mut Attempt::new(Mode::Portal, None),
            ))
            .unwrap()
            .unwrap();
        assert_eq!(
            started.session.remote().unwrap_err().to_string(),
            "missing PipeWire socket"
        );
    });
}

#[test]
#[ignore = "requires dbus-daemon"]
fn portal_restore() {
    with_portal(KEYBOARD, |bus, calls, _| restore(bus, calls));
}

#[test]
#[ignore = "requires dbus-daemon"]
fn portal_virtual_monitor() {
    for (available, returned, accepted) in [(1, 1, false), (5, 1, false), (5, 4, true)] {
        with_sources(0, available, returned, |bus, calls, _| {
            let (closed, _rx) = mpsc::unbounded_channel();
            let mut attempt = Attempt::new(Mode::Virtual, None);
            let result =
                glib::MainContext::new().block_on(share(bus, closed, true, None, &mut attempt));
            assert_eq!(matches!(result, Ok(Some(_))), accepted);
            if !accepted {
                assert_eq!(attempt.info.phase, Approval::VirtualUnavailable);
            }
            if available & VIRTUAL_MONITOR != 0 {
                let (method, options) = calls.try_recv().unwrap();
                assert_eq!(method, "SelectSources");
                assert_eq!(options["types"].get::<u32>(), Some(4));
                assert_eq!(options["multiple"].get::<bool>(), Some(false));
                assert!(!options.contains_key("persist_mode"));
                assert!(!options.contains_key("restore_token"));
            }
            assert!(calls.try_recv().is_err(), "unexpected fallback or retry");
        });
    }
}

fn restore(bus: &DBusConnection, calls: Receiver<(String, Dict)>) {
    let dir = tempfile::tempdir().unwrap();
    let key = [7; 32];
    let host = dir.path().join("host");
    airhand_paths::ensure_private_dir(&host).unwrap();
    config::TEST_PATH.with(|p| *p.borrow_mut() = Some(host.join("config.toml")));
    std::fs::write(
        config::path().unwrap(),
        format!(
            "wayland_mode = 'remember'\n[[relays]]\nserver = 'home:4433'\nfingerprint = ''\nenabled = true\n[[relays.paired]]\nkey = '{}'\n",
            airhand_link::secure::hex(&key)
        ),
    )
    .unwrap();
    let context = glib::MainContext::new();
    for (view_only, remember, expected, end) in [
        (false, false, None, None),
        (false, true, None, None),
        (true, true, None, None),
        (false, true, Some(format!("{DESKTOP}_1")), Some(End::Lost)),
        (true, true, Some(format!("{CAST}_0")), None),
        (
            false,
            true,
            Some(format!("{DESKTOP}_2")),
            Some(End::Revoked),
        ),
        (false, true, None, None),
    ] {
        let (closed, _rx) = mpsc::unbounded_channel();
        let mut attempt = Attempt::new(
            if remember {
                Mode::Remember
            } else {
                Mode::Portal
            },
            None,
        );
        let Started { session, eis } = context
            .block_on(share(
                bus,
                closed,
                view_only,
                remember.then_some(("home:4433".to_owned(), key)),
                &mut attempt,
            ))
            .unwrap()
            .unwrap();
        assert!(eis.is_none());
        assert_eq!(session.devices, if view_only { 0 } else { KEYBOARD });
        assert_eq!(attempt.grant.is_some(), remember);
        if remember {
            assert_eq!(attempt.info.phase, Approval::Saved);
            assert_eq!(attempt.info.restoring, expected.is_some());
        }
        let options = |method| {
            let (name, options) = calls.try_recv().unwrap();
            assert_eq!(name, method);
            options
        };
        let check = |opts: Dict, persist: bool| {
            assert_eq!(
                opts.get("persist_mode").and_then(Variant::get::<u32>),
                persist.then_some(2)
            );
            assert_eq!(
                opts.get("restore_token").and_then(Variant::str),
                expected.as_deref().filter(|_| persist)
            );
        };
        if !view_only {
            check(options("SelectDevices"), remember);
        }
        check(options("SelectSources"), remember && view_only);
        if let Some(reason) = end {
            attempt.ended(reason);
        }
    }
    config::TEST_PATH.with(|p| *p.borrow_mut() = None);
}

#[test]
#[ignore = "requires dbus-daemon"]
fn portal_eis() {
    use crate::runtime::input::InjectorThread;
    use airhand_proto::session::InputEvent;
    use reis::eis::{Context, Request, pointer_absolute};

    with_portal(POINTER, |bus, calls, respond| {
        glib::MainContext::new().block_on(async {
            let start = || async {
                let (closed, _rx) = mpsc::unbounded_channel();
                let started = share(
                    bus,
                    closed,
                    false,
                    None,
                    &mut Attempt::new(Mode::Portal, None),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(calls.try_recv().unwrap().0, "SelectDevices");
                assert_eq!(calls.try_recv().unwrap().0, "SelectSources");
                let (call, options) = calls.try_recv().unwrap();
                assert_eq!(call, format!("{DESKTOP}.ConnectToEIS:/test/session"));
                assert!(options.is_empty());
                started
            };
            respond
                .send(Err("org.freedesktop.DBus.Error.UnknownMethod"))
                .unwrap();
            let mut legacy = start().await;
            assert!(legacy.session.eis.is_none() && legacy.eis.is_none());
            assert_eq!(legacy.session.devices, POINTER);
            let notify = |session: &Session| {
                session.notify(
                    "NotifyPointerMotion",
                    (&session.handle, Dict::new(), 1., 2.).to_variant(),
                )
            };
            notify(&legacy.session).unwrap();
            assert_eq!(calls.try_recv().unwrap().0, "NotifyPointerMotion");
            // 老接口、缺少或重复的映射：根本不向门户发 ConnectToEIS。
            assert!(legacy.session.connect_eis(1).await.unwrap().is_none());
            legacy.session.streams.push(Stream::new(48, Dict::new()));
            assert!(legacy.session.connect_eis(2).await.unwrap().is_none());
            legacy.session.streams[1].mapping_id = Some("right".into());
            assert!(legacy.session.connect_eis(2).await.unwrap().is_none());
            assert!(calls.try_recv().is_err());
            respond
                .send(Err("org.freedesktop.DBus.Error.AccessDenied"))
                .unwrap();
            assert_eq!(start().await.session.devices, 0);
            let (bad, _) = UnixStream::pair().unwrap();
            respond.send(Ok(bad)).unwrap();
            assert_eq!(start().await.session.devices, 0);

            let (socket, client) = UnixStream::pair().unwrap();
            let server = Context::new(socket).unwrap();
            respond.send(Ok(client)).unwrap();
            let exercise = async {
                let (started, _) = tokio::join!(start(), eis::tests::setup(&server, POINTER));
                let session = Arc::new(started.session);
                assert!(session.eis.is_some());
                assert!(notify(&session).is_err());
                session.streams[0].set_pixels((3072, 1920));
                let layout = session.displays();
                assert_eq!((layout[0].width, layout[0].height), (2304, 1440));
                let check = async {
                    // 仅观看再切回控制会重建注入线程，但不能再次连接 EIS。
                    for _ in 0..2 {
                        let mut input = InjectorThread::wayland(Share::Portal(session.clone()));
                        input.handle(
                            vec![InputEvent::MouseMove {
                                stream: 0,
                                x: 1.,
                                y: 1.,
                            }],
                            &layout,
                        );
                        assert!(matches!(
                            eis::tests::framed(&server, 9).await,
                            Request::PointerAbsolute(
                                _,
                                pointer_absolute::Request::MotionAbsolute { x: 4223., y: 1519. }
                            )
                        ));
                    }
                    assert!(calls.try_recv().is_err());
                };
                tokio::select! {
                    _ = check => (),
                    result = started.eis.unwrap().run() => panic!("EIS closed: {result:?}"),
                }
            };
            tokio::select! {
                _ = exercise => (),
                _ = glib::timeout_future(Duration::from_secs(5)) => panic!("EIS test timed out"),
            }
        });
    });
}
