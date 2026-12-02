import CoreHaptics
import Foundation
import GameController
import Observation

/// 一个手柄现在的样子：XInput 的格式（同 Rust 的 `InputEvent::Gamepad`：扳机 0-255，摇杆 -32768...32767、Y 向上为正）
struct PadState: Equatable {
    var buttons = 0
    var leftTrigger = 0
    var rightTrigger = 0
    var leftX = 0
    var leftY = 0
    var rightX = 0
    var rightY = 0

    /// 摇杆变化不到这么多不算（-32768...32767 里约 0.2%）：放着不动时读数也在跳
    static let stickStep = 64

    /// 和上次发的比，值不值得再发：按钮、扳机变了，或者摇杆动了至少 [stickStep]（回到正中间也算）。和控制台的 gamepad.ts 一样
    func differs(from o: PadState?) -> Bool {
        guard let o else { return true }
        if buttons != o.buttons || leftTrigger != o.leftTrigger || rightTrigger != o.rightTrigger { return true }
        return [(leftX, o.leftX), (leftY, o.leftY), (rightX, o.rightX), (rightY, o.rightY)]
            .contains { abs($0.0 - $0.1) >= Self.stickStep || ($0.0 == 0) != ($0.1 == 0) }
    }

    /// -1...1 → -32768...32767
    static func stick(_ v: Float) -> Int {
        let x = min(max(v, -1), 1)
        return Int((x < 0 ? x * 32768 : x * 32767).rounded())
    }

    /// 0...1 → 0...255
    static func trigger(_ v: Float) -> Int { Int((min(max(v, 0), 1) * 255).rounded()) }
}

/// XInput 的按钮位（`airhand_proto::session::gamepad_buttons`）
enum XInput {
    static let dpadUp = 0x0001
    static let dpadDown = 0x0002
    static let dpadLeft = 0x0004
    static let dpadRight = 0x0008
    static let start = 0x0010
    static let back = 0x0020
    static let leftThumb = 0x0040
    static let rightThumb = 0x0080
    static let leftShoulder = 0x0100
    static let rightShoulder = 0x0200
    static let guide = 0x0400
    static let a = 0x1000
    static let b = 0x2000
    static let x = 0x4000
    static let y = 0x8000
}

/// 这台设备接着的一个手柄（界面列出来）
struct LocalPad: Identifiable, Equatable {
    let pad: Int
    let name: String
    let rumble: Bool
    var id: Int { pad }
}

/// 这台设备接着的手柄（Xbox、PlayStation、Switch Pro、MFi……，GameController 框架认得的）：变成发给被控端的手柄输入，
/// 被控端插成虚拟的 Xbox 360 手柄（见 Rust 的 `airhand_proto::session` 的"手柄"），游戏让它震动时这里跟着震。
/// 和控制台的 gamepad.ts、Android 的 Gamepads.kt 是同一套规则：
///
/// * 手柄的编号（pad，0..<[maxPads]）：先用到（按了键、动了摇杆）的用小的，拔掉之后空出来给下一个；拔掉时告诉对方；
/// * GameController 的按钮本来就是按位置排的（A 在下、B 在右……，和 Xbox 一样），Y 轴向上为正，和 XInput 一样；
///   Menu → Start，Options → Back，Home → 西瓜键（不让系统拿去打开游戏中心）。只在变了的时候发，按钮变了马上发，
///   只是摇杆动了合并着发（见 [InputSender]）；
/// * 震动：CoreHaptics，有左右两个马达的手柄（Xbox、DualSense）左边是大马达、右边是小马达，只有一个的用它；
///   一直震到下一次设置（循环的连续振动，用强度参数调）。
///
/// 都在主线程上用（GameController 的回调默认在主队列）。
@Observable
final class Gamepads {
    static let maxPads = 4

    /// 这里接着的、用过的手柄（按编号）
    private(set) var pads: [LocalPad] = []

    /// 把手柄交给对方（会话 live、对方说了能不能接、开关打开、画面在屏幕上）
    @ObservationIgnored var active = false {
        didSet {
            guard active != oldValue else { return }
            if active { resync() } else { stopRumble() }
        }
    }

    /// 对方接不了手柄：照样读，不发，按下按钮时说一声（[onRefused]）
    @ObservationIgnored var refuse = false {
        didSet { if oldValue && !refuse { resync() } }
    }

    @ObservationIgnored var onRefused: (() -> Void)?

    @ObservationIgnored private let send: ([JSON], Bool) -> Void
    @ObservationIgnored private var slots: [GCController?] = Array(repeating: nil, count: Gamepads.maxPads)
    @ObservationIgnored private var sent: [PadState?] = Array(repeating: nil, count: Gamepads.maxPads)
    @ObservationIgnored private var rumblers: [Rumbler?] = Array(repeating: nil, count: Gamepads.maxPads)
    @ObservationIgnored private var observers: [NSObjectProtocol] = []

    init(send: @escaping ([JSON], Bool) -> Void) {
        self.send = send
        let nc = NotificationCenter.default
        observers.append(nc.addObserver(forName: .GCControllerDidConnect, object: nil, queue: .main) { [weak self] n in
            if let c = n.object as? GCController { self?.setup(c) }
        })
        observers.append(nc.addObserver(forName: .GCControllerDidDisconnect, object: nil, queue: .main) { [weak self] n in
            if let c = n.object as? GCController { self?.removed(c) }
        })
        GCController.controllers().forEach(setup)
    }

    /// 界面关掉了：不再读手柄，停下震动
    func release() {
        for o in observers { NotificationCenter.default.removeObserver(o) }
        observers = []
        for c in GCController.controllers() { c.extendedGamepad?.valueChangedHandler = nil }
        stopRumble()
    }

    /// 对方把手柄放回了原位（释放所有按键）、刚能接手柄：把完整的状态发一遍，空着的编号说"拔掉了"
    func resync() {
        var events: [JSON] = []
        for pad in 0..<Self.maxPads {
            if let c = slots[pad], let g = c.extendedGamepad {
                let s = Self.read(g)
                sent[pad] = s
                events.append(Input.gamepad(pad, s))
            } else {
                sent[pad] = nil
                events.append(Input.gamepadRemoved(pad))
            }
        }
        if active && !refuse { send(events, true) }
    }

    /// 被控端让第 `pad` 个手柄震动（会话的线程上来）
    func rumble(_ pad: Int, large: Int, small: Int) {
        DispatchQueue.main.async { [weak self] in
            guard let self, self.active, (0..<Self.maxPads).contains(pad), let c = self.slots[pad] else { return }
            if self.rumblers[pad] == nil { self.rumblers[pad] = Rumbler(c) }
            self.rumblers[pad]?.set(large: large, small: small)
        }
    }

    private func setup(_ c: GCController) {
        guard let g = c.extendedGamepad else { return }
        // 这几个键默认会被系统拿去（游戏中心、截屏……）：交给对方
        for b in [g.buttonHome, g.buttonOptions, Optional(g.buttonMenu)] { b?.preferredSystemGestureState = .disabled }
        g.valueChangedHandler = { [weak self, weak c] g, _ in
            guard let self, let c else { return }
            self.changed(c, g)
        }
    }

    private func changed(_ c: GCController, _ g: GCExtendedGamepad) {
        guard active, let pad = assign(c) else { return }
        let s = Self.read(g)
        let prev = sent[pad]
        guard s.differs(from: prev) else { return }
        sent[pad] = s
        if refuse {
            if s.buttons != 0 && s.buttons != prev?.buttons { onRefused?() }
            return
        }
        send([Input.gamepad(pad, s)], prev == nil || prev?.buttons != s.buttons)
    }

    /// 这个手柄的编号（第一次用到时分一个空着的）。满了是 nil
    private func assign(_ c: GCController) -> Int? {
        if let i = slots.firstIndex(where: { $0 === c }) { return i }
        guard let free = slots.firstIndex(where: { $0 == nil }) else { return nil }
        slots[free] = c
        sent[free] = nil
        publish()
        return free
    }

    private func removed(_ c: GCController) {
        guard let pad = slots.firstIndex(where: { $0 === c }) else { return }
        slots[pad] = nil
        rumblers[pad]?.stop()
        rumblers[pad] = nil
        let wasSent = sent[pad] != nil
        sent[pad] = nil
        publish()
        if active && !refuse && wasSent { send([Input.gamepadRemoved(pad)], true) }
    }

    private func publish() {
        pads = slots.enumerated().compactMap { pad, c in
            guard let c else { return nil }
            return LocalPad(pad: pad, name: c.vendorName ?? c.productCategory, rumble: c.haptics != nil)
        }
    }

    private func stopRumble() {
        for r in rumblers { r?.stop() }
        rumblers = Array(repeating: nil, count: Self.maxPads)
    }

    /// 按位置读（见类的说明）
    static func read(_ g: GCExtendedGamepad) -> PadState {
        var b = 0
        func on(_ x: GCControllerButtonInput?, _ bit: Int) { if x?.isPressed == true { b |= bit } }
        on(g.buttonA, XInput.a)
        on(g.buttonB, XInput.b)
        on(g.buttonX, XInput.x)
        on(g.buttonY, XInput.y)
        on(g.leftShoulder, XInput.leftShoulder)
        on(g.rightShoulder, XInput.rightShoulder)
        on(g.buttonMenu, XInput.start)
        on(g.buttonOptions, XInput.back)
        on(g.buttonHome, XInput.guide)
        on(g.leftThumbstickButton, XInput.leftThumb)
        on(g.rightThumbstickButton, XInput.rightThumb)
        on(g.dpad.up, XInput.dpadUp)
        on(g.dpad.down, XInput.dpadDown)
        on(g.dpad.left, XInput.dpadLeft)
        on(g.dpad.right, XInput.dpadRight)
        return PadState(
            buttons: b,
            leftTrigger: PadState.trigger(g.leftTrigger.value),
            rightTrigger: PadState.trigger(g.rightTrigger.value),
            leftX: PadState.stick(g.leftThumbstick.xAxis.value),
            leftY: PadState.stick(g.leftThumbstick.yAxis.value),
            rightX: PadState.stick(g.rightThumbstick.xAxis.value),
            rightY: PadState.stick(g.rightThumbstick.yAxis.value)
        )
    }
}

/// 一个手柄的震动：左右两个马达（大、小）各一个引擎，只有一个马达的用一个（取两者里大的）。
/// 每个引擎放一段循环的连续振动，强度用动态参数调，0 就停
private final class Rumbler {
    private var engines: [CHHapticEngine] = []
    private var players: [CHHapticAdvancedPatternPlayer?] = []
    /// 每个引擎的锐度：大马达低沉，小马达尖
    private var sharpness: [Float] = []

    init?(_ c: GCController) {
        guard let h = c.haptics else { return nil }
        let both = h.supportedLocalities.contains(.leftHandle) && h.supportedLocalities.contains(.rightHandle)
        let localities: [(GCHapticsLocality, Float)] = both ? [(.leftHandle, 0.2), (.rightHandle, 0.8)] : [(.default, 0.5)]
        for (l, s) in localities {
            guard let e = h.createEngine(withLocality: l) else { continue }
            let i = engines.count
            // 引擎被系统停掉、重置了：播放器不能再用，下次重新建（回调在别的线程上）
            e.resetHandler = { [weak self] in DispatchQueue.main.async { self?.players[i] = nil } }
            e.stoppedHandler = { [weak self] _ in DispatchQueue.main.async { self?.players[i] = nil } }
            engines.append(e)
            players.append(nil)
            sharpness.append(s)
        }
        if engines.isEmpty { return nil }
    }

    func set(large: Int, small: Int) {
        let levels = engines.count >= 2 ? [large, small] : [max(large, small)]
        for (i, level) in levels.enumerated() where i < engines.count { play(i, Float(level) / 255) }
    }

    func stop() {
        for i in engines.indices { play(i, 0) }
        for e in engines { e.stop() }
    }

    private func play(_ i: Int, _ intensity: Float) {
        let control = [CHHapticDynamicParameter(parameterID: .hapticIntensityControl, value: intensity, relativeTime: 0)]
        if intensity <= 0 {
            try? players[i]?.stop(atTime: CHHapticTimeImmediate)
            players[i] = nil
            return
        }
        if let p = players[i] {
            try? p.sendParameters(control, atTime: CHHapticTimeImmediate)
            return
        }
        do {
            try engines[i].start()
            let event = CHHapticEvent(
                eventType: .hapticContinuous,
                parameters: [
                    CHHapticEventParameter(parameterID: .hapticIntensity, value: 1),
                    CHHapticEventParameter(parameterID: .hapticSharpness, value: sharpness[i]),
                ],
                relativeTime: 0,
                duration: 30
            )
            let p = try engines[i].makeAdvancedPlayer(with: CHHapticPattern(events: [event], parameters: []))
            p.loopEnabled = true
            try p.start(atTime: CHHapticTimeImmediate)
            try p.sendParameters(control, atTime: CHHapticTimeImmediate)
            players[i] = p
        } catch {
            Log.warn("can't make the gamepad vibrate: \(error)")
        }
    }
}
