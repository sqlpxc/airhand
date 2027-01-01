import CoreGraphics
import Foundation
import Observation
import UIKit

struct VirtualDisplayStatus {
    let size: ExtensionResolution
    let scale: Int
    let state: String
    let width, height, actualScale: Int
    var editable: Bool { state != "shared" && state != "applying" }

    init?(_ v: JSON) {
        guard let settings = v.obj("settings"), let state = v.str("state") else { return nil }
        size = ExtensionResolution(width: settings.int("width") ?? 0, height: settings.int("height") ?? 0,
                                   follow: settings.bool("follow"))
        scale = settings.int("scale") ?? 0
        self.state = state
        width = v.int("width") ?? 0
        height = v.int("height") ?? 0
        actualScale = v.int("scale") ?? 0
    }
}

/// 远端光标：形状由被控端发来，位置由本机决定（触控板模式下本机画出来）
struct CursorState {
    var visible = true
    var image: CGImage? = nil
    var hotX = 0
    var hotY = 0
    var inFrame = false
}

/// 一个远程会话（看 / 操作一台设备）。连接、断线重连、等对方上线都在这里，界面只观察状态。
///
/// * 第一次连接失败（控制码不对、对方不在线、要配对码……）：`.failed`，回到首页显示原因；
/// * 连上之后断了：带着重连凭证自动重连（`.reconnecting`）；对方离线了就等它上线（`.waitingHost`）；
/// * 对方断开了我们 / 换了控制码：`.ended`，不再重连。
///
/// 和 Android 的 RemoteSession.kt 是同一套逻辑。
@Observable
final class RemoteSession {
    enum Phase: Equatable {
        case connecting, live, reconnecting(Problem), waitingHost(Problem?), failed(Problem), ended(Problem), closed

        var isActive: Bool {
            switch self {
            case .connecting, .live, .reconnecting, .waitingHost: return true
            default: return false
            }
        }

        /// 授权可能在第一条 Hello 之前就断了。这时还没有“我的设备”记录，重连也必须能取消。
        var isDialing: Bool {
            switch self {
            case .connecting, .reconnecting: return true
            default: return false
            }
        }
    }

    let code: String
    var server: String { client.address }
    var deviceId: String { deviceKey(server, code) }
    private(set) var phase: Phase = .connecting
    var hostName: String
    private(set) var hostOs: String
    private(set) var hello: HostHello?
    private(set) var displays: [DisplayInfo] = []
    private(set) var currentDisplay = -1
    @ObservationIgnored private var binding: Commands.DisplayStream?
    private(set) var extensionState: ExtensionState?
    private(set) var virtualDisplay: VirtualDisplayStatus?
    var extensionSize: ExtensionResolution? {
        if case .extensionDisplay(let size) = mode { return size }
        return nil
    }
    private(set) var extensionRotatable = false
    private(set) var extensionPositionSupported = false
    private(set) var extensionShared = false
    private(set) var encoder: EncoderInfo?
    private(set) var stats: Stats?
    /// 被控端的提示，按类别（capture / audio / permissions / other）各保留一条
    private(set) var notices: [String: Notice] = [:]
    private(set) var videoSize: CGSize?
    private(set) var audioOn: Bool
    private(set) var hostMute: Bool?
    private(set) var hostMuteFailed = false
    @ObservationIgnored private var hostMuteWanted = false
    private(set) var avSyncOn: Bool
    /// 锁定鼠标：一直只发移动了多少（被控端隐藏光标时会自动这样，这是手动打开的）
    var mouseLock = false
    private(set) var audioError: String?
    private(set) var quality: Quality
    private(set) var resolution: StreamResolution
    /// 安全码（连上之后才有）：对方屏幕上显示的是同一个
    private(set) var safety: String?
    /// 被控端能不能接本机的麦克风（ready / busy / noDriver ...），nil：不支持
    private(set) var micState: String?
    private(set) var micOn = false
    /// 对方的防窥模式（Hello 之后对方会说，之后有变化再说）。对方不支持（Linux、手机）、还没说、
    /// 重连的间隙里为 nil：不显示这个开关。整台被控端一个状态，别的控制端打开 / 关掉了这里也跟着变
    private(set) var privacyState: PrivacyState?
    /// 没能打开防窥的原因（英文技术信息，对方给的）
    private(set) var privacyDetail: String?
    /// 对方能不能接这里的手柄（Hello 之后对方会说，见 Gamepads.swift）。对方是手机、还没说、
    /// 重连的间隙里为 nil：不读手柄
    private(set) var gamepadState: GamepadSupport?
    /// 对方插不上虚拟手柄的原因（英文技术信息）
    private(set) var gamepadDetail: String?
    /// 把这里的手柄插到对方电脑上（开关，默认开）
    private(set) var gamepadEnabled = true
    private(set) var xboxOneAvailable = false
    private(set) var xboxOneEnabled = false
    /// 游戏让第 pad 个手柄震动（大、小马达 0-255；在会话的线程上）：界面交给 Gamepads
    @ObservationIgnored var onRumble: ((Int, Int, Int) -> Void)?
    /// 让对方释放了所有按键（对方也把手柄放回了原位）：界面让 Gamepads 重新发一遍手柄现在的样子
    @ObservationIgnored var onReleaseAll: (() -> Void)?
    /// 这里接着的手柄（会话界面建的，菜单里列出来）
    @ObservationIgnored weak var gamepads: Gamepads?
    /// 远端光标（UIKit 的画面直接观察，不经过 SwiftUI）
    @ObservationIgnored var onCursor: ((CursorState) -> Void)?
    @ObservationIgnored var onPhase: ((Phase) -> Void)?
    @ObservationIgnored private(set) var cursor = CursorState()

    /// 对方的平台：连上之后以对方报告的为准，之前按系统名称猜
    var os: OsKind {
        if let p = hello?.platform, p != .unknown { return p }
        return OsKind.of(hostOs)
    }

    /// 重连沿用当前模式；没有收到被控端的权限消息时不提供切换。
    private(set) var mode: SessionMode
    private(set) var viewOnlyLocked: Bool?
    private(set) var viewOnlyPending = false
    var viewOnly: Bool { mode == .viewOnly || os == .ios }
    var viewOnlyLabel: String {
        L.t(os == .ios ? "view_only_host" : viewOnlyLocked == true ? "view_only_locked" : "view_only")
    }

    @ObservationIgnored private weak var app: AppModel?
    @ObservationIgnored private let client: ControllerClient
    @ObservationIgnored private let saved: SavedDevice?
    @ObservationIgnored private var resume: String?
    @ObservationIgnored private var hostKey: String?
    @ObservationIgnored private var pairing: String?
    @ObservationIgnored private let connection: SessionConnection
    private var closed: Bool { connection.closed }
    @ObservationIgnored private var background = false
    /// 远程画面不在屏幕上（回到了首页）：降到 5 fps，声音照常
    @ObservationIgnored private var hidden = false
    @ObservationIgnored private var handle: Int64 = 0
    @ObservationIgnored private var sid: Int64 = -1
    @ObservationIgnored private var cursorSlots: [Int: CursorState] = [:]
    @ObservationIgnored let sync = AvSync()
    @ObservationIgnored private(set) var decoder: VideoDecoder!
    @ObservationIgnored private var audio: AudioPlayer?
    @ObservationIgnored private let audioLock = NSLock()
    @ObservationIgnored private var mic: MicCapture?
    @ObservationIgnored private var micRequest: UUID?
    @ObservationIgnored private var sender: InputSender!
    @ObservationIgnored private var sentSettings: Quality?
    @ObservationIgnored private var sentAudio = false
    /// 要防窥模式（开关）：重连时在连接选项里带上，对方就一直保持着。跟着对方说的状态变。只在主线程上用
    @ObservationIgnored private var privacyWanted = false
    @ObservationIgnored private var viewport: VideoFit.Viewport?
    @ObservationIgnored private var pendingViewport: VideoFit.Viewport?
    @ObservationIgnored private var viewportWork: DispatchWorkItem?
    @ObservationIgnored private var frameLimit: (Codec, Int)?
    @ObservationIgnored private var rivMask = VideoDecoder.rivMask
    @ObservationIgnored private var rivFailed = false
    @ObservationIgnored private var grantName = ""
    @ObservationIgnored private var grantOs = ""
    @ObservationIgnored var onClipboardFiles: ((Int64, [JSON]) -> Void)?

    init(app: AppModel, code: String, forgetKey: Bool, pairing: String?, mode: SessionMode) {
        self.mode = mode
        connection = SessionConnection(code: code)
        self.app = app
        let client = app.controller
        self.client = client
        self.code = code
        self.pairing = pairing
        saved = app.devices.get(deviceKey(client.address, code))
        resume = saved?.resume.isEmpty == false ? saved?.resume : nil
        hostKey = forgetKey ? nil : saved?.hostKey
        hostName = saved?.title ?? Code.format(code)
        hostOs = saved?.hostOs ?? ""
        audioOn = app.settings.audio
        avSyncOn = app.settings.avSync
        // 握手和 Hello 后使用同一套偏好，避免先按 H.264 启动再马上重建编解码器。
        let codec = Self.preferredCodec(local: VideoDecoder.decodable, preferred: Codec.fromWire(app.settings.codec))
        quality = Preset.of(app.settings.preset).quality(codec)
        resolution = app.settings.resolution
        decoder = VideoDecoder(sync: sync, requestKeyframe: { [weak self] in
            self?.command { Commands.keyframe($0) }
        }, onTooLarge: { [weak self] c, w, h in self?.onTooLarge(c, w, h) },
           onRivError: { [weak self] layer in self?.rivError(layer) })
        sender = InputSender { [weak self] events in
            guard let self, !self.viewOnly else { return }
            self.command { Commands.input($0, events) }
        }
        // 只在新建会话时读偏好。重连沿用这次连接的实际开关。
        if mode == .desktop {
            privacyWanted = saved?.autoPrivacy == true
            hostMuteWanted = saved?.autoHostMute == true
        }
    }

    func start() {
        let t = Thread { [weak self] in self?.run() }
        t.name = "airhand-session"
        t.qualityOfService = .userInteractive
        t.start()
    }

    // ───────────────────────────── 连接 ─────────────────────────────

    private func main(_ f: @escaping () -> Void) { DispatchQueue.main.async(execute: f) }

    private func setPhase(_ p: Phase) {
        main {
            guard self.phase != .closed || p == .closed else { return }
            self.phase = p
            self.onPhase?(p)
        }
    }

    private func run() {
        client.acquire(connection)
        defer {
            stopAudio()
            client.release(connection)
            if closed { setPhase(.closed) }
        }
        let pin = pairing
        pairing = nil
        connection.run(pairing: pin, phase: setPhase, command: connectCommand) { h, ok, s in
            onConnected(h, ok, s)
            guard let end = pump(h, s) else { return nil }
            sid = -1
            // 对方还没重新说它的防窥模式（要不要开着留着，重连时告诉它）
            main {
                self.stats = nil
                self.stopMic()
                self.hostMute = nil
                self.privacyState = nil
                self.extensionState = nil
                self.virtualDisplay = nil
                self.extensionRotatable = false
                self.extensionPositionSupported = false
                self.extensionShared = false
                self.privacyDetail = nil
            }
            decoder.resetStream()
            stopAudio()
            return end
        }
    }

    private func connectCommand(_ pairing: String?, _ failures: Int, _ automatic: Bool) -> JSON {
        // 重连沿用主线程上已确认的权限、扩展屏尺寸和防窥开关。
        let (settings, mode, privacy, audio, route, display) = DispatchQueue.main.sync {
            let settings = currentSettings()
            sentSettings = settings
            return (settings, self.mode, privacyWanted, audioOn && !background, app?.settings.route ?? .auto,
                    extensionSize == nil && currentDisplay >= 0 ? currentDisplay : nil)
        }
        sentAudio = audio
        return Commands.connect(code: code, resume: resume, settings: settings, mode: mode, hostKey: hostKey, pairing: pairing,
                                audio: audio, privacy: privacy, route: route, automatic: automatic, failures: failures,
                                display: display)
    }

    private func onConnected(_ h: Int64, _ ok: JSON, _ s: UInt32) {
        handle = h
        sid = Int64(s)
        cursorSlots.removeAll()
        resume = Resume.fromJson(ok.arr("resume")) ?? resume
        if let k = ok.str("hostKey"), !k.isEmpty { hostKey = k }
        let safety = ok.str("safety")
        grantName = ok.str("hostName") ?? ""
        grantOs = ok.str("hostOs") ?? ""
        main {
            self.safety = safety?.isEmpty == false ? safety : nil
            self.viewOnlyLocked = nil
            self.viewOnlyPending = false
            if !self.grantName.isEmpty, self.saved?.alias.isEmpty != false { self.hostName = self.grantName }
            if !self.grantOs.isEmpty { self.hostOs = self.grantOs }
            self.micState = nil
            self.micOn = false
            self.hostMute = nil
            self.hostMuteFailed = false
            // 防窥模式：对方在 Hello 之后重新说（要不要开着已经在握手里告诉它了）；手柄也是
            self.privacyState = nil
            self.extensionState = nil
            self.virtualDisplay = nil
            self.privacyDetail = nil
            self.gamepadState = nil
            self.xboxOneAvailable = false
            self.gamepadDetail = nil
        }
        if audioOn && !background { startAudio(tell: !sentAudio) } else if sentAudio { command { Commands.audio($0, false) } }
        if background { applyBackground() }
        Log.info("connected to \(code) (\(grantName), \(grantOs))")
    }

    private func onHello() {
        main { [grantName, grantOs, resume, hostKey] in
            guard let app = self.app, app.session === self else { return }
            app.devices.connected(server: self.server, code: self.code, name: grantName,
                                  os: grantOs, resume: resume ?? "", hostKey: hostKey)
        }
        setPhase(.live)
    }

    /// 读到 Rust 的 closed 事件；用户关闭时返回 nil。
    private func pump(_ h: Int64, _ s: UInt32) -> SessionFailure? {
        while !closed {
            if client.handle != h { return .bridgeLost(Problem(kind: "serverLost", detail: "connection restarted")) }
            switch Native.ctlPollSession(h, s, 250) {
            case .timeout: continue
            case .gone: return .bridgeLost(Problem(kind: "sessionEnded"))
            case .data(let b):
                if b.first == UInt8(ascii: "{") {
                    guard let e = Json.parse(b) else { continue }
                    if e.str("type") == "closed" { return .closed(e) }
                    handleEvent(e)
                } else {
                    handlePacket(h, s, b)
                }
            }
        }
        return nil
    }

    private func handlePacket(_ h: Int64, _ s: UInt32, _ b: Data) {
        b.withUnsafeBytes { raw in
            switch Media.kind(raw) {
            case Media.video:
                guard let v = Media.video(raw) else {
                    Native.ctlAck(h, s, Media.seq(raw))
                    return
                }
                let size = CGSize(width: v.width, height: v.height)
                if videoSizeCache != size {
                    videoSizeCache = size
                    main { self.videoSize = size }
                }
                decoder.submit(VideoPacket(seq: v.seq, key: v.key, codec: v.codec, width: v.width, height: v.height,
                                           ptsUs: v.captureUs, data: b, offset: Media.headerLen(raw)) {
                    Native.ctlAck(h, s, v.seq)
                })
            case Media.cursor:
                let c = Media.cursor(raw)
                var shape: CursorState?
                if let sh = c.shape {
                    if let img = Self.cursorImage(raw, sh.w, sh.h) {
                        shape = CursorState(visible: c.visible, image: img, hotX: sh.hx, hotY: sh.hy)
                        cursorSlots[c.slot] = shape
                    }
                } else if c.cached {
                    shape = cursorSlots[c.slot]
                }
                var next = shape ?? cursor
                next.visible = c.visible
                next.inFrame = c.inFrame
                cursor = next
                main { self.onCursor?(next) }
            case Media.audio:
                let hl = Media.headerLen(raw)
                let start = raw[1] & 1 != 0
                let pts = Int64(bitPattern: Media.u64(raw, 16))
                audioLock.lock()
                let a = audio
                audioLock.unlock()
                a?.submit(AudioPacket(start: start, ptsUs: pts, data: b.dropFirst(hl), arrivedNs: Clock.nowNs))
            default: break
            }
        }
    }

    @ObservationIgnored private var videoSizeCache: CGSize?

    private func installView(_ event: JSON, displays: [DisplayInfo], initial: Bool) {
        let next = Commands.shown(event)
        let changed = !initial && binding != next
        binding = next
        if changed {
            decoder.resetStream()
            videoSizeCache = nil
        }
        let (h, s) = (handle, sid)
        main {
            guard self.handle == h, self.sid == s else { return }
            if changed {
                self.sender.clear()
                self.videoSize = nil
            }
            self.displays = displays
            self.currentDisplay = next?.display ?? -1
            if let next { self.command { Commands.viewReady($0, next) } }
        }
    }

    private func handleEvent(_ e: JSON) {
        switch e.str("type") {
        case "hello":
            let codecs = e.strings("codecs").compactMap(Codec.fromWire)
            let h = HostHello(hostname: e.str("hostname") ?? "", os: e.str("os") ?? "", version: e.str("version") ?? "",
                              displays: DisplayInfo.parseList(e.arr("displays")),
                              codecs: codecs, platform: OsKind.fromWire(e.str("platform")), touch: e.bool("touch"),
                              actions: e.strings("actions").compactMap { SystemAction(rawValue: $0) })
            installView(e, displays: h.displays, initial: true)
            main {
                self.hello = h
                if !h.hostname.isEmpty, self.saved?.alias.isEmpty != false { self.hostName = h.hostname }
                let best = self.pickCodec(codecs)
                if self.quality.codec != best {
                    var q = self.quality
                    q.codec = best
                    self.setQuality(q)
                } else {
                    self.refreshSettings()
                }
            }
            onHello()
        case "viewOnly":
            let on = e.bool("on"), locked = e.bool("locked")
            main {
                guard self.mode == .desktop || self.mode == .viewOnly else { return }
                self.viewOnlyPending = false
                self.viewOnlyLocked = locked || self.os == .ios
                self.applyViewOnly(on || locked || self.os == .ios)
            }
        case "encoder":
            let info = EncoderInfo(codec: Codec.fromWire(e.str("codec")) ?? .h264, name: e.str("name") ?? "", hardware: e.bool("hardware"),
                                   width: e.int("width") ?? 0, height: e.int("height") ?? 0)
            main { self.encoder = info }
        case "displays":
            installView(e, displays: DisplayInfo.parseList(e.arr("displays")), initial: false)
            main {
                self.frameLimit = nil
                self.refreshSettings()
            }
        case "stats":
            let route = e.obj("route")
            let st = Stats(fps: e.dbl("fps") ?? 0, kbps: e.dbl("kbps") ?? 0, rttMs: e.dbl("rttMs"), width: e.int("width") ?? 0,
                           height: e.int("height") ?? 0, direct: e.bool("direct"), routeState: route?.str("state"),
                           directMs: route?.dbl("directMs"), relayMs: route?.dbl("relayMs"), family: route?.int("family"))
            main { self.stats = st }
        case "notice":
            guard let o = e.obj("notice") else { return }
            let n = Notice(kind: o.str("kind") ?? "", detail: o.str("detail"), screen: o.bool("screen"), input: o.bool("input"),
                           active: o.bool("active"))
            main {
                var m = self.notices
                switch n.kind {
                case "captureRecovered": m["capture"] = nil
                case "audioRecovered": m["audio"] = nil
                case "captureFailed": m["capture"] = n
                case "audioFailed": m["audio"] = n
                case "missingPermissions": m["permissions"] = (!n.screen && !n.input) ? nil : n
                // 对方 Mac 走 Wi-Fi、AWDL 开着：插上网线、暂停了 AWDL 时撤下
                case "awdl": m["awdl"] = n.active ? n : nil
                default: m[n.kind] = n
                }
                self.notices = m
            }
        case "clipboard":
            if let text = e.str("text"), !text.isEmpty {
                main {
                    guard !self.viewOnly else { return }
                    UIPasteboard.general.string = text
                    self.app?.show(L.t("clipboard_received"))
                }
            }
        case "clipboardFiles":
            let items = (e.arr("items") ?? []).compactMap { $0 as? JSON }
            let clip = e.int("clip") ?? 0
            guard handle != 0, sid >= 0, !items.isEmpty else { return }
            let r = Json.parse(Native.ctlCall(handle, Json.string(["cmd": "remoteFiles", "sid": sid, "clip": clip])))
            if let key = (r?["ok"] as? NSNumber)?.int64Value {
                main { if !self.viewOnly { ClipFiles.received(key: key, items: items) } }
            }
        case "fileError":
            Log.warn("a clipboard file couldn't be transferred: \(e.str("name") ?? "") (\(e.str("error") ?? ""))")
        case "mic":
            let state = e.str("state")
            main {
                guard !self.viewOnly else { return }
                self.micState = state
                if state != "ready" && state != "preparing" && self.micOn { self.setMic(false) }
            }
        case "virtualDisplay":
            let status = e.obj("status").flatMap(VirtualDisplayStatus.init)
            main { if !self.viewOnly { self.virtualDisplay = status } }
        case "extension":
            let state = ExtensionState.fromWire(e.str("state"))
            let wide = e["landscape"] as? Bool
            let shared = e.bool("shared")
            let position = e.str("position").flatMap(ExtensionPosition.init(rawValue:))
            main {
                guard let size = self.extensionSize else { return }
                self.extensionState = state
                self.extensionShared = shared
                self.extensionRotatable = wide != nil && !shared
                self.extensionPositionSupported = position != nil
                self.mode = .extensionDisplay(size.confirmed(state, wide: wide, position: position))
            }
        case "hostMute":
            let on = e.bool("on"), failed = e.bool("failed")
            main {
                guard !self.viewOnly else { return }
                let first = self.hostMute == nil
                self.hostMute = on
                self.hostMuteFailed = failed
                if first && self.hostMuteWanted && !on { self.setHostMute(true) }
                else { self.hostMuteWanted = on }
            }
        case "privacy":
            let state = PrivacyState.fromWire(e.str("state"))
            let detail = e.str("detail")
            main {
                guard !self.viewOnly, self.extensionSize == nil else { return }
                let was = self.privacyState
                let previousDetail = self.privacyDetail
                let requested = was == nil && self.privacyWanted
                // 开关跟着对方说的变：别的控制端打开 / 关掉了、没能打开，都以对方的为准
                self.privacyWanted = state.active
                self.privacyState = state
                self.privacyDetail = detail
                if state == .screenOnly, was != state { self.app?.show(L.t("privacy_screen_only")) }
                if requested, state == .notAllowed { self.app?.show(L.t("privacy_not_allowed")) }
                if requested, state == .off { self.app?.show(L.t("privacy_not_started")) }
                // 没能打开（Windows 换虚拟显示器要几秒，用户可能已经关了菜单）：提示一下
                if state == .failed, was != .failed { self.app?.show(L.t("privacy_failed", detail ?? "—")) }
                // 自动开启或重连时尝试过才带原因，单纯缺权限或驱动不打扰。
                if state == .unavailable, requested || detail != nil, was != state || previousDetail != detail {
                    self.app?.show(L.t(self.os == .mac ? "privacy_unavailable_mac" : "privacy_unavailable"))
                }
            }
        case "gamepad":
            let state = GamepadSupport.fromWire(e.str("state"))
            let xboxOne = e.bool("xboxOne")
            let detail = e.str("detail")
            main {
                guard !self.viewOnly else { return }
                self.xboxOneAvailable = xboxOne
                if !xboxOne { self.xboxOneEnabled = false }
                self.gamepadDetail = detail
                self.gamepadState = state
            }
        case "rumble":
            guard !viewOnly else { return }
            onRumble?(e.int("pad") ?? 0, e.int("large") ?? 0, e.int("small") ?? 0)
        default: break
        }
    }

    // ───────────────────────────── 画质 ─────────────────────────────

    private func currentSettings() -> Quality {
        var q = quality
        q.rivVideoMask = q.codec == .riv ? rivMask : 0
        q.maxShort = decodableMaxShort(q)
        if background { q.fps = 2 } else if hidden { q.fps = min(q.fps, 5) }
        return q
    }

    private func decodableMaxShort(_ q: Quality) -> Int {
        var s = resolution.cap(q.maxShort)
        if let d = displays.first(where: { $0.index == currentDisplay }), let viewport {
            s = viewport.limit(d.width, d.height, cap: s, auto: resolution == .auto && extensionSize == nil)
        }
        if let (c, limit) = frameLimit, c == q.codec { s = VideoFit.stricter(s, limit) }
        return s
    }

    private func onTooLarge(_ c: Codec, _ w: Int, _ h: Int) {
        main {
            let short = min(w, h)
            let limit = short > 1440 ? 1440 : (short > 1080 ? 1080 : 720)
            self.frameLimit = (c, limit)
            Log.info("\(w)x\(h) doesn't fit the \(c.label) decoder, asking for a short side of at most \(limit)")
            self.refreshSettings()
        }
    }

    private func refreshSettings() {
        if currentSettings() != sentSettings { sendSettings() }
    }

    private func sendSettings() {
        let s = currentSettings()
        if sendCommand({ Commands.settings($0, s) }) { sentSettings = s }
    }

    // ───────────────────────────── 命令 ─────────────────────────────

    /// 给当前会话发命令。没连上时丢掉
    func command(_ make: @escaping (UInt32) -> JSON) {
        _ = sendCommand(make)
    }

    private func sendCommand(_ make: (UInt32) -> JSON) -> Bool {
        let h = handle
        let s = sid
        guard h != 0, s >= 0, !closed else { return false }
        let cmd = make(UInt32(s))
        let r = Native.ctlCall(h, Json.string(cmd))
        if r.contains("\"err\"") {
            Log.warn("\(cmd.str("cmd") ?? "?") failed: \(r)")
            return false
        }
        return true
    }

    /// 输入事件（触控、键盘）。`now=false` 的会和后面的鼠标移动合并
    func input(_ events: [JSON], now: Bool = true) {
        guard !viewOnly, phase == .live, extensionSize == nil || extensionState == .on else { return }
        sender.send(events, now: now)
        if events.contains(where: { $0.str("type") == "releaseAll" }) { onReleaseAll?() }
    }

    /// 这里的手柄的输入（Gamepads 拼好的）。`now=false` 的和后面的合并
    func gamepad(_ events: [JSON], now: Bool) {
        guard !viewOnly, phase == .live, gamepadEnabled else { return }
        guard xboxOneAvailable && xboxOneEnabled else { sender.send(events, now: now); return }
        var tagged = events
        for i in tagged.indices where tagged[i].str("type") == "gamepad" {
            tagged[i]["xboxOne"] = true
        }
        sender.send(tagged, now: now)
    }

    func setXboxOne(_ on: Bool) {
        guard !viewOnly, gamepadEnabled, xboxOneAvailable, xboxOneEnabled != on else { return }
        xboxOneEnabled = on
        gamepads?.resync()
    }

    /// 把这里的手柄插到对方电脑上（开关）：关掉时对方拔掉它们
    func setGamepadEnabled(_ on: Bool) {
        guard !viewOnly, on != gamepadEnabled else { return }
        if !on, phase == .live, gamepadState != nil {
            sender.send((0..<Gamepads.maxPads).map { Input.gamepadRemoved($0) }, now: true)
        }
        gamepadEnabled = on
    }

    func setQuality(_ q: Quality) {
        quality = q
        sendSettings()
    }

    func setPreset(_ preset: Preset) {
        resolution = preset.resolution
        setQuality(preset.quality(quality.codec))
    }

    func setResolution(_ choice: StreamResolution) {
        resolution = choice
        refreshSettings()
    }

    /// Use the first layout immediately. Rotation, split view and pinch zoom
    /// share one settling timer so an intermediate layout cannot reset zoom.
    func setViewport(_ next: VideoFit.Viewport) {
        guard next.size.width > 0, next.size.height > 0, next != pendingViewport else { return }
        pendingViewport = next
        viewportWork?.cancel()
        if viewport == nil {
            viewport = next
            refreshSettings()
            return
        }
        let w = DispatchWorkItem { [weak self] in
            self?.viewport = next
            self?.refreshSettings()
        }
        viewportWork = w
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4, execute: w)
    }

    /// 双方支持的格式，按自动选择的优先级排列。
    var usableCodecs: [Codec] { Codec.priority.filter { (hello?.codecs ?? []).contains($0) && VideoDecoder.decodable.contains($0) } }

    private func pickCodec(_ host: [Codec]) -> Codec {
        let local = VideoDecoder.decodable.filter { !rivFailed || $0 != .riv }
        return Self.preferredCodec(local: local, host: host, preferred: Codec.fromWire(app?.settings.codec))
    }

    private func rivError(_ layer: Codec?) {
        main {
            guard self.quality.codec == .riv else { return }
            if let layer {
                self.rivMask &= ~layer.rivBit
            } else {
                self.rivFailed = true
                self.quality.codec = self.pickCodec(self.hello?.codecs ?? Codec.priority)
            }
            self.refreshSettings()
            self.command { Commands.keyframe($0) }
        }
    }

    static func preferredCodec(local: [Codec], host: [Codec] = Codec.priority, preferred: Codec?) -> Codec {
        if let preferred, local.contains(preferred), host.contains(preferred) { return preferred }
        return Codec.priority.first { local.contains($0) && host.contains($0) } ?? .h264
    }

    /// 选编码格式（nil = 自动）：记进设置，以后的会话也用它
    func setCodec(_ c: Codec?) {
        app?.settings.codec = c?.wire ?? ""
        if c == .riv || c == nil {
            rivFailed = false
            rivMask = VideoDecoder.rivMask
            decoder.retryRiv()
        }
        guard let host = hello?.codecs else { return }
        let next = pickCodec(host)
        if quality.codec != next {
            var q = quality
            q.codec = next
            setQuality(q)
        } else {
            refreshSettings()
        }
    }

    func setExtensionOrientation(_ mode: ExtensionOrientation) {
        guard extensionRotatable, extensionState == .on, var size = extensionSize else { return }
        size.follow = mode == .follow
        self.mode = .extensionDisplay(size)
        if mode != .follow { orientExtension(mode == .landscape) }
    }

    func setExtensionPosition(_ position: ExtensionPosition) {
        guard phase == .live, extensionPositionSupported, !extensionShared, extensionState == .on,
              let size = extensionSize, size.position != position else { return }
        command { Commands.positionExtension($0, position) }
    }

    func configureVirtualDisplay(_ size: ExtensionResolution, scale: Int) {
        guard !viewOnly, phase == .live, virtualDisplay?.editable == true,
              size == ExtensionResolution(width: 0, height: 0) || (extensionSize == nil && size.valid) else { return }
        command { Commands.virtualDisplay($0, size, scale) }
    }

    func orientExtension(_ wide: Bool) {
        guard phase == .live, extensionRotatable, extensionState == .on,
              let size = extensionSize, size.landscape != wide else { return }
        command { Commands.orientExtension($0, wide) }
    }

    func selectDisplay(_ index: Int) {
        guard extensionSize == nil else { return }
        command { Commands.view($0, index) }
    }

    func setViewOnly(_ on: Bool) {
        guard phase == .live, sid >= 0, !closed, mode == .desktop || mode == .viewOnly, os != .ios,
              viewOnlyLocked == false, !viewOnlyPending, on != viewOnly else { return }
        viewOnlyPending = true
        // 先停止操作，恢复控制必须等对方确认。
        if on { applyViewOnly(true) }
        command { Commands.viewOnly($0, on) }
    }

    private func applyViewOnly(_ on: Bool) {
        mode = on ? .viewOnly : .desktop
        guard on else { return }
        sender.clear()
        mouseLock = false
        stopMic()
        micState = nil
        hostMute = nil
        hostMuteWanted = false
        privacyState = nil
        privacyWanted = false
        virtualDisplay = nil
        gamepadState = nil
        xboxOneAvailable = false
    }

    func setHostMute(_ on: Bool) {
        guard !viewOnly, hostMute != nil else { return }
        hostMuteWanted = on
        command { Commands.hostMute($0, on) }
    }

    func setAudio(_ on: Bool) {
        audioOn = on
        if on { startAudio() } else { stopAudio() }
    }

    func setAvSync(_ on: Bool) {
        avSyncOn = on
        app?.settings.avSync = on
        audioLock.lock()
        sync.setEnabled(on && audio != nil)
        audioLock.unlock()
        decoder.refreshTiming()
    }

    private func startAudio(tell: Bool = true) {
        audioLock.lock()
        guard !closed, !background, audioOn else { audioLock.unlock(); return }
        if audio == nil {
            let token = sync.reset()
            do {
                let player = try AudioPlayer(sync: sync, token: token) { [weak self] player, error in
                    // 引擎启停和换设备的结果异步回到主线程，忽略重连前的旧播放器。
                    guard let self, self.audioLock.withLock({ self.audio === player }) else { return }
                    self.audioError = error
                }
                audio = player
                sync.setEnabled(avSyncOn)
                AudioIO.shared.start(player)
            } catch {
                // 初始化失败不能同步回调再取 audioLock，否则连收画面的线程也会卡住。
                sync.setEnabled(false)
                audioLock.unlock()
                decoder.refreshTiming()
                main { self.audioError = String(describing: error) }
                command { Commands.audio($0, false) }
                return
            }
        }
        audioLock.unlock()
        if tell { command { Commands.audio($0, true) } }
    }

    private func stopAudio() {
        command { Commands.audio($0, false) }
        audioLock.lock()
        audio?.release()
        audio = nil
        _ = sync.reset()
        sync.setEnabled(false)
        audioLock.unlock()
        decoder.refreshTiming()
        main {
            if self.audioLock.withLock({ self.audio == nil }) { self.audioError = nil }
        }
    }

    // ── 麦克风 ──

    /// 打开 / 关闭本机麦克风（转发给被控端，它那边的程序当作一个麦克风用）
    func setMic(_ on: Bool) {
        if on && viewOnly { return }
        if on == micOn { return }
        if on {
            guard micState == "ready" else {
                app?.show(L.t(micState == "busy" ? "mic_busy" : "mic_unavailable"))
                return
            }
            let request = UUID()
            micRequest = request
            MicCapture.requestPermission { [weak self] granted in
                guard let self, self.micRequest == request else { return }
                self.micRequest = nil
                guard !self.closed, !self.background, !self.viewOnly, self.phase == .live, self.micState == "ready" else { return }
                guard granted else {
                    self.app?.show(L.t("mic_denied"))
                    return
                }
                let h = self.handle
                let s = self.sid
                guard h != 0, s >= 0 else { return }
                self.command { Commands.mic($0, true) }
                let m = MicCapture(onFailure: { [weak self] capture in
                    guard let self, self.mic === capture else { return }
                    self.stopMic()
                    self.app?.show(L.t("mic_unavailable"))
                }) { packet in Native.ctlMic(h, UInt32(s), packet) }
                do {
                    try m.start()
                    self.mic = m
                    self.micOn = true
                    self.app?.show(L.t("mic_on_toast"))
                } catch {
                    Log.warn("can't start the microphone: \(error)")
                    self.command { Commands.mic($0, false) }
                    self.app?.show(L.t("mic_unavailable"))
                }
            }
        } else {
            stopMic()
        }
    }

    private func stopMic() {
        micRequest = nil
        let m = mic
        mic = nil
        m?.stop()
        if micOn || m != nil { command { Commands.mic($0, false) } }
        micOn = false
    }

    // ── 防窥模式 ──

    /// 打开 / 关闭对方的防窥模式。实际保护范围由对方的 privacy 状态说明。
    /// 先显示成正在打开 / 已关闭，对方换好了再说（Windows 换成虚拟显示器要几秒）。对方还没说它的状态时只记下来
    func setPrivacy(_ on: Bool) {
        guard !viewOnly, extensionSize == nil else { return }
        if let s = privacyState, !s.usable { return }
        privacyWanted = on
        guard privacyState != nil, handle != 0, sid >= 0, !closed else { return }
        command { Commands.privacy($0, on) }
        privacyDetail = nil
        privacyState = on ? .starting : .off
    }

    // ── 其他 ──

    /// 系统操作（只有对方在 Hello 里列出的才发）
    func system(_ a: SystemAction) {
        if hello?.actions.contains(a) == true { input([Input.system(a)]) }
    }

    func sendClipboard(_ text: String) {
        if !viewOnly, !text.isEmpty { command { Commands.clipboard($0, text) } }
    }

    /// 以键盘输入的方式把文本打到对方当前的输入框里
    func typeText(_ text: String) {
        var rest = Substring(text)
        while !rest.isEmpty {
            let chunk = rest.prefix(512)
            input([Input.text(String(chunk))])
            rest = rest.dropFirst(chunk.count)
        }
    }

    /// 把本机的文件放进对方的剪贴板（对方粘贴时才传）。文件描述符不管成不成都归这里：
    /// 交给 Rust 就由 Rust 关（出错时也是），没连着时在这里关
    func offerFiles(_ files: [JSON]) -> Bool {
        let h = handle
        let s = sid
        guard !viewOnly, h != 0, s >= 0, !closed else {
            for f in files { if let fd = f.int("fd") { Darwin.close(Int32(fd)) } }
            return false
        }
        let r = Native.ctlCall(h, Json.string(["cmd": "offerFiles", "sid": s, "files": files]))
        return !r.contains("\"err\"")
    }

    func retryNow() { connection.retryNow() }

    func setHidden(_ h: Bool) {
        if hidden == h { return }
        hidden = h
        sendSettings()
    }

    /// 画面不在屏幕上（应用切到后台）：降到很低的帧率，回来时恢复
    func setBackground(_ bg: Bool) {
        if background == bg { return }
        background = bg
        applyBackground()
    }

    private func applyBackground() {
        sendSettings()
        if background {
            stopAudio()
            stopMic()
        } else if audioOn {
            startAudio()
        }
        // 回到前台：系统可能已经让解码器失效了，从关键帧重新开始
        if !background { decoder.restart() }
    }

    func close() {
        if closed { return }
        connection.cancel()
        stopMic()
        stopAudio()
        decoder.release()
        if case .failed = phase {} else { phase = .closed }
    }

    /// 光标形状：头后面的 RGBA（非预乘）→ CGImage
    static func cursorImage(_ b: UnsafeRawBufferPointer, _ w: Int, _ h: Int) -> CGImage? {
        let o = Media.headerLen(b)
        guard w > 0, h > 0, w <= 256, h <= 256, b.count >= o + w * h * 4 else { return nil }
        let data = Data(bytes: b.baseAddress!.advanced(by: o), count: w * h * 4)
        guard let provider = CGDataProvider(data: data as CFData) else { return nil }
        return CGImage(width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: w * 4,
                       space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.last.rawValue),
                       provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent)
    }
}

/// 向对方要多大的画面（被控端只认“短边上限”），和 Android 的 VideoFit 一样
enum VideoFit {
    struct Viewport: Equatable {
        let size: CGSize
        let zoom: CGFloat

        func limit(_ srcW: Int, _ srcH: Int, cap: Int, auto: Bool) -> Int {
            let short = min(srcW, srcH)
            guard short > 0, size.width > 0, size.height > 0 else { return cap }
            if zoom > 1 {
                let need = VideoFit.zoomMaxShort(srcW, srcH, size.width * zoom, size.height * zoom)
                return auto && cap == 0 ? need : VideoFit.looser(cap, need)
            }
            let scale = min(size.width / CGFloat(srcW), size.height / CGFloat(srcH))
            guard auto, scale < 1 else { return cap }
            return VideoFit.stricter(cap, max(360, Int(CGFloat(short) * scale + 1e-6)))
        }
    }

    static let zoomSteps = [720, 1080, 1440, 2160]

    /// 双指放大之后要的短边上限（按档位往上取，够到对方屏幕的短边就是原始分辨率 0）
    static func zoomMaxShort(_ srcW: Int, _ srcH: Int, _ shownW: CGFloat, _ shownH: CGFloat) -> Int {
        let short = min(srcW, srcH)
        guard short > 0, shownW > 0, shownH > 0 else { return 0 }
        let need = CGFloat(short) * min(shownW / CGFloat(srcW), shownH / CGFloat(srcH)) / 1.04
        guard let step = zoomSteps.first(where: { CGFloat($0) >= need }) else { return 0 }
        return step >= short ? 0 : step
    }

    static func stricter(_ a: Int, _ b: Int) -> Int { a == 0 ? b : (b == 0 ? a : min(a, b)) }
    static func looser(_ a: Int, _ b: Int) -> Int { (a == 0 || b == 0) ? 0 : max(a, b) }
}
