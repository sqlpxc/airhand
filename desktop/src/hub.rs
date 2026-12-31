use airhand_link::{ServerState, lan};
use airhand_profile::{
    Device, Profile, Relay as SavedRelay,
    devices::{ConnectionPreferences, ExtensionSize},
};
use airhand_proto::handshake::{ExtensionPosition, RoutePolicy};
use airhand_proto::session::QualitySettings;
use gpui_kit::component::{
    Disableable, Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    scroll::ScrollableElement,
    switch::Switch,
};
use gpui_kit::{prelude::*, *};
use std::sync::Arc;

use crate::controller::Controller;
use crate::launch::{self, ConnectionMode, SessionLaunch};
use crate::local::Local;
use crate::preferences::{self, Preferences};
use crate::remote::Remote;
use crate::sessions;
use crate::ui::*;
use crate::video_quality::{self, QualityEdit};
use crate::workspace::Workspace;

mod device;
mod power;
mod session;
mod settings;
mod storage;

use device::ExtensionDraft;
use settings::{Settings, Tab};

/// Navigation commands that need no device or session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    Quick,
    Local,
    LocalTerminals,
    ManageRelays,
    Settings,
    #[cfg(windows)]
    Components,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DeviceKey {
    server: String,
    code: String,
}

impl DeviceKey {
    fn new(device: &Device) -> Self {
        Self {
            server: device.server.clone(),
            code: device.code.clone(),
        }
    }

    fn element_id(&self, prefix: &str) -> ElementId {
        format!("{prefix}:{}/{}", self.server, self.code).into()
    }

    fn lookup<'a>(&self, profile: &'a Profile) -> Option<&'a Device> {
        if !configured(profile, &self.server) {
            return None;
        }
        launch::find_device(&profile.devices, &self.server, &self.code)
    }
}

fn configured(profile: &Profile, server: &str) -> bool {
    server == lan::NAMESPACE
        || (!server.is_empty()
            && (profile.server == server || profile.relays.iter().any(|r| r.server == server)))
}

// A one-off launch may use a saved address with a different certificate pin.
// Do not borrow the saved name or mark that entry as selected in this case.
fn display_relay<'a>(profile: &'a Profile, server: &str) -> Option<&'a SavedRelay> {
    profile.relays.iter().find(|r| {
        r.server == server && (server != profile.server || r.fingerprint == profile.fingerprint)
    })
}

fn relay_label(profile: &Profile, server: &str) -> String {
    if server == lan::NAMESPACE {
        return tr("局域网直连", "Direct LAN").into();
    }
    display_relay(profile, server).map_or_else(|| server.to_owned(), saved_relay_label)
}

fn saved_relay_label(relay: &SavedRelay) -> String {
    if relay.name.is_empty() {
        relay.server.clone()
    } else {
        format!("{} · {}", relay.name, relay.server)
    }
}

fn quick_placeholder(no_relay: bool) -> &'static str {
    if no_relay {
        tr("输入或粘贴局域网 IP:端口", "Enter or paste a LAN IP:port")
    } else {
        tr(
            "6 位控制码或局域网 IP:端口",
            "Six-digit code or LAN IP:port",
        )
    }
}

fn search_placeholder() -> &'static str {
    tr("名称、码、IP 或服务器", "Name, code, IP or relay")
}

#[derive(Clone, PartialEq)]
enum Page {
    Quick,
    Device(DeviceKey),
    Local,
    Settings(Tab),
}

impl Page {
    fn show_relay_warning(&self, reason: &airhand_link::Problem) -> bool {
        // Routine outages shouldn't move unrelated controls. Keep security
        // and configuration failures (e.g. a changed certificate) prominent.
        matches!(
            self,
            Self::Quick | Self::Device(_) | Self::Settings(Tab::Connections)
        ) || !relay_outage(reason)
    }
}

pub struct Hub {
    power: power::Power,
    workspace: Entity<Workspace>,
    local: Option<Entity<Local>>,
    preferences: Entity<Preferences>,
    settings: Settings,
    storage: storage::Storage,
    collapsed: bool,
    manual_mode: ConnectionMode,
    options: device::Options,
    advanced: bool,
    page: Page,
    search: Entity<InputState>,
    code: Entity<InputState>,
    quick_key: (String, String),
    code_error: bool,
    manual_quality: QualitySettings,
    manual_preferences: ConnectionPreferences,
    manual_extension: ExtensionDraft,
    device_extension: ExtensionDraft,
    bitrate_input: Option<Entity<InputState>>,
    alias: Entity<InputState>,
    language: &'static str,
    editing_alias: bool,
    confirming_removal: bool,
    notice: Option<String>,
}

impl Hub {
    pub fn new(workspace: Entity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hub = cx.weak_entity();
        let quick_key = workspace.read(cx).relay_key();
        cx.observe_in(&workspace, window, move |hub, workspace, w, cx| {
            let next = workspace.read(cx).relay_key();
            if hub.quick_key != next {
                // Never submit a code typed for a different address or pin,
                // including when another console changed the selection.
                hub.code.update(cx, |s, cx| {
                    // A LAN address has no dependency on the relay selection.
                    if lan::parse_address(s.value().trim()).is_err() {
                        s.set_value("", w, cx);
                    }
                    s.set_placeholder(quick_placeholder(next.0.is_empty()), w, cx);
                });
                hub.code_error = false;
                hub.quick_key = next;
                if hub.page == Page::Quick {
                    cx.focus_view(&hub.code, w);
                }
            }
            if matches!(hub.page, Page::Device(_)) && hub.selected(cx).is_none() {
                hub.select(Page::Quick, w, cx);
            }
            cx.notify();
        })
        .detach();
        // Don't dismiss the confirmation UI while changing a machine relay.
        window.on_window_should_close(cx, move |_, cx| {
            hub.upgrade()
                .is_none_or(|hub| !hub.read(cx).settings.applying)
        });
        cx.observe_window_activation(window, |this, w, cx| {
            if w.is_window_active() {
                cx.set_global(crate::remote::Foreground(w.window_handle().window_id()));
                this.refresh_profile(w, cx);
                if let Page::Settings(tab) = this.page {
                    this.refresh_settings(tab, cx);
                }
            }
        })
        .detach();
        let search = field(search_placeholder(), "", window, cx);
        let code = field(quick_placeholder(quick_key.0.is_empty()), "", window, cx);
        let alias = field(tr("备注名", "Device alias"), "", window, cx);
        cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        cx.subscribe_in(&code, window, |this, _, event: &InputEvent, w, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) && this.page == Page::Quick {
                this.launch(this.manual_mode, w, cx);
            } else if matches!(event, InputEvent::Change) {
                this.code_error = false;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&alias, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) && this.editing_alias {
                this.save_alias(cx);
            }
        })
        .detach();
        let local = Local::attach(window, cx);
        let page = if local.is_some()
            && std::env::args_os().nth(1).as_deref() == Some("--host".as_ref())
        {
            Page::Local
        } else {
            Page::Quick
        };
        if let Some(view) = &local {
            cx.observe(view, |_, _, cx| cx.notify()).detach();
            cx.subscribe_in(view, window, |hub, _, target: &Destination, w, cx| {
                hub.navigate(*target, w, cx);
            })
            .detach();
        }
        let hub = Self {
            power: power::Power::default(),
            preferences: Preferences::new(window, cx),
            settings: Settings::default(),
            storage: storage::Storage::default(),
            alias,
            language: tr("zh", "en"),
            workspace,
            local,
            page,
            search,
            code,
            quick_key,
            code_error: false,
            manual_quality: QualitySettings::default(),
            manual_preferences: Default::default(),
            manual_extension: ExtensionDraft::default(),
            device_extension: ExtensionDraft::default(),
            bitrate_input: None,
            collapsed: false,
            manual_mode: ConnectionMode::Control,
            options: device::Options::Video,
            advanced: false,
            editing_alias: false,
            confirming_removal: false,
            notice: None,
        };
        #[cfg(feature = "loopback-bench")]
        let mut hub = hub;
        #[cfg(feature = "loopback-bench")]
        if std::env::var_os("AIRHAND_TEST_PROFILE").is_some() {
            // Keep the loopback GPU and readback runs on the same relay route.
            hub.manual_preferences.sound = false;
            hub.manual_preferences.route = Some(RoutePolicy::RelayOnly);
            hub.manual_preferences.auto_resolution = false;
            hub.manual_quality = QualitySettings {
                codec: airhand_proto::session::Codec::H264,
                fps: 30,
                bitrate_kbps: 4000,
                max_short: 720,
                adaptive: false,
                ..Default::default()
            };
        }
        if hub.page == Page::Quick {
            cx.focus_view(&hub.code, window);
        }
        hub
    }

    /// Never reveal pairing information when navigating, even when the
    /// sharing page is already visible.
    pub fn navigate(&mut self, target: Destination, w: &mut Window, cx: &mut Context<Self>) {
        if self.settings.applying {
            return;
        }
        match target {
            Destination::Quick => self.select(Page::Quick, w, cx),
            Destination::ManageRelays => {
                self.select(Page::Settings(Tab::Connections), w, cx);
                self.settings.show_relays();
            }
            Destination::Settings => self.select(Page::Settings(Tab::General), w, cx),
            #[cfg(windows)]
            Destination::Components => self.select(Page::Settings(Tab::Components), w, cx),
            Destination::Local | Destination::LocalTerminals => {
                if let Some(local) = &self.local {
                    // Pairing/QR shortcuts must not reopen the last terminal viewer.
                    local.update(cx, |local, cx| local.open(target, cx));
                    self.select(Page::Local, w, cx);
                } else {
                    self.select(Page::Settings(Tab::General), w, cx);
                    self.notice =
                        Some(tr("本机共享不可用。", "Local sharing is unavailable.").into());
                }
            }
        }
    }

    fn refresh_profile(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        // Keep the revision checked before asking the host to change. Otherwise
        // reactivating the window could silently accept a concurrent write.
        if self.settings.busy() {
            return;
        }
        self.relay_task(Profile::refresh, Self::profile_refreshed, w, cx);
    }

    fn profile_refreshed(
        &mut self,
        result: anyhow::Result<bool>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(false) => {}
            Ok(true) => {
                self.power.clear();
                self.editing_alias = false;
                self.confirming_removal = false;
                self.bitrate_input = None;
                self.settings.close_editor();
                if matches!(self.page, Page::Device(_)) && self.selected(cx).is_none() {
                    self.select(Page::Quick, w, cx);
                }
                self.notice = Some(
                    tr(
                        "已同步另一控制台保存的设置和设备。",
                        "Synced settings and devices from another console.",
                    )
                    .into(),
                );
            }
            Err(e) => {
                self.notice = Some(format!(
                    "{} {e}",
                    tr(
                        "未能同步配置，请重新打开控制台：",
                        "Could not sync settings. Reopen the console:"
                    )
                ));
            }
        }
    }

    fn profile<'a>(&self, cx: &'a App) -> &'a Profile {
        &self.workspace.read(cx).profile
    }

    fn edit_profile<T: Send + 'static>(
        &self,
        cx: &mut App,
        edit: impl FnOnce(&mut Profile) -> anyhow::Result<T> + Send + 'static,
    ) -> Task<anyhow::Result<T>> {
        self.workspace.update(cx, |state, cx| state.edit(cx, edit))
    }

    fn save_change(
        &mut self,
        failure: &'static str,
        edit: impl FnOnce(&mut Profile) -> anyhow::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.notice = None;
        let task = self.edit_profile(cx, edit);
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |hub, cx| {
                    hub.notice = Some(format!("{failure} {error:#}"));
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn select(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.applying {
            return;
        }
        self.code_error = false;
        self.power.clear();
        if let Some(local) = &self.local {
            local.update(cx, |view, cx| {
                view.conceal();
                cx.notify();
            });
        }
        self.notice = None;
        self.editing_alias = false;
        self.confirming_removal = false;
        self.bitrate_input = None;
        self.settings.close_editor();
        if self.page != page {
            self.device_extension = ExtensionDraft::default();
            self.advanced = false;
            self.options = if page == Page::Quick && self.manual_mode == ConnectionMode::Extend {
                device::Options::Display
            } else {
                device::Options::Video
            };
        }
        self.page = page;
        match self.page {
            Page::Quick => cx.focus_view(&self.code, window),
            Page::Settings(tab) => {
                self.refresh_settings(tab, cx);
                #[cfg(windows)]
                if tab == Tab::Components {
                    crate::components::visit(cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn selected<'a>(&self, cx: &'a App) -> Option<&'a Device> {
        let Page::Device(key) = &self.page else {
            return None;
        };
        key.lookup(self.profile(cx))
    }

    fn edit_device(
        &mut self,
        edit: impl FnOnce(&mut Device) + Send + 'static,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = self.selected(cx).cloned() else {
            return false;
        };
        self.save_change(
            tr("未能保存设备：", "Could not save devices:"),
            move |p| change_device(p, &target, |list, i| edit(&mut list[i])),
            cx,
        );
        true
    }

    fn edit_quality(&mut self, action: QualityEdit, cx: &mut Context<Self>) {
        self.bitrate_input = None;
        if self.page == Page::Quick {
            action.select(
                &mut self.manual_quality,
                &mut self.manual_preferences.auto_resolution,
            );
            self.notice = None;
            cx.notify();
        } else {
            self.edit_device(
                move |d| {
                    action.select(
                        d.quality.get_or_insert_default(),
                        &mut d.connection.auto_resolution,
                    )
                },
                cx,
            );
        }
    }

    fn forget(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.selected(cx).cloned() else {
            return;
        };
        // 窗口几何随设备一起清除（仅在删除成功后）。
        let remembered = target.host_key.clone();
        self.confirming_removal = false;
        self.power.clear();
        let page = self.page.clone();
        let task = self.edit_profile(cx, move |p| {
            change_device(p, &target, |list, i| {
                list.remove(i);
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |hub, w, cx| {
                match result {
                    Ok(()) => {
                        if let Some(key) = remembered.as_deref() {
                            preferences::forget_geometry(key, cx);
                        }
                        if hub.page == page && hub.selected(cx).is_none() {
                            hub.select(Page::Quick, w, cx);
                        }
                    }
                    Err(error) => {
                        hub.notice = Some(format!(
                            "{} {error:#}",
                            tr("未能保存设备：", "Could not save devices:")
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn launch_pending(&self, cx: &App) -> bool {
        let state = self.workspace.read(cx);
        state.pending()
            || self.settings.busy()
            || (self.page == Page::Quick && self.quick_key != state.relay_key())
    }

    fn target_server<'a>(&'a self, cx: &'a App) -> &'a str {
        let quick = &self.profile(cx).server;
        match &self.page {
            Page::Quick => launch::manual_server(quick, &self.code.read(cx).value()),
            Page::Device(key) => &key.server,
            _ => quick,
        }
    }

    fn lan_target(&self, cx: &App) -> bool {
        self.target_server(cx) == lan::NAMESPACE
    }

    fn launch_unavailable(&self, cx: &App) -> bool {
        self.launch_pending(cx)
            || self
                .workspace
                .read(cx)
                .controller_for(self.target_server(cx))
                .is_none()
    }

    fn launch(&mut self, mode: ConnectionMode, w: &mut Window, cx: &mut Context<Self>) {
        // Do not launch with a stale route, credential, or device preference.
        if self.launch_unavailable(cx) {
            return;
        }
        let device = match self.page {
            Page::Settings(_) | Page::Local => return,
            Page::Device(_) => {
                let Some(device) = self.selected(cx) else {
                    return;
                };
                device.clone()
            }
            Page::Quick => {
                match launch::manual_target(
                    &self.profile(cx).devices,
                    &self.profile(cx).server,
                    &self.code.read(cx).value(),
                    self.manual_quality,
                    self.manual_preferences,
                ) {
                    Ok(target) => target,
                    Err(airhand_link::Problem::InvalidCode) => {
                        self.code_error = true;
                        self.notice = None;
                        cx.focus_view(&self.code, w);
                        cx.notify();
                        return;
                    }
                    Err(e) => {
                        self.notice = Some(problem_message(&e));
                        cx.notify();
                        return;
                    }
                }
            }
        };
        let Some(controller) = self
            .workspace
            .read(cx)
            .controller_for(&device.server)
            .cloned()
        else {
            return;
        };
        let extension_override = if mode == ConnectionMode::Extend {
            let Some(size) = self
                .extension_draft()
                .resolution(device.connection.extension, w, cx)
            else {
                self.notice = Some(device::size_error().into());
                cx.notify();
                return;
            };
            Some(size)
        } else {
            None
        };
        self.notice = None;
        let Some(ticket) = sessions::open(&device, mode, cx) else {
            cx.notify();
            return;
        };
        let launch = SessionLaunch {
            view: Vec::new(),
            session: mode.session_defaults(&device, self.profile(cx).session_defaults),
            route: device.connection.route.unwrap_or(self.profile(cx).route),
            extension_override,
            device,
            mode,
        };
        let task = Remote::open(launch, controller, self.workspace.clone(), cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            cx.update(|cx| ticket.finish(result.as_ref().ok(), cx));
            if let Err(err) = result {
                let _ = this.update(cx, |hub, cx| {
                    hub.notice = Some(format!(
                        "{} {err:#}",
                        tr("无法打开会话窗口：", "Could not open the session window:")
                    ));
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn presence(&self, device: &Device, cx: &App) -> (u32, &'static str) {
        if device.is_lan() {
            return (BLUE, tr("局域网直连", "Direct LAN"));
        }
        match self.workspace.read(cx).online(device) {
            Some(true) => (GREEN, tr("在线", "Online")),
            Some(false) => (0x8995ac, tr("离线", "Offline")),
            None => (0x8995ac, tr("状态未知", "Unknown status")),
        }
    }

    fn navigation(
        &self,
        target: Destination,
        glyph: &'static str,
        title: &'static str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = matches!(
            (target, &self.page),
            (Destination::Quick, Page::Quick)
                | (Destination::Local, Page::Local)
                | (Destination::Settings, Page::Settings(_))
        );
        nav_item(glyph, title, selected)
            .h(px(40.))
            .px(px(13.))
            .on_click(cx.listener(move |this, _, w, cx| this.navigate(target, w, cx)))
            .child(icon(glyph, 18.))
            .when(!self.collapsed, |r| {
                r.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .child(title),
                )
            })
            .when(self.collapsed, |r| {
                r.tooltip(move |w, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(title).build(w, cx)
                })
            })
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> Div {
        let gutter = px(12.);
        let query = if self.collapsed {
            String::new()
        } else {
            self.search.read(cx).value().trim().to_lowercase()
        };
        let profile = self.profile(cx);
        let devices = profile
            .devices
            .iter()
            .filter(|d| configured(profile, &d.server))
            .collect::<Vec<_>>();
        let total = devices.len();
        let digits = query.replace(char::is_whitespace, "");
        let mut entries = column().gap_1();
        let mut count = 0;
        for d in devices {
            let relay = relay_label(profile, &d.server);
            if !query.is_empty()
                && !d.title().to_lowercase().contains(&query)
                && !d.name.to_lowercase().contains(&query)
                && !d.code.contains(&digits)
                && !relay.to_lowercase().contains(&query)
            {
                continue;
            }
            let key = DeviceKey::new(d);
            let id = key.element_id("device");
            let page = Page::Device(key);
            let selected = self.page == page;
            let (color, _) = self.presence(d, cx);
            count += 1;
            let code = code_label(&d.code);
            let title = format!("{} · {code} · {relay}", d.title());
            entries =
                entries.child(
                    nav_item(id, title.clone(), selected)
                        .h(px(if self.collapsed { 54. } else { 68. }))
                        .px(px(6.))
                        .tooltip(move |w, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(title.clone()).build(w, cx)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select(page.clone(), window, cx)
                        }))
                        .child(
                            device_badge(
                                &d.os,
                                if selected { shade(BLUE) } else { shade(MUTED) },
                                32.,
                            )
                            .relative()
                            .child(
                                div()
                                    .absolute()
                                    .right(px(-2.))
                                    .bottom(px(-2.))
                                    .rounded_full()
                                    .border_2()
                                    .border_color(elevated())
                                    .child(dot(color)),
                            ),
                        )
                        .when(!self.collapsed, |row| {
                            row.child(
                                column()
                                    .flex_1()
                                    .min_w_0()
                                    .line_height(px(18.))
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(d.title()),
                                    )
                                    .child(note(code).text_size(px(12.)).truncate())
                                    .child(note(relay).text_size(px(12.)).truncate()),
                            )
                        }),
                );
        }
        if count == 0 && !self.collapsed {
            entries = entries.child(
                column()
                    .items_center()
                    .p_3()
                    .gap_2()
                    .mt_3()
                    .child(
                        icon(
                            if total == 0 {
                                "monitor-smartphone"
                            } else {
                                "search"
                            },
                            29.,
                        )
                        .text_color(shade(MUTED).opacity(0.68)),
                    )
                    .child(
                        note(if total == 0 {
                            tr(
                                "连接成功后，设备将显示在这里",
                                "Your devices will appear here after you connect.",
                            )
                        } else {
                            tr("没有匹配的设备", "No matching devices")
                        })
                        .text_center()
                        .text_size(px(12.)),
                    ),
            );
        }
        let show_search = total > 0 || !query.is_empty();
        column()
            .h_full()
            .flex_none()
            .overflow_hidden()
            .border_r_1()
            .border_color(shade(LINE))
            .px(gutter)
            .pt(px(18.))
            .pb_3()
            .gap_1()
            .child(self.navigation(
                Destination::Quick,
                "monitor-smartphone",
                tr("快速连接", "Quick connect"),
                cx,
            ))
            .when(self.local.is_some(), |p| {
                p.child(self.navigation(
                    Destination::Local,
                    "cast",
                    tr("共享本机", "Share this device"),
                    cx,
                ))
            })
            .child(
                row()
                    .h(px(26.))
                    .flex_none()
                    .justify_between()
                    .px_2()
                    .mt_4()
                    .mb_1()
                    .when(self.collapsed, |r| {
                        r.child(div().h(px(1.)).w_full().bg(shade(LINE)))
                    })
                    .when(!self.collapsed, |r| {
                        r.child(
                            note(tr("我的设备", "My devices"))
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(
                            note(total.to_string())
                                .rounded_full()
                                .bg(wash())
                                .px(px(7.))
                                .text_size(px(12.)),
                        )
                    }),
            )
            .when(show_search, |p| {
                let search = row().mb_1().h(px(32.)).flex_none();
                if self.collapsed {
                    p.child(
                        search.justify_center().child(
                            Button::new("expand-search")
                                .ghost()
                                .icon(icon("search", 17.))
                                .accessibility_label(tr("搜索设备", "Search devices"))
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.collapsed = false;
                                    cx.focus_view(&this.search, w);
                                    cx.notify();
                                })),
                        ),
                    )
                } else {
                    p.child(
                        search.child(
                            Input::new(&self.search)
                                .cleanable(true)
                                .bordered(false)
                                .bg(paper())
                                .prefix(icon("search", 15.).text_color(shade(MUTED))),
                        ),
                    )
                }
            })
            .child(scroll_pane("saved-devices", gutter, entries))
            .child(div().h(px(1.)).mx_2().my_2().bg(shade(LINE)))
            .child(self.navigation(
                Destination::Settings,
                "settings",
                tr("设置", "Settings"),
                cx,
            ))
    }

    fn visible_status<'a>(&self, cx: &'a App) -> Option<&'a ServerState> {
        if self.lan_target(cx) {
            return None;
        }
        let state = self.workspace.read(cx);
        match &self.page {
            Page::Device(key) => state.status_for(&key.server),
            _ if state.profile.server.is_empty() => None,
            _ => Some(&state.status),
        }
    }

    fn title_bar(&self, w: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (glyph, tip) = if self.collapsed {
            ("panel-left-open", tr("展开侧栏", "Expand sidebar"))
        } else {
            ("panel-left-close", tr("收起侧栏", "Collapse sidebar"))
        };
        let can_close = !self.settings.applying;
        caption(
            w,
            row()
                .justify_between()
                .child(
                    div().occlude().child(
                        Button::new("toggle-sidebar")
                            .ghost()
                            .small()
                            .accessibility_label(tip)
                            .tooltip(tip)
                            .icon(icon(glyph, 16.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.collapsed = !this.collapsed;
                                cx.notify();
                            })),
                    ),
                )
                .child(
                    row()
                        .mr(px(10.))
                        .pr_3()
                        .border_r_1()
                        .border_color(shade(LINE))
                        .child(self.relay_indicator(cx)),
                ),
        )
        .on_close_window(move |_, w, _| {
            if can_close {
                w.remove_window()
            }
        })
    }
}

// Keep the icon on the same axis as the rail animates between widths.
fn nav_item(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    selected: bool,
) -> Stateful<Div> {
    row()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .aria_selected(selected)
        .focusable()
        .tab_stop(true)
        .focus_visible(|s| s.bg(shade(BLUE).opacity(0.16)))
        .relative()
        .flex_none()
        .w_full()
        .min_w_0()
        .gap(px(10.))
        .rounded(px(10.))
        .cursor_pointer()
        .when(selected, |el| {
            el.bg(color(0xffffff, 0x92b8ff).opacity(if dark() { 0.15 } else { 0.54 }))
                .text_color(shade(BLUE))
                .shadow_xs()
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .w(px(3.))
                        .rounded_full()
                        .bg(shade(BLUE))
                        .with_animation(
                            "selection",
                            Animation::new(std::time::Duration::from_millis(140))
                                .with_easing(ease_out_quint()),
                            |bar, t| bar.h(px(6. + 12. * t)).opacity(t),
                        ),
                )
        })
        .when(!selected, |el| el.hover(|s| s.bg(wash())))
}

/// Apply just the selected field to the worker's current list, not a copy
/// captured before earlier edits, handshakes or layout changes completed.
fn change_device(
    profile: &mut Profile,
    target: &Device,
    edit: impl FnOnce(&mut Vec<Device>, usize),
) -> anyhow::Result<()> {
    let mut list = profile.devices.clone();
    let index = list
        .iter()
        .position(|d| d.same_target(target) && d.host_key == target.host_key)
        .ok_or_else(|| anyhow::anyhow!("saved device changed; select it again"))?;
    edit(&mut list, index);
    profile.save_devices(list)
}

fn label(text: &'static str) -> Div {
    div().w(px(120.)).flex_none().child(text)
}

fn network_routes() -> [(RoutePolicy, &'static str); 3] {
    [
        (RoutePolicy::Auto, tr("自动", "Auto")),
        (RoutePolicy::PreferDirect, tr("优先直连", "Prefer direct")),
        (RoutePolicy::RelayOnly, tr("仅中转", "Relay only")),
    ]
}

fn choice(text: impl Into<SharedString>, active: bool) -> Button {
    let text = text.into();
    Button::new(text.clone())
        .label(text)
        .compact()
        .ghost()
        .rounded(px(9.))
        .h(px(30.))
        .aria_selected(active)
        .cursor_pointer()
        .when(active, |b| {
            b.bg(shade(BLUE).opacity(0.125)).text_color(shade(BLUE))
        })
}

fn switch_row(
    title: &'static str,
    subtitle: &'static str,
    checked: bool,
    on_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> Div {
    row()
        .justify_between()
        .py_1()
        .gap_4()
        .child(
            column()
                .min_w_0()
                .flex_1()
                .gap_1()
                .child(title)
                .child(note(subtitle)),
        )
        .child(
            Switch::new(title)
                .accessibility_label(title)
                .checked(checked)
                .on_change(on_change),
        )
}

/// GPUI overlays the scrollbar on the viewport. Extend only the viewport
/// through the parent's gutters, keeping the content aligned with fixed rows.
fn scroll_frame(gutter: Pixels) -> Div {
    column().flex_1().min_h_0().mx(-gutter)
}

fn scroll_pane(id: impl Into<ElementId>, gutter: Pixels, content: Div) -> Div {
    scroll_frame(gutter).child(content.px(gutter).overflow_y_scrollbar().id(id))
}

fn page_width(view: Div) -> Div {
    view.w_full().max_w(px(1050.)).mx_auto()
}

impl Hub {
    fn page_pane(&self, page_id: usize, gutter: Pixels, content: Div) -> Div {
        let scroll_id = match &self.page {
            Page::Device(key) => key.element_id("page"),
            _ => ("page", page_id).into(),
        };
        scroll_pane(
            scroll_id,
            gutter,
            column().child(page_arrival(
                page_width(column().flex_none().flex_grow_1().pb_6().child(content)),
                page_id,
            )),
        )
    }
}

impl Render for Hub {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.language != tr("zh", "en") {
            self.language = tr("zh", "en");
            for (input, placeholder) in [
                (&self.search, search_placeholder()),
                (&self.code, quick_placeholder(self.quick_key.0.is_empty())),
                (&self.alias, tr("备注名", "Device alias")),
            ] {
                input.update(cx, |s, cx| s.set_placeholder(placeholder, w, cx));
            }
        }
        let compact = w.viewport_size().width < px(960.);
        let gutter = px(if compact { 18. } else { 26. });
        let mut panel = column()
            .min_w_0()
            .flex_1()
            .size_full()
            .gap_3()
            .px(gutter)
            .pt(px(18.))
            .bg(color(0xf5f8ff, 0x0d1524).opacity(0.16))
            .children(self.relay_feedback(cx));
        if let Some(msg) = &self.notice {
            panel = panel.child(
                row()
                    .flex_none()
                    .rounded_lg()
                    .bg(paper())
                    .px_3()
                    .py_2()
                    .child(note(msg.clone()).flex_1().min_w_0().text_color(shade(TEXT)))
                    .child(
                        Button::new("dismiss")
                            .small()
                            .ghost()
                            .accessibility_label(tr("关闭提示", "Dismiss"))
                            .icon(icon("x", 15.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.notice = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(ServerState::Disconnected { reason }) = self.visible_status(cx)
            && self.page.show_relay_warning(reason)
        {
            panel = panel.child(
                row()
                    .p_3()
                    .flex_none()
                    .rounded_lg()
                    .bg(shade(0xfff4df))
                    .child(icon("wifi-off", 16.))
                    .child(div().flex_1().child(problem_message(reason)))
                    .when(self.page != Page::Settings(Tab::Connections), |r| {
                        r.child(
                            Button::new("fix-connection")
                                .small()
                                .label(tr("检查设置", "Check settings"))
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.navigate(Destination::ManageRelays, w, cx)
                                })),
                        )
                    }),
            );
        }
        let body = match self.page {
            Page::Local => self.page_pane(3, gutter, column().children(self.local.clone())),
            Page::Settings(tab) => {
                // Keep the tabs still and reachable while scrolling or switching sections.
                panel = panel.child(page_width(self.settings_header(cx)));
                self.settings_page(tab, gutter, cx)
            }
            Page::Device(_) => {
                let content = self
                    .selected(cx)
                    .cloned()
                    .map(|d| self.detail(&d, w, cx))
                    .unwrap_or_else(|| note(tr("设备已移除", "Device removed")));
                self.page_pane(2, gutter, content)
            }
            Page::Quick => {
                let content = self.quick_page(w, cx);
                self.page_pane(0, gutter, content)
            }
        };
        let width = if self.collapsed {
            68.
        } else if compact {
            196.
        } else {
            216.
        };
        backdrop(w).child(self.title_bar(w, cx)).child(
            row()
                .w_full()
                .flex_1()
                .min_h_0()
                .gap_0()
                .child(sidebar_motion(self.sidebar(cx), width))
                .child(panel.child(body)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Device, DeviceKey, Page, Profile, Tab, relay_label};
    use airhand_link::Problem;

    #[test]
    fn same_code_rows_and_selections_stay_bound_to_their_own_relay() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = Profile::isolated(root.path().join("profile"), "launch:1").unwrap();
        let device = |server: &str, token| Device {
            server: server.into(),
            name: "Office".into(),
            code: "123456".into(),
            resume: Some([token; 16]),
            ..Default::default()
        };
        let a = device("alpha:1", 1);
        let b = device("beta:1", 2);
        let unknown = device("imported:1", 3);
        for d in [&a, &b] {
            profile
                .edit_relay(
                    None,
                    Some(airhand_profile::Relay {
                        name: "Work".into(),
                        server: d.server.clone(),
                        fingerprint: String::new(),
                    }),
                )
                .unwrap();
        }
        profile
            .save_devices(vec![a.clone(), b.clone(), unknown.clone()])
            .unwrap();
        let first = DeviceKey::new(&a);
        let second = DeviceKey::new(&b);
        assert_ne!(first, second);
        for prefix in ["device", "page"] {
            assert_ne!(first.element_id(prefix), second.element_id(prefix));
        }
        assert_eq!(relay_label(&profile, &a.server), "Work · alpha:1");
        assert_eq!(relay_label(&profile, &b.server), "Work · beta:1");
        assert!(DeviceKey::new(&unknown).lookup(&profile).is_none());
        for quick in [&a.server, &b.server] {
            profile.use_relay(quick).unwrap();
            assert_eq!(first.lookup(&profile), Some(&a));
            assert_eq!(second.lookup(&profile), Some(&b));
            assert_eq!(profile.server, *quick);
        }
        let removed = profile
            .relays
            .iter()
            .find(|r| r.server == a.server)
            .unwrap()
            .clone();
        profile.edit_relay(Some(&removed), None).unwrap();
        assert!(profile.devices.contains(&a));
        assert!(first.lookup(&profile).is_none());
        assert_eq!(second.lookup(&profile), Some(&b));
    }

    #[test]
    fn lan_devices_stay_selectable_with_no_relays() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = Profile::isolated(root.path().join("profile"), "launch:1").unwrap();
        let local = Device {
            server: airhand_link::lan::NAMESPACE.into(),
            code: "192.168.20.3:4434".into(),
            ..Default::default()
        };
        profile.save_devices(vec![local.clone()]).unwrap();
        let key = DeviceKey::new(&local);
        assert_eq!(key.lookup(&profile), Some(&local));
        while let Some(relay) = profile.relays.last().cloned() {
            profile.edit_relay(Some(&relay), None).unwrap();
        }
        assert!(profile.server.is_empty());
        assert_eq!(key.lookup(&profile), Some(&local));
        assert_ne!(relay_label(&profile, &local.server), local.server);
        profile.set_server("another:1", "").unwrap();
        assert_eq!(key.lookup(&profile), Some(&local));
    }

    #[test]
    fn network_outages_dont_move_unrelated_pages() {
        let offline = Problem::ServerUnreachable {
            detail: "offline".into(),
        };
        assert!(Page::Quick.show_relay_warning(&offline));
        let key = DeviceKey {
            server: "a:1".into(),
            code: "123456".into(),
        };
        assert!(Page::Device(key).show_relay_warning(&offline));
        assert!(Page::Settings(Tab::Connections).show_relay_warning(&offline));
        assert!(!Page::Local.show_relay_warning(&offline));
        assert!(!Page::Settings(Tab::General).show_relay_warning(&offline));
        #[cfg(windows)]
        assert!(!Page::Settings(Tab::Components).show_relay_warning(&offline));
        assert!(Page::Settings(Tab::Storage).show_relay_warning(&Problem::CertMismatch));
    }
}
