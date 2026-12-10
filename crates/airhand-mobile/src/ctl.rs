//! 控制端：在 [`airhand_link::controller::ControllerService`] 外面包一层给手机界面（Kotlin / Swift）用的接口。
//!
//! * 服务事件（与服务器的连接状态、等待的被控端上线了）：JSON 字符串，[`Ctl::poll_event`] 取：
//!   `{"type":"server","state":ServerState}`、`{"type":"hostOnline","code":123456}`（和网页控制台一样）；
//! * 会话数据：每个会话一个队列，[`Ctl::poll_session`] 取。画面 / 光标 / 声音是媒体包
//!   （`airhand_proto::media`，第一个字节是类型 1 / 2 / 3），会话事件是 JSON（第一个字节是 `{`）；
//! * 命令：JSON（[`Cmd`]：`connect`、`connectLan`、`discoverLan` 和各端共用的 [`Command`]），[`Ctl::call`] 执行。
//!   画面的确认走单独的 [`Ctl::ack`]（每帧一次，不经过 JSON）。
//!
//! 和网页控制台一样用 [`Frontend::Browser`]：画面在 Kotlin 那边确认；默认送进解码器后确认，
//! 音画同步时进入有界等待队列后确认，避免主动等待被当成网络拥塞。剪贴板也由 Kotlin 自己处理。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use airhand_link::controller::{Command, ConnectOptions, ControllerService, Frontend, HostOnline};
use airhand_link::lan::{LanDiscovery, host_key_hash};
use airhand_link::net::{MemoryTrust, Report, TrustStore, format_fingerprint, parse_fingerprint};
use airhand_link::secure::{Identity, hex, unhex32};
use airhand_link::{LinkConfig, Problem, ServerState};
use anyhow::Result;
use serde::Deserialize;
use serde_json::json;

use crate::queue::Queue;
use crate::rt::rt;
use crate::session_queue::SessionQueue;

/// 移动端的连接配置（Kotlin / Swift 传来的 JSON）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkSettings {
    pub server: String,
    /// 设置里填的证书指纹；空字符串表示第一次连上时记下（见 `airhand_link::net`）
    #[serde(default)]
    pub fingerprint: String,
    /// 之前第一次连上服务器时记下的指纹（Kotlin 保存在设置里，见 [`TRUST_EVENT`]）
    #[serde(default)]
    pub trust: Option<Learned>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub os: String,
    /// 本机的端到端加密身份：64 位十六进制的私钥（Kotlin 保存在应用的私有目录里）。
    /// 没有时生成一个，用 [`IDENTITY_EVENT`] 交给 Kotlin 保存。做被控端和做控制端用的是同一个
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default)]
    pub lan_mode: bool,
    #[serde(default)]
    pub lan_discovery: bool,
}

/// 本机还没有身份、刚生成了一个：`{"type":"identity","key":"64 位十六进制的私钥"}`，
/// Kotlin 保存下来，下次启动时放在 [`LinkSettings::identity`] 里传回来
pub const IDENTITY_EVENT: &str = "identity";

/// 第一次连上服务器时记下的指纹
#[derive(Debug, Deserialize)]
pub struct Learned {
    pub server: String,
    pub fp: String,
}

/// 第一次连上服务器时发给 Kotlin 的事件：`{"type":"serverTrust","server":"...","fp":"64 位十六进制"}`，
/// Kotlin 保存下来，下次启动时放在 [`LinkSettings::trust`] 里传回来
pub const TRUST_EVENT: &str = "serverTrust";

/// 记下的指纹先放在内存里，同时交给 Kotlin 保存
struct EventTrust {
    mem: MemoryTrust,
    events: Arc<Queue<String>>,
}

impl TrustStore for EventTrust {
    fn load(&self, server: &str) -> Option<[u8; 32]> {
        self.mem.load(server)
    }

    fn save(&self, server: &str, fp: [u8; 32]) {
        self.mem.save(server, fp);
        self.events.push(
            json!({ "type": TRUST_EVENT, "server": server, "fp": format_fingerprint(&fp) })
                .to_string(),
        );
    }
}

impl LinkSettings {
    /// 本机的身份（见 [`LinkSettings::identity`]）。没有就生成一个，把它作为事件（[`IDENTITY_EVENT`]）放进 `events`
    pub fn identity(&self, events: &Queue<String>) -> Identity {
        if let Some(k) = self.identity.as_deref().and_then(unhex32) {
            return Identity::from_private(k);
        }
        let id = Identity::generate();
        events.push(json!({ "type": IDENTITY_EVENT, "key": hex(id.private()) }).to_string());
        id
    }

    /// `events`：第一次连上服务器时把记下的指纹作为事件（[`TRUST_EVENT`]）放进这里
    pub fn link(&self, events: Arc<Queue<String>>) -> Result<LinkConfig> {
        let learned = self.trust.as_ref().and_then(|t| {
            let fp = parse_fingerprint(&t.fp).ok()??;
            Some((t.server.trim(), fp))
        });
        let mem = match learned {
            Some((server, fp)) => MemoryTrust::with(server, Some(fp)),
            None => MemoryTrust::default(),
        };
        Ok(LinkConfig::new(
            self.server.trim(),
            &self.fingerprint,
            self.name.clone(),
            self.os.clone(),
        )?
        .with_store(Arc::new(EventTrust { mem, events })))
    }
}

/// Kotlin 发来的命令
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Cmd {
    /// 连接被控端（阻塞到有结果），回复 `SessionInfo`。`code` 加上 [`ConnectOptions`] 的字段：重连凭证、
    /// 记下的对方公钥、配对码、开始时的画质和声音（和桌面版、网页版一样）
    Connect {
        code: String,
        #[serde(flatten)]
        opts: ConnectOptions,
    },
    ConnectLan {
        addr: String,
        #[serde(flatten)]
        opts: ConnectOptions,
    },
    DiscoverLan,
    /// 被控端复制的文件（会话事件 `clipboardFiles` 的 `clip`）：回复给 Kotlin 用的 `key`（见 crate::files）
    RemoteFiles {
        sid: u32,
        clip: u32,
    },
    /// 手机上分享给 Airhand 的文件（打开着的文件描述符）：公告给被控端，它粘贴时才来取（见 crate::files）
    OfferFiles {
        sid: u32,
        files: Vec<crate::files::FdFile>,
    },
    /// 对会话的操作
    #[serde(untagged)]
    Session(Command),
}

pub struct Ctl {
    svc: ControllerService,
    events: Arc<Queue<String>>,
    sessions: Mutex<HashMap<u32, Arc<SessionQueue>>>,
}

impl Ctl {
    pub fn start(cfg: &LinkSettings) -> Result<Arc<Ctl>> {
        Self::start_with_discovery(cfg, LanDiscovery::default())
    }

    fn start_with_discovery(cfg: &LinkSettings, mut discovery: LanDiscovery) -> Result<Arc<Ctl>> {
        let events = Arc::new(Queue::new(256));
        let link = (!cfg.lan_mode)
            .then(|| cfg.link(events.clone()))
            .transpose()?;
        let identity = cfg.identity(&events);
        discovery.self_host_key_hash = Some(host_key_hash(identity.public()));
        let handle = rt().handle().clone();
        let mut svc = if let Some(link) = link {
            let ev = events.clone();
            let report: Report = Arc::new(move |s: ServerState| {
                ev.push(json!({ "type": "server", "state": s }).to_string());
            });
            let ev = events.clone();
            let host_online: HostOnline = Arc::new(move |code: u32| {
                ev.push(json!({ "type": "hostOnline", "code": code }).to_string());
            });
            ControllerService::start(Arc::new(link), handle, report, host_online, identity)
        } else {
            ControllerService::start_lan(&cfg.name, &cfg.os, handle, identity)
        };
        if cfg.lan_discovery {
            svc.set_lan_discovery(Some(discovery));
        }
        Ok(Arc::new(Ctl {
            svc,
            events,
            sessions: Mutex::default(),
        }))
    }

    pub fn poll_event(&self, timeout: Duration) -> Option<String> {
        self.events.pop(timeout)
    }

    /// 这个会话的信箱还在（会话结束、断开之后就不在了）
    pub fn has_session(&self, sid: u32) -> bool {
        self.sessions.lock().unwrap().contains_key(&sid)
    }

    pub fn poll_session(&self, sid: u32, timeout: Duration) -> Option<Vec<u8>> {
        let q = self.sessions.lock().unwrap().get(&sid).cloned()?;
        q.pop(timeout)
    }

    /// 界面收到了这一帧。Android 只看一个显示器：都是第 0 路画面
    pub fn ack(&self, sid: u32, seq: u32) {
        let _ = self.svc.ack(sid, 0, seq);
    }

    /// 界面采集、编码好的一个麦克风声音包（`airhand_proto::media` 的声音包：头 + Opus）。
    /// 先用 `mic` 命令打开；没打开、包不对、网络跟不上时丢掉
    pub fn mic(&self, sid: u32, packet: &[u8]) {
        let _ = self.svc.mic(sid, bytes::Bytes::copy_from_slice(packet));
    }

    /// 执行命令，返回 JSON：`{"ok": ...}` 或 `{"err": Problem}`
    pub fn call(&self, json: &str) -> String {
        let cmd: Cmd = match serde_json::from_str(json) {
            Ok(c) => c,
            Err(e) => return err(Problem::failed(format!("bad command: {e}"))),
        };
        let r = match cmd {
            Cmd::Connect { code, opts } => return self.connect(&code, opts, false),
            Cmd::ConnectLan { addr, opts } => return self.connect(&addr, opts, true),
            Cmd::DiscoverLan => {
                return match rt().block_on(self.svc.discover_lan()) {
                    Ok(peers) => json!({ "ok": { "peers": peers } }).to_string(),
                    Err(p) => err(p),
                };
            }
            Cmd::RemoteFiles { sid, clip } => {
                return match self.svc.remote_files(sid, clip) {
                    Ok(o) => json!({ "ok": crate::files::register(o) }).to_string(),
                    Err(p) => err(p),
                };
            }
            Cmd::OfferFiles { sid, files } => {
                let provider = crate::files::FdFiles::new(files);
                if provider.is_empty() {
                    Ok(())
                } else {
                    self.svc.offer_files(sid, Arc::new(provider))
                }
            }
            Cmd::Session(c) => {
                if let Command::Disconnect { sid } = c
                    && let Some(q) = self.sessions.lock().unwrap().remove(&sid)
                {
                    q.close();
                }
                self.svc.command(c)
            }
        };
        match r {
            Ok(()) => json!({ "ok": null }).to_string(),
            Err(p) => err(p),
        }
    }

    fn connect(&self, target: &str, opts: ConnectOptions, lan: bool) -> String {
        let queue = Arc::new(SessionQueue::default());
        let result = rt().block_on(async {
            if lan {
                self.svc
                    .connect_lan(target, opts, queue.clone(), Frontend::Browser)
                    .await
            } else {
                self.svc
                    .connect(target, opts, queue.clone(), Frontend::Browser)
                    .await
            }
        });
        match result {
            Ok(info) => {
                self.sessions.lock().unwrap().insert(info.sid, queue);
                json!({ "ok": info }).to_string()
            }
            Err(p) => err(p),
        }
    }
}

impl Drop for Ctl {
    fn drop(&mut self) {
        self.events.close();
        for (_, q) in self.sessions.lock().unwrap().drain() {
            q.close();
        }
    }
}

fn err(p: Problem) -> String {
    json!({ "err": p }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{Host, HostConfig};
    use airhand_link::controller::SessionInfo;
    use airhand_link::lan::{DiscoveryResponder, Listener};
    use airhand_proto::session::{LAN_MAX_BITRATE_KBPS, QualitySettings};
    use serde_json::Value;
    use std::time::Instant;

    #[test]
    fn commands_parse() {
        // 和桌面版、网页版共用的命令样例（crates/airhand-link/tests/protocol.json）
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../airhand-link/tests/protocol.json")).unwrap();
        for c in fixture["commands"].as_array().unwrap() {
            let parsed: Cmd =
                serde_json::from_value(c.clone()).unwrap_or_else(|e| panic!("{c}: {e}"));
            assert!(matches!(parsed, Cmd::Session(_)), "{c}");
        }

        // connect：`code` 加上共用的连接选项（同一个样例）
        let mut connect = fixture["connectOptions"].clone();
        connect["cmd"] = json!("connect");
        connect["code"] = json!("123 456");
        let Cmd::Connect { code, opts } = serde_json::from_value(connect).unwrap() else {
            panic!("not a connect");
        };
        assert_eq!(code, "123 456");
        assert_eq!(
            opts,
            serde_json::from_value::<ConnectOptions>(fixture["connectOptions"].clone()).unwrap()
        );
        assert!(opts.audio && opts.resume.is_some_and(|r| r[15] == 16));
        // 第一次连：只有控制码
        let c: Cmd = serde_json::from_str(r#"{"cmd":"connect","code":"123456"}"#).unwrap();
        assert!(matches!(c, Cmd::Connect { opts, .. } if opts == ConnectOptions::default()));

        let mut direct = fixture["connectOptions"].clone();
        direct["cmd"] = json!("connectLan");
        direct["addr"] = json!("127.0.0.1:1234");
        let Cmd::ConnectLan {
            addr,
            opts: direct_opts,
        } = serde_json::from_value(direct).unwrap()
        else {
            panic!("not a connectLan");
        };
        assert_eq!(addr, "127.0.0.1:1234");
        assert_eq!(direct_opts, opts);
        let discover: Cmd = serde_json::from_value(json!({ "cmd": "discoverLan" })).unwrap();
        assert!(matches!(discover, Cmd::DiscoverLan));
    }

    #[test]
    fn bad_config_is_an_error() {
        let cfg = LinkSettings {
            server: "127.0.0.1:4433".into(),
            fingerprint: "zz".into(),
            trust: None,
            name: String::new(),
            os: String::new(),
            identity: None,
            lan_mode: false,
            lan_discovery: false,
        };
        assert!(cfg.link(Arc::new(Queue::new(4))).is_err());
    }

    /// 第一次连上时记下的指纹：Kotlin 传回来的按服务器地址认，新记下的作为事件交给 Kotlin
    #[test]
    fn learned_fingerprint_roundtrip() {
        let cfg: LinkSettings = serde_json::from_str(&format!(
            r#"{{"server":" relay:4433 ","fingerprint":"","trust":{{"server":"relay:4433","fp":"{}"}}}}"#,
            "ab".repeat(32)
        ))
        .unwrap();
        let events = Arc::new(Queue::new(4));
        let link = cfg.link(events.clone()).unwrap();
        assert!(!link.pinned());
        let airhand_link::net::Trust::FirstUse(store) = &link.trust else {
            panic!("expected trust on first use");
        };
        assert_eq!(store.load("relay:4433"), Some([0xab; 32]));
        assert_eq!(store.load("other:4433"), None);
        store.save("other:4433", [1; 32]);
        let e: serde_json::Value =
            serde_json::from_str(&events.pop(Duration::ZERO).unwrap()).unwrap();
        assert_eq!(
            e,
            json!({ "type": "serverTrust", "server": "other:4433", "fp": "01".repeat(32) })
        );
        // 没有 trust 字段（之前的版本存的设置）也能用
        let old: LinkSettings =
            serde_json::from_str(r#"{"server":"relay:4433","fingerprint":""}"#).unwrap();
        assert!(old.trust.is_none());
        assert!(!old.lan_mode && !old.lan_discovery);
    }

    #[test]
    fn invalid_code() {
        let ctl = Ctl::start(&LinkSettings {
            server: "127.0.0.1:1".into(),
            fingerprint: String::new(),
            trust: None,
            name: "test".into(),
            os: "test".into(),
            identity: Some("11".repeat(32)),
            lan_mode: false,
            lan_discovery: false,
        })
        .unwrap();
        let r: serde_json::Value = serde_json::from_str(&ctl.call(
            r#"{"cmd":"connect","code":"12","resume":null,"settings":{"fps":30,"bitrateKbps":4000,"maxShort":1080,"adaptive":true,"codec":"h264"},"audio":false}"#,
        ))
        .unwrap();
        assert_eq!(r, json!({ "err": { "kind": "invalidCode" } }));
        // 没有这个会话
        let r: serde_json::Value =
            serde_json::from_str(&ctl.call(r#"{"cmd":"keyframe","sid":9}"#)).unwrap();
        assert_eq!(r, json!({ "err": { "kind": "noSession" } }));
        // 第一个事件是"正在连接服务器"
        let e: serde_json::Value =
            serde_json::from_str(&ctl.poll_event(Duration::from_secs(5)).unwrap()).unwrap();
        assert_eq!(
            e,
            json!({ "type": "server", "state": { "state": "connecting" } })
        );
    }

    fn wait_host_event(host: &Host, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let event = host
                .poll_event(deadline.saturating_duration_since(Instant::now()))
                .expect("timed out waiting for a host event");
            let value = serde_json::from_str(&event).unwrap();
            if matches(&value) {
                return value;
            }
            assert!(Instant::now() < deadline, "last host event: {value}");
        }
    }

    fn host_config(server: &str, fingerprint: &str, lan_mode: bool, discovery: bool) -> HostConfig {
        serde_json::from_value(json!({
            "server": server, "fingerprint": fingerprint, "lanMode": lan_mode,
            "lanDiscovery": discovery, "name": "Phone", "os": "Mobile",
            "version": "test", "displays": [], "codecs": ["h264"], "input": false,
            "pairing": {"code": "482913", "locked": false, "paired": []},
        }))
        .unwrap()
    }

    fn call(ctl: &Ctl, cmd: Value) -> Value {
        serde_json::from_str(&ctl.call(&cmd.to_string())).unwrap()
    }

    fn connected(ctl: &Ctl, cmd: Value) -> SessionInfo {
        let response = call(ctl, cmd);
        let info: SessionInfo = serde_json::from_value(response["ok"].clone())
            .unwrap_or_else(|error| panic!("{response}: {error}"));
        assert!(info.lan);
        assert!(ctl.has_session(info.sid));
        info
    }

    #[test]
    fn pure_lan_pairs_and_applies_500_mbps() {
        let occupied = {
            let _runtime = rt().enter();
            Listener::bind(0).unwrap()
        };
        let port = occupied.local_addr().unwrap().port();
        let host = Host::start_with_lan(host_config("", "invalid", true, true), port, || {
            Err(std::io::ErrorKind::AddrInUse.into())
        })
        .unwrap();
        let cfg = serde_json::from_value(json!({
            "server": "", "fingerprint": "invalid", "lanMode": true, "identity": "11".repeat(32),
        }))
        .unwrap();
        let ctl = Ctl::start(&cfg).unwrap();
        let failed = wait_host_event(&host, |v| v["type"] == "lan");
        assert_eq!(failed["listening"], false);
        assert_eq!(failed["port"], port);
        assert_eq!(failed["addrs"], json!([]));
        assert!(failed["error"].is_string());
        drop(occupied);
        let lan = wait_host_event(&host, |v| v["type"] == "lan");
        assert_eq!(lan["listening"], true);
        assert_eq!(lan["port"], port);
        assert!(lan["error"].is_null());
        assert!(lan["addrs"].is_array());
        let settings = QualitySettings {
            bitrate_kbps: LAN_MAX_BITRATE_KBPS,
            adaptive: false,
            ..QualitySettings::default()
        };
        connected(
            &ctl,
            json!({
                "cmd": "connectLan", "addr": format!("127.0.0.1:{port}"), "pairing": "482913",
                "settings": settings,
            }),
        );
        let active = wait_host_event(&host, |v| {
            v["type"] == "controllers" && v["list"][0]["justPaired"] == true
        });
        let id: u64 = active["list"][0]["id"].as_str().unwrap().parse().unwrap();
        assert!(id > airhand_link::host::LAN_SESSION_ID_BASE);
        assert_eq!(host.video_hub().tick().unwrap().kbps, LAN_MAX_BITRATE_KBPS);
        assert!(ctl.poll_event(Duration::ZERO).is_none());

        host.call(r#"{"op":"newCode"}"#).unwrap();
        wait_host_event(&host, |v| {
            v["type"] == "pairing" && v["state"]["paired"] == json!([])
        });
        wait_host_event(&host, |v| {
            v["type"] == "controllers" && v["list"] == json!([])
        });
    }

    #[test]
    fn dual_track_discovers_and_reconnects_by_key_without_relay() {
        // 让指定 QUIC 端口被占用，并为发现应答和未启动的中转保留独立的地址。
        let (occupied, responder) = {
            let _runtime = rt().enter();
            (
                Listener::bind(0).unwrap(),
                DiscoveryResponder::bind_addr("127.0.0.1:0".parse().unwrap()).unwrap(),
            )
        };
        let requested_port = occupied.local_addr().unwrap().port();
        let discovery_addr = responder.local_addr().unwrap();
        let offline_relay = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let server = offline_relay.local_addr().unwrap().to_string();
        let host = Host::start_with_lan(
            host_config(&server, "", false, true),
            requested_port,
            || Ok(responder),
        )
        .unwrap();
        let cfg = serde_json::from_value(json!({
            "server": server, "lanDiscovery": true, "identity": "22".repeat(32),
        }))
        .unwrap();
        let ctl = Ctl::start_with_discovery(
            &cfg,
            LanDiscovery {
                targets: Some(vec![discovery_addr]),
                ..LanDiscovery::default()
            },
        )
        .unwrap();
        let lan = wait_host_event(&host, |v| v["type"] == "lan");
        assert_eq!(lan["listening"], true);
        let port = lan["port"].as_u64().unwrap();
        assert_ne!(port, u64::from(requested_port));
        let addr = format!("127.0.0.1:{port}");
        let peers = call(&ctl, json!({"cmd": "discoverLan"}));
        assert_eq!(peers["ok"]["peers"].as_array().unwrap().len(), 1);
        assert_eq!(peers["ok"]["peers"][0]["addr"], addr);
        assert_eq!(peers["ok"]["peers"][0]["hostName"], "Phone");
        let first = connected(
            &ctl,
            json!({"cmd": "connectLan", "addr": addr, "pairing": "482913"}),
        );
        wait_host_event(&host, |v| {
            v["type"] == "controllers" && v["list"][0]["justPaired"] == true
        });
        host.call(r#"{"op":"kickAll"}"#).unwrap();
        wait_host_event(&host, |v| {
            v["type"] == "controllers" && v["list"] == json!([])
        });

        let second = connected(
            &ctl,
            json!({"cmd": "connect", "code": "123456", "hostKey": first.host_key}),
        );
        assert_eq!(second.host_key, first.host_key);
        wait_host_event(&host, |v| {
            v["type"] == "controllers" && v["list"][0]["justPaired"] == false
        });
    }
}
