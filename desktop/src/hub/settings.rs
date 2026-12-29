//! The controller profile and the current host have independent relay lists.
//! Selecting or editing a controller relay never changes machine settings.
use super::*;
use crate::shell::Shell;
use airhand_host::config::{HostRelay, RelayChange, ServerChoice};
use airhand_host::status::{AppStatus, HostRuntime, RelayStatus};
use airhand_profile::MAX_RELAYS;
use gpui_kit::component::InteractiveElementExt as _;

mod editor;
mod relays;
mod selector;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Tab {
    General,
    Sessions,
    Connections,
    #[cfg(windows)]
    Components,
    Storage,
}

#[derive(Default)]
pub(super) struct Settings {
    connections: ScrollHandle,
    editor: Option<editor::Editor>,
    pending: bool,
    pub applying: bool,
    // A missing host acknowledgement must survive navigation and device saves.
    problem: Option<String>,
}

impl Settings {
    pub fn show_relays(&self) {
        // The relay card follows the route. Use its laid-out position, not
        // a fixed offset: wrapping varies with language and window width.
        self.connections.scroll_to_top_of_item(1);
    }

    pub fn busy(&self) -> bool {
        self.pending || self.applying
    }

    pub fn close_editor(&mut self) {
        if !self.applying {
            self.editor = None;
        }
    }
}

// The last service snapshot can outlive its connection. Never consult it to
// display host settings, authorize an edit or decide that sharing is off.
fn live_relays(status: &AppStatus) -> Option<&[RelayStatus]> {
    (status.runtime() == HostRuntime::Running).then_some(&status.host.relays)
}

fn connection_status(status: &ServerState) -> (u32, &'static str) {
    match status {
        ServerState::Connected => (GREEN, tr("服务器已连接", "Relay connected")),
        ServerState::Connecting => (ORANGE, tr("正在连接服务器", "Connecting to relay…")),
        ServerState::Disconnected { .. } => (ORANGE, tr("服务器未连接", "Relay offline")),
    }
}

fn selected_relay(profile: &Profile) -> Option<&SavedRelay> {
    display_relay(profile, &profile.server)
}

fn certificate(pin: &str) -> String {
    if pin.is_empty() {
        return tr(
            "未固定 · 使用已记住的证书或首次连接时记住",
            "No pin · use the remembered certificate or trust on first use",
        )
        .into();
    }
    // Keep the full SHA-256 visible in narrow forms and native prompts.
    pin.as_bytes()
        .chunks(8)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ")
}

impl Hub {
    fn checked_host(
        &mut self,
        check: impl FnOnce(&[SavedRelay], &[RelayStatus]) -> bool,
        cx: &mut Context<Self>,
    ) -> Option<Shell> {
        let shell = Shell::get(cx).filter(|shell| {
            live_relays(&shell.hub.borrow())
                .is_some_and(|hosts| check(&self.profile(cx).relays, hosts))
        });
        if shell.is_none() {
            self.notice = Some(
                tr(
                    "本机被控端不可用或服务器设置已更改。请核对后重试。",
                    "The host is unavailable or relay settings changed. Review them and try again.",
                )
                .into(),
            );
            cx.notify();
        }
        shell
    }

    /// Serialize profile reads and writes with the editor and host requests.
    pub(super) fn relay_task<T: Send + 'static>(
        &mut self,
        edit: impl FnOnce(&mut Profile) -> anyhow::Result<T> + Send + 'static,
        finish: impl FnOnce(&mut Self, anyhow::Result<T>, &mut Window, &mut Context<Self>) + 'static,
        w: &Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.pending = true;
        let task = self.edit_profile(cx, edit);
        cx.spawn_in(w, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |hub, w, cx| {
                hub.settings.pending = false;
                finish(hub, result, w, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// `apply` captures the exact values in the prompt, never the current
    /// selection, row number or a second read of editable text.
    fn confirm_relay(
        &mut self,
        title: &'static str,
        detail: &str,
        accept: &'static str,
        apply: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.notice = None;
        self.settings.pending = true;
        let answer = w.prompt(
            PromptLevel::Warning,
            title,
            Some(detail),
            &[
                PromptButton::cancel(tr("取消", "Cancel")),
                PromptButton::new(accept),
            ],
            cx,
        );
        cx.spawn_in(w, async move |this, cx| {
            let accepted = matches!(answer.await, Ok(1));
            let _ = this.update_in(cx, |hub, w, cx| {
                hub.settings.pending = false;
                if accepted && hub.page == Page::Settings(Tab::Connections) {
                    apply(hub, w, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Recheck OS settings on entry and when returning from System Settings.
    pub(super) fn refresh_settings(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if tab == Tab::Storage {
            self.refresh_storage(cx);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if tab == Tab::General
            && let Some(shell) = Shell::get(cx)
        {
            shell.action(airhand_host::management::Action::RefreshAutostart);
        }
    }

    fn relay_status(&self, cx: &App) -> (u32, &'static str) {
        if self.profile(cx).server.is_empty() {
            return (MUTED, tr("未选择服务器", "No relay selected"));
        }
        connection_status(&self.workspace.read(cx).status)
    }

    pub(super) fn relay_feedback(&self, cx: &mut Context<Self>) -> Option<Div> {
        let banner = row().flex_none().rounded_lg().px_3().py_2();
        if self.settings.applying {
            return Some(banner.bg(paper()).child(dot(ORANGE)).child(tr(
                "正在等待本机被控端确认共享设置…",
                "Waiting for the local host to confirm sharing settings…",
            )));
        }
        let problem = self.settings.problem.clone()?;
        Some(
            banner
                .bg(shade(0xfff4df))
                .child(div().flex_1().min_w_0().child(problem))
                .child(
                    Button::new("acknowledge-relay-error")
                        .small()
                        .label(tr("知道了", "Dismiss"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.settings.problem = None;
                            cx.notify();
                        })),
                ),
        )
    }

    fn can_switch_relay(&self, cx: &App) -> bool {
        self.settings.editor.is_none() && !self.launch_pending(cx)
    }

    fn switch_relay(&mut self, relay: &SavedRelay, w: &mut Window, cx: &mut Context<Self>) {
        if !self.can_switch_relay(cx) || selected_relay(self.profile(cx)) == Some(relay) {
            return;
        }
        let relay = relay.clone();
        self.relay_task(
            move |p| {
                // An already queued edit must not silently change the pin
                // between choosing the menu item and committing the switch.
                anyhow::ensure!(
                    p.relays.contains(&relay),
                    tr(
                        "服务器已更改，请重新选择。",
                        "Relay changed. Select it again."
                    )
                );
                p.use_relay(&relay.server)
            },
            |hub, result, _, _| {
                hub.notice = result.err().map(|error| {
                    format!(
                        "{} {error:#}",
                        tr("切换服务器失败：", "Could not switch relays:")
                    )
                });
            },
            w,
            cx,
        );
    }

    pub(super) fn settings_header(&self, cx: &mut Context<Self>) -> Div {
        let mut tabs = capsule().flex_wrap();
        for (tab, title) in [
            (Tab::General, tr("通用", "General")),
            (Tab::Sessions, tr("会话", "Sessions")),
            (
                Tab::Connections,
                tr("连接与服务器", "Connections & servers"),
            ),
            #[cfg(windows)]
            (Tab::Components, tr("组件", "Components")),
            (Tab::Storage, tr("存储与数据", "Storage")),
        ] {
            tabs = tabs.child(
                segment(title, title, self.page == Page::Settings(tab))
                    .disabled(self.settings.applying)
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if tab == Tab::Connections {
                            this.settings.connections.scroll_to_top_of_item(0);
                        }
                        this.select(Page::Settings(tab), w, cx);
                    })),
            );
        }
        row()
            .justify_between()
            .flex_none()
            .flex_wrap()
            .mb_1()
            .child(heading(tr("设置", "Settings")))
            .child(tabs)
    }

    pub(super) fn settings_page(&self, tab: Tab, gutter: Pixels, cx: &mut Context<Self>) -> Div {
        let (page_id, content) = match tab {
            Tab::General => {
                let host = self
                    .local
                    .as_ref()
                    .and_then(|view| view.update(cx, |local, cx| local.general_settings(cx)));
                (
                    10,
                    column()
                        .gap_4()
                        .child(self.preferences.clone())
                        .children(host),
                )
            }
            Tab::Sessions => (15, self.session_panel(None, cx)),
            Tab::Connections => {
                if let Some(editor) = &self.settings.editor {
                    (11, self.relay_form(editor, cx))
                } else {
                    return self.connections_pane(gutter, cx);
                }
            }
            Tab::Storage => (13, self.storage_page(cx)),
            #[cfg(windows)]
            Tab::Components => {
                let gpu = self
                    .local
                    .as_ref()
                    .and_then(|view| view.update(cx, Local::gpu));
                (
                    14,
                    column()
                        .gap_4()
                        .child(crate::components::page(cx))
                        .children(gpu),
                )
            }
        };
        self.page_pane(page_id, gutter, content)
    }

    fn connections_pane(&self, gutter: Pixels, cx: &mut Context<Self>) -> Div {
        let scroll = &self.settings.connections;
        let (relays, lan) = self.relay_sections(cx);
        let sections = column()
            .id("connection-sections")
            .size_full()
            .px(gutter)
            .pb_6()
            .gap_4()
            .overflow_y_scroll()
            .lock_scroll_axis()
            .track_scroll(scroll)
            .child(page_width(self.default_route(cx)))
            .child(page_width(relays))
            .children(lan.map(page_width));
        scroll_frame(gutter).child(page_arrival(
            div().size_full().child(sections).vertical_scrollbar(scroll),
            12,
        ))
    }

    fn default_route(&self, cx: &mut Context<Self>) -> Div {
        let mut routes = row().flex_wrap();
        for (route, name) in network_routes() {
            routes = routes.child(choice(name, self.profile(cx).route == route).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.save_change(
                        tr("未保存：", "Changes not saved:"),
                        move |p| p.set_default_route(route),
                        cx,
                    )
                }),
            ));
        }
        panel_surface()
            .p_5()
            .gap_3()
            .child(
                row()
                    .flex_wrap()
                    .justify_between()
                    .child(section_title(
                        "network",
                        tr("默认网络路径", "Default network route"),
                    ))
                    .child(routes),
            )
            .child(note(tr(
                "仅适用于控制码连接。局域网 IP 地址始终直连。",
                "Applies only to control codes. LAN addresses always connect directly.",
            )))
    }
}
