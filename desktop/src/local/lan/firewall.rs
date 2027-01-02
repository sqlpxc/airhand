use airhand_host::winsvc::firewall::{CGNAT_SCOPE, Change, Network, Policy, Profile, Status};

use super::*;

fn label(network: &Network) -> String {
    let category = match network.profile {
        Profile::Public => tr("公用网络", "Public"),
        Profile::Private => tr("专用网络", "Private"),
        Profile::Domain => tr("域网络", "Domain"),
    };
    let name = access::device_name(&network.name);
    let adapter = access::device_name(&network.interface);
    format!("{adapter} · {name} · {category}")
}

fn priority(firewall: Option<&Status>, addr: SocketAddr) -> (bool, bool, bool) {
    // Prefer the approved address, then adapters with a connected Windows
    // network profile over e.g. the WSL virtual switch. Keep all QR codes.
    (
        firewall.and_then(|s| s.allowed) != Some(addr),
        firewall.and_then(|s| s.network(addr.ip())).is_none(),
        addr.is_ipv6(),
    )
}

impl Local {
    pub(super) fn prioritize_lan_addresses(
        &self,
        addresses: impl Iterator<Item = SocketAddr>,
    ) -> Vec<SocketAddr> {
        let mut addresses: Vec<_> = addresses.collect();
        addresses.sort_by_key(|a| priority(self.state.lan_firewall.as_ref(), *a));
        addresses
    }

    pub(super) fn lan_firewall_hint(&self, port: u16) -> String {
        if let Some(address) = self.state.lan_firewall.as_ref().and_then(|s| s.allowed) {
            return airhand_host::tr!(
                "请连接 {address}。撤销放行只移除 Airhand 添加的规则，不影响其他防火墙规则。",
                "Connect to {address}. Removing Airhand’s rule leaves other firewall rules unchanged."
            );
        }
        if let Some(status) = &self.state.lan_firewall
            && self.state.lan_addresses.iter().any(|a| {
                status
                    .network(a.ip())
                    .is_some_and(|n| n.policy == Policy::Enabled)
            })
        {
            return tr(
                "连接超时？在手机能访问的地址旁选择「允许此网络」。仅对可信网络授权，无需更改 Windows 网络类型。",
                "Connection timed out? Choose “Allow this network” by the address your phone can reach. Only approve trusted networks. No Windows category change is needed.",
            ).to_owned();
        }
        airhand_host::tr!(
            "如无法直连，请检查 Windows 防火墙是否允许来自可信子网、仅限 Airhand 的入站 UDP {port}。无需更改网络类型。",
            "If a connection fails, check that Windows Firewall allows inbound UDP {port} for Airhand only from your trusted subnet. No network category change is needed."
        )
    }

    pub(super) fn lan_firewall_control(
        &self,
        address: SocketAddr,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let status = self.state.lan_firewall.as_ref()?;
        let network = status.network(address.ip())?;
        let mut panel = column().gap_1().child(note(label(network)));
        let allowed = status.allowed == Some(address);
        let hint = match network.policy {
            Policy::Disabled => Some(tr(
                "此网络的 Windows 防火墙已关闭。",
                "Windows Firewall is off for this network.",
            )),
            Policy::Restricted => Some(tr(
                "系统策略限制入站例外，请联系管理员。",
                "Policy restricts inbound exceptions. Contact your administrator.",
            )),
            Policy::Enabled if allowed => Some(tr("已添加 Airhand 放行规则", "Airhand rule added")),
            Policy::Enabled => None,
        };
        if let Some(hint) = hint {
            panel = panel.child(note(hint));
        }
        if network.policy == Policy::Enabled && (allowed || status.allowed.is_none()) {
            let change = Change {
                expected: network.clone(),
                port: address.port(),
                allow: !allowed,
            };
            let id: SharedString = format!("lan-firewall:{address}").into();
            let button = Button::new(id)
                .small()
                .disabled(self.lan.busy() || self.lan.port.is_some())
                .label(if allowed {
                    tr("撤销放行", "Remove rule")
                } else {
                    tr("允许此网络", "Allow this network")
                })
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.request_firewall(change.clone(), w, cx);
                }));
            panel = panel.child(row().child(button));
        }
        Some(panel)
    }

    fn current_firewall(&self, change: &Change) -> bool {
        let latest = self.shell.hub.borrow();
        let address = SocketAddr::new(change.expected.ip, change.port);
        latest.shared_lan().is_some_and(|lan| {
            lan.server == ServerState::Connected && lan.addresses.contains(&address)
        }) && latest.host.lan_firewall.as_ref().is_some_and(|s| {
            s.network(address.ip()) == Some(&change.expected)
                && s.allowed == (!change.allow).then_some(address)
        })
    }

    fn request_firewall(&mut self, change: Change, w: &mut Window, cx: &mut Context<Self>) {
        if self.lan.busy() || self.confirmation.is_some() || !self.current_firewall(&change) {
            return;
        }
        self.lan.problem = None;
        if !change.allow {
            return self.apply_firewall(change, cx);
        }
        let network = label(&change.expected);
        let subnet = &change.expected.subnet;
        let target = SocketAddr::new(change.expected.ip, change.port);
        let detail = airhand_host::tr!(
            "{network}\n\n仅允许来自 {subnet} 的设备通过 UDP 访问 Airhand 的 {target}。配对要求不变。只在你信任的网络上放行，不要在公共场所的 Wi-Fi 上放行。\n\n不会更改网络类型。规则随共享端口更新，关闭共享、停止服务或切换网络时移除。",
            "{network}\n\nAllow devices on {subnet} to reach Airhand at {target} over UDP. Pairing is still required. Only approve networks you trust, not public Wi-Fi.\n\nThe Windows network category stays unchanged. The rule follows port changes and is removed when sharing or the service stops, or the network changes."
        );
        let detail = if subnet == CGNAT_SCOPE {
            let warning = tr(
                "此规则允许所选网卡上整个 CGNAT 地址段的连接。运营商也使用该网段，请确认选中的是可信网卡。",
                "This rule covers the entire CGNAT range on the selected adapter. Carriers also use this range. Verify that you trust this adapter.",
            );
            format!("{detail}\n\n{warning}")
        } else {
            detail
        };
        let answer = w.prompt(
            PromptLevel::Warning,
            tr(
                "信任此网络并允许局域网直连？",
                "Trust this network and allow LAN connections?",
            ),
            Some(&detail),
            &[
                PromptButton::cancel(tr("取消", "Cancel")),
                PromptButton::new(tr("信任并放行", "Trust and allow")),
            ],
            cx,
        );
        self.lan.confirmation = Some(cx.spawn(async move |this, cx| {
            let approved = matches!(answer.await, Ok(1));
            let _ = this.update(cx, |this, cx| {
                this.lan.confirmation = None;
                if approved && this.area == Area::Sharing && this.current_firewall(&change) {
                    this.apply_firewall(change, cx);
                }
                cx.notify();
            });
        }));
    }

    fn apply_firewall(&mut self, change: Change, cx: &mut Context<Self>) {
        self.lan.saving = true;
        let shell = self.shell.clone();
        cx.spawn(async move |this, cx| {
            let result = shell.set_lan_firewall(change).await;
            let _ = this.update(cx, |this, cx| {
                this.lan.saving = false;
                if result.is_err() {
                    this.lan.problem = Some(tr(
                        "未能确认防火墙变更。请核对当前网络和共享端口后重试。",
                        "Firewall change not confirmed. Check the current network and sharing port, then retry.",
                    ).to_owned());
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{Status, priority};

    #[test]
    fn listed_network_precedes_wsl_and_approval_precedes_both() {
        let wsl = "172.20.16.1:4434".parse().unwrap();
        let wifi = "192.168.1.20:4434".parse().unwrap();
        let allowed = "[fd00::1]:4434".parse().unwrap();
        let status: Status = serde_json::from_value(serde_json::json!({
            "networks": [{
                "identity": "adapter/network/connection", "name": "Home", "interface": "WLAN",
                "ip": "192.168.1.20", "subnet": "192.168.1.0/24",
                "profile": "Public", "policy": "Enabled"
            }],
            "allowed": "[fd00::1]:4434", "failed": false
        }))
        .unwrap();
        let mut addresses = [wsl, wifi, allowed];
        addresses.sort_by_key(|a| priority(Some(&status), *a));
        assert_eq!(addresses, [allowed, wifi, wsl]);
    }
}
