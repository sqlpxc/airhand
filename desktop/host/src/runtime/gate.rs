//! 被控端的端到端身份和授权（协议见 `airhand_proto::handshake`）：本机的身份密钥、配对码、配对过的控制端。
//!
//! * 每个中转地址和局域网入口各有一份身份和配对记录。仅观看等本机策略仍对所有入口生效；
//! * 配对的规则（没配对过的都要配对码、连错几次暂停、换码之后旧握手作废）和 Android 共用，在
//!   [`airhand_link::host::pairing`]；这里只管保存到哪里、托盘里显示什么；
//! * 更换控制码时配对码也换一个、配对过的控制端全部忘掉（见 [`DesktopGate::reset`]）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use tokio::sync::watch;

use airhand_link::host::{Admitted, Gate, Pairing, PairingState, PairingStore};
use airhand_link::secure::{Identity, PairingAttempt, hex};
use airhand_proto::handshake::{PublicKey, SessionMode};
use tracing::{info, warn};

use crate::config;
use crate::status::StatusHub;

static VIEW_ONLY: LazyLock<watch::Sender<bool>> =
    LazyLock::new(|| watch::Sender::new(config::settings().host_view_only));

pub struct DesktopGate {
    server: String,
    identity: Identity,
    pairing: Pairing,
    unsaved: Arc<AtomicBool>,
    hub: StatusHub,
    #[cfg(any(windows, target_os = "macos"))]
    file_revoked: watch::Sender<()>,
}

/// 配对状态写进 config.toml，托盘里显示配对码、暂停了没有、配对过几个
struct ConfigStore {
    hub: StatusHub,
    server: String,
    identity: Identity,
    unsaved: Arc<AtomicBool>,
}

impl PairingStore for ConfigStore {
    fn changed(&self, state: &PairingState) {
        let result = config::save_security(&self.server, self.identity.private(), state);
        if let Err(e) = &result {
            warn!("can't save the pairing state: {e:#}");
        }
        self.unsaved.store(result.is_err(), Ordering::Release);
        publish(&self.hub, &self.server, state, result.is_err());
    }
}

fn publish(hub: &StatusHub, server: &str, state: &PairingState, unsaved: bool) {
    let pairing = Some(state.code.clone());
    let (locked, paired) = (state.locked, state.paired.len());
    hub.send_if_modified(|s| {
        let (code, paused, count, dirty) = if server == airhand_link::lan::NAMESPACE {
            let lan = &mut s.host.lan;
            if !lan.settings.enabled {
                return false;
            }
            (
                &mut lan.pairing,
                &mut lan.pairing_locked,
                &mut lan.paired,
                &mut lan.pairing_unsaved,
            )
        } else if let Some(r) = s
            .host
            .relays
            .iter_mut()
            .find(|r| r.relay.enabled && r.relay.choice.server == server)
        {
            (
                &mut r.pairing,
                &mut r.pairing_locked,
                &mut r.paired,
                &mut r.pairing_unsaved,
            )
        } else {
            return false;
        };
        let changed =
            *code != pairing || *paused != locked || *count != paired || *dirty != unsaved;
        *dirty = unsaved;
        *code = pairing;
        *paused = locked;
        *count = paired;
        changed
    });
}

impl DesktopGate {
    /// 读出 config.toml 里的身份、配对码、配对过的控制端；没有的生成并保存（写不进去的只在这次运行里有效）
    pub(super) fn load(hub: StatusHub, server: String, saved: config::HostSecurity) -> Arc<Self> {
        let identity = match saved.key {
            Some(k) => Identity::from_private(k),
            None => {
                let id = Identity::generate();
                info!(key = %hex(id.public()), "created this computer's end-to-end identity");
                id
            }
        };
        let unsaved = Arc::new(AtomicBool::new(false));
        let pairing = Pairing::new(
            // A new identity starts with a fresh code and no inherited grants.
            saved.key.map(|_| saved.pairing),
            ConfigStore {
                hub: hub.clone(),
                server: server.clone(),
                identity: identity.clone(),
                unsaved: unsaved.clone(),
            },
        );
        Arc::new(Self {
            server,
            identity,
            pairing,
            unsaved,
            hub,
            #[cfg(any(windows, target_os = "macos"))]
            file_revoked: watch::channel(()).0,
        })
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    #[cfg(target_os = "linux")]
    pub(super) fn status(&self) -> StatusHub {
        self.hub.clone()
    }

    pub(super) fn public_key(&self) -> PublicKey {
        *self.identity.public()
    }

    pub(super) fn publish(&self) {
        publish(
            &self.hub,
            &self.server,
            &self.pairing.state(),
            self.needs_save(),
        );
    }

    pub(super) fn needs_save(&self) -> bool {
        self.unsaved.load(Ordering::Acquire)
    }

    pub(super) fn retry_save(&self) {
        if self.needs_save() {
            self.pairing.persist();
        }
    }

    #[cfg(test)]
    pub(super) fn security(&self) -> config::HostSecurity {
        config::HostSecurity {
            key: Some(*self.identity.private()),
            pairing: self.pairing.state(),
        }
    }

    /// 本机用户换一个配对码（托盘菜单）：暂停的配对也随之恢复。配对过的控制端不受影响
    pub fn new_pairing_code(&self) {
        self.pairing.new_code();
    }

    /// 忘掉所有配对过的控制端（托盘菜单）：它们下次要重新输入配对码
    pub fn forget_paired(&self) {
        self.pairing.forget();
        #[cfg(any(windows, target_os = "macos"))]
        self.file_revoked.send_replace(());
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub(super) fn file_revocation(&self) -> watch::Receiver<()> {
        self.file_revoked.subscribe()
    }

    /// 更换控制码：配对码也换一个，配对过的控制端全部忘掉
    pub fn reset(&self) {
        self.pairing.reset();
        #[cfg(any(windows, target_os = "macos"))]
        self.file_revoked.send_replace(());
    }

    pub(super) fn view_only_enabled() -> bool {
        *VIEW_ONLY.borrow()
    }

    pub(crate) fn set_view_only(hub: &StatusHub, on: bool) {
        match config::save_host_view_only(on) {
            Ok(()) => {
                VIEW_ONLY.send_replace(on);
                if on {
                    // 也结束断线后保留、没有活动会话的终端。
                    super::terminal::kill_all();
                }
            }
            Err(e) => warn!("can't change view-only access: {e:#}"),
        }
        hub.send_modify(|s| s.host.view_only = Some(*VIEW_ONLY.borrow()));
    }

    pub fn mode_changed(&self, session_id: u64, view_only: bool) {
        self.hub.send_modify(|s| {
            if let Some(c) = s
                .host
                .controllers
                .iter_mut()
                .find(|c| c.relay == self.server && c.session_id == session_id)
            {
                c.view_only = view_only;
            }
        });
    }

    /// 会话已经通过认证并开始：只显示加密握手中确认过的名称。服务器的 Incoming 不发布到列表。
    pub fn admitted(&self, session_id: u64, ip: std::net::IpAddr, a: &Admitted) {
        self.hub.send_modify(|s| {
            s.host.controllers.push(crate::status::Controller {
                relay: self.server.clone(),
                session_id,
                peer: airhand_proto::signal::Peer {
                    name: a.name.clone(),
                    ip,
                },
                safety: Some(a.safety.clone()),
                terminal: a.mode == SessionMode::Terminal,
                files: a.mode == SessionMode::Files,
                application: a.mode == SessionMode::Application,
                extension: matches!(a.mode, SessionMode::Extension { .. }),
                view_only: a.mode == SessionMode::ViewOnly,
            });
        });
    }
}

impl Gate for DesktopGate {
    fn view_only(&self) -> watch::Receiver<bool> {
        VIEW_ONLY.subscribe()
    }

    fn identity(&self) -> Identity {
        self.identity.clone()
    }

    fn begin_pairing(&self) -> Option<Box<dyn PairingAttempt + '_>> {
        self.pairing.begin()
    }

    fn is_known(&self, key: &PublicKey) -> bool {
        self.pairing.is_known(key)
    }

    /// 远程终端：本机用户没关掉就提供（见 `runtime::terminal`）
    fn terminal(&self) -> bool {
        super::terminal::allowed()
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn file_manager(&self) -> bool {
        !Self::view_only_enabled() && super::file_access::allowed()
    }

    fn extension(&self) -> bool {
        super::virtual_display::available()
    }

    #[cfg(windows)]
    fn application(&self) -> bool {
        super::capture::window::supported()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airhand_link::host::pairing::MAX_FAILURES;

    fn gate(hub: &StatusHub, server: &str) -> Arc<DesktopGate> {
        let relay = config::HostRelay {
            choice: config::ServerChoice::new(server, "").unwrap(),
            enabled: true,
        };
        hub.send_modify(|s| s.host.relays.push(crate::status::RelayStatus::new(relay)));
        DesktopGate::load(hub.clone(), server.to_owned(), Default::default())
    }

    #[test]
    fn failed_initial_save_retries_identity_and_grants_in_one_edit() {
        let text =
            "autostart = false\n[[relays]]\nserver = 'a:4433'\nfingerprint = ''\nenabled = true\n";
        config::tests::with_file(text, |path| {
            std::fs::write(path, "invalid = [").unwrap();
            let hub = crate::status::new_hub();
            let gate = gate(&hub, "a:4433");
            assert!(gate.needs_save());
            let key = *Identity::generate().public();
            assert!(gate.begin_pairing().unwrap().complete(key, "PC"));
            std::fs::write(path, text).unwrap();
            gate.retry_save();
            let loaded = config::tests::saved().remove(0).security;
            let reopened = DesktopGate::load(hub, "a:4433".into(), loaded);
            assert_eq!(reopened.public_key(), gate.public_key());
            assert_eq!(reopened.pairing.state().code, gate.pairing.state().code);
            assert!(reopened.is_known(&key));
            assert!(!gate.needs_save());
        });
    }

    #[test]
    fn revocation_survives_a_failed_write_and_retries_the_latest_state() {
        let server = "a:4433";
        config::tests::with_file(
            "autostart = false\n[[relays]]\nserver = 'a:4433'\nfingerprint = ''\nenabled = true\n",
            |path| {
                let hub = crate::status::new_hub();
                let gate = gate(&hub, server);
                let key = *Identity::generate().public();
                assert!(gate.begin_pairing().unwrap().complete(key, "PC"));
                let previous = std::fs::read(path).unwrap();
                std::fs::write(path, "invalid = [").unwrap();
                #[cfg(any(windows, target_os = "macos"))]
                let revoked = gate.file_revocation();
                gate.forget_paired();
                #[cfg(any(windows, target_os = "macos"))]
                assert!(revoked.has_changed().unwrap());
                assert!(!gate.is_known(&key));
                assert!(hub.borrow().host.relays[0].pairing_unsaved);
                gate.new_pairing_code();
                std::fs::write(path, previous).unwrap();
                gate.retry_save();
                assert!(!hub.borrow().host.relays[0].pairing_unsaved);
                let loaded = config::tests::saved().remove(0);
                assert_eq!(loaded.security.pairing, gate.security().pairing);
                assert!(loaded.security.pairing.paired.is_empty());
            },
        );
    }

    /// 名额被占满时，真的握手也被拒绝，控制端不会出现在托盘的列表里；名额放掉之后暂停配对，托盘里看得到
    #[tokio::test]
    async fn reserved_pairing_budget_rejects_a_real_handshake_without_publishing_a_controller() {
        use airhand_link::secure::{
            InitiatorParams, ResponderParams, controller_intro, initiate, respond,
        };
        let hub = crate::status::new_hub();
        let gate = gate(&hub, "a:4433");
        let reserved: Vec<_> = (0..MAX_FAILURES)
            .map(|_| gate.begin_pairing().unwrap())
            .collect();
        let code = reserved[0].code().to_string();
        assert_eq!(
            hub.borrow().host.relays[0].pairing.as_deref(),
            Some(code.as_str())
        );
        let me = Identity::generate();
        let intro = controller_intro(
            "unverified",
            "test",
            Default::default(),
            false,
            Vec::new(),
            false,
        );
        let (a, b) = tokio::io::duplex(65536);
        let (mut ar, mut aw) = tokio::io::split(a);
        let (br, mut bw) = tokio::io::split(b);
        let (initiator, init) = initiate(InitiatorParams {
            code: 123456,
            me: &me,
            host_key: None,
            pairing: Some(&code),
            intro: &intro,
        })
        .unwrap();
        let (controller, host) = tokio::join!(
            initiator.finish(&mut ar, &mut aw),
            respond(
                &init,
                &mut bw,
                async { Ok(br) },
                ResponderParams {
                    code: 123456,
                    gate: &*gate
                }
            ),
        );
        let error = controller
            .err()
            .expect("a sixth concurrent attempt must be refused");
        assert_eq!(
            error.downcast_ref::<airhand_link::Problem>(),
            Some(&airhand_link::Problem::PairingUnavailable)
        );
        assert!(host.is_err());
        assert!(hub.borrow().host.controllers.is_empty());
        drop(reserved);
        assert!(hub.borrow().host.relays[0].pairing_locked);
        gate.new_pairing_code();
        assert!(!hub.borrow().host.relays[0].pairing_locked);
    }

    /// 托盘里的配对过几个跟着变；更换控制码时全部忘掉
    #[test]
    fn the_tray_follows_the_pairing_state() {
        let hub = crate::status::new_hub();
        let other = gate(&hub, "b:4433");
        let gate = gate(&hub, "a:4433");
        assert_ne!(other.identity().public(), gate.identity().public());
        let key = *Identity::generate().public();
        assert!(gate.begin_pairing().unwrap().complete(key, "PC"));
        assert!(gate.is_known(&key));
        assert!(!other.is_known(&key));
        assert_eq!(hub.borrow().host.relays[1].paired, 1);
        for _ in 0..MAX_FAILURES {
            drop(other.begin_pairing().unwrap());
        }
        assert!(hub.borrow().host.relays[0].pairing_locked);
        assert!(!hub.borrow().host.relays[1].pairing_locked);
        gate.reset();
        assert!(!gate.is_known(&key));
        assert_eq!(hub.borrow().host.relays[1].paired, 0);
        assert!(hub.borrow().host.relays[0].pairing_locked);
    }
}
