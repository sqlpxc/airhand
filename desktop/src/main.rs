#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
#[cfg(windows)]
mod components;
mod controller;
#[cfg(any(windows, target_os = "macos"))]
mod file_manager;
mod gaming;
mod hub;
mod input;
mod launch;
mod local;
mod logging;
mod playback;
mod preferences;
mod remote;
mod sessions;
mod shell;
mod startup;
mod terminal;
mod tray;
mod ui;
mod video_quality;
mod workspace;

use airhand_profile::Profile;
use gpui_kit::*;

fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    if let Some(code) = components::command() {
        std::process::exit(code);
    }
    // No Runtime, GPUI, user profile or media initialization in an SCM,
    // agent, installer, capture or terminal helper process.
    if let Some(code) = airhand_host::platform_command() {
        std::process::exit(code);
    }
    if let Some(arg) = std::env::args_os().nth(1) {
        #[cfg(target_os = "linux")]
        if arg == "--serve" && std::env::args_os().len() == 2 {
            return airhand_host::console::run();
        }
        if arg == "--version" {
            println!("Airhand {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        if arg == "--help" {
            println!("airhand [--controller | --host [--background] | --version]");
            #[cfg(target_os = "linux")]
            println!(
                "airhand --serve (interactive host) · airhand-headless x11|wayland [WIDTHxHEIGHT]"
            );
            return Ok(());
        }
    }
    airhand_host::enable_dpi_awareness();
    #[cfg(windows)]
    unsafe {
        // Match the shortcut's AppUserModelID even for portable launches.
        windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
            &windows::core::HSTRING::from(airhand_paths::DESKTOP_ID),
        )?;
    }
    logging::init();
    let start = match startup::Startup::prepare() {
        Ok(Some(start)) => start,
        Ok(None) => return Ok(()),
        Err(e) => return failed_start(e),
    };
    let _log = logging::start(&startup::paths().logs);
    let runtime = tokio::runtime::Runtime::new()?;
    let entered = runtime.enter();
    // Probe HEVC extensions/plugins outside the UI and networking threads.
    runtime.spawn_blocking(airhand_player::riv_video_mask);
    if !start.mode.isolated {
        #[cfg(target_os = "linux")]
        airhand_clipboard::clipfiles::linux::sweep_stale();
    }
    let (events, rx) = async_channel::unbounded();
    let app = gpui_kit::application()
        .with_assets(assets::AllAssets)
        .with_quit_mode(QuitMode::Explicit);
    #[cfg(target_os = "macos")]
    app.on_reopen({
        let tx = events.clone();
        move |_| {
            let _ = tx.try_send(tray::Event::Open);
        }
    });
    let preferences = preferences::Worker::start(startup::paths().clone());
    let launch = preferences.clone();
    app.run(move |cx| {
        gpui_kit::init(cx);
        // LaunchServices login has no --background argument. Inspect the
        // current Apple event before yielding to the preferences worker.
        #[cfg(target_os = "macos")]
        let start = {
            let mut start = start;
            if start.mode.resident && !start.mode.background && startup::login_launch() {
                start.mode.background = true;
            }
            start
        };
        launch.init(cx, move |cx| app::run(start, events, rx, cx));
    });
    // GPUI allows only a short wait in its quit callback. Where run returns,
    // give slow writes a bounded chance to finish before an upgrade.
    runtime.block_on(preferences.shutdown());
    app::after_exit();
    drop(entered);
    // A stuck native callback must not keep an old binary alive during upgrade.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    Ok(())
}

fn failed_start(error: anyhow::Error) -> anyhow::Result<()> {
    if std::env::var_os("AIRHAND_TEST_PROFILE").is_some() {
        return Err(error);
    }
    tracing::error!("startup failed: {error:#}");
    gpui_kit::application()
        .with_assets(assets::AllAssets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx| {
            gpui_kit::init(cx);
            ui::apply_theme(airhand_host::theme::Theme::System, cx);
            let options = ui::window("Airhand", 900., 540., cx);
            ui::open_glass(options, cx, move |_, cx| {
                cx.new(|_| LoadError {
                    message: format!("{error:#}"),
                    local: None,
                })
            })
            .detach_and_log_err(cx);
        });
    Ok(())
}

fn load_profile() -> anyhow::Result<Profile> {
    #[cfg(feature = "loopback-bench")]
    if std::env::var_os("AIRHAND_QPC_BENCH_V1").is_some() {
        anyhow::ensure!(
            std::env::var_os("AIRHAND_TEST_PROFILE").is_some(),
            "missing isolated benchmark profile"
        );
    }
    #[cfg(not(any(debug_assertions, feature = "loopback-bench")))]
    anyhow::ensure!(
        std::env::var_os("AIRHAND_TEST_PROFILE").is_none(),
        "test profiles require a benchmark build"
    );
    #[cfg(any(debug_assertions, feature = "loopback-bench"))]
    if std::env::var_os("AIRHAND_TEST_PROFILE").is_some() {
        let server: std::net::SocketAddr = std::env::var("AIRHAND_SERVER")?.parse()?;
        anyhow::ensure!(server.ip().is_loopback(), "test relay must use loopback");
        return Profile::isolated(startup::paths().controller.clone(), &server.to_string());
    }
    Profile::load(startup::paths())
}

struct LoadError {
    message: String,
    local: Option<Entity<local::Local>>,
}

impl Render for LoadError {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::scroll::ScrollableElement;
        use gpui_kit::prelude::FluentBuilder as _;
        ui::backdrop(window)
            .when(!window.is_fullscreen(), |el| {
                el.child(ui::caption(window, ui::row()))
            })
            .child(ui::column()
            .flex_1().min_h_0()
            .p_8()
            .gap_4()
            .child(ui::badge_icon("triangle-alert",rgb(ui::ORANGE),48.))
            .child(ui::heading(if self.local.is_some() {
                ui::tr("控制端不可用，本机共享仍在运行", "Controller unavailable. Local sharing is still running.")
            } else {
                ui::tr("无法打开 Airhand", "Could not open Airhand")
            }))
            .child(ui::tr("Airhand 没有重置已有设备和身份信息。请检查启动参数、账户和配置文件权限后重新打开。",
                "Your identity and devices were not reset. Check launch arguments, user account and configuration permissions, then try again."))
            .child(self.message.clone())
            .children(self.local.clone())
            .overflow_y_scrollbar()
            .id("startup-error"))
    }
}
