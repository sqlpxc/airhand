import XCTest
@testable import Airhand

/// 游戏按键里画面上的手柄：按钮、扳机、摇杆拼成整个手柄的样子；摇杆换种类；方案存取（和 Android 的 GameControlsTest 对应）
final class GameTests: XCTestCase {
    func testPadButtonsTriggersAndSticksMakeUpThePad() {
        let out = GameOutput()
        var states: [PadState] = []
        var events: [JSON] = []
        out.pad = { states.append($0) }
        out.send = { events += $0 }

        out.press("pad:a")
        XCTAssertEqual(states.last, PadState(buttons: XInput.a))
        // 扳机按着是按到底
        out.press("pad:lt")
        XCTAssertEqual(states.last, PadState(buttons: XInput.a, leftTrigger: 255))
        // 同一个键两处按着：都松开才松开
        out.press("pad:a")
        out.release("pad:a")
        XCTAssertEqual(states.count, 2)
        out.release("pad:a")
        XCTAssertEqual(states.last, PadState(leftTrigger: 255))

        // 摇杆推到哪里发到哪里（Y 向上为正），放开就回到中间
        let stick = NSObject()
        out.stick(stick, side: "left", x: 0, y: 1)
        XCTAssertEqual(states.last, PadState(leftTrigger: 255, leftY: 32767))
        out.stick(stick, side: "left", x: 0, y: 0)
        XCTAssertEqual(states.last, PadState(leftTrigger: 255))
        out.stick(stick, side: "right", x: -1, y: 0)
        XCTAssertEqual(states.last, PadState(leftTrigger: 255, rightX: -32768))

        // 全部松开：手柄放回原位；已经在原位就不再发
        out.releaseAll()
        XCTAssertEqual(states.last, PadState())
        let n = states.count
        out.releaseAll()
        XCTAssertEqual(states.count, n)

        // 键盘的键照常发，不动手柄
        out.press("KeyW")
        XCTAssertEqual(states.count, n)
        XCTAssertEqual(events.count, 1)
        XCTAssertTrue(events.allSatisfy { $0.str("type") == "key" })
    }

    func testStickKinds() {
        var s = GameItem(kind: .stick, x: 0.5, y: 0.5, size: 150, keys: GameItem.wasd, sprint: "ShiftLeft")
        XCTAssertFalse(s.usesPad)
        XCTAssertEqual(s.stickKind, "wasd")
        // Shift 不是手柄摇杆的加按键：换成手柄的摇杆时去掉
        s.stickKind = "left"
        XCTAssertEqual(s.analog, "left")
        XCTAssertNil(s.sprint)
        XCTAssertTrue(s.usesPad)
        s.sprint = "pad:ls"
        s.stickKind = "right"
        XCTAssertEqual(s.sprint, "pad:ls")
        s.stickKind = "dpad"
        XCTAssertEqual(s.keys, GameItem.dpad)
        XCTAssertNil(s.analog)
        XCTAssertNil(s.sprint)
        XCTAssertTrue(s.usesPad)
        XCTAssertEqual(GameItem.padButton("pad:lt"), "lt")
        XCTAssertNil(GameItem.padButton("pad:zz"))
        XCTAssertNil(GameItem.padButton("KeyA"))
        XCTAssertEqual(GameItem.keyLabel("pad:guide", os: .windows), "Xbox")
    }

    func testGamepadTemplateRoundTripsAndOldLayoutsStillLoad() throws {
        let l = GameTemplates.gamepad()
        XCTAssertTrue(l.usesPad)
        XCTAssertFalse(GameTemplates.shooter().usesPad)
        XCTAssertEqual(l.items.filter { $0.analog != nil }.count, 2)
        let back = try JSONDecoder().decode(GameLayout.self, from: JSONEncoder().encode(l))
        XCTAssertEqual(back, l)

        // 以前存的摇杆没有 analog：照样读出来，是按键的摇杆
        let old = """
        {"id":"\(UUID().uuidString)","kind":"stick","x":0.2,"y":0.7,"size":150,"keys":["KeyW","KeyA","KeyS","KeyD"],
         "label":"","toggle":false,"look":false,"floating":true}
        """
        let item = try JSONDecoder().decode(GameItem.self, from: Data(old.utf8))
        XCTAssertNil(item.analog)
        XCTAssertEqual(item.stickKind, "wasd")
    }
}
