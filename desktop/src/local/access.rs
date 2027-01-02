use super::*;
use airhand_host::status::ControllerView;
use airhand_link::lan::NAMESPACE;
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Code {
    Control,
    Pairing,
}

impl Code {
    fn value(self, relay: &RelayView) -> Option<&str> {
        match self {
            Self::Control => relay.code.as_deref(),
            Self::Pairing => relay.pairing.as_deref(),
        }
    }
}

/// Reordering registrations or pairing another device doesn't invalidate a
/// visible code. A rotation, disconnect, removed relay or pin change does.
pub(super) fn same_codes(before: Option<&RelayView>, after: Option<&RelayView>) -> bool {
    let (Some(a), Some(b)) = (before, after) else {
        return false;
    };
    a.choice == b.choice
        && a.server == ServerState::Connected
        && b.server == ServerState::Connected
        && a.code == b.code
        && a.pairing == b.pairing
        && a.pairing_locked == b.pairing_locked
}

fn id(name: &str, server: &str) -> SharedString {
    format!("{name}:{server}").into()
}

pub(super) fn endpoint_name(server: &str) -> &str {
    if server == NAMESPACE {
        tr("局域网直连", "Direct LAN")
    } else {
        server
    }
}

fn tool(id: SharedString, glyph: &'static str, label: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .icon(icon(glyph, 17.))
        .accessibility_label(label)
        .tooltip(label)
}

pub(super) fn device_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(96)
        .collect();
    if name.trim().is_empty() {
        tr("未知设备", "Unknown device").to_owned()
    } else {
        name
    }
}

impl Local {
    pub(super) fn rotating(&self, server: &str) -> bool {
        self.pending(Field::Code(server.to_owned()))
            || self.pending(Field::Pairing(server.to_owned()))
    }

    fn current_code<'a>(&self, shown: &'a RelayView, kind: Code) -> Option<&'a str> {
        // Both the rendered frame and Local's watch task can trail the hub.
        let server = shown.choice.namespace();
        if self.area != Area::Sharing
            || self.rotating(server)
            || !same_codes(Some(shown), self.state.relay(server))
            || !same_codes(
                Some(shown),
                self.shell.hub.borrow().relay_view(server).as_ref(),
            )
        {
            return None;
        }
        kind.value(shown)
    }

    fn set_reveal(&mut self, relay: &RelayView, show: bool, cx: &mut Context<Self>) {
        if self.current_code(relay, Code::Pairing).is_none() {
            return;
        }
        let server = relay.choice.namespace();
        // A late Hide click (e.g. after expiry) must never reveal a code.
        if self
            .reveal
            .as_ref()
            .is_some_and(|(shown, _)| shown == server)
            == show
        {
            return;
        }
        self.reveal = None;
        if show {
            self.reveal = Some((
                server.to_owned(),
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(30))
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        this.reveal = None;
                        cx.notify();
                    });
                }),
            ));
        }
        cx.notify();
    }

    fn copy_code(&mut self, relay: &RelayView, kind: Code, cx: &mut Context<Self>) {
        let Some(value) = self.current_code(relay, kind) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(value.to_owned()));
        self.copied = Some((
            relay.choice.namespace().to_owned(),
            kind,
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(1600))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.copied = None;
                    cx.notify();
                });
            }),
        ));
        cx.notify();
    }

    pub(super) fn code_row(&self, relay: &RelayView, kind: Code, cx: &mut Context<Self>) -> Div {
        let server = relay.choice.namespace();
        let (title, copy_id, copy_label, change_id, change_label, field, action) = match kind {
            Code::Control => (
                tr("控制码", "Control code"),
                "copy-code",
                tr("复制控制码", "Copy control code"),
                "change-code",
                tr("更换控制码", "Change control code"),
                Field::Code(server.to_owned()),
                Action::NewCode {
                    server: server.to_owned(),
                },
            ),
            Code::Pairing => (
                tr("配对码", "Pairing code"),
                "copy-pairing",
                tr("复制配对码", "Copy pairing code"),
                "change-pairing",
                tr("更换配对码", "Change pairing code"),
                Field::Pairing(server.to_owned()),
                Action::NewPairing {
                    server: server.to_owned(),
                },
            ),
        };
        let changing = self.pending(Field::Code(server.to_owned())) || self.pending(field.clone());
        let value = if changing { None } else { kind.value(relay) };
        let locked = kind == Code::Pairing && relay.pairing_locked && !changing;
        let hidden = kind == Code::Pairing
            && self
                .reveal
                .as_ref()
                .is_none_or(|(shown, _)| shown != server);
        let label = match value {
            _ if locked => tr("配对已暂停", "Pairing paused").to_owned(),
            None => "––– –––".to_owned(),
            Some(_) if hidden => "••• •••".to_owned(),
            Some(code) => code_label(code),
        };
        let copied = self
            .copied
            .as_ref()
            .is_some_and(|(address, copied, _)| address == server && *copied == kind);
        let rotating = self.rotating(server);
        let mut actions = row().gap_1();
        if kind == Code::Pairing && value.is_some() {
            let (glyph, title) = if hidden {
                (
                    "eye",
                    tr("显示配对码 30 秒", "Show pairing code for 30 seconds"),
                )
            } else {
                ("eye-off", tr("隐藏配对码", "Hide pairing code"))
            };
            let shown = relay.clone();
            actions = actions.child(
                tool(id("show-pairing", server), glyph, title)
                    .disabled(rotating)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if window.is_window_active() {
                            this.set_reveal(&shown, hidden, cx);
                        }
                    })),
            );
        }
        if value.is_some() {
            let shown = relay.clone();
            actions = actions.child(
                tool(
                    id(copy_id, server),
                    if copied { "check" } else { "copy" },
                    if copied {
                        tr("已复制", "Copied")
                    } else {
                        copy_label
                    },
                )
                .disabled(rotating)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if window.is_window_active() {
                        this.copy_code(&shown, kind, cx);
                    }
                })),
            );
        }
        actions = actions.child(
            self.button(
                id(change_id, server),
                if locked {
                    tr("换码并恢复", "Reset and resume")
                } else {
                    tr("更换", "Change")
                },
                action,
                cx,
            )
            .small()
            .accessibility_label(change_label)
            .tooltip(change_label)
            .disabled(rotating || (kind == Code::Control && value.is_none())),
        );
        column()
            .gap_2()
            .flex_1()
            .min_w_0()
            .rounded(px(14.))
            .bg(wash())
            .p_4()
            .child(
                row()
                    .gap_2()
                    .child(
                        icon(
                            if kind == Code::Control {
                                "monitor"
                            } else {
                                "lock-keyhole"
                            },
                            17.,
                        )
                        .text_color(shade(BLUE)),
                    )
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(title)),
            )
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(!locked, |v| {
                        v.font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(30.))
                    })
                    .child(label),
            )
            .child(actions.flex_wrap())
            .when(locked, |r| {
                r.child(warning(tr(
                    "多次输入错误，配对已暂停。更换配对码后才能继续。",
                    "Too many incorrect attempts. Change the pairing code to resume pairing.",
                )))
            })
            .children(self.feedback(field, cx))
    }

    pub(super) fn paired_row(&self, relay: &RelayView, cx: &mut Context<Self>) -> Div {
        let server = relay.choice.namespace();
        row()
            .justify_between()
            .pt_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                row()
                    .child(tr("已配对设备", "Paired devices"))
                    .child(note(relay.paired.to_string())),
            )
            .child(
                self.button(
                    id("forget-paired", server),
                    tr("全部忘掉", "Forget all"),
                    Action::ForgetPaired {
                        server: server.to_owned(),
                    },
                    cx,
                )
                .small()
                .danger()
                .outline()
                .when(relay.paired == 0 || self.rotating(server), |button| {
                    button.disabled(true)
                }),
            )
            .children(self.feedback(Field::Paired(server.to_owned()), cx))
    }

    pub(super) fn codes(&self, cx: &mut Context<Self>) -> Div {
        let mut cards = column().gap_4().child(self.lan_card(cx));
        for relay in self.state.lan_access.iter().chain(&self.state.relays) {
            if relay.pairing_unsaved {
                cards = cards.child(note(format!("{} · {}",
                    endpoint_name(relay.choice.namespace()),
                    tr("配对更改只在本次运行中生效，重启可能恢复旧授权。请检查磁盘空间和权限，正在自动重试保存。",
                       "Pairing changes are in memory only. Restarting may restore old access. Check disk space and permissions. Retrying automatically.")
                )).text_color(cx.theme().danger));
            }
        }
        if self.state.relays.is_empty() {
            return cards.child(note(tr(
                "尚未通过服务器共享本机。点击「管理服务器」可为每台服务器单独开启共享。",
                "Not sharing through any relays. Choose Manage relays to enable sharing for each relay.",
            )));
        }
        cards = cards.child(note(tr(
            "请让对方选择相同的服务器，首次连接需要配对码。请只将号码提供给信任的人，配对后对方可以直接连接本机。",
            "Use the same relay on both devices. Share these codes only with someone you trust. The pairing code is needed the first time; paired devices can reconnect without asking.",
        )));
        for relay in &self.state.relays {
            let server = relay.choice.namespace();
            let (color, status) = match relay.server {
                ServerState::Connected if self.pending(Field::Code(server.to_owned())) => {
                    (ORANGE, tr("正在更换控制码…", "Changing the control code…"))
                }
                ServerState::Connected if relay.code.is_some() => {
                    (GREEN, tr("可连接", "Ready to connect"))
                }
                ServerState::Connected => {
                    (ORANGE, tr("正在获取控制码…", "Waiting for a control code…"))
                }
                ServerState::Connecting => (ORANGE, tr("连接服务器中", "Connecting to server")),
                ServerState::Disconnected { .. } => (ORANGE, tr("未连接服务器", "Server offline")),
            };
            let mut card = panel_surface().p_5().gap_4().child(
                row()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(16.))
                            .child(server.to_owned()),
                    )
                    .child(row().child(dot(color)).child(note(status))),
            );
            // The watch task may still be queued when another event repaints
            // the window. Never render credentials from a superseded frame.
            if relay.code.is_some()
                && same_codes(
                    Some(relay),
                    self.shell.hub.borrow().relay_view(server).as_ref(),
                )
            {
                card = card
                    .child(
                        row()
                            .gap_4()
                            .items_start()
                            .child(self.code_row(relay, Code::Control, cx))
                            .child(self.code_row(relay, Code::Pairing, cx)),
                    )
                    .child(self.paired_row(relay, cx));
            }
            cards = cards.child(card);
        }
        cards
    }

    pub(super) fn connections(&self, cx: &mut Context<Self>) -> Div {
        let host = &self.state;
        // Group the flat session lists, not the relay config, so even a
        // session that is still closing remains visible to the local user.
        let servers: BTreeSet<_> = host
            .controllers
            .iter()
            .map(|c| &c.relay)
            .chain(host.terminals.iter().map(|t| &t.relay))
            .collect();
        let mut card = section(
            "users",
            tr("本机的远程连接", "Remote connections on this device"),
        );
        for server in servers {
            let controllers = host.controllers.iter().filter(|c| c.relay == *server);
            let count = controllers.clone().count();
            let (attached, background) = terminals::counts(host, server);
            card = card.child(
                row()
                    .justify_between()
                    .flex_wrap()
                    .pt_2()
                    .child(
                        column()
                            .gap_1()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(endpoint_name(server).to_owned()),
                            )
                            .when(count > 0, |v| {
                                v.child(note(format!(
                                    "{}  ·  {count}",
                                    tr("当前连接", "Active connections")
                                )))
                            }),
                    )
                    .child(
                        self.button(
                            id("disconnect-relay", server),
                            if count == 0 {
                                tr("结束此来源的终端…", "End terminals here…")
                            } else if server == NAMESPACE {
                                tr("断开局域网连接", "Disconnect LAN devices")
                            } else {
                                tr("断开此服务器上的连接", "Disconnect on this relay")
                            },
                            Action::KickRelay {
                                server: server.clone(),
                            },
                            cx,
                        )
                        .danger()
                        .small(),
                    ),
            );
            for device in controllers {
                card = card.child(controller_row(device, cx));
            }
            if attached + background > 0 {
                card = card.child(
                    row()
                        .flex_wrap()
                        .justify_between()
                        .rounded_lg()
                        .px_3()
                        .py_2()
                        .bg(wash())
                        .child(
                            row()
                                .child(dot(if background > 0 { ORANGE } else { GREEN }))
                                .child(note(airhand_host::tr!(
                                    "终端：{attached} 个已连接 · {background} 个后台运行",
                                    "Terminals: {attached} connected · {background} in background"
                                ))),
                        )
                        .child(
                            Button::new(id("manage-terminals", server))
                                .small()
                                .ghost()
                                .icon(icon("terminal", 15.))
                                .label(tr("管理终端", "Manage terminals"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.select_area(Area::Terminals, cx)
                                })),
                        ),
                );
            }
        }
        card.when(
            host.controllers.iter().any(|c| c.safety.is_some()),
            |card| {
                card.child(note(tr(
                    "请与对方核对安全码，不一致时请断开连接。",
                    "Compare safety codes with the other device. Disconnect if they don’t match.",
                )))
            },
        )
    }
}

fn controller_row(device: &ControllerView, cx: &App) -> Div {
    let mut badges = row().flex_wrap().gap_1();
    for (shown, label) in [
        (device.terminal, tr("终端", "Terminal")),
        (device.files, tr("文件传输", "Files")),
        (device.application, tr("远程应用", "Remote app")),
        (device.extension, tr("扩展屏", "Wireless display")),
        (device.view_only, tr("仅观看", "View only")),
        (
            !device.terminal
                && !device.files
                && !device.application
                && !device.extension
                && !device.view_only,
            tr("远程控制", "Control"),
        ),
    ] {
        if shown {
            badges = badges.child(
                div()
                    .text_size(px(12.))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgba(0x4568f61a))
                    .child(label),
            );
        }
    }
    column()
        .gap_1()
        .pt_2()
        .border_t_1()
        .border_color(cx.theme().border)
        .child(
            row()
                .justify_between()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(device_name(&device.name)),
                )
                .child(badges),
        )
        .child(
            row()
                .flex_wrap()
                .justify_between()
                .child(note(device.ip.clone()))
                .when_some(device.safety.as_ref(), |r, safety| {
                    r.child(
                        row()
                            .child(icon("shield-check", 14.).text_color(rgb(GREEN)))
                            .child(note(format!("{}  {safety}", tr("安全码", "Safety code")))),
                    )
                }),
        )
}
