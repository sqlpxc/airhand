//! 控制端服务：局域网独立拨号或维护中转连接，管理多个并发会话。
//!
//! 与界面无关。原生桌面、网页控制台和移动端使用同一套接口：
//!
//! * 界面 → 服务：[`ControllerService::connect`] 开始会话（[`ConnectOptions`]），之后都是 [`Command`]（JSON 形状三边一样）；
//! * 服务 → 界面：会话的画面、光标、声音是媒体包（[`airhand_proto::media`]，原样转交），
//!   其它是 [`SessionEvent`]（JSON），都交给 [`SessionUi`]。
//!
//! 界面的 JSON 全都是 camelCase：字段名、枚举值（`"h264"`、`"android"`、`"quickSettings"`）、
//! 带字段的枚举用一个字段标明是哪一种（命令 `cmd`、事件和输入 `type`、问题和提示 `kind`）。
//! 样例见 `crates/airhand-link/tests/protocol.json`，三种界面的测试都读它。
//!
//! 剪贴板由本机适配器同步，或交给界面自行处理（[`ClipboardMode`]）。
//! 视频交付和确认独立于剪贴板策略，见 [`SessionUi`]。
//!
//! # 被控端掉线后的重连
//!
//! 会话断了由 [`policy`] 决定是否重连。界面只负责取消、等待和按计划再次调用 [`ControllerService::connect_with_policy`]。连上时得到的重连凭证
//!（[`SessionInfo::resume`]，见 `airhand_proto::signal` 模块说明）由控制台保管，重连时带上：
//! 这样的重连不会被服务器当成猜码而限速。被控端不在线时 `connect` 返回 [`Problem::HostOffline`]，
//! 被控端重新上线时服务器通知，本服务调用 [`HostOnline`]，控制台这时再连一次即可，等待期间不需要反复尝试。
//! 与服务器的连接断过之后服务器不再记得谁在等谁，控制台在重新连上服务器时再连一次（还不在线的话会重新登记）。
//!
//! 凭证作废后自动重连就此停下。用户主动打开时仅在服务内部去掉凭证再试一次。
//! 用户提交配对码是新尝试，不带重连凭证，也绝不自动重放配对码。
//!
//! # 端到端加密
//!
//! `connect` 发起会话时就带着握手的第一条消息（[`crate::secure::initiate`]，协议见 `airhand_proto::handshake`），
//! 服务器批准之后在控制通道上做完（[`establish`]），之后每条通道的每一帧都是密文。本机的身份（[`Identity`]）由平台保存，
//! 启动服务时给进来；被控端的公钥由界面保管（"我的设备"，和重连凭证一样，见 [`ConnectOptions::host_key`]）：
//!
//! * LAN 首次连接直接要求配对，不做未固定公钥的试探连接。配对成功后界面保存 [`SessionInfo::host_key`]；
//! * 之后只认它：对不上返回 [`Problem::HostKeyChanged`]，不自动重连，由用户决定要不要相信新的身份
//!   （不带公钥再连一次）；
//! * 被控端要求配对时返回 [`Problem::PairingRequired`]：界面请用户输入对方托盘里的配对码，带着它再连一次
//!   （[`ConnectOptions::pairing`]）。配对之后被控端记住本机，以后不用再输；
//! * [`SessionInfo::safety`] 是安全码：被控端显示的是同一个，第一次连接时两边的人可以对一下。
//!
//! # 通道和数据报
//!
//! 一条服务器连接上可能有好几个会话：连接的 [`Router`] 按会话 ID 把被控端的通道（单向流）和数据报
//! （声音、控制数据报）交给对应的会话（见 [`crate::lanes`]），会话的 [`HostReceiver`] 把它们解密、交出来。
//!
//! # 直连
//!
//! 会话开始之后被控端发来候选地址，控制端从连服务器的那个 endpoint 连过去（见 [`crate::direct`]）。
//! 直连接上不等于媒体走直连；只有被控端把画面、声音换过去时 [`SessionEvent::Stats`] 的 `direct` 才是 true。
//!
//! # 麦克风
//!
//! 被控端用 [`SessionEvent::Mic`] 说明它能不能接麦克风。
//! 界面打开麦克风（[`Command::Mic`]）之后自己采集、编码，把打好的声音包交给 [`ControllerService::mic`]：
//! 这里带上之前几包的副本、加密，发成声音数据报（走画面来的那条路）。界面不知道有冗余、有几条路。
//!
//! # 手柄
//!
//! 被控端用 [`SessionEvent::Gamepad`] 说明它能不能接手柄（见 `airhand_proto::session` 的"手柄"），能接时界面把本机
//! 手柄的状态当作输入发过去（`{"type":"gamepad","pad":0,...}`、拔掉时 `gamepadRemoved`，和键盘鼠标在同一个
//! [`Command::Input`] 里），游戏让手柄震动时收到 [`SessionEvent::Rumble`]。同一个手柄只有摇杆、扳机变了的相邻几个状态
//! 在排队时合并；不在原位的手柄每隔一会儿再发一次，丢掉排着的输入时补上每个手柄现在的样子：被控端放回原位之后
//! 按着不动的不会一直是松开的（见 `queue`）。
//!
//! # 防窥模式
//!
//! 被控端用 [`SessionEvent::Privacy`] 说明它能不能开、开着没有（见 `airhand_proto::session` 的"防窥模式"），
//! 界面用 [`Command::Privacy`] 打开、关闭。断线重连时界面在连接选项里带上它（[`ConnectOptions::privacy`]）：
//! 被控端一开始就保持着，本机屏幕不会在重连的间隙露出来。
//!
//! # 远程终端
//!
//! 设置 [`ConnectOptions::mode`] 为 `SessionMode::Terminal`（见 `airhand_proto::terminal`）：对方不传画面，界面用
//! [`Command::TerminalOpen`] 开终端，输入是 [`Command::TerminalInput`]，输出是 [`SessionEvent::TerminalOutput`]（解好的文字）。
//! 界面显示了多少就用 [`Command::TerminalAck`] 确认多少：对方发出去、没确认的输出有上限，界面处理不过来时不会在中间越积越多。
//! 会话断了照常重连，带着 [`SessionEvent::TerminalOpened`] 给的 `token` 和收到了哪里再开，就接回原来的终端。

mod clipboard;
mod clock;
mod cursor;
pub mod dualsense;
pub(crate) mod link;
pub mod policy;
mod queue;
mod receiver;
mod session;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::direct;
use crate::files::{Files, Provider, RemoteOffer};
use crate::lanes::Router;
use crate::secure::{self, Identity, InitiatorParams};
use crate::tasks::OwnedTask;
use crate::wire::{read_msg, write_msg};
use airhand_proto::files::FileMsg;
use airhand_proto::framing;
use airhand_proto::handshake::{
    ControllerIntro, DeviceAction, ExtensionPosition, PublicKey, RoutePolicy, SEAL_OVERHEAD,
    SessionMode,
};
use airhand_proto::media;
use airhand_proto::session::{
    Annotation, ControllerMsg, DeviceActionStatus, DisplayStream, HostMsg, InputEvent,
    QualitySettings, StreamView, VirtualDisplaySettings, VirtualMonitor,
};
use airhand_proto::signal::{
    ClientMsg, DevicePresence, MAX_WATCHED_DEVICES, ResumeToken, ServerMsg, SessionGrant,
    WatchedDevice, connect_outcome,
};
use airhand_proto::terminal::{MAX_INPUT, Resume, TermRequest, TermSize};
use airhand_proto::{MAX_SIGNAL_MSG, Role};
use anyhow::{Result, anyhow};
use bytes::Bytes;
use quinn::{Connection, Endpoint};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};

use crate::net::{self, LinkConfig, Reconnect, Report};
use crate::{Problem, ServerState};
pub use clipboard::{CLIPBOARD_POLL, Clip, ClipboardMode, ClipboardSync};
pub use clock::CaptureClockSync;
pub use link::{Established, establish};
pub use receiver::{FromHost, HostReceiver};
pub use session::{AvailableTerminal, NoticeView, SessionEvent, SessionUi, UiClosed};

/// 大块通道（剪贴板）最多排着这么多条：网络慢的时候再复制，丢掉的是这一次（之前排着的发完了就轮到下一次）
const BULK_QUEUE: usize = 4;
/// 麦克风的声音包最多排着这么多个没发出去（约 320 ms），再多就丢：本来就是数据报
const MIC_QUEUE: usize = 16;
/// 本机刚公告了文件时，输入最多扣住这么久等被控端放好（见 [`ControllerService::command`] 的输入）
const HOLD_INPUT: Duration = Duration::from_secs(1);

/// 发给被控端的文件消息（见 [`crate::files::Peer`]）：控制通道上的经命令队列，大块通道上的（公告、列表）经大块通道。
/// 会话结束时（[`Files::close`]）放开它们
struct ControllerPeer(Mutex<Option<(queue::Sender, mpsc::Sender<Bytes>)>>);

impl crate::files::Peer for ControllerPeer {
    fn send(&self, msg: FileMsg) -> bool {
        let Some((tx, bulk)) = self.0.lock().unwrap().clone() else {
            return false;
        };
        let msg = ControllerMsg::Files(Some(msg));
        match msg.lane() {
            airhand_proto::SessionLane::Bulk => {
                let b = framing::encode_with_spare(&msg, SEAL_OVERHEAD);
                b.len() <= airhand_proto::MAX_BULK_MSG && bulk.try_send(Bytes::from(b)).is_ok()
            }
            _ => tx.send(msg).is_ok(),
        }
    }

    fn close(&self) {
        self.0.lock().unwrap().take();
    }
}

/// 服务器通知：控制码为 `code` 的被控端重新上线了，在等它的会话（[`Problem::HostOffline`]）现在重连
pub type HostOnline = Arc<dyn Fn(u32) + Send + Sync>;

struct DeviceWatch {
    generation: u32,
    devices: Vec<WatchedDevice>,
    notify: Arc<dyn Fn(&DevicePresence) + Send + Sync>,
}

/// 界面对一个会话的操作。JSON：`{"cmd": "input", "sid": 1, "events": [{"type": "releaseAll"}]}`，三种界面一样
/// （GPUI 直接调用，网页经 `web/src/protocol.rs`，手机经 JNI 或 C ABI）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Command {
    /// 输入事件（同一批里相邻的鼠标移动会合并）
    Input {
        sid: u32,
        events: Vec<InputEvent>,
    },
    Settings {
        sid: u32,
        settings: QualitySettings,
    },
    /// 请被控端马上给第 `stream` 路画面编一个关键帧（解码器出错、刚切回这个会话）
    Keyframe {
        sid: u32,
        #[serde(default)]
        stream: u8,
    },
    /// 应用会话：选择一个窗口、停止采集并刷新列表，或调整已选窗口的大小。
    Application {
        sid: u32,
        window: Option<u32>,
        size: Option<[u32; 2]>,
    },
    /// 界面已经撤掉旧的解码器和输出，并应用了 Displays 的完整映射。
    ViewReady {
        sid: u32,
        shown: Vec<DisplayStream>,
    },
    /// 看被控端的哪几个显示器：第 `i` 项是第 `i` 路画面，带着它按显示的大小要的短边上限
    /// （见 `airhand_proto::session` 的"多屏"）
    View {
        sid: u32,
        streams: Vec<StreamView>,
    },
    /// 开启 / 关闭声音传输
    Audio {
        sid: u32,
        enabled: bool,
    },
    /// 只静音被控端的默认输出，和本机要不要播放声音无关
    HostMute {
        sid: u32,
        on: bool,
    },
    ViewOnly {
        sid: u32,
        on: bool,
    },
    /// 本机选择 USB DualSense 和是否允许录音。代号 0 关闭。
    DualSense {
        sid: u32,
        generation: u32,
        microphone: bool,
    },
    /// 打开 / 关闭本机的麦克风（见模块说明的"麦克风"）：打开之后界面把声音包交给 [`ControllerService::mic`]。
    /// 被控端不支持时什么也不做
    Mic {
        sid: u32,
        enabled: bool,
    },
    Camera {
        sid: u32,
        generation: u32,
    },
    Annotate {
        sid: u32,
        generation: u32,
        action: Annotation,
    },
    /// 打开 / 关闭被控端的防窥模式（见模块说明的"防窥模式"）。被控端不支持时什么也不做
    Privacy {
        sid: u32,
        on: bool,
    },
    OrientExtension {
        sid: u32,
        landscape: bool,
    },
    PositionExtension {
        sid: u32,
        position: ExtensionPosition,
    },
    VirtualDisplay {
        sid: u32,
        settings: VirtualDisplaySettings,
    },
    VirtualLayout {
        sid: u32,
        monitors: Vec<VirtualMonitor>,
    },
    /// 把界面复制的文本发给被控端（网页版、Android：剪贴板由界面自己读）。走大块通道，网络慢、
    /// 前面还排着好几次没发完时丢掉这一次
    Clipboard {
        sid: u32,
        text: String,
    },
    /// 打开 / 关闭剪贴板同步。关闭同时撤销双向文件公告和未完成的读取。
    ClipboardSync {
        sid: u32,
        enabled: bool,
    },
    /// 界面这边的剪贴板换成了文字以外的东西、清空了（网页版、Android：界面自己读剪贴板）：之前公告的文件不再是最新的
    /// （公告文件见 [`ControllerService::offer_files`]）
    ClipboardCleared {
        sid: u32,
    },
    /// 界面收到了第 `stream` 路画面的第 `seq` 帧（累积确认），见 [`SessionUi::packet`]
    Ack {
        sid: u32,
        seq: u32,
        #[serde(default)]
        stream: u8,
    },
    /// 断开会话（先松开所有按着的键）
    Disconnect {
        sid: u32,
    },
    /// 远程终端（见模块说明的"远程终端"）：开第 `term` 个终端（编号由界面分配，一个会话里不重复；不叫 `id`：
    /// 控制台的命令里 `id` 是请求的编号）。带着 `resume` 是接回断线前的那个
    TerminalOpen {
        sid: u32,
        term: u32,
        size: TermSize,
        #[serde(default)]
        resume: Option<TerminalResume>,
    },
    /// 终端的输入（键盘、粘贴），长的分几条发（最多 [`MAX_TERMINAL_INPUT`] 字节）
    TerminalInput {
        sid: u32,
        term: u32,
        data: String,
    },
    /// 终端的大小变了
    TerminalResize {
        sid: u32,
        term: u32,
        size: TermSize,
    },
    /// 界面显示了到 `offset` 为止的输出（累积：`TerminalOpened` 的 `offset` 加上之后每条输出的 `bytes`）
    TerminalAck {
        sid: u32,
        term: u32,
        offset: u64,
    },
    /// 关掉终端（结束里面的程序）
    TerminalClose {
        sid: u32,
        term: u32,
    },
}

/// 接回断线前的终端（[`Command::TerminalOpen`]）：`token` 是 [`SessionEvent::TerminalOpened`] 给的，
/// `offset` 是界面收到了哪里
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalResume {
    pub token: String,
    pub offset: u64,
}

/// 一次 [`Command::TerminalInput`] 最多这么多字节（粘贴太大的不发）
pub const MAX_TERMINAL_INPUT: usize = 1 << 20;

impl Command {
    /// 这个命令针对的会话
    pub fn sid(&self) -> u32 {
        match self {
            Command::Input { sid, .. }
            | Command::Settings { sid, .. }
            | Command::Keyframe { sid, .. }
            | Command::ViewReady { sid, .. }
            | Command::Application { sid, .. }
            | Command::View { sid, .. }
            | Command::Audio { sid, .. }
            | Command::HostMute { sid, .. }
            | Command::ViewOnly { sid, .. }
            | Command::DualSense { sid, .. }
            | Command::Mic { sid, .. }
            | Command::Camera { sid, .. }
            | Command::Annotate { sid, .. }
            | Command::Privacy { sid, .. }
            | Command::OrientExtension { sid, .. }
            | Command::PositionExtension { sid, .. }
            | Command::VirtualDisplay { sid, .. }
            | Command::VirtualLayout { sid, .. }
            | Command::Clipboard { sid, .. }
            | Command::ClipboardSync { sid, .. }
            | Command::ClipboardCleared { sid }
            | Command::Ack { sid, .. }
            | Command::Disconnect { sid }
            | Command::TerminalOpen { sid, .. }
            | Command::TerminalInput { sid, .. }
            | Command::TerminalResize { sid, .. }
            | Command::TerminalAck { sid, .. }
            | Command::TerminalClose { sid, .. } => *sid,
        }
    }
}

type Pending = Arc<Mutex<HashMap<u32, oneshot::Sender<Result<SessionGrant, Problem>>>>>;

/// 怎样连这台被控端（除了控制码），开始时的画质和声音。界面保管这些，下次连时带上。
///
/// JSON 是 camelCase，三种界面一样：`connect` 命令是它的字段加上 `code`（和各自的通道需要的，例如网页版的 `ch`）
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConnectOptions {
    /// 仅供本地控制端决策，不进入握手。已保存设备首次手动打开仍是 false。
    #[serde(default)]
    pub automatic: bool,
    /// 自上次成功或等待上线以来连续失败的次数。
    #[serde(default)]
    pub failures: u32,
    /// 本次连接的选路偏好。控制端和被控端都在收集候选之前检查仅中转。
    #[serde(default)]
    pub route: RoutePolicy,
    /// 重连凭证：之前连上这个控制码时得到的（[`SessionInfo::resume`]），第一次连接时为 `None`
    #[serde(default)]
    pub resume: Option<ResumeToken>,
    /// 之前记下的被控端公钥（[`SessionInfo::host_key`]，64 位十六进制）：只认它（见模块说明的"端到端加密"）
    #[serde(default)]
    pub host_key: Option<String>,
    /// 配对码（被控端要求配对时用户输入的，6 位数字）
    #[serde(default)]
    pub pairing: Option<String>,
    /// 开始时的画质：在端到端握手里交给被控端，它一开始就按这个建编码器
    #[serde(default)]
    pub settings: QualitySettings,
    /// 开始时要不要声音（同上）
    #[serde(default)]
    pub audio: bool,
    /// 开始时看哪几个显示器（同上，见 [`Command::View`]）；空的是只看主显示器
    #[serde(default)]
    pub view: Vec<StreamView>,
    /// 开始时要不要防窥模式（见模块说明的"防窥模式"）：重连时带上界面现在的开关
    #[serde(default)]
    pub privacy: bool,
    /// Required on UI bridges: a missing/unknown mode must never open an
    /// interactive desktop in place of a viewer, terminal or single app.
    pub mode: SessionMode,
}

impl ConnectOptions {
    fn pairing_code(&self) -> Option<&str> {
        self.pairing
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
    }
}

#[derive(Clone)]
struct Live {
    conn: Connection,
    /// 连服务器的 endpoint：直连也从它发起（同一个 socket，见 [`crate::direct`]）
    endpoint: Endpoint,
    punch: direct::Punch,
    /// 被控端的通道、数据报按会话交给会话
    router: Arc<Router>,
    tx: mpsc::Sender<ClientMsg>,
    pending: Pending,
    /// 一次粘贴经中转最多传多少（服务器在版本握手里说的，见 `airhand_proto::files`）
    file_limit: Option<u64>,
}

/// Parse once at the service boundary; never try the other transport on
/// failure. In particular a malformed control code cannot cause a LAN dial.
#[derive(Clone, Copy)]
enum Target {
    Relay(u32),
    Lan(SocketAddr),
}

impl Target {
    fn parse(text: &str, lan: bool) -> Result<Self, Problem> {
        if lan {
            crate::lan::parse_address(text)
                .map(Self::Lan)
                .map_err(Problem::failed)
        } else {
            airhand_proto::parse_code(text)
                .map(Self::Relay)
                .ok_or(Problem::InvalidCode)
        }
    }
}

/// Only brokered sessions need candidate exchange and a resume token.
struct Opened {
    link: Established,
    code: String,
    host_name: String,
    host_os: String,
    resume: Option<ResumeToken>,
    file_limit: Option<u64>,
    negotiation: Option<(Endpoint, direct::Punch, SocketAddr)>,
}

struct SessionHandle {
    ui: std::sync::Weak<dyn SessionUi>,
    tx: queue::Sender,
    view: Arc<Mutex<session::ViewGate>>,
    terminal: bool,
    /// 大块通道（剪贴板）：编码好的消息
    bulk: mpsc::Sender<Bytes>,
    task: AbortHandle,
    /// 桌面版：是否同步剪贴板
    clipboard_gate: Option<Arc<Mutex<clipboard::ClipboardGate>>>,
    /// 每一路画面的帧什么时候到的：确认时带上（见 [`session::Arrivals`]）
    arrivals: Arc<Mutex<Vec<session::Arrivals>>>,
    /// 画面确认（控制数据报）
    feedback: Arc<session::Feedback>,
    mic: Mic,
    camera: crate::camera::Feed,
    files: Files,
    /// 本机刚公告了文件、对方还没放好时扣住的输入（见 [`ControllerService::command`] 的输入）
    held: Arc<Mutex<Option<VecDeque<ControllerMsg>>>>,
    /// 被控端剪贴板里最新的文件（网页版、Android 从这里取，见 [`ControllerService::remote_files`]）
    remote: Arc<Mutex<Option<RemoteOffer>>>,
}

impl SessionHandle {
    fn stop_dualsense(&self) {
        if let Some(ui) = self.ui.upgrade()
            && let Some(port) = ui.dualsense()
        {
            port.stop();
        }
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        // The UI can outlive a disconnected session.
        self.stop_dualsense();
    }
}

/// 一个会话的麦克风
struct Mic {
    tx: mpsc::Sender<Bytes>,
    /// 界面打开了麦克风（[`Command::Mic`]）：关着的时候交过来的包不发
    on: AtomicBool,
}

struct Inner {
    cfg: Arc<LinkConfig>,
    /// 本机的身份（端到端握手里的静态密钥）：被控端据此认出配对过的控制端
    identity: Identity,
    rt: Handle,
    live: Mutex<Option<Live>>,
    sessions: Mutex<HashMap<u32, SessionHandle>>,
    next_req: AtomicU32,
    next_sid: AtomicU32,
    host_online: HostOnline,
    /// 与具体的信令连接无关。替换订阅不等待网络；掉线期间只保留最后一份。
    devices: watch::Sender<Option<DeviceWatch>>,
}

pub struct ControllerService {
    inner: Arc<Inner>,
    _relay: Option<OwnedTask<()>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub sid: u32,
    /// Display control code for a relay, canonical socket address on LAN.
    pub code: String,
    pub host_name: String,
    pub host_os: String,
    /// Relay grant only. LAN authenticates reconnects by pinned key.
    pub resume: Option<ResumeToken>,
    /// 被控端的公钥（64 位十六进制）：界面保存下来，之后连它时带上（[`ConnectOptions::host_key`]）
    pub host_key: String,
    /// 安全码（见模块说明的"端到端加密"）
    pub safety: String,
}

impl ControllerService {
    /// 在 `rt` 上启动服务：连接服务器并在掉线后自动重连，连接状态的变化通过 `report` 通知，
    /// 在等的被控端上线了通过 `host_online` 通知。`identity` 是本机的身份（平台保存，见模块说明的"端到端加密"）。
    /// 服务被 drop 时断开所有会话和连接。
    pub fn start(
        cfg: Arc<LinkConfig>,
        rt: Handle,
        report: Report,
        host_online: HostOnline,
        identity: Identity,
    ) -> Self {
        let inner = Arc::new(Inner {
            cfg,
            identity,
            rt: rt.clone(),
            live: Mutex::default(),
            sessions: Mutex::default(),
            next_req: AtomicU32::new(0),
            next_sid: AtomicU32::new(0),
            host_online,
            devices: watch::Sender::new(None),
        });
        let relay = if inner.cfg.is_lan() {
            // Ready for an explicit LAN dial. No socket, DNS, polling or
            // server connection is required while the controller is idle.
            report(ServerState::Connected);
            None
        } else {
            Some(OwnedTask(rt.spawn(run(inner.clone(), report))))
        };
        Self {
            inner,
            _relay: relay,
        }
    }

    /// 替换本服务器上订阅的设备。与等待重连的会话无关；空列表取消订阅。
    /// 界面在服务器断开时清除快照，重连后的快照仍带着当前的 `generation`。
    pub fn watch_devices(
        &self,
        generation: u32,
        devices: Vec<WatchedDevice>,
        notify: impl Fn(&DevicePresence) + Send + Sync + 'static,
    ) -> Result<(), Problem> {
        if self.inner.cfg.is_lan() {
            return if devices.is_empty() {
                Ok(())
            } else {
                Err(Problem::failed("LAN has no relay presence subscription"))
            };
        }
        if devices.len() > MAX_WATCHED_DEVICES {
            return Err(Problem::failed("too many watched devices"));
        }
        self.inner.devices.send_replace(Some(DeviceWatch {
            generation,
            devices,
            notify: Arc::new(notify),
        }));
        Ok(())
    }

    /// Single entry point for all interactive clients. The failure carries
    /// the complete next transition; timers and cancellation stay in the UI.
    pub async fn connect_with_policy(
        &self,
        code: &str,
        opts: ConnectOptions,
        ui: Arc<dyn SessionUi>,
        clipboard_mode: ClipboardMode,
    ) -> Result<SessionInfo, policy::Failure> {
        if self.inner.cfg.is_lan() {
            return self
                .connect_lan_with_policy(code, opts, ui, clipboard_mode)
                .await;
        }
        let failure = policy::on_failure(&opts);
        self.connect(code, opts, ui, clipboard_mode)
            .await
            .map_err(failure)
    }

    /// Explicit entry point for a mixed controller (e.g. an authorized Web
    /// console). The caller must check its deployment's destination allowlist.
    pub async fn connect_lan_with_policy(
        &self,
        address: &str,
        opts: ConnectOptions,
        ui: Arc<dyn SessionUi>,
        clipboard_mode: ClipboardMode,
    ) -> Result<SessionInfo, policy::Failure> {
        let failure = policy::on_lan_failure(&opts);
        let target = Target::parse(address, true);
        let result = match target {
            Ok(target) => self.connect_target(target, opts, ui, clipboard_mode).await,
            Err(reason) => Err(reason),
        };
        result.map_err(failure)
    }

    /// `code` is a control code on a relay, or a numeric address on a LAN service.
    /// `opts`：重连凭证、记下的被控端公钥、配对码、开始时的画质和声音（见 [`ConnectOptions`]）
    pub async fn connect(
        &self,
        code: &str,
        opts: ConnectOptions,
        ui: Arc<dyn SessionUi>,
        clipboard_mode: ClipboardMode,
    ) -> Result<SessionInfo, Problem> {
        let target = Target::parse(code, self.inner.cfg.is_lan())?;
        self.connect_target(target, opts, ui, clipboard_mode).await
    }

    async fn connect_target(
        &self,
        target: Target,
        opts: ConnectOptions,
        ui: Arc<dyn SessionUi>,
        clipboard_mode: ClipboardMode,
    ) -> Result<SessionInfo, Problem> {
        if matches!(target, Target::Lan(_)) && opts.resume.is_some() {
            return Err(Problem::failed("unexpected relay credential for LAN"));
        }
        let resume = policy::resume_for_attempt(&opts);
        let retry_revoked = policy::retry_revoked(&opts);
        let pairing = match opts.pairing_code() {
            None => None,
            Some(p) => Some(airhand_proto::parse_pairing(p).ok_or(Problem::PairingFailed)?),
        };
        let host_key = match opts.host_key.as_deref() {
            None | Some("") => None,
            Some(k) => {
                Some(secure::unhex32(k).ok_or_else(|| Problem::failed("invalid saved host key"))?)
            }
        };
        match opts.mode {
            SessionMode::DeviceAction(_) => {
                return Err(Problem::failed("use the device action API"));
            }
            SessionMode::Extension { size, .. } if !size.valid() => {
                return Err(Problem::failed("invalid extension resolution"));
            }
            _ => {}
        }
        // An address is only a locator. Without an existing pin we already
        // know we need a PAKE, so do not spend a QUIC + XX handshake just
        // to ask, or disclose the controller identity to an unverified peer.
        if matches!(target, Target::Lan(_)) {
            if opts.automatic && pairing.is_some() {
                return Err(Problem::failed("automatic pairing is not permitted"));
            }
            if host_key.is_none() && pairing.is_none() {
                return Err(Problem::PairingRequired);
            }
        }
        // 端到端握手的第一条消息随请求一起发给服务器，它转给被控端（见模块说明的"端到端加密"）。
        // 开始时的画质和声音在介绍里：被控端一开始就按它建编码器，不用先按默认设置建一个再重建
        let mut intro = secure::controller_intro(
            &self.inner.cfg.name,
            &self.inner.cfg.os,
            opts.settings,
            opts.audio,
            opts.view,
            opts.privacy && opts.mode == SessionMode::Desktop,
        );
        if matches!(target, Target::Relay(_)) {
            intro.route = opts.route;
        }
        intro.mode = opts.mode;
        let opened = match self
            .open_link(target, host_key, pairing.as_deref(), resume, &intro)
            .await
        {
            Err(Problem::Kicked) if retry_revoked => {
                self.open_link(target, host_key, None, None, &intro).await?
            }
            result => result?,
        };
        self.start_session(opened, ui, clipboard_mode, intro.mode, intro.route)
    }

    /// 只连已配对的设备一次。不建可重连的会话，不接入剪贴板；断线时不能推断成功，也不能重发。
    pub async fn device_action(
        &self,
        code: &str,
        host_key: &str,
        resume: Option<ResumeToken>,
        action: DeviceAction,
    ) -> Result<DeviceActionStatus, Problem> {
        let target = Target::parse(code, self.inner.cfg.is_lan())?;
        let key = secure::unhex32(host_key).ok_or(Problem::PairingRequired)?;
        let mut intro = secure::controller_intro(
            &self.inner.cfg.name,
            &self.inner.cfg.os,
            QualitySettings::default(),
            false,
            Vec::new(),
            false,
        );
        intro.mode = SessionMode::DeviceAction(action);
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut link = self
                .open_link(target, Some(key), None, resume, &intro)
                .await?
                .link;
            match link.receiver.recv().await {
                Ok(FromHost::Control(HostMsg::DeviceAction(status))) => Ok(status),
                Ok(FromHost::Control(HostMsg::Bye(reason))) => Err(reason.into()),
                _ => Err(Problem::HostEnded),
            }
        })
        .await
        .unwrap_or(Err(Problem::HostUnresponsive))
    }

    /// 普通会话和一次性设备操作使用相同的中转授权、公钥校验和端到端握手。
    async fn open_link(
        &self,
        target: Target,
        host_key: Option<PublicKey>,
        pairing: Option<&str>,
        resume: Option<ResumeToken>,
        intro: &ControllerIntro,
    ) -> Result<Opened, Problem> {
        let code = match target {
            Target::Relay(code) => code,
            Target::Lan(address) => {
                if resume.is_some() {
                    return Err(Problem::failed("unexpected relay credential for LAN"));
                }
                let (conn, id, init) =
                    crate::lan::dial(address, &self.inner.identity, host_key, pairing, intro)
                        .await?;
                let mut link = link::establish_on(None, &conn, id, init)
                    .await
                    .map_err(|e| crate::lan::setup_error(e, conn.close_reason()))?;
                let (host_name, host_os) = link
                    .host
                    .take()
                    .ok_or_else(|| Problem::failed("missing LAN identity"))?;
                return Ok(Opened {
                    link,
                    code: address.to_string(),
                    host_name,
                    host_os,
                    resume: None,
                    file_limit: None,
                    negotiation: None,
                });
            }
        };
        let (initiator, init) = secure::initiate(InitiatorParams {
            code,
            me: &self.inner.identity,
            host_key,
            pairing,
            intro,
        })
        .map_err(Problem::failed)?;
        let live = self
            .inner
            .live
            .lock()
            .unwrap()
            .clone()
            .ok_or(Problem::NotConnected)?;
        let req_id = self.inner.next_req.fetch_add(1, Ordering::Relaxed);
        let (otx, orx) = oneshot::channel();
        {
            let mut pending = live.pending.lock().unwrap();
            if pending.len() >= 64 {
                return Err(Problem::failed("too many pending connections"));
            }
            pending.insert(req_id, otx);
        }
        // Also remove cancelled requests, not just requests that time out.
        struct RequestGuard(Pending, u32);
        impl Drop for RequestGuard {
            fn drop(&mut self) {
                self.0.lock().unwrap().remove(&self.1);
            }
        }
        let _request = RequestGuard(live.pending.clone(), req_id);
        live.tx
            .try_send(ClientMsg::Connect {
                req_id,
                code,
                resume,
                init,
            })
            .map_err(|_| server_gone())?;
        let grant = match tokio::time::timeout(Duration::from_secs(10), orx).await {
            Ok(Ok(Ok(g))) => g,
            Ok(Ok(Err(e))) => return Err(e),
            Ok(Err(_)) => return Err(server_gone()),
            Err(_) => {
                live.pending.lock().unwrap().remove(&req_id);
                return Err(Problem::ServerTimeout);
            }
        };

        // 在控制通道上做完握手：确认对方的身份、让对方确认本机
        let link = establish(&live.router, &live.conn, grant.session_id, initiator)
            .await
            .map_err(|e| establish_problem(e, live.conn.close_reason().is_some()))?;
        Ok(Opened {
            link,
            code: airhand_proto::format_code(code),
            host_name: grant.host_name,
            host_os: grant.host_os,
            resume: Some(grant.resume),
            file_limit: live.file_limit,
            negotiation: Some((live.endpoint, live.punch, grant.observed)),
        })
    }

    fn start_session(
        &self,
        opened: Opened,
        ui: Arc<dyn SessionUi>,
        clipboard_mode: ClipboardMode,
        session_mode: SessionMode,
        policy: RoutePolicy,
    ) -> Result<SessionInfo, Problem> {
        let Opened {
            link,
            code,
            host_name,
            host_os,
            resume,
            file_limit,
            negotiation,
        } = opened;
        let (peer, safety) = (link.peer, link.safety.clone());
        let arrivals = Arc::new(Mutex::new(session::arrivals()));

        let sid = self.inner.next_sid.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = queue::channel();
        let (bulk_tx, bulk_rx) = mpsc::channel(BULK_QUEUE);
        let (mic_tx, mic_rx) = mpsc::channel(MIC_QUEUE);
        let camera = crate::camera::Feed::new();
        let mic = Mic {
            tx: mic_tx,
            on: AtomicBool::new(false),
        };
        let (file_keys, file_streams) = link.files;
        let (files, files_task) = Files::start(
            link.session_id,
            link.paths.clone(),
            file_keys,
            file_limit,
            ControllerPeer(Mutex::new(Some((tx.clone(), bulk_tx.clone())))),
            file_streams,
        );
        let terminal = session_mode == SessionMode::Terminal;
        let view_only = session_mode == SessionMode::ViewOnly;
        tx.set_view_only(view_only);
        files.set_paused(view_only);
        if let ClipboardMode::Local { enabled, .. } = &clipboard_mode {
            files.set_clipboard_enabled(*enabled);
        }
        let remote: Arc<Mutex<Option<RemoteOffer>>> = Arc::default();
        // Ping、画面确认：控制数据报，中转上发、直连通着时直连上也发
        let feedback = Arc::new(session::Feedback::new(link.datagrams));
        let direct = negotiation.map(|(endpoint, punch, observed)| {
            let (offers_tx, offers) = mpsc::channel(4);
            let answer = tx.clone();
            let diagnostics = direct::controller::Diagnostics::new(policy);
            let task = direct::controller::run(direct::controller::Session {
                diagnostics: diagnostics.clone(),
                endpoint,
                punch,
                observed,
                session_id: link.session_id,
                paths: link.paths.clone(),
                feed: link.feed,
                offers,
                answer: Box::new(move |offer| {
                    let _ = answer.send(ControllerMsg::Direct(offer));
                }),
            });
            session::Direct {
                diagnostics,
                offers: offers_tx,
                task: Box::pin(task),
            }
        });
        let local_clipboard = clipboard::LocalClipboard::from_mode(clipboard_mode);
        let view = Arc::new(Mutex::new(session::ViewGate::new(session_mode)));
        let clipboard_gate = local_clipboard.as_ref().map(|local| local.gate.clone());
        let weak_ui = Arc::downgrade(&ui);
        let io = session::SessionIo {
            view: view.clone(),
            control: link.control,
            bulk: (link.bulk.0, bulk_rx, link.bulk.1),
            bulk_tx: bulk_tx.clone(),
            recv: link.receiver,
            ui,
            local_clipboard,
            arrivals: arrivals.clone(),
            feedback: feedback.clone(),
            paths: link.paths,
            direct,
            mic: (link.session_id, mic_rx, link.mic),
            camera: (camera.clone(), link.camera),
            files: (files.clone(), files_task),
            remote: remote.clone(),
        };
        let registration = link.registration;
        let inner = self.inner.clone();
        let tx2 = tx.clone();
        // Hold the registry lock until insertion; a fast EOF must not remove a
        // not-yet-inserted entry and leave a dead handle behind.
        let mut sessions = self.inner.sessions.lock().unwrap();
        let handle = self.inner.rt.spawn(async move {
            // 会话结束或者被中止时随之注销
            let _registration = registration;
            session::run(sid, io, tx2, rx).await;
            inner.sessions.lock().unwrap().remove(&sid);
        });
        sessions.insert(
            sid,
            SessionHandle {
                ui: weak_ui,
                tx,
                view,
                terminal,
                bulk: bulk_tx,
                task: handle.abort_handle(),
                clipboard_gate,
                arrivals,
                feedback,
                mic,
                camera,
                files,
                held: Arc::default(),
                remote,
            },
        );
        info!(sid, lan = resume.is_none(), "session established");
        Ok(SessionInfo {
            sid,
            code,
            host_name,
            host_os,
            resume,
            host_key: secure::hex(&peer),
            safety,
        })
    }

    /// 执行界面的命令
    pub fn command(&self, cmd: Command) -> Result<(), Problem> {
        let msg = match cmd {
            Command::Input { sid, events } => return self.input(sid, queue::input(events)),
            Command::Settings { sid, settings } => {
                (sid, ControllerMsg::Settings(settings.sanitized()))
            }
            Command::Keyframe { sid, stream } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                // 没有这一路（界面的毛病）：不要
                let Some(after) = s
                    .arrivals
                    .lock()
                    .unwrap()
                    .get(stream as usize)
                    .map(|a| a.last())
                else {
                    return Ok(());
                };
                return s.tx.send(ControllerMsg::RequestKeyframe { after, stream });
            }
            Command::ViewReady { sid, shown } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                let mut view = s.view.lock().unwrap();
                let mut held = s.held.lock().unwrap();
                if !view.confirm(&shown, held.as_mut()) {
                    return Ok(());
                }
                s.tx.send(ControllerMsg::ViewReady(shown))?;
                for (i, after) in view.take_missed().into_iter().enumerate() {
                    if let Some(after) = after {
                        s.tx.send(ControllerMsg::RequestKeyframe {
                            after,
                            stream: i as u8,
                        })?;
                    }
                }
                return Ok(());
            }
            Command::Application { sid, window, size } => {
                (sid, ControllerMsg::Application { id: window, size })
            }
            Command::View { sid, mut streams } => {
                streams.truncate(airhand_proto::MAX_STREAMS as usize);
                (sid, ControllerMsg::View { streams })
            }
            Command::Audio { sid, enabled } => (sid, ControllerMsg::Audio { enabled }),
            Command::HostMute { sid, on } => (sid, ControllerMsg::HostMute { on }),
            Command::Annotate {
                sid,
                generation,
                action,
            } => {
                if generation == 0 || !action.valid() {
                    return Ok(());
                }
                (sid, ControllerMsg::Annotate { generation, action })
            }
            Command::ViewOnly { sid, on } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                // 切入立即停止，切出必须等被控端确认。
                if on {
                    if let Some(q) = s.held.lock().unwrap().as_mut() {
                        q.clear();
                    }
                    s.stop_dualsense();
                    s.tx.set_view_only(true);
                    s.files.set_paused(true);
                    s.mic.on.store(false, Ordering::Relaxed);
                    s.camera.request(0);
                }
                return s.tx.send(ControllerMsg::ViewOnly { on });
            }
            Command::Privacy { sid, on } => (sid, ControllerMsg::Privacy { on }),
            Command::OrientExtension { sid, landscape } => {
                (sid, ControllerMsg::OrientExtension { landscape })
            }
            Command::PositionExtension { sid, position } => {
                (sid, ControllerMsg::PositionExtension(position))
            }
            Command::VirtualDisplay { sid, settings } => {
                (sid, ControllerMsg::VirtualDisplay(settings))
            }
            Command::VirtualLayout { sid, monitors } => {
                if !airhand_proto::session::valid_virtual_layout(&monitors) {
                    return Ok(());
                }
                (sid, ControllerMsg::VirtualLayout(monitors))
            }
            Command::DualSense {
                sid,
                generation,
                microphone,
            } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                let ui = s.ui.upgrade().ok_or(Problem::NoSession)?;
                let port = ui
                    .dualsense()
                    .ok_or_else(|| Problem::failed("DualSense unavailable"))?;
                if generation == 0 {
                    port.stop();
                    return Ok(());
                }
                if s.tx.view_only() || s.terminal {
                    return Err(Problem::failed("DualSense requires desktop control"));
                }
                return port.start(s, generation, microphone);
            }
            Command::Mic { sid, enabled } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                s.mic.on.store(enabled, Ordering::Relaxed);
                return s.tx.send(ControllerMsg::Mic { enabled });
            }
            Command::Camera { sid, generation } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                if s.tx.view_only() || s.terminal {
                    return Ok(());
                }
                s.camera.request(generation);
                return s.tx.send(ControllerMsg::Camera { generation });
            }
            Command::Clipboard { sid, text } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                if s.tx.view_only()
                    || s.files.paused()
                    || s.clipboard_gate
                        .as_ref()
                        .is_some_and(|g| !g.lock().unwrap().enabled())
                {
                    return Ok(());
                }
                // 文字取代之前公告的文件
                s.files.withdraw();
                clipboard::send_text(&s.bulk, text);
                return Ok(());
            }
            Command::ClipboardSync { sid, enabled } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                // 事件模式也必须在文件层撤销授权，仅清理浏览器的文件列表不够。
                if let Some(gate) = &s.clipboard_gate {
                    gate.lock().unwrap().set(enabled);
                }
                s.files.set_clipboard_enabled(enabled);
                if !enabled {
                    s.remote.lock().unwrap().take();
                }
                return Ok(());
            }
            Command::ClipboardCleared { sid } => {
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                s.files.withdraw();
                return Ok(());
            }
            Command::Ack { sid, seq, stream } => return self.ack(sid, stream, seq),
            Command::Disconnect { sid } => {
                self.disconnect(sid);
                return Ok(());
            }
            Command::TerminalOpen {
                sid,
                term: id,
                size,
                resume,
            } => {
                let resume = match resume {
                    None => None,
                    Some(r) => Some(Resume {
                        token: secure::unhex(&r.token)
                            .ok_or_else(|| Problem::failed("invalid terminal token"))?,
                        offset: r.offset,
                    }),
                };
                let size = size.sanitized();
                (sid, terminal(TermRequest::Open { id, size, resume }))
            }
            Command::TerminalInput {
                sid,
                term: id,
                data,
            } => {
                if data.len() > MAX_TERMINAL_INPUT {
                    return Err(Problem::failed("the terminal input is too large"));
                }
                let sessions = self.inner.sessions.lock().unwrap();
                let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
                for chunk in data.as_bytes().chunks(MAX_INPUT) {
                    let data = chunk.to_vec();
                    s.tx.send(terminal(TermRequest::Input { id, data }))?;
                }
                return Ok(());
            }
            Command::TerminalResize {
                sid,
                term: id,
                size,
            } => {
                let size = size.sanitized();
                (sid, terminal(TermRequest::Resize { id, size }))
            }
            Command::TerminalAck {
                sid,
                term: id,
                offset,
            } => (sid, terminal(TermRequest::Ack { id, offset })),
            Command::TerminalClose { sid, term: id } => (sid, terminal(TermRequest::Close { id })),
        };
        self.send(msg.0, msg.1)
    }

    fn send(&self, sid: u32, msg: ControllerMsg) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        s.tx.send(msg)
    }

    /// 一批输入。本机刚公告了文件、被控端还没放好时（最多 [`HOLD_INPUT`]）先扣住，之后的输入也排在后面：
    /// 公告走大块通道、输入走控制通道，刚复制完就在远端按粘贴的话，粘贴键不能赶在公告前面
    /// （见 `airhand_proto::files` 的"公告"）
    fn input(&self, sid: u32, msg: ControllerMsg) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        let mut held = s.held.lock().unwrap();
        if let Some(q) = held.as_mut() {
            q.push_back(msg);
            return Ok(());
        }
        if !s.files.awaiting_ready() {
            drop(held);
            return s.tx.send(msg);
        }
        *held = Some(VecDeque::from([msg]));
        let (files, held, tx) = (s.files.clone(), s.held.clone(), s.tx.clone());
        self.inner.rt.spawn(async move {
            if !files.await_ready(HOLD_INPUT).await {
                debug!(
                    "the host didn't confirm the clipboard files in time, sending the input anyway"
                );
            }
            // 按顺序发出去；发的时候又来了的也排在后面一起发，空了才不再扣
            loop {
                let mut held = held.lock().unwrap();
                let Some(next) = held.as_mut().and_then(VecDeque::pop_front) else {
                    *held = None;
                    break;
                };
                if tx.send(next).is_err() {
                    *held = None;
                    break;
                }
            }
        });
        Ok(())
    }

    /// 界面这边复制了文件（由 `provider` 读）：公告给被控端，它粘贴时才来取。
    pub fn offer_files(&self, sid: u32, provider: Arc<dyn Provider>) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        if s.clipboard_gate
            .as_ref()
            .is_some_and(|g| !g.lock().unwrap().enabled())
        {
            return Err(Problem::NoSession);
        }
        s.files.offer(provider);
        Ok(())
    }

    /// Release the native clipboard lease on focus transfer. File replies for
    /// this one copy can still arrive; no local files remain readable by B.
    pub fn detach_clipboard_files(&self, sid: u32) -> Option<RemoteOffer> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid)?;
        let mut gate = s.clipboard_gate.as_ref()?.lock().unwrap();
        if !gate.enabled() {
            return None;
        }
        gate.set(false);
        let offer = s.remote.lock().unwrap().take();
        s.files.detach_copy(offer)
    }

    /// An explicit action in a second, interactive desktop window. No
    /// provider is constructed from filenames supplied by another machine.
    pub fn forward_clipboard_files(&self, sid: u32, copy: RemoteOffer) -> bool {
        let sessions = self.inner.sessions.lock().unwrap();
        let Some(s) = sessions.get(&sid) else {
            return false;
        };
        let Some(gate) = &s.clipboard_gate else {
            return false;
        };
        let mut gate = gate.lock().unwrap();
        if !gate.enabled() || s.tx.view_only() || s.terminal || s.files.paused() {
            return false;
        }
        // Don't let slow metadata for the last local copy overwrite this one.
        gate.set(true);
        if s.files.forward_copy(copy).is_none() {
            return false;
        }
        s.files.remote_cleared();
        true
    }

    /// 被控端剪贴板里最新的文件（网页版、Android：界面收到 [`SessionEvent::ClipboardFiles`] 之后从这里取）。
    /// 编号不是 `clip` 的（已经被新的取代了）不给
    pub fn remote_files(&self, sid: u32, clip: u32) -> Result<RemoteOffer, Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        let offer = s.remote.lock().unwrap().clone();
        offer
            .filter(|o| o.clip() == clip && o.is_current())
            .ok_or_else(|| Problem::failed("these clipboard files are no longer available"))
    }

    /// 界面收到了第 `stream` 路的这一帧（[`Command::Ack`]；Android 每帧走一次 JNI，不经过 JSON）。确认是累积的，
    /// 带着这一帧开始从网络上到达的时刻，发成控制数据报（见 `ControllerDatagram::Ack`）
    pub fn ack(&self, sid: u32, stream: u8, seq: u32) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        let arrived = s
            .arrivals
            .lock()
            .unwrap()
            .get_mut(stream as usize)
            .and_then(|a| a.take(seq));
        let Some(arrived) = arrived else {
            // 不是这个会话交出去的帧（界面的毛病），或者已经确认过了：确认是累积的，不用再发
            debug!(
                sid,
                stream, seq, "ignoring an acknowledgement for an unknown frame"
            );
            return Ok(());
        };
        s.feedback.ack(stream, seq, arrived);
        Ok(())
    }

    /// 界面采集、编码好的一个麦克风声音包（`airhand_proto::media` 格式：头 + Opus 包，见模块说明的"麦克风"）。
    /// 麦克风没打开、包不对、网络跟不上（排满了）时丢掉。
    pub fn mic(&self, sid: u32, packet: Bytes) -> Result<(), Problem> {
        let sessions = self.inner.sessions.lock().unwrap();
        let s = sessions.get(&sid).ok_or(Problem::NoSession)?;
        if s.tx.view_only() || !s.mic.on.load(Ordering::Relaxed) {
            return Ok(());
        }
        if packet.len() > media::MAX_AUDIO_PACKET || media::AudioHeader::decode(&packet).is_none() {
            debug!(
                sid,
                len = packet.len(),
                "ignoring a malformed microphone packet"
            );
            return Ok(());
        }
        if let Err(mpsc::error::TrySendError::Full(_)) = s.mic.tx.try_send(packet) {
            debug!(sid, "the microphone queue is full, dropping a packet");
        }
        Ok(())
    }

    /// 不允许持有旧会话或旧开关代号的采集回调继续送图。
    pub fn camera(&self, sid: u32, generation: u32, jpeg: Bytes) {
        if let Some(s) = self.inner.sessions.lock().unwrap().get(&sid)
            && !s.tx.view_only()
        {
            s.camera.push(generation, jpeg);
        }
    }

    /// 断开会话（[`Command::Disconnect`]）
    pub fn disconnect(&self, sid: u32) {
        if let Some(s) = self.inner.sessions.lock().unwrap().remove(&sid) {
            // 关掉终端标签后马上再开，不必等旧连接超时才能看到它。意外断线由被控端的 Drop 兜底。
            let _ = s.tx.send(if s.terminal {
                terminal(TermRequest::DetachAll)
            } else {
                queue::input(vec![InputEvent::ReleaseAll])
            });
            // 给写任务一点时间把最后的请求发出去
            let task = s.task.clone();
            self.inner.rt.spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                task.abort();
            });
        }
    }
}

/// 远程终端的一条请求
fn terminal(r: TermRequest) -> ControllerMsg {
    ControllerMsg::Terminal(Some(r))
}

/// 等待连接结果时与服务器的连接断了
fn server_gone() -> Problem {
    Problem::ServerLost {
        detail: "the connection closed while waiting for the answer".into(),
    }
}

// A grant can race a relay disconnect. Preserve typed refusals even if the
// connection closed too, and never infer a network error from an error string.
fn establish_problem(error: anyhow::Error, relay_closed: bool) -> Problem {
    let timeout = error.is::<tokio::time::error::Elapsed>();
    let transport = relay_closed
        || error.is::<quinn::ConnectionError>()
        || error.is::<quinn::WriteError>()
        || error.chain().any(|cause| cause.is::<std::io::Error>());
    Problem::from_error(error, |detail| {
        if transport {
            Problem::ServerLost { detail }
        } else if timeout {
            Problem::HostUnresponsive
        } else {
            Problem::Failed { detail }
        }
    })
}

#[tokio::test(start_paused = true)]
async fn handshake_disconnect_does_not_hide_a_refusal_or_retry_invalid_messages() {
    let refusal = anyhow!(Problem::HostKeyChanged).context("handshake");
    assert_eq!(establish_problem(refusal, true), Problem::HostKeyChanged);
    let lost = crate::wire::WireError::Io(std::io::ErrorKind::ConnectionReset.into());
    assert!(matches!(
        establish_problem(anyhow!(lost), false),
        Problem::ServerLost { .. }
    ));
    assert!(matches!(
        establish_problem(anyhow!("invalid handshake"), false),
        Problem::Failed { .. }
    ));
    let timeout = tokio::time::timeout(Duration::from_secs(1), std::future::pending::<()>())
        .await
        .unwrap_err();
    assert_eq!(
        establish_problem(anyhow!(timeout).context("handshake"), false),
        Problem::HostUnresponsive
    );
}

impl Drop for ControllerService {
    fn drop(&mut self) {
        for (_, s) in self.inner.sessions.lock().unwrap().drain() {
            s.task.abort();
        }
    }
}

async fn run(inner: Arc<Inner>, report: Report) {
    let mut reconnect = Reconnect::new(report.clone());
    loop {
        reconnect.begin();
        // 控制端不会主动要求重连：控制流正常结束也算掉线
        let result = connect_once(&inner, &report)
            .await
            .and_then(|()| Err(anyhow!("the server closed the control stream")));
        let live = inner.live.lock().unwrap().take();
        if let Some(live) = live {
            // 让所有等待中的连接请求立即失败
            live.pending.lock().unwrap().clear();
        }
        reconnect.end("controller", result).await;
    }
}

async fn connect_once(inner: &Arc<Inner>, report: &Report) -> Result<()> {
    let sig = net::connect_signal(&inner.cfg, Role::Controller, None).await?;
    let (tx, mut rx) = mpsc::channel::<ClientMsg>(64);
    let pending: Pending = Arc::default();
    // 被控端的通道、数据报按会话 ID 交给会话（见模块说明的"通道和数据报"）
    let (router, _router): (_, OwnedTask<()>) = Router::start(&sig.conn);
    *inner.live.lock().unwrap() = Some(Live {
        conn: sig.conn.clone(),
        endpoint: sig.endpoint.clone(),
        punch: sig.punch.clone(),
        router,
        tx,
        pending: pending.clone(),
        file_limit: sig.file_limit,
    });
    report(ServerState::Connected);
    info!("controller connected to the server");

    let mut send = sig.send;
    let mut recv = sig.recv;
    let mut devices = inner.devices.subscribe();
    // subscribe 把现值视为已读；新连接必须重发已有的非空订阅。
    if devices
        .borrow()
        .as_ref()
        .is_some_and(|w| !w.devices.is_empty())
    {
        devices.mark_changed();
    }
    let inner = inner.clone();
    let writer = async move {
        loop {
            let m = tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => m,
                    None => break,
                },
                Ok(()) = devices.changed() => {
                    let current = devices.borrow_and_update();
                    let Some(w) = current.as_ref() else { continue };
                    ClientMsg::WatchDevices { generation: w.generation, devices: w.devices.clone() }
                }
            };
            write_msg(&mut send, &m).await?;
        }
        anyhow::Ok(())
    };
    let reader = async move {
        let mut buf = Vec::new();
        while let Some(m) = read_msg::<_, ServerMsg>(&mut recv, MAX_SIGNAL_MSG, &mut buf).await? {
            match m {
                ServerMsg::ConnectResult {
                    req_id,
                    grant,
                    error,
                } => {
                    if let Some(tx) = pending.lock().unwrap().remove(&req_id) {
                        let _ = tx.send(connect_outcome(grant, error).map_err(Problem::from));
                    }
                }
                ServerMsg::HostOnline { code } => {
                    info!(code, "a host we were waiting for is back");
                    (inner.host_online)(code);
                }
                ServerMsg::DevicePresence(snapshot) => {
                    let notify = inner
                        .devices
                        .borrow()
                        .as_ref()
                        .filter(|w| w.generation == snapshot.generation)
                        .map(|w| w.notify.clone());
                    if let Some(notify) = notify {
                        notify(&snapshot);
                    }
                }
                other => warn!("ignoring server message: {other:?}"),
            }
        }
        anyhow::Ok(())
    };
    tokio::select! {
        r = reader => r,
        r = writer => r,
        e = sig.conn.closed() => Err(anyhow!(e)),
    }
}
