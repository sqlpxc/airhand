//! One LAN gate and pairing code serve every currently bound address.
//! QR images are generated locally from SocketAddr alone, never credentials.
#[cfg(windows)]
mod firewall;

use std::{net::SocketAddr, sync::Arc};

use airhand_host::config::{LanChange, LanSettings};
use airhand_link::lan::{NAMESPACE, parse_address};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use qrcodegen::{QrCode, QrCodeEcc};

use super::*;

#[derive(Default)]
pub(super) struct Panel {
    pub port: Option<Entity<InputState>>,
    pub confirmation: Option<Task<()>>,
    saving: bool,
    problem: Option<String>,
    images: HashMap<SocketAddr, Arc<RenderImage>>,
}

impl Panel {
    fn busy(&self) -> bool {
        self.saving || self.confirmation.is_some()
    }

    pub fn update_images(&mut self, addresses: &[SocketAddr], window: &mut Window) {
        self.images.retain(|address, image| {
            if addresses.contains(address) {
                return true;
            }
            let _ = window.drop_image(image.clone());
            false
        });
        for &address in addresses {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.images.entry(address)
                && let Some(image) = qr_image(address)
            {
                slot.insert(render_image(image));
            }
        }
    }
}

fn port_number(text: &str) -> Option<u16> {
    let text = text.trim();
    if text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|&port| port != 0)
}

fn qr_payload(address: SocketAddr) -> Option<String> {
    let addr = address.to_string();
    (parse_address(&addr).ok()? == address).then(|| format!("airhand://lan/{addr}"))
}

fn qr_image(address: SocketAddr) -> Option<image::RgbaImage> {
    let qr = QrCode::encode_text(&qr_payload(address)?, QrCodeEcc::Medium).ok()?;
    // Four light modules all around the symbol, even in dark mode. Draw
    // each module at 8×8 for a crisp 2x display at the logical size below.
    let side = (qr.size() as u32 + 8) * 8;
    Some(image::RgbaImage::from_fn(side, side, |x, y| {
        let dark = qr.get_module((x / 8) as i32 - 4, (y / 8) as i32 - 4);
        let value = if dark { 0 } else { 255 };
        image::Rgba([value, value, value, 255])
    }))
}

impl Local {
    fn edit_lan_port(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let input = field(tr("端口", "Port"), self.state.lan.port.to_string(), w, cx);
        cx.subscribe_in(
            &input,
            w,
            |this, _, event: &InputEvent, w, cx| match event {
                InputEvent::Change => {
                    this.lan.problem = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.save_lan_port(w, cx),
                _ => {}
            },
        )
        .detach();
        cx.focus_view(&input, w);
        self.lan.port = Some(input);
        self.lan.problem = None;
        cx.notify();
    }

    fn save_lan_port(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = &self.lan.port else { return };
        let Some(port) = port_number(&input.read(cx).value()) else {
            self.lan.problem = Some(
                tr(
                    "请输入 1 到 65535 之间的 UDP 端口号。",
                    "Enter a UDP port from 1 to 65535.",
                )
                .to_owned(),
            );
            cx.notify();
            return;
        };
        let expected = self.state.lan;
        if port == expected.port {
            self.lan.port = None;
            self.lan.problem = None;
            cx.notify();
            return;
        }
        self.request_lan(
            LanChange {
                expected,
                replacement: LanSettings { port, ..expected },
            },
            w,
            cx,
        );
    }

    fn current_lan(&self, settings: LanSettings) -> bool {
        let latest = self.shell.hub.borrow();
        self.state.runtime == HostRuntime::Running
            && latest.runtime() == HostRuntime::Running
            && self.state.lan == settings
            && latest.host.lan.settings == settings
    }

    fn request_lan(&mut self, change: LanChange, w: &mut Window, cx: &mut Context<Self>) {
        if self.lan.busy() || self.confirmation.is_some() || !self.current_lan(change.expected) {
            return;
        }
        self.lan.problem = None;
        let port = change.replacement.port;
        let (title, detail, accept) = match (change.expected.enabled, change.replacement.enabled) {
            (false, false) => return self.apply_lan(change, cx),
            (false, true) => (
                tr("开启局域网共享？", "Turn on LAN sharing?"),
                airhand_host::tr!(
                    "本机将在局域网和 CGNAT 地址（如 Tailscale）上监听 UDP {port}。请仅在可信网络上开启。已在局域网配对的设备可直接重新连接。",
                    "This computer will listen on UDP {port} on LAN and CGNAT addresses, including Tailscale. Use only on trusted networks. Devices already paired over LAN can reconnect without asking."
                ),
                tr("开启共享", "Turn on"),
            ),
            (true, false) => (
                tr("停止局域网共享？", "Stop LAN sharing?"),
                tr(
                    "将断开局域网连接并结束相应的远程终端。保留配对记录，不影响服务器共享。",
                    "LAN sessions and their remote terminals will end. LAN pairings are kept and relay sharing is unchanged.",
                ).to_owned(),
                tr("停止共享", "Stop sharing"),
            ),
            (true, true) => (
                tr("更改局域网端口？", "Change the LAN port?"),
                airhand_host::tr!(
                    "将断开局域网连接并结束相应的远程终端。本机会保留配对记录。请使用新端口 UDP {port} 重新连接。",
                    "LAN sessions and their remote terminals will end. This computer will keep LAN pairings. Reconnect on UDP {port}."
                ),
                tr("更改端口", "Change port"),
            ),
        };
        #[cfg(windows)]
        let detail = if self
            .state
            .lan_firewall
            .as_ref()
            .is_some_and(|s| s.allowed.is_some())
        {
            let note = if change.replacement.enabled {
                tr(
                    "Airhand 的防火墙规则会同步改用新端口。",
                    "The Airhand firewall rule will move to the new port.",
                )
            } else {
                tr(
                    "将移除 Airhand 为本次共享添加的防火墙规则。",
                    "The firewall rule added for this sharing session will be removed.",
                )
            };
            format!("{detail}\n\n{note}")
        } else {
            detail
        };
        let answer = w.prompt(
            PromptLevel::Warning,
            title,
            Some(&detail),
            &[
                PromptButton::cancel(tr("取消", "Cancel")),
                PromptButton::new(accept),
            ],
            cx,
        );
        self.lan.confirmation = Some(cx.spawn(async move |this, cx| {
            let approved = matches!(answer.await, Ok(1));
            let _ = this.update(cx, |this, cx| {
                this.lan.confirmation = None;
                if approved && this.area == Area::Sharing && this.current_lan(change.expected) {
                    this.apply_lan(change, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn apply_lan(&mut self, change: LanChange, cx: &mut Context<Self>) {
        self.lan.saving = true;
        let shell = self.shell.clone();
        cx.spawn(async move |this, cx| {
            let result = shell.change_lan(change).await;
            let _ = this.update(cx, |this, cx| {
                this.lan.saving = false;
                match result {
                    Ok(()) => {
                        this.lan.port = None;
                        this.lan.problem = None;
                    }
                    Err(e) => {
                        let failed = tr(
                            "被控端未确认更改。请核对局域网共享设置后重试：",
                            "The host did not confirm the change. Check LAN sharing before retrying:",
                        );
                        this.lan.problem = Some(format!("{failed} {e:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn lan_port_control(&self, cx: &mut Context<Self>) -> Div {
        let busy = self.lan.busy();
        if let Some(input) = &self.lan.port {
            row()
                .flex_wrap()
                .child(tr("UDP 端口", "UDP port"))
                .child(div().w(px(104.)).child(Input::new(input).disabled(busy)))
                .child(
                    Button::new("save-lan-port")
                        .small()
                        .primary()
                        .disabled(busy)
                        .label(tr("保存", "Save"))
                        .on_click(cx.listener(|this, _, w, cx| this.save_lan_port(w, cx))),
                )
                .child(
                    Button::new("cancel-lan-port")
                        .small()
                        .disabled(busy)
                        .label(tr("取消", "Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.lan.port = None;
                            this.lan.problem = None;
                            cx.notify();
                        })),
                )
        } else {
            row().child(format!("UDP {}", self.state.lan.port)).child(
                Button::new("edit-lan-port")
                    .small()
                    .disabled(busy)
                    .label(tr("更改端口", "Change port"))
                    .on_click(cx.listener(|this, _, w, cx| this.edit_lan_port(w, cx))),
            )
        }
    }

    fn lan_address(&self, address: SocketAddr, cx: &mut Context<Self>) -> Div {
        let copy_id: SharedString = format!("copy-lan:{address}").into();
        let copy = Button::new(copy_id)
            .small()
            .label(tr("复制地址", "Copy address"))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.shell.hub.borrow().shared_lan().is_some_and(|lan| {
                    lan.server == ServerState::Connected && lan.addresses.contains(&address)
                }) {
                    cx.write_to_clipboard(ClipboardItem::new_string(address.to_string()));
                }
            }));
        let mut item = row().flex_wrap().gap_4().pt_2();
        if let Some(image) = self.lan.images.get(&address) {
            let size = image.size(0).width.0 as f32 / 2.;
            item = item.child(img(image.clone()).size(px(size)).flex_none());
        }
        let details = column()
            .gap_2()
            .flex_1()
            .min_w(px(190.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .whitespace_normal()
                    .child(address.to_string()),
            )
            .child(row().child(copy));
        #[cfg(windows)]
        let details = details.children(self.lan_firewall_control(address, cx));
        item.child(details)
    }

    pub(super) fn lan_card(&self, cx: &mut Context<Self>) -> Div {
        let settings = self.state.lan;
        let port = settings.port;
        let access = self.state.lan_access.as_ref();
        let (color, status) = lan_status(access.map(|a| &a.server));
        let toggle = Switch::new("share-lan")
            .accessibility_label(tr("局域网共享", "LAN sharing"))
            .checked(settings.enabled)
            .disabled(self.lan.busy() || self.lan.port.is_some())
            .on_change(cx.listener(move |this, _, w, cx| {
                let change = LanChange {
                    expected: settings,
                    replacement: LanSettings {
                        enabled: !settings.enabled,
                        ..settings
                    },
                };
                this.request_lan(change, w, cx);
            }));
        let mut card = panel_surface()
            .gap_3()
            .p_5()
            .child(
                row()
                    .justify_between()
                    .flex_wrap()
                    .child(section_title("monitor", tr("局域网直连", "Direct LAN")))
                    .child(row().child(dot(color)).child(note(status)).child(toggle)),
            )
            .child(note(tr(
                "通过局域网或 Tailscale 等虚拟网络直连，无需中转服务器。仅在可信网络上开启，配对记录与服务器分开保存。",
                "Connect over a LAN or a virtual network such as Tailscale without a relay. Use only on trusted networks. LAN pairings are separate from relay pairings.",
            )))
            .child(self.lan_port_control(cx));
        if self.lan.saving {
            card = card.child(note(tr("正在等待本机确认…", "Waiting for the host…")));
        }
        if let Some(problem) = &self.lan.problem {
            card = card.child(warning(problem.clone()));
        }
        #[cfg(windows)]
        if self.state.lan_firewall.as_ref().is_some_and(|f| f.failed) {
            card = card.child(warning(tr(
                "无法确认 Airhand 的防火墙规则。请在 Windows 防火墙中检查「Airhand - LAN (managed)」。",
                "Could not verify the Airhand rule. Check “Airhand - LAN (managed)” in Windows Firewall.",
            )));
        }
        let Some(relay) = access else { return card };
        #[cfg(windows)]
        {
            card = card.child(note(self.lan_firewall_hint(port)));
        }
        #[cfg(target_os = "macos")]
        {
            card = card.child(note(tr(
                "如系统询问，请允许 Airhand 访问本地网络。",
                "If prompted, allow Airhand to access the local network.",
            )));
        }
        if let ServerState::Disconnected { reason } = &relay.server {
            let message = problem_message(reason);
            return card.child(warning(airhand_host::tr!(
                "无法监听 UDP {port}。请检查专用网络连接及端口占用。{message}",
                "Cannot listen on UDP {port}. Check your private network connection and whether the port is in use. {message}"
            )));
        }
        {
            // A DHCP update can invalidate the QR without rotating the gate.
            let latest = self.shell.hub.borrow();
            if !relay.ready()
                || self.lan.saving
                || self.state.lan_addresses != latest.host.lan.addresses
                || !access::same_codes(access, latest.relay_view(NAMESPACE).as_ref())
            {
                return card;
            }
        }
        card = card
            .child(note(tr(
                "用手机上的 Airhand 扫描可达地址的二维码，或手动输入地址。二维码仅含地址和端口。首次连接需另行输入配对码；已配对的设备可直接重连。",
                "Scan a reachable address in Airhand on your phone, or enter it manually. Each QR contains only the address and port. Enter the pairing code separately the first time. Paired devices can reconnect without asking.",
            )))
            .child(row().child(self.code_row(relay, access::Code::Pairing, cx)))
            .child(self.paired_row(relay, cx));
        if self.state.lan_addresses.is_empty() {
            card = card.child(note(tr("正在获取本机地址…", "Getting local addresses…")));
        }
        let addresses = self.state.lan_addresses.iter().copied();
        #[cfg(windows)]
        let addresses = self.prioritize_lan_addresses(addresses);
        for address in addresses {
            card = card.child(self.lan_address(address, cx));
        }
        card
    }
}

#[cfg(test)]
mod tests {
    use super::{port_number, qr_image, qr_payload};

    #[test]
    fn payload_is_only_the_canonical_lan_socket_address() {
        for addr in [
            "192.168.1.2:4434",
            "100.101.102.103:4434",
            "[fd00::1]:4434",
            "10.1.2.3:65535",
        ] {
            let address = addr.parse().unwrap();
            assert_eq!(
                qr_payload(address).unwrap(),
                format!("airhand://lan/{addr}")
            );
            let image = qr_image(address).unwrap();
            assert_eq!(image.width(), image.height());
            assert_eq!(image.get_pixel(31, 32).0, [255; 4]);
            assert_eq!(image.get_pixel(32, 32).0, [0, 0, 0, 255]);
        }
        for addr in ["127.0.0.1:4434", "8.8.8.8:4434", "10.0.0.1:0"] {
            assert!(qr_payload(addr.parse().unwrap()).is_none());
        }
    }

    #[test]
    fn port_must_be_nonzero_decimal_and_in_range() {
        for bad in ["", "0", "65536", "+22", "-1", "4434.0", "0x21"] {
            assert_eq!(port_number(bad), None);
        }
        assert_eq!(port_number(" 4434 "), Some(4434));
        assert_eq!(port_number("65535"), Some(u16::MAX));
    }
}
