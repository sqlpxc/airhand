use super::*;

#[derive(Clone, Copy)]
struct RelayRow<'a> {
    server: &'a str,
    controller: Option<&'a SavedRelay>,
    host: Option<&'a RelayStatus>,
}

/// Keep controller order, then show the remaining service registrations,
/// including disabled ones. Neither order nor a control code identifies a host.
fn relay_rows<'a>(
    saved: &'a [SavedRelay],
    hosts: &'a [RelayStatus],
) -> impl Iterator<Item = RelayRow<'a>> {
    let configured = saved.iter().map(move |r| RelayRow {
        server: &r.server,
        controller: Some(r),
        host: hosts.iter().find(|h| h.relay.choice.server == r.server),
    });
    let host_only = hosts.iter().filter_map(move |h| {
        let server = h.relay.choice.server.as_str();
        (!saved.iter().any(|r| r.server == server)).then_some(RelayRow {
            server,
            controller: None,
            host: Some(h),
        })
    });
    configured.chain(host_only)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sharing {
    Share,
    Stop,
    UpdatePin,
    Remove,
}

impl RelayRow<'_> {
    fn id(self, action: &str) -> ElementId {
        format!("relay:{action}:{}", self.server).into()
    }

    /// Re-enabling uses the host's existing pin, even if the controller's pin
    /// differs. Replacing a pin is its own explicit, independently confirmed edit.
    fn change(self, action: Sharing) -> Option<RelayChange> {
        let host = self.host.map(|h| &h.relay);
        let enabled = host.is_some_and(|r| r.enabled);
        let controller = || {
            self.controller.map(|r| ServerChoice {
                server: r.server.clone(),
                fingerprint: r.fingerprint.clone(),
            })
        };
        let replacement = match action {
            Sharing::Share if !enabled => Some(HostRelay {
                choice: host.map(|r| r.choice.clone()).or_else(controller)?,
                enabled: true,
            }),
            Sharing::Stop if enabled => Some(HostRelay {
                choice: host?.choice.clone(),
                enabled: false,
            }),
            Sharing::UpdatePin => {
                let choice = controller()?;
                if host?.choice == choice {
                    return None;
                }
                Some(HostRelay { choice, enabled })
            }
            Sharing::Remove if host.is_some() && !enabled => None,
            _ => return None,
        };
        Some(RelayChange {
            server: self.server.to_owned(),
            expected: host.cloned(),
            replacement,
        })
    }
}

impl Sharing {
    fn label(self) -> &'static str {
        match self {
            Self::Share => tr("共享本机", "Share this device"),
            Self::Stop => tr("停止共享", "Stop sharing"),
            Self::UpdatePin => tr("更新被控端指纹", "Update host pin"),
            Self::Remove => tr("移除共享配置", "Remove hosting"),
        }
    }

    fn prompt(self, change: &RelayChange) -> (&'static str, String) {
        let (title, warning) = match self {
            Self::Share => (
                tr(
                    "通过此服务器共享本机？",
                    "Share this device through this relay?",
                ),
                tr(
                    "本机将使用下方的证书设置注册并接受远程连接。请先核实地址和指纹。被控端独立记住证书。",
                    "The host will register and accept incoming connections. Verify the address and host certificate setting below. The host remembers certificates separately.",
                ),
            ),
            Self::Stop => (
                tr(
                    "停止通过此服务器共享本机？",
                    "Stop sharing through this relay?",
                ),
                tr(
                    "此服务器上的传入连接和远程终端将断开。保留控制码和配对凭据，以便再次开启共享。",
                    "This ends incoming connections and remote terminals on this relay. The control code and pairing credentials are kept for later.",
                ),
            ),
            Self::UpdatePin => (
                tr(
                    "将控制端的证书设置用于本机共享？",
                    "Use the controller’s certificate setting for hosting?",
                ),
                tr(
                    "请核实新指纹后再替换被控端的证书设置。共享开关不变，但此服务器上的传入连接可能断开。",
                    "Verify the new setting before replacing the host pin. Sharing stays on or off as before, but incoming sessions on this relay may end.",
                ),
            ),
            Self::Remove => (
                tr(
                    "永久移除此服务器的共享配置？",
                    "Permanently remove hosting on this relay?",
                ),
                tr(
                    "将删除本机在此服务器上的控制码、配对凭据和证书记录。再次共享时需要重新配对。控制端记录不变。",
                    "This deletes the host’s control code, pairing credentials and remembered certificate for this relay. Devices must pair again. Controller records are kept.",
                ),
            ),
        };
        let mut detail = format!("{warning}\n\n{}", change.server);
        if let Some(host) = &change.expected {
            detail.push_str(&format!(
                "\n{}: {}",
                tr("被控端 SHA-256", "Host SHA-256"),
                certificate(&host.choice.fingerprint),
            ));
        }
        if let Some(next) = &change.replacement
            && change
                .expected
                .as_ref()
                .is_none_or(|old| old.choice != next.choice)
        {
            detail.push_str(&format!(
                "\n{}: {}",
                tr("新的被控端 SHA-256", "New host SHA-256"),
                certificate(&next.choice.fingerprint),
            ));
        }
        (title, detail)
    }

    fn current(self, change: &RelayChange, saved: &[SavedRelay], hosts: &[RelayStatus]) -> bool {
        relay_rows(saved, hosts)
            .find(|row| row.server == change.server)
            .and_then(|row| row.change(self))
            .as_ref()
            == Some(change)
    }
}

impl Hub {
    fn request_sharing(
        &mut self,
        action: Sharing,
        change: RelayChange,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings.busy()
            || self
                .checked_host(|saved, hosts| action.current(&change, saved, hosts), cx)
                .is_none()
        {
            return;
        }
        let (title, detail) = action.prompt(&change);
        self.confirm_relay(
            title,
            &detail,
            action.label(),
            move |hub, w, cx| hub.apply_sharing(action, change, w, cx),
            w,
            cx,
        );
    }

    fn apply_sharing(
        &mut self,
        action: Sharing,
        change: RelayChange,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Recheck the exact address, old host record and proposed pin
        // after confirmation. The host also enforces `expected` at commit.
        let Some(shell) =
            self.checked_host(|saved, hosts| action.current(&change, saved, hosts), cx)
        else {
            return;
        };
        self.settings.applying = true;
        let server = change.server.clone();
        cx.spawn_in(w, async move |this, cx| {
            let result = shell.change_relay(change).await;
            let updated = this.update_in(cx, |hub, _, cx| {
                hub.settings.applying = false;
                match result {
                    Ok(()) => {
                        hub.settings.problem = None;
                        let saved = tr("已更新共享设置：", "Hosting settings updated:");
                        hub.notice = Some(format!("{saved} {server}"));
                    }
                    Err(e) => {
                        let failed = tr(
                            "被控端未确认更改。请核对共享状态后再试：",
                            "The host did not confirm the change. Check sharing before retrying:",
                        );
                        hub.settings.problem = Some(format!("{server} · {failed} {e:#}"));
                    }
                }
                cx.notify();
            });
            if updated.is_err() {
                tracing::warn!("Console closed during relay change; verify hosting settings");
            }
        })
        .detach();
    }

    pub(super) fn relay_sections(&self, cx: &mut Context<Self>) -> (Div, Option<Div>) {
        let profile = self.profile(cx);
        let shell = Shell::get(cx);
        let snapshot = shell.as_ref().map(|s| s.hub.borrow());
        let hosts = snapshot.as_deref().and_then(live_relays);
        let count = profile.relays.len();
        let can_add = !self.settings.busy() && count < MAX_RELAYS;
        let add = Button::new("add-relay")
            .primary()
            .icon(icon("circle-plus", 16.))
            .label(tr("添加服务器", "Add relay"))
            .disabled(!can_add)
            .on_click(cx.listener(|this, _, w, cx| this.show_editor(None, None, None, w, cx)));
        let mut list = panel_surface()
            .p_5()
            .gap_3()
            .child(
                row()
                    .flex_wrap()
                    .justify_between()
                    .child(section_title("server", tr("中转服务器", "Relay servers")))
                    .child(
                        row()
                            .child(note(format!("{} {count} / {MAX_RELAYS}", tr("控制端", "Controller"))))
                            .child(add),
                    ),
            )
            .child(note(tr(
                "切换服务器只影响快速连接。已保存的设备仍使用各自的服务器，本机共享需逐台开启。",
                "Switching relays only affects Quick connect. Saved devices keep their own relays. Enable sharing separately for each relay.",
            )));
        if count == 0 {
            list = list.child(note(tr(
                "控制端还没有保存服务器。",
                "No relays saved in this controller profile.",
            )));
        }
        if shell.is_none() {
            list = list.child(note(tr(
                "当前仅运行控制端，不会更改本机共享设置。",
                "Controller-only mode. Hosting settings are not changed.",
            )));
        } else if hosts.is_none() {
            list = list.child(note(tr(
                "尚未连接本机被控端，暂时无法查看或更改共享设置。",
                "The local host is not connected. Sharing settings are unavailable.",
            )));
        }
        let host_full = hosts.is_some_and(|hosts| hosts.len() >= MAX_RELAYS);
        if host_full {
            list = list.child(note(tr(
                "已达到本机共享服务器数量上限。如需添加，请先移除一项已停止的共享配置。",
                "The host relay list is full. Remove a stopped hosting entry before adding another.",
            )));
        }
        let selected = selected_relay(profile);
        let (color, status) = self.relay_status(cx);
        if !profile.server.is_empty() && selected.is_none() {
            // A launch-only override may even use a saved address with a
            // different pin. It is not a source for new host registrations.
            list = list.child(
                column()
                    .gap_1()
                    .rounded_lg()
                    .bg(wash())
                    .p_3()
                    .child(
                        row()
                            .flex_wrap()
                            .child(dot(color))
                            .child(tr("本次启动临时使用", "In use for this launch"))
                            .child(note(status)),
                    )
                    .child(profile.server.clone())
                    .child(note(format!(
                        "SHA-256: {}",
                        certificate(&profile.fingerprint)
                    ))),
            );
        }
        for entry in relay_rows(&profile.relays, hosts.unwrap_or_default()) {
            let mut controls = row().flex_wrap();
            let mut info = column().gap_1().flex_1().min_w(px(160.));
            if let Some(relay) = entry.controller {
                if !relay.name.is_empty() {
                    info = info.child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(relay.name.clone()),
                    );
                }
                info = info
                    .child(div().truncate().child(relay.server.clone()))
                    .child(note(if relay.fingerprint.is_empty() {
                        tr("首次连接时记住证书", "Trust on first use")
                    } else {
                        tr("已固定证书指纹", "Certificate pinned")
                    }));
                if selected == Some(relay) {
                    controls = controls
                        .child(dot(color))
                        .child(note(format!("{} · {status}", tr("使用中", "In use"))));
                } else {
                    if relay.server != profile.server
                        && let Some(state) = self.workspace.read(cx).status_for(&relay.server)
                    {
                        let (color, status) = connection_status(state);
                        controls = controls.child(dot(color)).child(note(status));
                    }
                    let target = relay.clone();
                    controls =
                        controls.child(
                            Button::new(entry.id("use"))
                                .small()
                                .disabled(!self.can_switch_relay(cx))
                                .label(tr("切换", "Use"))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.switch_relay(&target, w, cx)
                                })),
                        );
                }
                let edit = relay.clone();
                controls = controls.child(
                    Button::new(entry.id("edit"))
                        .small()
                        .disabled(self.settings.busy())
                        .label(tr("编辑", "Edit"))
                        .on_click(cx.listener(move |this, _, w, cx| this.edit_relay(&edit, w, cx))),
                );
            } else if let Some(host) = entry.host {
                let choice = host.relay.choice.clone();
                info = info
                    .child(div().truncate().child(choice.server.clone()))
                    .child(note(tr("仅被控端", "Host only")));
                controls = controls.child(
                    Button::new(entry.id("copy"))
                        .small()
                        .disabled(!can_add)
                        .label(tr("添加到控制端", "Add to controller"))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.show_editor(None, None, Some(&choice), w, cx);
                        })),
                );
            }
            let mut card = column()
                .border_t_1()
                .border_color(shade(LINE))
                .pt_3()
                .gap_2()
                .child(
                    row()
                        .flex_wrap()
                        .justify_between()
                        .child(info)
                        .child(controls),
                );
            if host_full && entry.host.is_none() {
                card = card.child(note(tr("未共享本机", "Not sharing")));
            } else if hosts.is_some() {
                card = card.child(self.sharing_row(entry, cx));
            }
            list = list.child(card);
        }
        // LAN has no controller relay, pin or registration; it must stay
        // available even with an empty or full relay list.
        let lan = snapshot
            .as_deref()
            .filter(|_| hosts.is_some())
            .map(|s| self.lan_summary(s, cx));
        (list, lan)
    }

    fn lan_summary(&self, status: &AppStatus, cx: &mut Context<Self>) -> Div {
        let (color, label) = crate::local::lan_status(status.shared_lan().map(|s| &s.server));
        let port = status.host.lan.settings.port;
        let manage = Button::new("manage-lan")
            .small()
            .disabled(self.settings.busy())
            .label(tr("管理共享", "Manage sharing"))
            .accessibility_label(tr("管理局域网共享", "Manage LAN sharing"))
            .on_click(cx.listener(|this, _, w, cx| {
                this.navigate(Destination::Local, w, cx);
            }));
        panel_surface()
            .px_5()
            .py_3()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap_3()
            .justify_between()
            .child(section_title("monitor", tr("局域网直连", "Direct LAN")))
            .child(
                row()
                    .child(dot(color))
                    .child(note(format!("{label} · UDP {port}"))),
            )
            .child(manage)
    }

    fn sharing_row(&self, entry: RelayRow<'_>, cx: &Context<Self>) -> Div {
        let summary = match entry.host {
            None => tr("未共享本机", "Not sharing"),
            Some(host) if !host.relay.enabled => {
                tr("已停止共享 · 保留凭据", "Sharing off · credentials kept")
            }
            Some(host) => match host.server {
                ServerState::Connected => tr("已开启共享 · 已连接", "Sharing on · connected"),
                ServerState::Connecting => tr("已开启共享 · 正在连接", "Sharing on · connecting"),
                ServerState::Disconnected { .. } => {
                    tr("已开启共享 · 未连接", "Sharing on · offline")
                }
            },
        };
        let mut info = column()
            .gap_1()
            .flex_1()
            .min_w(px(160.))
            .child(note(summary));
        if let Some(host) = entry.host {
            if host.relay.enabled
                && let ServerState::Disconnected { reason } = &host.server
            {
                info = info.child(note(problem_message(reason)));
            }
            if entry
                .controller
                .is_some_and(|r| r.fingerprint != host.relay.choice.fingerprint)
            {
                info = info.child(note(tr(
                    "被控端与控制端的证书设置不同。",
                    "The host and controller have different certificate settings.",
                )));
            }
        }
        let mut buttons = row().flex_wrap();
        for action in [
            Sharing::Share,
            Sharing::Stop,
            Sharing::UpdatePin,
            Sharing::Remove,
        ] {
            let Some(change) = entry.change(action) else {
                continue;
            };
            buttons = buttons.child(
                Button::new(entry.id(action.label()))
                    .small()
                    .disabled(self.settings.busy())
                    .label(action.label())
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.request_sharing(action, change.clone(), w, cx);
                    })),
            );
        }
        row()
            .flex_wrap()
            .justify_between()
            .child(info)
            .child(buttons)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HostRelay, RelayStatus, SavedRelay, ServerChoice, Sharing, certificate, relay_rows,
    };

    fn host(address: &str, pin: &str, enabled: bool) -> RelayStatus {
        RelayStatus::new(HostRelay {
            choice: ServerChoice::new(address, pin).unwrap(),
            enabled,
        })
    }

    #[test]
    fn merge_by_canonical_address_not_position_code_or_selection() {
        assert_eq!(relay_rows(&[], &[]).count(), 0);
        let saved = [
            SavedRelay::new("Work", " WORK:04433 ", "").unwrap(),
            SavedRelay::new("", "controller:1", "").unwrap(),
        ];
        let mut hosts = [host("home:1", "", true), host("work:4433", "", true)];
        for h in &mut hosts {
            h.code = Some(123456);
        }
        let rows = relay_rows(&saved, &hosts).collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].controller, Some(&saved[0]));
        assert_eq!(rows[0].host, Some(&hosts[1]));
        assert!(rows[1].host.is_none());
        assert!(rows[2].controller.is_none());
        assert_eq!(rows[2].change(Sharing::Stop).unwrap().server, "home:1");
        assert_eq!(relay_rows(&[], &hosts).count(), 2);
    }

    #[test]
    fn sharing_a_controller_relay_requires_the_same_address_and_pin_at_confirmation() {
        let mut saved = [SavedRelay::new("", "home:1", &"ab".repeat(32)).unwrap()];
        let row = relay_rows(&saved, &[]).next().unwrap();
        assert!(row.change(Sharing::Remove).is_none());
        let change = row.change(Sharing::Share).unwrap();
        assert!(change.expected.is_none());
        assert_eq!(
            change.replacement,
            Some(host("home:1", &saved[0].fingerprint, true).relay)
        );
        let (_, detail) = Sharing::Share.prompt(&change);
        assert!(detail.contains("home:1"));
        assert!(detail.contains(&certificate(&saved[0].fingerprint)));
        assert!(Sharing::Share.current(&change, &saved, &[]));
        assert!(!Sharing::Share.current(&change, &saved, &[host("home:1", "", false)]));
        assert!(!Sharing::Share.current(&change, &[], &[]));
        saved[0].fingerprint.clear();
        assert!(!Sharing::Share.current(&change, &saved, &[]));
    }

    #[test]
    fn stopping_retains_the_host_choice_and_only_a_separate_removal_purges_it() {
        let mut hosts = [host("home:1", &"cd".repeat(32), true)];
        let row = relay_rows(&[], &hosts).next().unwrap();
        assert!(row.change(Sharing::Remove).is_none());
        let stop = row.change(Sharing::Stop).unwrap();
        assert_eq!(stop.expected.as_ref(), Some(&hosts[0].relay));
        hosts[0].relay.enabled = false;
        assert_eq!(stop.replacement.as_ref(), Some(&hosts[0].relay));
        assert!(!Sharing::Stop.current(&stop, &[], &hosts));
        let row = relay_rows(&[], &hosts).next().unwrap();
        let remove = row.change(Sharing::Remove).unwrap();
        assert_eq!(remove.expected.as_ref(), Some(&hosts[0].relay));
        assert!(remove.replacement.is_none());
        assert!(Sharing::Remove.current(&remove, &[], &hosts));
        hosts[0].relay.enabled = true;
        assert!(!Sharing::Remove.current(&remove, &[], &hosts));
    }

    #[test]
    fn resuming_never_updates_a_different_pin_and_pin_changes_never_enable_sharing() {
        let old = "cd".repeat(32);
        let new = "ab".repeat(32);
        let mut hosts = [host("home:1", &old, false), host("work:2", "", true)];
        let saved = [SavedRelay::new("", "home:1", &new).unwrap()];
        let row = relay_rows(&saved, &hosts).next().unwrap();
        let resume = row.change(Sharing::Share).unwrap();
        assert_eq!(resume.replacement, Some(host("home:1", &old, true).relay));
        let update = row.change(Sharing::UpdatePin).unwrap();
        assert_eq!(update.replacement, Some(host("home:1", &new, false).relay));
        let (_, detail) = Sharing::UpdatePin.prompt(&update);
        assert!(detail.contains(&certificate(&old)));
        assert!(detail.contains(&certificate(&new)));
        hosts.swap(0, 1);
        assert!(Sharing::UpdatePin.current(&update, &saved, &hosts));
        hosts[1].relay.choice.fingerprint.clear();
        assert!(!Sharing::UpdatePin.current(&update, &saved, &hosts));
        assert!(!Sharing::Share.current(&resume, &saved, &hosts));
    }
}
