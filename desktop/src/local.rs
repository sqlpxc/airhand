//! Local-only controls. The shell owns the host; closing this view never stops it.
mod access;
mod commands;
mod lan;
#[cfg(any(windows, target_os = "macos"))]
mod privacy;
mod settings;
mod terminals;
#[cfg(windows)]
mod windows;

use std::collections::HashMap;
use std::time::Duration;

use airhand_host::{
    management::Action,
    status::{HostRuntime, HostView, RelayView},
};
use airhand_link::ServerState;
use gpui_kit::component::{
    ActiveTheme, Disableable, Sizable,
    button::{Button, ButtonVariants},
    switch::Switch,
};
use gpui_kit::{prelude::*, *};

use crate::hub::Destination;
use crate::{shell::Shell, ui::*};
use commands::{Field, Progress};

impl EventEmitter<Destination> for Local {}

pub(crate) fn lan_status(server: Option<&ServerState>) -> (u32, &'static str) {
    match server {
        None => (MUTED, tr("已关闭", "Off")),
        Some(ServerState::Connected) => (GREEN, tr("监听中", "Listening")),
        Some(ServerState::Connecting) => (ORANGE, tr("正在启动…", "Starting…")),
        Some(ServerState::Disconnected { .. }) => (ORANGE, tr("暂不可用", "Unavailable")),
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Area {
    #[default]
    Sharing,
    Permissions,
}

pub struct Local {
    area: Area,
    shell: Shell,
    state: HostView,
    lan: lan::Panel,
    _updates: Task<()>,
    progress: HashMap<Field, Progress>,
    confirmation: Option<commands::Confirmation>,
    // Dropping these tasks cancels them, including any pending terminal read.
    reveal: Option<(String, Task<()>)>,
    copied: Option<(String, access::Code, Task<()>)>,
    reader: Option<terminals::Reader>,
    #[cfg(windows)]
    display: windows::Display,
}

impl Local {
    pub fn attach(window: &mut Window, cx: &mut App) -> Option<Entity<Self>> {
        let shell = Shell::get(cx)?;
        let mut updates = shell.hub.subscribe();
        let state = HostView::of(&updates.borrow_and_update());
        Some(cx.new(|cx: &mut Context<Self>| {
            // The host can also be shown without the hub on a profile error.
            cx.observe_window_activation(window, |this, w, cx| {
                if !w.is_window_active() {
                    this.conceal();
                    cx.notify();
                }
            })
            .detach();
            let watcher = cx.spawn(async move |this, cx| {
                while updates.changed().await.is_ok() {
                    // Never hold the watch read lock across a UI update or an action.
                    let next = HostView::of(&updates.borrow_and_update());
                    if this.update(cx, |this, cx| this.sync(next, cx)).is_err() {
                        break;
                    }
                }
            });
            Self {
                area: Area::default(),
                shell,
                state,
                lan: Default::default(),
                _updates: watcher,
                progress: HashMap::new(),
                confirmation: None,
                reveal: None,
                copied: None,
                reader: None,
                #[cfg(windows)]
                display: Default::default(),
            }
        }))
    }

    /// Don't keep terminal contents or a revealed pairing code behind another page.
    pub fn conceal(&mut self) {
        self.reveal = None;
        self.copied = None;
        self.reader = None;
    }

    pub(crate) fn show_sharing(&mut self, cx: &mut Context<Self>) {
        self.conceal();
        self.area = Area::Sharing;
        cx.notify();
    }

    fn sync(&mut self, mut next: HostView, cx: &mut Context<Self>) {
        for relay in &mut next.relays {
            if let Some(previous) = self.state.relay(relay.choice.namespace())
                && previous.choice == relay.choice
                && keep_relay_feedback(&previous.server, &relay.server)
            {
                relay.server.clone_from(&previous.server);
            }
        }
        if next == self.state {
            return;
        }
        if next.lan != self.state.lan || next.runtime != self.state.runtime {
            self.lan.port = None;
            self.lan.confirmation = None;
        }
        if self.confirmation.as_ref().is_some_and(|p| !p.valid(&next)) {
            self.confirmation = None;
        }
        if next.runtime != HostRuntime::Running {
            self.area = Area::Sharing;
            self.conceal();
        } else {
            if let Some((server, _)) = &self.reveal
                && !access::same_codes(self.state.relay(server), next.relay(server))
            {
                self.reveal = None;
            }
            if let Some((server, _, _)) = &self.copied
                && !access::same_codes(self.state.relay(server), next.relay(server))
            {
                self.copied = None;
            }
            if let Some(reader) = &self.reader
                && !reader.current(&next)
            {
                self.reader = None;
            }
        }
        self.progress
            .retain(|key, _| !key.changed(&self.state, &next));
        #[cfg(windows)]
        if self.state.privacy_settings != next.privacy_settings {
            self.display.invalid_image = false;
        }
        self.state = next;
        cx.notify();
    }

    fn header(&self) -> Div {
        let h = &self.state;
        let (color, status) = match h.runtime {
            HostRuntime::Stopped => (ORANGE, tr("服务未运行", "Service stopped").to_owned()),
            HostRuntime::Starting => (ORANGE, tr("服务启动中", "Service starting").to_owned()),
            HostRuntime::Elsewhere => (
                MUTED,
                tr("在其他用户处运行", "Running for another user").to_owned(),
            ),
            HostRuntime::Running if h.relays.is_empty() && h.lan_access.is_none() => {
                (MUTED, tr("未共享", "Not sharing").to_owned())
            }
            HostRuntime::Running if h.relays.is_empty() => {
                match h.lan_access.as_ref().map(|v| &v.server) {
                    Some(ServerState::Connected) => {
                        (GREEN, tr("局域网监听中", "Listening on LAN").to_owned())
                    }
                    Some(ServerState::Disconnected { .. }) => {
                        (ORANGE, tr("局域网不可用", "LAN unavailable").to_owned())
                    }
                    _ => (ORANGE, tr("局域网启动中", "Starting LAN…").to_owned()),
                }
            }
            HostRuntime::Running => {
                let total = h.relays.len();
                let connected = h
                    .relays
                    .iter()
                    .filter(|r| r.server == ServerState::Connected)
                    .count();
                let mut status = airhand_host::tr!(
                    "在线服务器：{connected}/{total}",
                    "Relays online: {connected}/{total}"
                );
                let mut ready = connected == total;
                if let Some(lan) = &h.lan_access {
                    if lan.ready() {
                        status.push_str(tr(" · 局域网监听中", " · Listening on LAN"));
                    } else {
                        ready = false;
                        status.push_str(tr(" · 局域网未就绪", " · LAN not ready"));
                    }
                }
                (if ready { GREEN } else { ORANGE }, status)
            }
        };
        let (name, _) = airhand_host::sysinfo::host_identity();
        row()
            .justify_between()
            .flex_wrap()
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(heading(tr("共享本机", "Share this device")))
                    .when(!name.is_empty(), |v| {
                        v.child(note(access::device_name(&name)).truncate())
                    }),
            )
            .child(
                row()
                    .rounded_full()
                    .px_3()
                    .py_1()
                    .bg(rgba((color << 8) | 0x16))
                    .child(dot(color))
                    .child(div().font_weight(FontWeight::MEDIUM).child(status)),
            )
    }

    fn service(&self, cx: &mut Context<Self>) -> Div {
        let stopped = self.state.runtime == HostRuntime::Stopped;
        let detail = match self.state.runtime {
            HostRuntime::Stopped => tr(
                "被控服务没有运行，暂时无法远程控制本机。",
                "The host service is stopped. You can’t connect to this computer remotely.",
            ),
            HostRuntime::Elsewhere => tr(
                "被控服务正在另一位用户的会话中运行。请在那位用户的 Airhand 窗口查看共享信息。",
                "The host is running in another user’s session. Open Airhand in that session to see sharing details.",
            ),
            _ => tr(
                "正在等待被控服务启动…",
                "Waiting for the host service to start…",
            ),
        };
        section("monitor", tr("被控服务", "Host service"))
            .child(note(detail))
            .when(stopped, |card| {
                card.child(
                    row().child(
                        self.button(
                            "start-service",
                            tr("启动服务", "Start service"),
                            Action::StartService,
                            cx,
                        )
                        .primary(),
                    ),
                )
            })
            .children(self.feedback(Field::Service, cx))
    }
}

fn description(title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Div {
    column()
        .flex_1()
        .min_w_0()
        .gap_1()
        .child(div().font_weight(FontWeight::MEDIUM).child(title.into()))
        .child(note(detail))
}

fn warning(text: impl Into<SharedString>) -> Div {
    row()
        .w_full()
        .rounded_lg()
        .p_3()
        .bg(rgba(0xe698331a))
        .child(icon("triangle-alert", 16.).text_color(rgb(ORANGE)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(13.))
                .child(text.into()),
        )
}

impl Render for Local {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !window.is_window_active() {
            self.conceal();
        }
        let h = &self.state;
        self.lan.update_images(&h.lan_addresses, window);
        let mut page = column()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_4()
            .child(self.header());
        if h.runtime != HostRuntime::Running {
            return page.child(self.service(cx));
        }
        let access = self.access(cx);
        let mut tools = row().flex_wrap();
        if access.is_some() || h.privacy_settings.is_some() {
            let mut tabs = capsule();
            for (area, title) in [
                (Area::Sharing, tr("共享与配对", "Sharing & pairing")),
                (Area::Permissions, tr("访问与隐私", "Access & privacy")),
            ] {
                tabs = tabs.child(
                    segment(title, title, self.area == area).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if this.area != area {
                                this.conceal();
                                this.area = area;
                                cx.notify();
                            }
                        },
                    )),
                );
            }
            tools = tools.justify_between().child(tabs);
        } else {
            self.area = Area::Sharing;
            tools = tools.justify_end();
        }
        page = page.child(
            tools.child(
                Button::new("manage-host-relays")
                    .small()
                    .icon(icon("server", 16.))
                    .label(tr("管理服务器", "Manage relays"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Destination::ManageRelays))),
            ),
        );
        // Never hide incoming sessions or a host warning behind a tab.
        if !h.controllers.is_empty() || !h.terminals.is_empty() {
            page = page.child(self.connections(cx));
        }
        for relay in &h.relays {
            if let ServerState::Disconnected { reason } = &relay.server {
                page = page.child(warning(format!(
                    "{}  ·  {}",
                    relay.choice.namespace(),
                    crate::ui::problem_message(reason)
                )));
            }
        }
        page = page.children(self.permissions(cx));
        if h.user_install {
            page = page.child(warning(tr(
                    "仅为当前用户安装，无法控制锁屏、登录界面或 UAC 提示。要控制这些界面，请先卸载 Airhand，再选择为所有用户安装。",
                    "Installed just for you. To control the lock screen, sign-in screen or UAC prompts, uninstall Airhand first, then reinstall it for all users.",
                )));
        }
        if h.windows_to_go {
            page = page.child(warning(tr(
                    "系统标记为 Windows To Go，硬件编码不可用，远程画面帧率可能偏低。",
                    "Windows To Go disables hardware encoding. Remote video may have a lower frame rate.",
                )));
        }
        let body = match self.area {
            Area::Permissions => {
                let pane = column().gap_4().children(access);
                #[cfg(any(windows, target_os = "macos"))]
                let pane = pane.children(h.privacy_settings.map(|p| self.privacy(p, cx)));
                pane
            }
            Area::Sharing => self.codes(cx),
        };
        page.child(appear(body, ("local-area", self.area as usize)))
    }
}
