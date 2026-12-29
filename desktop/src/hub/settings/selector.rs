//! Both entry points select the controller's Quick connect relay. A saved
//! device's own relay is shown for context, never offered as an editable route.
use super::*;
use gpui_kit::component::{
    Side,
    menu::{DropdownMenu, PopupMenuItem},
    tooltip::Tooltip,
};

fn launch_label(profile: &Profile) -> String {
    format!("{} · {}", profile.server, tr("本次启动", "This launch"))
}

// The title bar already identifies the server. Show an additional picker by
// the control code only when a different saved relay can actually be chosen.
fn quick_choice(profile: &Profile) -> Option<String> {
    let selected = selected_relay(profile);
    profile
        .relays
        .iter()
        .any(|r| Some(r) != selected)
        .then(|| selected.map_or_else(|| launch_label(profile), saved_relay_label))
}

fn picker_heading(title: &'static str, (color, status): (u32, &'static str)) -> PopupMenuItem {
    PopupMenuItem::element(move |_, _| {
        row()
            .flex_1()
            .h(px(28.))
            .gap_4()
            .justify_between()
            .child(
                note(title)
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                row()
                    .gap(px(5.))
                    .child(dot(color).size(px(7.)))
                    .child(note(status).text_size(px(12.))),
            )
    })
    .accessibility_label(format!("{title} · {status}"))
    .disabled(true)
}

fn picker_relay(server: &str, name: &str, checked: bool) -> PopupMenuItem {
    let server = SharedString::from(server.to_owned());
    let (title, address, label) = if name.is_empty() {
        (server.clone(), None, server)
    } else {
        let label = format!("{name} · {server}").into();
        (name.to_owned().into(), Some(server), label)
    };
    let tooltip = label.clone();
    PopupMenuItem::element(move |_, _| {
        let tint = shade(if checked { BLUE } else { MUTED });
        let tooltip = tooltip.clone();
        row()
            .flex_1()
            .min_w_0()
            .py(px(5.))
            .gap(px(9.))
            .child(badge_icon("server", tint, 28.))
            .child(
                column()
                    .id("relay-details")
                    .flex_1()
                    .min_w_0()
                    // Bound the text itself so long names leave room for the menu's check.
                    .max_w(px(248.))
                    .line_height(px(18.))
                    .tooltip(move |w, cx| Tooltip::new(tooltip.clone()).build(w, cx))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .when(checked, |s| s.text_color(tint))
                            .child(title.clone()),
                    )
                    .when_some(address.clone(), |s, addr| {
                        s.child(note(addr).text_size(px(12.)).truncate())
                    }),
            )
    })
    .accessibility_label(label)
    .checked(checked)
}

fn manage_item() -> PopupMenuItem {
    let title = tr("管理服务器…", "Manage relays…");
    PopupMenuItem::element(move |_, _| {
        row()
            .flex_1()
            .h(px(32.))
            .gap(px(9.))
            .text_size(px(13.))
            .child(icon("settings", 16.).mx(px(6.)).text_color(shade(MUTED)))
            .child(div().flex_1().child(title))
            .child(icon("chevron-right", 14.).text_color(shade(MUTED)))
    })
    .accessibility_label(title)
}

impl Hub {
    pub(in crate::hub) fn quick_relay(&self, cx: &Context<Self>) -> Option<Div> {
        let profile = self.profile(cx);
        if profile.server.is_empty() {
            return Some(
                row().child(
                    Button::new("configure-relays")
                        .icon(icon("server", 16.))
                        .label(tr("为控制码添加服务器", "Add a relay for control codes"))
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.navigate(Destination::ManageRelays, w, cx)
                        })),
                ),
            );
        }
        if self.lan_target(cx) {
            return None;
        }
        let current = quick_choice(profile)?;
        let title = tr("中转服务器", "Relay");
        let button = Button::new("quick-relay")
            .icon(icon("server", 16.))
            .label(current.clone())
            .accessibility_label(format!("{title}: {current}"))
            .tooltip(format!(
                "{current}\n{}",
                tr(
                    "切换服务器会清空控制码。",
                    "Switching relays clears the control code."
                )
            ))
            .max_w(px(360.));
        Some(
            row()
                .child(note(title))
                .child(self.relay_picker(button, cx)),
        )
    }

    pub(in crate::hub) fn relay_indicator(&self, cx: &Context<Self>) -> Div {
        let profile = self.profile(cx);
        let server = self.target_server(cx);
        let visible = self.visible_status(cx);
        let (color, name, details) = if server.is_empty()
            || (self.page == Page::Quick
                && profile.server.is_empty()
                && lan::parse_address(self.code.read(cx).value().trim()).is_err())
        {
            let none = tr("未选择服务器", "No relay selected");
            (MUTED, none, none.to_owned())
        } else if server == lan::NAMESPACE {
            (
                BLUE,
                tr("局域网直连", "Direct LAN"),
                tr("局域网直连 · 无需服务器", "Direct LAN · No relay needed").to_owned(),
            )
        } else {
            let (color, status) = connection_status(visible.unwrap_or(&ServerState::Connecting));
            let relay = display_relay(profile, server);
            let name = relay
                .filter(|r| !r.name.is_empty())
                .map_or(server, |r| r.name.as_str());
            let label = match relay {
                Some(relay) => saved_relay_label(relay),
                None if server == profile.server => launch_label(profile),
                None => server.to_owned(),
            };
            (color, name, format!("{label}\n{status}"))
        };
        let tooltip = match visible {
            Some(ServerState::Disconnected { reason }) => {
                format!("{details}\n{}", problem_message(reason))
            }
            _ => details.clone(),
        };
        let warning = match visible {
            Some(ServerState::Connecting) => Some(tr("连接中", "Connecting")),
            Some(ServerState::Disconnected { .. }) => Some(tr("未连接", "Offline")),
            _ => None,
        };
        let button = Button::new("relay-status")
            .ghost()
            .xsmall()
            .h(px(26.))
            .px_2()
            .max_w(px(260.))
            .cursor_pointer()
            .accessibility_label(details)
            .tooltip(tooltip)
            .child(dot(color))
            .child(note(name).text_size(px(12.)).min_w_0().truncate())
            .when_some(warning, |b, status| {
                b.child(note(status).flex_none().text_size(px(12.)))
            });
        // Exclude the trigger from title-bar drag and double-click zoom.
        div().occlude().child(self.relay_picker(button, cx))
    }

    fn relay_picker(&self, button: Button, cx: &Context<Self>) -> impl IntoElement + use<> {
        let hub = cx.weak_entity();
        button
            .dropdown_caret(true)
            .disabled(!self.can_switch_relay(cx))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                // Take the snapshot when opening, not twice on every render.
                let Some(owner) = hub.upgrade() else {
                    return menu;
                };
                let this = owner.read(cx);
                let profile = this.profile(cx);
                let selected = selected_relay(profile);
                let mut menu = menu
                    .accessibility_label(tr("中转服务器", "Relay servers"))
                    .check_side(Side::Right)
                    .min_w(px(240.))
                    .max_w(px(420.))
                    .scrollable(true);
                if let Page::Device(key) = &this.page {
                    let title = tr("此设备", "This device");
                    if key.server == lan::NAMESPACE {
                        menu = menu.item(picker_heading(
                            title,
                            (BLUE, tr("局域网直连", "Direct LAN")),
                        ));
                    } else {
                        let status = connection_status(
                            this.visible_status(cx).unwrap_or(&ServerState::Connecting),
                        );
                        let name =
                            display_relay(profile, &key.server).map_or("", |r| r.name.as_str());
                        menu = menu
                            .item(picker_heading(title, status))
                            .item(picker_relay(&key.server, name, false).disabled(true));
                    }
                    menu = menu.separator();
                }
                menu = menu.item(picker_heading(
                    tr("快速连接", "Quick connect"),
                    this.relay_status(cx),
                ));
                if !profile.server.is_empty() && selected.is_none() {
                    menu = menu.item(
                        picker_relay(&profile.server, tr("本次启动", "This launch"), true)
                            .disabled(true),
                    );
                }
                for relay in &profile.relays {
                    let item = picker_relay(&relay.server, &relay.name, selected == Some(relay));
                    let relay = relay.clone();
                    let hub = hub.clone();
                    menu = menu.item(item.on_click(move |_, w, cx| {
                        let _ = hub.update(cx, |this, cx| this.switch_relay(&relay, w, cx));
                    }));
                }
                let hub = hub.clone();
                menu.separator()
                    .item(manage_item().on_click(move |_, w, cx| {
                        let _ = hub.update(cx, |this, cx| {
                            if this.can_switch_relay(cx) {
                                this.navigate(Destination::ManageRelays, w, cx);
                            }
                        });
                    }))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{Profile, SavedRelay, display_relay, quick_choice, selected_relay};

    #[test]
    fn one_choice_needs_no_second_picker_and_devices_keep_their_own_labels() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = Profile::isolated(root.path().join("profile"), "127.0.0.1:4433").unwrap();
        let home = SavedRelay::new("Home", "home:4433", "").unwrap();
        let office = SavedRelay::new("Office", "office:4433", "").unwrap();
        profile.relays = vec![home.clone()];
        profile.server.clone_from(&home.server);
        assert_eq!(quick_choice(&profile), None);
        profile.relays.push(office.clone());
        assert_eq!(quick_choice(&profile).as_deref(), Some("Home · home:4433"));
        profile.server.clone_from(&office.server);
        assert_eq!(selected_relay(&profile), Some(&office));
        assert_eq!(display_relay(&profile, &home.server), Some(&home));
        assert_eq!(
            quick_choice(&profile).as_deref(),
            Some("Office · office:4433")
        );
    }

    #[test]
    fn temporary_pin_does_not_masquerade_as_the_saved_relay() {
        let root = tempfile::tempdir().unwrap();
        let mut profile = Profile::isolated(root.path().join("profile"), "127.0.0.1:4433").unwrap();
        profile.relays = vec![SavedRelay::new("Home", &profile.server, &"ab".repeat(32)).unwrap()];
        assert!(selected_relay(&profile).is_none());
        assert!(
            quick_choice(&profile)
                .unwrap()
                .starts_with("127.0.0.1:4433 · ")
        );
        profile.relays.clear();
        assert!(quick_choice(&profile).is_none());
    }
}
