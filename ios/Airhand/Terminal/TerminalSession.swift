import Foundation
import Observation
import UIKit

/// 远程终端（终端会话，见 Rust 的 `airhand_proto::terminal`）：不传画面，在对方电脑上开一个终端，用 xterm.js 显示
/// （TerminalWebView）。和桌面控制台的 `client/src/lib/terminal.ts`、Android 的 TerminalSession.kt 是同一套做法。
///
/// * 连接、断线重连、等对方上线和 RemoteSession 一样（重连凭证、配对码），只是连接选项里带着 `terminal`：
///   对方不采集画面。第一次就没连上（控制码不对、要配对码、对方没开远程终端……）是 `.failed`，回到首页说明原因；
/// * 会话断了（网络断了）对方把终端留着（最多 30 分钟）、里面的程序照常运行；重连之后带着对方给的凭证（token）和
///   收到了哪里再开，就接回原来的终端，断开期间的输出补上；
/// * 流量控制：页面里的 xterm 处理完一段输出才确认（terminalAck）。对方发出去、没确认的输出有上限，
///   `cat` 大文件时输出不会在中间越积越多，Ctrl+C 也马上起作用。
///
/// 连接在自己的线程上；终端的状态（开着第几个、收到了哪里……）都在主线程上改，和页面的消息一个顺序。
/// 同一时间一个终端会话（和远程画面的会话互不影响），属于整个应用：离开终端界面再回来还是它。
@Observable
final class TerminalSession {
    /// 终端现在怎么样（会话连着的时候）：正在开 / 接回、开着、里面的程序退出了、开不了
    enum TermState { case opening, open, exited, failed }

    /// 开不了的原因（Rust 的 `TermError`：unavailable / noUser / tooMany / expired / spawnFailed）和技术信息
    struct TermError: Equatable {
        var error: String
        var detail: String?
    }

    /// 页面上的手势，界面来处理
    enum Gesture { case tap, longPress, bell }

    let code: String
    private(set) var phase: RemoteSession.Phase = .connecting
    private(set) var hostName: String
    private(set) var hostOs: String
    /// 对方报告的平台（Hello 之后才有）
    private(set) var platform: OsKind = .unknown
    /// 往返时延（输入、输出都走控制通道）
    private(set) var rttMs: Double?
    /// 安全码（连上之后才有）：对方屏幕上显示的是同一个
    private(set) var safety: String?
    private(set) var termState: TermState = .opening
    /// 里面的程序的退出码（`.exited`，不知道时为 nil）
    private(set) var exitCode: Int?
    private(set) var termError: TermError?
    private(set) var fontSize: Int
    /// 显示终端的页面：会话一开始就建好，界面只是把它放进来。页面的进程没了时换一个新的（`pageGone`），界面跟着换
    private(set) var web: TerminalWebView

    @ObservationIgnored var onPhase: ((RemoteSession.Phase) -> Void)?
    @ObservationIgnored var onGesture: ((Gesture) -> Void)?

    /// 对方的平台：连上之后以对方报告的为准，之前按系统名称猜
    var os: OsKind { platform != .unknown ? platform : OsKind.of(hostOs) }

    @ObservationIgnored private weak var app: AppModel?
    @ObservationIgnored private let client: ControllerClient
    @ObservationIgnored private let saved: SavedDevice?
    @ObservationIgnored private var resume: String?
    @ObservationIgnored private var hostKey: String?
    @ObservationIgnored private var pairing: String?
    @ObservationIgnored private let wake = NSCondition()
    @ObservationIgnored private var woken = false
    @ObservationIgnored private var closed = false
    @ObservationIgnored private var connectedOnce = false
    @ObservationIgnored private var handle: Int64 = 0
    @ObservationIgnored private var sid: Int64 = -1
    @ObservationIgnored private var handlerIds: [UUID] = []

    // ── 终端的状态（主线程）──

    /// 这个会话里的终端的编号（每开一次、接回一次加一）
    @ObservationIgnored private var termId = 0
    /// 接回终端用的凭证（对方开好时给的）
    @ObservationIgnored private var token: String?
    /// 交给页面的输出到了哪里（下一个字节的位置）：接回终端时从这里接着要
    @ObservationIgnored private var received: Int64 = 0
    /// 页面量出来的终端大小（字符数），还没量时是 0
    @ObservationIgnored private var cols = 0
    @ObservationIgnored private var rows = 0
    @ObservationIgnored private var openTimeout: DispatchWorkItem?
    /// 软键盘挡住了页面底下多高（点）
    @ObservationIgnored private var inset = 0
    /// 新的页面量出大小之后让程序重画（`pageGone`）
    @ObservationIgnored private var redraw = false

    /// 终端会话用不上画质，Rust 那边要一个：按默认的
    private static let settings = Quality(fps: 30, kbps: 4000, maxShort: 1080, adaptive: true, codec: .h264)
    /// 一次最多粘贴这么多（和桌面一样）
    static let maxPaste = 512 * 1024
    /// 一条输入最多这么多个字（长的粘贴分几条发）
    private static let inputChunk = 16 * 1024
    /// "复制文字"最多拿最近这么多行
    private static let copyLines = 2000
    static let fontRange = 8...28

    init(app: AppModel, code: String, pairing: String?) {
        self.app = app
        self.client = app.controller
        self.code = code
        self.pairing = pairing
        saved = app.devices.get(code)
        resume = saved?.resume.isEmpty == false ? saved?.resume : nil
        hostKey = saved?.hostKey
        hostName = saved?.title ?? Code.format(code)
        hostOs = saved?.hostOs ?? ""
        let font = min(max(app.settings.terminalFont, Self.fontRange.lowerBound), Self.fontRange.upperBound)
        fontSize = font
        web = TerminalWebView(fontSize: font)
        wire(web)
    }

    private func wire(_ w: TerminalWebView) {
        w.onMessage = { [weak self] m in self?.pageMessage(m) }
        w.onGone = { [weak self] in self?.pageGone() }
    }

    func start() {
        handlerIds.append(client.onHostOnline { [weak self] c in if c == self?.code { self?.signal() } })
        var was: ServerState?
        handlerIds.append(client.onServer { [weak self] s in
            if s.isConnected, was?.isConnected != true { self?.signal() }
            was = s
        })
        let t = Thread { [weak self] in self?.run() }
        t.name = "airhand-terminal"
        t.qualityOfService = .userInteractive
        t.start()
    }

    // ───────────────────────────── 连接 ─────────────────────────────

    private func signal() {
        wake.lock()
        woken = true
        wake.broadcast()
        wake.unlock()
    }

    private func sleep(_ seconds: Double) {
        wake.lock()
        if !woken && !closed { _ = wake.wait(until: Date().addingTimeInterval(seconds)) }
        woken = false
        wake.unlock()
    }

    /// 在主线程上改终端的状态（会话关了就不改了）
    private func ui(_ f: @escaping () -> Void) {
        DispatchQueue.main.async { if !self.closed { f() } }
    }

    private func setPhase(_ p: RemoteSession.Phase) {
        DispatchQueue.main.async {
            guard self.phase != .closed || p == .closed else { return }
            self.phase = p
            self.onPhase?(p)
        }
    }

    private func run() {
        client.acquire()
        defer {
            client.release()
            if closed { setPhase(.closed) }
        }
        var attempts = 0
        while !closed {
            if let p = waitServer(connectedOnce ? .infinity : 12) {
                setPhase(.failed(p))
                break
            }
            if closed { break }
            let h = client.handle
            // 终端会话用不上画质和声音（对方不采集画面）
            let cmd = Commands.connect(code: code, resume: resume, settings: Self.settings, hostKey: hostKey, pairing: pairing,
                                       audio: false, terminal: true)
            let r = Json.parse(Native.ctlCall(h, Json.string(cmd))) ?? ["err": ["kind": "failed", "detail": "bad reply"]]
            if closed {
                if let ok = r.obj("ok"), let s = ok.int("sid") { _ = Native.ctlCall(h, Json.string(Commands.disconnect(UInt32(s)))) }
                break
            }
            if let ok = r.obj("ok"), let s = ok.int("sid") {
                attempts = 0
                onConnected(h, ok, UInt32(s))
                guard let end = pump(h, UInt32(s)) else { break }
                sid = -1
                DispatchQueue.main.async { self.rttMs = nil }
                if closed { break }
                if !end.retry {
                    // 对方断开了我们、换了控制码：终端也结束了，凭证不再有用
                    if end.problem.kind == "kicked" || end.problem.kind == "codeChanged" {
                        resume = nil
                        ui { self.token = nil }
                    }
                    setPhase(.ended(end.problem))
                    break
                }
                setPhase(.reconnecting(end.problem))
                sleep(0.8)
                continue
            }
            let p = Problem.parse(r.obj("err"))
            attempts += 1
            switch p.kind {
            // 和远程画面一样：带着凭证而对方不在线时等它上线
            case "hostOffline":
                setPhase(.waitingHost(p))
                sleep(60)
            // 重连凭证作废了：还没连上过就丢掉凭证、用控制码直接连；连上过就不再自动重连
            case "kicked":
                let retryPlain = resume != nil && !connectedOnce
                resume = nil
                if retryPlain { continue }
                setPhase(connectedOnce ? .ended(p) : .failed(p))
                return
            case "notConnected", "serverTimeout", "serverLost":
                if !connectedOnce && attempts >= 3 {
                    setPhase(.failed(p))
                    return
                }
                if connectedOnce { setPhase(.reconnecting(p)) }
                sleep(1.6)
            default:
                setPhase(connectedOnce ? .ended(p) : .failed(p))
                return
            }
        }
    }

    /// 等到连上服务器。返回 nil 表示连上了；第一次连接时等不到就返回原因（和 RemoteSession 一样）
    private func waitServer(_ limit: Double) -> Problem? {
        let start = Date()
        while !closed {
            switch client.state {
            case .connected:
                if client.handle != 0 { return nil }
            case .disconnected(let reason):
                if !connectedOnce && ["incompatible", "certMismatch", "failed"].contains(reason.kind) { return reason }
                if Date().timeIntervalSince(start) > limit { return reason }
            case .connecting:
                if Date().timeIntervalSince(start) > limit { return Problem(kind: "serverTimeout") }
            }
            Thread.sleep(forTimeInterval: 0.1)
        }
        return nil
    }

    /// 连上了（第一次和每次重连）：记进"我的设备"，开终端（断线前开着的就接回来）
    private func onConnected(_ h: Int64, _ ok: JSON, _ s: UInt32) {
        handle = h
        sid = Int64(s)
        resume = Resume.fromJson(ok.arr("resume")) ?? resume
        if let k = ok.str("hostKey"), !k.isEmpty { hostKey = k }
        pairing = nil
        connectedOnce = true
        let safety = ok.str("safety")
        let name = ok.str("hostName") ?? ""
        let os = ok.str("hostOs") ?? ""
        let r = resume ?? ""
        let key = hostKey
        ui {
            self.safety = safety?.isEmpty == false ? safety : nil
            if !name.isEmpty, self.saved?.alias.isEmpty != false { self.hostName = name }
            if !os.isEmpty { self.hostOs = os }
            // 和桌面一样：只记下这台电脑和重连凭证
            self.app?.devices.connected(code: self.code, name: name, os: os, resume: r, hostKey: key)
            self.openTerminal()
        }
        setPhase(.live)
        Log.info("terminal session connected to \(code) (\(name), \(os))")
    }

    /// 读会话数据直到会话结束。返回 (原因, 是否重连)；用户关闭时返回 nil
    private func pump(_ h: Int64, _ s: UInt32) -> (problem: Problem, retry: Bool)? {
        while !closed {
            if client.handle != h { return (Problem(kind: "serverLost", detail: "connection restarted"), true) }
            switch Native.ctlPollSession(h, s, 250) {
            case .timeout: continue
            case .gone: return (Problem(kind: "sessionEnded"), true)
            case .data(let b):
                // 终端会话只有事件（JSON），没有画面、声音
                guard b.first == UInt8(ascii: "{"), let e = Json.parse(b) else { continue }
                if e.str("type") == "closed" {
                    _ = Native.ctlCall(h, Json.string(Commands.disconnect(s)))
                    return (Problem.parse(e.obj("reason")), (e["retry"] as? Bool) ?? true)
                }
                handleEvent(e)
            }
        }
        return nil
    }

    private func handleEvent(_ e: JSON) {
        switch e.str("type") {
        case "hello":
            let p = OsKind.fromWire(e.str("platform"))
            let name = e.str("hostname") ?? ""
            ui {
                self.platform = p
                // 对方是 Windows：输出来自 ConPTY（换行、改大小时的重排由它做）
                self.web.call("windows", p == .windows)
                if !name.isEmpty, self.saved?.alias.isEmpty != false { self.hostName = name }
            }
        case "stats":
            let rtt = e.dbl("rttMs")
            ui { self.rttMs = rtt }
        case "terminalOpened":
            let term = e.int("term") ?? 0
            let tok = e.str("token") ?? ""
            let offset = (e["offset"] as? NSNumber)?.int64Value ?? 0
            let resumed = e.bool("resumed")
            ui { self.onOpened(term, tok, offset, resumed) }
        case "terminalOutput":
            let term = e.int("term") ?? 0
            let data = e.str("data") ?? ""
            let bytes = (e["bytes"] as? NSNumber)?.int64Value ?? 0
            ui { self.onOutput(term, data, bytes) }
        case "terminalExited":
            let term = e.int("term") ?? 0
            let code = e.int("code")
            ui { self.onExited(term, code) }
        case "terminalFailed":
            let term = e.int("term") ?? 0
            let error = e.str("error").flatMap { $0.isEmpty ? nil : $0 } ?? "unavailable"
            let err = TermError(error: error, detail: e.str("detail"))
            ui { self.onFailed(term, err) }
        default: break
        }
    }

    // ───────────────────────────── 终端（主线程）─────────────────────────────

    /// 会话连上了：开终端，断线前开着的就接回来。程序退出了、开不了的不再开（用户点"重新打开"才开新的）
    private func openTerminal() {
        guard sid >= 0, termState != .exited, termState != .failed else { return }
        termState = .opening
        termId += 1
        let id = termId
        let (c, r) = size()
        let back: (token: String, offset: Int64)? = token.map { (token: $0, offset: received) }
        command { Commands.terminalOpen($0, id, cols: c, rows: r, resume: back) }
        openTimeout?.cancel()
        let w = DispatchWorkItem { [weak self] in
            guard let self, self.termId == id, self.termState == .opening, self.sid >= 0 else { return }
            // 对方的 Airhand 多半太旧，不认识终端的消息
            self.termError = TermError(error: "unavailable", detail: "no answer (the remote Airhand may be too old for terminals)")
            self.termState = .failed
        }
        openTimeout = w
        DispatchQueue.main.asyncAfter(deadline: .now() + 15, execute: w)
    }

    /// 终端的大小：页面量出来的；还没量（终端界面还没打开）时按屏幕的大小估一个，打开之后再改
    private func size() -> (Int, Int) {
        if cols > 0, rows > 0 { return (cols, rows) }
        let b = UIScreen.main.bounds
        let font = Double(fontSize)
        // 等宽字大约 0.6 个字号宽，一行大约 1.3 个字号高；上下还有状态栏、标题栏、快捷键栏
        let c = Int((Double(b.width) - 8) / (font * 0.6))
        let r = Int((Double(b.height) - 190) / (font * 1.3))
        return (min(max(c, 20), 500), min(max(r, 5), 300))
    }

    private func onOpened(_ term: Int, _ tok: String, _ offset: Int64, _ resumed: Bool) {
        guard term == termId else { return }
        if resumed && offset > received {
            // 断开太久，中间有一段输出对方没留住
            web.call("note", L.t("terminal_gap"))
        } else if !resumed && token != nil {
            // 原来的终端已经不在了，这是新开的
            web.call("note", L.t("terminal_new_shell"))
        }
        openTimeout?.cancel()
        token = tok
        received = offset
        web.call("begin", termId, offset)
        termState = .open
        // 对方开的时候按的是那时的大小：期间可能变了
        sendResize()
    }

    private func onOutput(_ term: Int, _ data: String, _ bytes: Int64) {
        guard term == termId else { return }
        received += bytes
        web.call("write", data, received, termId)
    }

    private func onExited(_ term: Int, _ code: Int?) {
        guard term == termId else { return }
        exitCode = code
        termState = .exited
        token = nil
    }

    private func onFailed(_ term: Int, _ err: TermError) {
        guard term == termId else { return }
        openTimeout?.cancel()
        if err.error == "expired", token != nil {
            // 要接回的终端不在了（断开太久、对方重启过）：开一个新的
            token = nil
            web.call("note", L.t("terminal_expired"))
            openTerminal()
            return
        }
        termError = err
        termState = .failed
    }

    /// 程序退出了 / 开不了之后，开一个新的终端
    func restart() {
        token = nil
        exitCode = nil
        termError = nil
        termState = .opening
        web.call("reset")
        openTerminal()
    }

    private func sendResize() {
        guard sid >= 0, termState == .open, cols > 0, rows > 0 else { return }
        let (id, c, r) = (termId, cols, rows)
        command { Commands.terminalResize($0, id, cols: c, rows: r) }
    }

    // ── 页面发来的（主线程）──

    private func pageMessage(_ m: JSON) {
        switch m.str("t") {
        case "ready":
            if m.bool("measured") { onSize(m.int("cols") ?? 0, m.int("rows") ?? 0) }
        case "data":
            if let d = m.str("d"), !d.isEmpty { onData(d) }
        case "size":
            onSize(m.int("cols") ?? 0, m.int("rows") ?? 0)
        case "ack":
            let term = m.int("term") ?? 0
            let offset = (m["offset"] as? NSNumber)?.int64Value ?? 0
            guard term == termId, sid >= 0, termState == .open else { return }
            command { Commands.terminalAck($0, term, offset) }
        case "tap": onGesture?(.tap)
        case "longPress": onGesture?(.longPress)
        case "bell": onGesture?(.bell)
        case "font":
            if let s = m.int("size") { fontChanged(s) }
        default: break
        }
    }

    private func onData(_ d: String) {
        guard sid >= 0, termState == .open else { return }
        let id = termId
        var rest = Substring(d)
        while !rest.isEmpty {
            let part = String(rest.prefix(Self.inputChunk))
            rest = rest.dropFirst(part.count)
            command { Commands.terminalInput($0, id, part) }
        }
    }

    private func onSize(_ c: Int, _ r: Int) {
        guard c > 0, r > 0 else { return }
        cols = c
        rows = r
        if redraw, r > 1, sid >= 0, termState == .open {
            // 大小变一下（再变回来）：程序收到 SIGWINCH 会重画整个屏幕
            redraw = false
            let id = termId
            command { Commands.terminalResize($0, id, cols: c, rows: r - 1) }
        }
        sendResize()
    }

    private func fontChanged(_ size: Int) {
        let s = min(max(size, Self.fontRange.lowerBound), Self.fontRange.upperBound)
        fontSize = s
        if app?.settings.terminalFont != s { app?.settings.terminalFont = s }
    }

    /// 页面的进程没了（系统在后台收回了内存、崩溃了）：换一个新的页面，终端照常。之前显示的没了，交给旧页面、
    /// 还没确认的输出也没了：都确认掉（不然对方的窗口满了就不再发），再让终端里的程序重画一遍
    private func pageGone() {
        guard !closed else { return }
        Log.warn("the terminal page is gone, starting a new one")
        let old = web
        let w = TerminalWebView(fontSize: fontSize)
        wire(w)
        web = w
        old.release()
        w.call("windows", platform == .windows)
        w.call("inset", inset)
        w.call("note", L.t("terminal_redrawn"))
        w.call("begin", termId, received)
        if sid >= 0, termState == .open {
            let (id, at) = (termId, received)
            command { Commands.terminalAck($0, id, at) }
            redraw = true
        }
    }

    // ───────────────────────────── 输入（界面调用，主线程）─────────────────────────────

    /// 快捷键栏 / 外接键盘的特殊键（W3C 的 KeyboardEvent.key，见 client/mobile-terminal/keys.js）
    func key(_ name: String, ctrl: Bool = false, alt: Bool = false, shift: Bool = false) {
        web.call("key", name, ["ctrl": ctrl, "alt": alt, "shift": shift])
    }

    /// 软键盘 / 外接键盘打的字
    func text(_ s: String, ctrl: Bool = false, alt: Bool = false) {
        guard !s.isEmpty else { return }
        web.call("text", s, ["ctrl": ctrl, "alt": alt, "shift": false])
    }

    /// 粘贴（太长的截掉：本机和对方之间的队列放不下）
    func paste(_ s: String) {
        guard !s.isEmpty else { return }
        web.call("paste", String(s.prefix(Self.maxPaste)))
    }

    func setFont(_ size: Int) {
        let s = min(max(size, Self.fontRange.lowerBound), Self.fontRange.upperBound)
        web.call("font", s)
        fontChanged(s)
    }

    /// 软键盘挡住的高度（点，就是页面的 CSS 像素）：终端不改大小，页面把光标所在的行挪到键盘上面
    func setInset(_ points: Int) {
        guard points != inset else { return }
        inset = points
        web.call("inset", points)
    }

    /// 回到最新的输出
    func scrollToBottom() { web.call("bottom") }

    /// 最近的输出的文字（"复制文字"）
    func copyText(_ done: @escaping (String) -> Void) { web.copyText(Self.copyLines, done) }

    // ───────────────────────────── 其他 ─────────────────────────────

    /// 给当前会话发命令（`make` 拿到会话的 sid）。没连上时丢掉
    private func command(_ make: (UInt32) -> JSON) {
        let h = handle
        let s = sid
        guard h != 0, s >= 0, !closed else { return }
        let cmd = make(UInt32(s))
        let r = Native.ctlCall(h, Json.string(cmd))
        if r.contains("\"err\"") { Log.warn("\(cmd.str("cmd") ?? "?") failed: \(r)") }
    }

    /// 立即重试（等对方上线时用户点了"重试"）
    func retryNow() { signal() }

    /// 结束：关掉终端（里面的程序随之结束），再断开。主线程上调用
    func close() {
        if closed { return }
        let (h, s, id) = (handle, sid, termId)
        closed = true
        signal()
        handlerIds.forEach { client.removeHandler($0) }
        openTimeout?.cancel()
        if h != 0, s >= 0 {
            DispatchQueue.global().async {
                _ = Native.ctlCall(h, Json.string(Commands.terminalClose(UInt32(s), id)))
                _ = Native.ctlCall(h, Json.string(Commands.disconnect(UInt32(s))))
            }
        }
        web.release()
        if case .failed = phase {} else { phase = .closed }
    }
}
