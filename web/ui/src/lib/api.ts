// 与 Rust 端的命令 / 数据结构一一对应。
//
// 浏览器通过 WebSocket 连接 airhand-web 的 `ws`（browser.ts），协议见 web/src/protocol.rs。
//
// 对会话的操作是 Command（与 Rust 的 airhand_link::controller::Command 相同，Android 也一样），
// 画面 / 光标 / 声音是媒体包（见 media.ts）。样例见 crates/airhand-link/tests/protocol.json。
//
// 和 Rust 之间的 JSON 全都是 camelCase：字段名、枚举值（"h264"、"android"、"quickSettings"），
// 带字段的联合类型用一个字段标明是哪一种（命令 cmd、事件和输入 type、问题和提示 kind）。
import type { ConsoleLink } from "./console";

export type Codec = "h264" | "h265" | "av1" | "av1High" | "riv";

/** 与 airhand_proto::session::QualitySettings 对应 */
export interface QualitySettings {
  fps: number;
  bitrateKbps: number;
  /** 输出画面短边上限，0 = 原始分辨率 */
  maxShort: number;
  adaptive: boolean;
  codec: Codec;
  /**
   * 让对方把光标画进画面里（游戏模式，见 input.ts）。不是画质的一部分：由会话按鼠标模式在发出去的时候加上
   * （session.ts 的 effectiveSettings），保存的画质里没有它
   */
  drawCursor?: boolean;
  /** 仅本次视频订阅；旧被控端忽略，按同一条设置里的低帧率和低码率发送。 */
  videoPaused?: boolean;
  /** RIV VideoSet，按会话动态生成，不保存。0 表示只接收无损桌面。 */
  rivVideoMask?: number;
}

/**
 * 鼠标模式（见 input.ts 和 airhand_proto::session 的"鼠标"）：
 * auto：平时跟着本机指针，对方隐藏光标时（游戏里转视角）自动锁定、发相对移动（默认）；
 * desktop：一直跟着本机指针，从不锁定；
 * game：锁定本机指针、一直发相对移动，对方把光标画进画面里
 */
export type MouseMode = "auto" | "desktop" | "game";
export const MOUSE_MODES: MouseMode[] = ["auto", "desktop", "game"];

export interface DisplayInfo {
  index: number;
  name: string;
  x: number;
  y: number;
  width: number;
  height: number;
  primary: boolean;
}

export interface AppWindow {
  id: number;
  title: string;
  width: number;
  height: number;
  /** 只有选中后的新被控端报告，坐标相对窗口左上角，不含桌面位置。 */
  frame?: {
    resizable: boolean;
    maximized: boolean;
    captionHeight: number;
    drag: [number, number][];
  };
}

export type ApplicationState = "choose" | "closed" | "locked" | "active" | "inactive" | "minimized" | "failed";

/**
 * 一路画面看哪个显示器（airhand_proto::session::StreamView，见那里的"多屏"）：`display` 是 DisplayInfo.index，
 * `maxShort` 是按这一路显示的大小要的短边上限（0 = 不限，和画质设置里的取较严的）
 */
export interface StreamView {
  display: number;
  maxShort: number;
}

/** 数组下标是流编号。generation 在这个编号换源时改变。 */
export interface DisplayStream {
  display: number;
  generation: number;
}

export type ServerState =
  | { state: "connecting" }
  | { state: "connected" }
  | { state: "disconnected"; reason: Problem };

/** 重试间隔和下一次要带的失败次数都由 Rust 决定。只有连接失败时才可能需要等被控端上线。 */
export type CloseRecovery = { action: "stop" } | { action: "after"; delayMs: number; failures: number };
export type Recovery = CloseRecovery | { action: "whenOnline" };

/**
 * 显示给用户的问题，与 Rust 端 airhand_link::Problem 一一对应（JSON 以 kind 区分）。
 *
 * Rust 端只传类型，界面显示时才按当前语言变成文字（见 messages.ts 的 problemText），
 * 所以不会出现别的电脑或服务器的语言，切换语言时已显示的问题也会跟着变。
 * `detail` 是技术信息（英文），原样显示。
 */
export type Problem = ProblemDetail & {
  /** Only a failed connect carries a plan. Other commands are never replayed. */
  recovery?: Recovery;
};
type ProblemDetail =
  // 与中转服务器的连接
  | { kind: "serverUnreachable"; detail: string }
  | { kind: "certMismatch" }
  | { kind: "incompatible"; server: number; client: number }
  | { kind: "serverLost"; detail: string }
  // 连接被控端
  | { kind: "notConnected" }
  | { kind: "invalidCode" }
  | { kind: "codeNotFound" }
  | { kind: "rateLimited" }
  | { kind: "hostBusy" }
  | { kind: "serverTimeout" }
  /** 重连时对方不在线（服务器确认过是之前连上的那台）：对方重新上线时会收到 onHostOnline */
  | { kind: "hostOffline" }
  // 端到端加密（见 Rust 的 airhand_proto::handshake）
  /** 对方的身份（公钥）和记下的不一样：不自动重连，用户确认是对方重装之后输入配对码重新配对 */
  | { kind: "hostKeyChanged" }
  /** 对方要求配对码（第一次连这台电脑） */
  | { kind: "pairingRequired" }
  | { kind: "pairingFailed" }
  /** 对方暂停了配对（有人多次输错配对码） */
  | { kind: "pairingUnavailable" }
  /** 与对方的会话版本不兼容：peer 比 ours 大要更新本机，否则对方更新 */
  | { kind: "peerIncompatible"; peer: number; ours: number }
  /** 要开远程终端，对方不提供（手机，或者对方关掉了"允许远程终端"）：不自动重连 */
  | { kind: "terminalUnavailable" }
  | { kind: "applicationUnavailable" }
  | { kind: "extensionUnavailable" }
  // 会话
  | { kind: "hostEnded" }
  | { kind: "hostUnresponsive" }
  | { kind: "kicked" }
  | { kind: "codeChanged" }
  | { kind: "sessionEnded" }
  // 其它
  | { kind: "noSession" }
  | { kind: "noClipboardText" }
  | { kind: "failed"; detail: string }
  // 只在控制台里产生（Rust 端没有）
  /** 与 airhand-web 的连接断了 */
  | { kind: "consoleLost" }
  | { kind: "relayChanged" }
  | { kind: "lanDenied" }
  /** 浏览器不允许读取剪贴板 */
  | { kind: "clipboardBlocked" };

/** 被控端发来的提示，与 Rust 端 airhand_link::controller::NoticeView 对应 */
export type RemoteNotice =
  | { kind: "noDisplays" }
  | { kind: "wayland" }
  | { kind: "captureFailed"; detail: string }
  /** 屏幕采集恢复：撤下 captureFailed（本身不显示） */
  | { kind: "captureRecovered" }
  /** 被控端无法采集声音（只发给开着声音的控制端） */
  | { kind: "audioFailed"; detail: string }
  /** 声音采集恢复：撤下 audioFailed（本身不显示） */
  | { kind: "audioRecovered" }
  /** 被控端（macOS）缺少的系统权限；两项都为 false 表示已经全部授予 */
  | { kind: "missingPermissions"; screen: boolean; input: boolean }
  /** 对方 Mac 走 Wi-Fi、AWDL（隔空投送等用的 Wi-Fi 直连）开着，画面可能周期性地卡顿；active 为 false 时撤下 */
  | { kind: "awdl"; active: boolean }
  /** 对方电脑（Windows）被标记成了 Windows To Go，系统不给用硬件编码器，画面只能软件编码 */
  | { kind: "windowsToGo" };

export interface AppInfo {
  version: string;
  /** 中转服务器地址；只启用局域网时是保留名称 lan */
  server: string;
  pinned: boolean;
  /** 被控端看到的本控制端名称 */
  hostname: string;
}

/** 本次访问期间记住的设备。 */
export interface SavedDevice {
  server: string;
  /** 中转服务器的 6 位控制码，或 lan 下服务端给出的规范 IP:端口 */
  code: string;
  /** 用户起的名字，null 表示用对方的设备名 */
  alias: string | null;
  /** 对方的设备名 */
  name: string;
  os: string;
  /** 重连凭证：对方不在线时等它上线，不算猜码 */
  resume: ResumeToken | null;
  /** 最后一次连上的时间（Unix 毫秒） */
  lastUsed: number;
  /** 上次用的画质 */
  quality: QualitySettings | null;
  /** 上次用的鼠标模式；没有记录时使用自动模式 */
  mouse?: MouseMode | null;
  /** 操作这台电脑时互换物理 Ctrl 和 Command 键，默认关闭 */
  swapCtrlCommand?: boolean;
  /** 新建远程桌面时请求防窥。实际状态、是否允许和防窥方式仍由对方决定。 */
  autoPrivacy?: boolean;
  /** 新建远程桌面时请求静音对方的默认输出，不影响本机播放。 */
  autoHostMute?: boolean;
  /** 远程桌面的本地显示方式。默认适应窗口不记，原始大小是 100%。 */
  viewStyle?: { mode: "localFit" } | { mode: "native"; percent: number } | null;
  /** 用户在远程桌面会话中选择的虚拟屏设置，不是 Windows 读回的实际值。 */
  virtualDisplay?: VirtualDisplaySettings | null;
  virtualLayout?: VirtualMonitor[];
  /** 对方的端到端加密公钥（64 位十六进制，第一次连上时记下）：之后只认它 */
  hostKey: string | null;
}

/**
 * 重连凭证（与 airhand_proto::signal::ResumeToken 对应，16 个字节）：连上时得到，会话断了之后重连时原样带上。
 * 带凭证的重连不会被服务器当成猜控制码而限速；对方不在线时回答 hostOffline，对方回来时通知 onHostOnline
 */
export type ResumeToken = number[];

/** 一条服务器连接上已确认的设备状态。没有条目表示未知，不是离线。 */
export type DevicePresence = ReadonlyMap<string, boolean>;

export interface SessionInfo {
  sid: number;
  code: string;
  hostName: string;
  hostOs: string;
  /** 局域网直连不经过中转服务器，没有重连凭证。 */
  resume: ResumeToken | null;
  /** 对方的端到端加密公钥：记进我的设备，下次连时带上（ConnectOptions.hostKey） */
  hostKey: string;
  /** 安全码：对方托盘里显示的是同一个 */
  safety: string;
}

export interface ExtensionResolution { width: number; height: number }
export const EXTENSION_POSITIONS = ["left", "right", "above", "below"] as const;
export type ExtensionPosition = typeof EXTENSION_POSITIONS[number];

export type SessionMode =
  | { kind: "desktop" | "viewOnly" | "terminal" | "application" }
  | { kind: "extension"; size: ExtensionResolution; position: ExtensionPosition };

export interface VirtualDisplaySettings extends ExtensionResolution {
  /** 0 = match host, 1 = Windows recommended, otherwise a percentage. */
  scale: number;
  follow: boolean;
}

export interface VirtualDisplayStatus extends ExtensionResolution {
  settings: VirtualDisplaySettings;
  state: "prepared" | "applying" | "ready" | "deferred" | "failed" | "scaleFailed" | "shared";
  scale: number;
}

export interface VirtualMonitor {
  settings: VirtualDisplaySettings;
  position: ExtensionPosition;
}

export interface VirtualLayoutStatus {
  monitors: VirtualMonitor[];
  state: VirtualDisplayStatus["state"];
  actual: VirtualDisplayStatus[];
}

export type RoutePolicy = "auto" | "preferDirect" | "relayOnly";

/** 不把候选地址、端口或指纹送到界面。observed 是中转实际观测到的地址族位图。 */
export interface RouteStats {
  policy: RoutePolicy;
  state: "waiting" | "punching" | "punchFailed" | "handshakeFailed" | "measuring" | "relayFaster"
    | "direct" | "lost" | "relayOnly" | "noAnswer" | "unavailable" | "standby";
  round: number;
  localObserved: number | null;
  peerObserved: number | null;
  family: 4 | 6 | null;
  relayMs: number | null;
  directMs: number | null;
}

/**
 * 怎样连这台电脑（除了控制码），开始时的画质和声音。与 Rust 的 airhand_link::controller::ConnectOptions 对应，
 * 三种界面的 connect 都是这些字段加上控制码
 */
export interface ConnectOptions {
  mode: SessionMode;
  automatic?: boolean;
  failures?: number;
  route?: RoutePolicy;
  /** 重连凭证：之前连上时得到的，第一次连接时为 null */
  resume: ResumeToken | null;
  /** 之前记下的对方公钥：只认它（对不上是 hostKeyChanged） */
  hostKey: string | null;
  /** 配对码（对方要求配对时） */
  pairing: string | null;
  /** 开始时的画质：在端到端握手里交给对方，它一开始就按这个建编码器 */
  settings: QualitySettings;
  /** 开始时要不要声音（同上） */
  audio: boolean;
  /** 开始时看哪几个显示器（第 i 项是第 i 路画面）；不带、空的是只看主显示器（第一次连时还不知道对方有哪些显示器） */
  view?: StreamView[];
  /** 开始时要不要防窥模式：重连时带上现在的开关，对方的屏幕不会在重连的间隙里露出来；不带是不要 */
  privacy?: boolean;
}

export interface AvailableTerminal {
  number: number;
  token: string;
}

/** 终端的大小（字符数，airhand_proto::terminal::TermSize） */
export interface TermSize {
  cols: number;
  rows: number;
}

/**
 * 终端开不了的原因（airhand_proto::terminal::TermError）：unavailable = 对方开不了终端，noUser = 对方电脑没有人登录，
 * tooMany = 开的终端太多了，expired = 要接回的终端已经不在了，spawnFailed = 启动 shell 失败
 */
export type TermError = "unavailable" | "noUser" | "tooMany" | "expired" | "spawnFailed";

/**
 * 剪贴板里的文件的一项（airhand_proto::files::FileEntry）：公告里 path 只有一段（名称），列表里是相对被列的目录的几段。
 * 链接带着它指向的路径（分隔符是 /）
 */
export interface FileEntry {
  path: string[];
  kind: "file" | "dir" | "link";
  size: number;
  /** 修改时间（Unix 毫秒） */
  mtime: number | null;
  target?: string;
}

/** 剪贴板里的文件为什么传不了（airhand_proto::files::FileError） */
export type FileError =
  | "notFound"
  | "denied"
  | "changed"
  | "io"
  | "tooLarge"
  | "expired"
  | "invalid"
  | "busy"
  | "tooMany"
  | "closed";

/** 被控端的平台，与 airhand_proto::session::Platform 对应（对方的版本更新、报了这边不认识的平台时是 linux） */
export type Platform = "windows" | "mac" | "linux" | "android" | "ios";

/**
 * 被控端能不能接本机的麦克风（airhand_proto::session::MicState）：unsupported = 那个平台还不支持；
 * noDriver = Windows 缺驱动 usbip-win2，preparing = 正在准备设备。
 */
export type MicState =
  | "unsupported"
  | "ready"
  | "busy"
  | "failed"
  | "preparing"
  | "noDriver";

/**
 * 被控端的防窥模式（airhand_proto::session::PrivacyState）：unavailable = 对方的防窥方式不可用，
 * notAllowed = 对方的设置不允许，starting = 正在打开或等待普通桌面恢复，
 * screenOnly = 仅遮住桌面、本机键鼠仍可用，failed = 刚才没能打开（已恢复原样）。
 */
export type PrivacyState = "unavailable" | "notAllowed" | "off" | "starting" | "on" | "failed" | "screenOnly";
export type ExtensionState = "unavailable" | "off" | "starting" | "on" | "privacy" | "failed";

/**
 * 被控端能不能接本机的手柄（airhand_proto::session::GamepadSupport）：unsupported = 那个平台不支持（macOS），
 * noDriver = 缺驱动（Windows 没装 usbip-win2，Linux 没有 vhci-hcd / uinput），noPermission = Linux 上不能用 /dev/uinput，
 * failed = 插不上（下次用手柄时再试）。
 */
export type GamepadSupport = "unsupported" | "noDriver" | "noPermission" | "ready" | "failed";

/** 系统操作（手机的导航键等），与 airhand_proto::session::SystemAction 对应 */
export type SystemAction =
  | "back"
  | "home"
  | "recents"
  | "notifications"
  | "quickSettings"
  | "screenshot"
  | "lockScreen"
  | "powerMenu"
  | "volumeUp"
  | "volumeDown";

export type CameraState = "unsupported" | "available" | "ready" | "streaming" | "busy" | "noDriver" | "noPermission" | "failed";
/** 一笔是一条完整的折线。坐标相对单块显示器，两个轴分别为 0..65535。 */
export type Annotation =
  | { type: "stroke"; display: number; color: number; width: number; points: [number, number][] }
  | { type: "undo" | "clear" };

export type SessionEvent =
  | {
      type: "hello";
      hostname: string;
      os: string;
      version: string;
      displays: DisplayInfo[];
      shown: DisplayStream[];
      /** 对方最多能同时发几路画面（同时看几个显示器） */
      maxStreams: number;
      codecs: Codec[];
      platform: Platform;
      /** 能接收多点触摸（控制台用鼠标，不发触摸） */
      touch: boolean;
      /** 支持的系统操作 */
      actions: SystemAction[];
    }
  | { type: "displays"; displays: DisplayInfo[]; shown: DisplayStream[] }
  | { type: "applications"; state: ApplicationState; windows: AppWindow[]; firstSeq: number }
  | {
      type: "stats";
      fps: number;
      kbps: number;
      rttMs: number | null;
      /** 往返时延前后两次相差多少（平滑过），还没量过两次时为 null */
      jitterMs: number | null;
      /** 最近收到的画面里受丢包影响的占百分之几（等重传卡住过的，或者收到了却解不了、跳过的） */
      stallPct: number;
      width: number;
      height: number;
      frames: number;
      /** 被控端当前是否选用直连传输画面和声音，静止画面也会更新 */
      direct: boolean;
      route?: RouteStats;
    }
  /** 第 stream 路画面的编码器 */
  | { type: "encoder"; stream: number; codec: Codec; name: string; hardware: boolean; width: number; height: number }
  | { type: "notice"; notice: RemoteNotice }
  /** 被控端复制的文本，由 browser.ts 同步到本机剪贴板 */
  | { type: "clipboard"; text: string }
  /** 被控端能不能接本机的麦克风：会话开始时一次，之后有变化再来；对方的版本旧时没有。detail：出错时的技术信息 */
  | { type: "mic"; state: MicState; detail: string | null }
  | { type: "camera"; generation: number; state: CameraState }
  | { type: "hostMute"; on: boolean; failed: boolean }
  | { type: "annotation"; generation: number }
  | { type: "viewOnly"; on: boolean; locked: boolean }
  | { type: "virtualDisplay"; status: VirtualDisplayStatus | null }
  | { type: "virtualLayout"; status: VirtualLayoutStatus | null }
  /** 被控端的防窥模式：会话开始时一次，之后有变化再来；对方不支持（Linux、手机、版本旧）时没有。detail：没能打开的原因 */
  | { type: "privacy"; state: PrivacyState; detail: string | null }
  | { type: "extension"; state: ExtensionState; landscape?: boolean; shared?: boolean; position?: ExtensionPosition }
  /** 被控端能不能接本机的手柄：会话开始时一次，之后有变化再来；对方不能接（手机、版本旧）时没有。detail：出错时的技术信息 */
  | { type: "gamepad"; state: GamepadSupport; detail: string | null; xboxOne?: boolean }
  /** 游戏让第 pad 个手柄震动：大马达、小马达 0-255，照着震到下一次；都是 0 是停下 */
  | { type: "rumble"; pad: number; large: number; small: number }
  /** 被控端复制了文件：要内容时用 remoteList / remoteRead 取 */
  | { type: "clipboardFiles"; clip: number; items: FileEntry[] }
  /** 剪贴板里的文件传不了（被控端那边的、这边的）：哪个文件、为什么 */
  | { type: "fileError"; name: string; error: FileError }
  /** 新标签可以接回的终端，只包含属于本控制端且已断开的终端。 */
  | { type: "terminalAvailable"; terminals: AvailableTerminal[] }
  /**
   * 终端开好了 / 接回来了：token 是断线重连之后接回它用的，offset 是接下来的输出从第几个字节开始
   * （接回来的比要的晚：中间丢了一段）
   */
  | { type: "terminalOpened"; term: number; token: string; offset: number; number: number; replay: number }
  /** 终端的输出（解好的文字）。bytes：这些文字是几个字节，显示了就加到收到的位置上（确认、接回终端用） */
  | { type: "terminalOutput"; term: number; data: string; bytes: number }
  /** 终端里的程序退出了（输出都已经来了） */
  | { type: "terminalExited"; term: number; code: number | null }
  /** 终端开不了、接不回来 */
  | { type: "terminalFailed"; term: number; error: TermError; detail: string | null }
  | { type: "closed"; reason: Problem; recovery: CloseRecovery };

export type MouseButton = "left" | "right" | "middle" | "back" | "forward";

export type TouchPhase = "down" | "move" | "up" | "cancel";

/** 与 airhand_proto::session::InputEvent 对应（以 type 区分） */
export type InputEvent =
  /** 移到这个位置（0..1，相对第 stream 路画面；第 0 路不写） */
  | { type: "mouseMove"; x: number; y: number; stream?: number }
  /** 相对移动（被控端光标隐藏时，例如游戏里转视角）：鼠标的原始计数，约等于被控端的像素 */
  | { type: "mouseDelta"; dx: number; dy: number }
  | { type: "mouseButton"; button: MouseButton; down: boolean }
  | { type: "wheel"; dx: number; dy: number }
  /** capsLock：控制端在按键时读到的锁定状态，省略时只转发物理键 */
  | { type: "key"; code: string; down: boolean; capsLock?: boolean }
  | { type: "text"; text: string }
  /** 触摸点（只发给能接收触摸的被控端；控制台用鼠标，不发） */
  | { type: "touch"; id: number; phase: TouchPhase; x: number; y: number }
  | { type: "system"; action: SystemAction }
  | { type: "releaseAll" }
  /**
   * 第 pad 个手柄现在的样子（同 XInput 的 XINPUT_GAMEPAD）：buttons 是 XInput 的位，扳机 0-255，摇杆 -32768..32767、
   * Y 向上为正。是 0 的可以不写。只发给说了能接手柄的被控端（见 gamepad.ts）
   */
  | {
      type: "gamepad";
      pad: number;
      xboxOne?: boolean;
      buttons?: number;
      leftTrigger?: number;
      rightTrigger?: number;
      leftX?: number;
      leftY?: number;
      rightX?: number;
      rightY?: number;
    }
  /** 第 pad 个手柄拔掉了：被控端拔掉对应的虚拟手柄 */
  | { type: "gamepadRemoved"; pad: number };

/** 对会话的操作，与 airhand_link::controller::Command 对应（JSON 以 cmd 区分） */
export type Command =
  | { cmd: "input"; sid: number; events: InputEvent[] }
  | { cmd: "settings"; sid: number; settings: QualitySettings }
  /** 请被控端马上给第 stream 路画面编一个关键帧（不写是第 0 路） */
  | { cmd: "keyframe"; sid: number; stream?: number }
  | { cmd: "viewReady"; sid: number; shown: DisplayStream[] }
  | { cmd: "application"; sid: number; window: number | null; size?: [number, number] }
  /** 看被控端的哪几个显示器：第 i 项是第 i 路画面（多屏同时显示） */
  | { cmd: "view"; sid: number; streams: StreamView[] }
  /** 开启 / 关闭被控端的声音 */
  | { cmd: "audio"; sid: number; enabled: boolean }
  | { cmd: "hostMute"; sid: number; on: boolean }
  | { cmd: "annotate"; sid: number; generation: number; action: Annotation }
  | { cmd: "viewOnly"; sid: number; on: boolean }
  | { cmd: "orientExtension"; sid: number; landscape: boolean }
  | { cmd: "positionExtension"; sid: number; position: ExtensionPosition }
  | { cmd: "virtualDisplay"; sid: number; settings: VirtualDisplaySettings }
  | { cmd: "virtualLayout"; sid: number; monitors: VirtualMonitor[] }
  /** 打开 / 关闭本机的麦克风（打开之后 Worker 把编好的声音包发给控制端服务，见 media.ts 的 micMessage） */
  | { cmd: "mic"; sid: number; enabled: boolean }
  | { cmd: "camera"; sid: number; generation: number }
  /** 打开 / 关闭被控端的防窥模式，实际保护范围由对方的 privacy 状态说明 */
  | { cmd: "privacy"; sid: number; on: boolean }
  /** 把这里复制的文本发给被控端（网页版：浏览器自己读剪贴板） */
  | { cmd: "clipboard"; sid: number; text: string }
  /** 打开 / 关闭剪贴板同步 */
  | { cmd: "clipboardSync"; sid: number; enabled: boolean }
  /** 这里的剪贴板换成了文件以外的东西：之前公告的文件不再是最新的（网页版） */
  | { cmd: "clipboardCleared"; sid: number }
  /** 收到了第 seq 帧画面（累积确认；控制台的 Worker 收到画面时自己发，走二进制，见 ack.ts） */
  | { cmd: "ack"; sid: number; seq: number; stream?: number }
  | { cmd: "disconnect"; sid: number }
  /** 开一个终端（终端会话里，term 由这边分配：不叫 id，控制台的命令里 id 是请求的编号）；带着 resume 是接回断线前的那个（token 和收到了哪里） */
  | { cmd: "terminalOpen"; sid: number; term: number; size: TermSize; resume?: { token: string; offset: number } }
  /** 终端的输入（键盘、粘贴） */
  | { cmd: "terminalInput"; sid: number; term: number; data: string }
  | { cmd: "terminalResize"; sid: number; term: number; size: TermSize }
  /** 显示了到 offset 为止的输出（累积） */
  | { cmd: "terminalAck"; sid: number; term: number; offset: number }
  /** 关掉终端（结束里面的程序） */
  | { cmd: "terminalClose"; sid: number; term: number };

/** sid、画面通道和文件请求编号都只在这一条连接内唯一。 */
export type SessionLink = Pick<ConsoleLink,
  "view" | "connect" | "command" | "offerFiles" | "remoteList" | "remoteRead" | "remoteClose"
  | "serverStatus" | "onServerStatus" | "onHostOnline" | "watchDevices" | "lanTargets">;

export interface SessionTarget {
  server: string;
  link: SessionLink;
}

/** Rust 命令失败时返回的是 Problem；其它异常（例如前端自己抛出的）包装成 failed */
export function toProblem(e: unknown): Problem {
  if (typeof e === "object" && e !== null && typeof (e as { kind?: unknown }).kind === "string") return e as Problem;
  return { kind: "failed", detail: e instanceof Error ? e.message : String(e) };
}
