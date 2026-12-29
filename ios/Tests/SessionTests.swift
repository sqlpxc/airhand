import AVFoundation
import Metal
import UIKit
import XCTest
@testable import Airhand

final class SessionTests: XCTestCase {
    func testStreamResolutionIsIndependentOfThePresetAndViewport() throws {
        var settings = try JSONDecoder().decode(AppSettings.self, from: Data(#"{"preset":"native"}"#.utf8))
        XCTAssertEqual(settings.resolution, .native)
        settings.resolution = .auto
        let saved = try JSONEncoder().encode(settings)
        XCTAssertEqual(try JSONDecoder().decode(AppSettings.self, from: saved).resolution, .auto)
        settings.preset = "native"
        XCTAssertEqual(settings.resolution, .native)
        settings.preset = "hd"
        XCTAssertEqual(settings.resolution, .auto)
        XCTAssertEqual(StreamResolution.auto.cap(1440), 1440)
        XCTAssertEqual(StreamResolution.native.cap(1440), 0)
        XCTAssertEqual(StreamResolution.p720.cap(1440), 720)
    }

    func testViewportUsesPhysicalPixelsWithoutChangingNativeOrFixedLimits() {
        let phone = VideoFit.Viewport(size: CGSize(width: 2400, height: 1080), zoom: 1)
        XCTAssertEqual(phone.limit(3840, 2160, cap: 0, auto: true), 1080)
        XCTAssertEqual(phone.limit(3840, 2160, cap: 720, auto: true), 720)
        XCTAssertEqual(phone.limit(2160, 3840, cap: 1440, auto: true), 607)
        XCTAssertEqual(phone.limit(3840, 2160, cap: 0, auto: false), 0)
        XCTAssertEqual(phone.limit(3840, 2160, cap: 1440, auto: false), 1440)
        let zoom = VideoFit.Viewport(size: phone.size, zoom: 1.2)
        XCTAssertEqual(zoom.limit(3840, 2160, cap: 0, auto: true), 1440)
        XCTAssertEqual(zoom.limit(3840, 2160, cap: 0, auto: false), 0)
        let tablet = VideoFit.Viewport(size: CGSize(width: 2266, height: 1488), zoom: 1)
        XCTAssertEqual(tablet.limit(3840, 2160, cap: 0, auto: true), 1274)
    }

    @MainActor
    func testTapsNearLineHitLocalViewNotRemoteCanvas() {
        let canvas = SessionCanvas(frame: CGRect(x: 0, y: 0, width: 874, height: 402))
        let edge = MenuEdgeLine()
        canvas.addSubview(edge)
        edge.layoutIn(canvas.bounds.insetBy(dx: 60, dy: 0))
        let y = edge.frame.midY
        for distance: CGFloat in [1, 55, 65, 90] {
            let point = CGPoint(x: edge.right ? canvas.bounds.width - distance : distance, y: y)
            XCTAssertTrue(canvas.hitTest(point, with: nil) === edge)
        }
        XCTAssertTrue(canvas.hitTest(CGPoint(x: 437, y: y), with: nil) === canvas)
        var opened = false
        edge.onOpen = { opened = true }
        XCTAssertTrue(edge.accessibilityActivate())
        XCTAssertTrue(opened)
    }

    @MainActor
    func testPhoneNavigationKeysReflectSupportedActions() {
        XCTAssertEqual(NavKeysBar.supported([.recents, .notifications, .back]), [.back, .recents])
        XCTAssertEqual(NavKeysBar.supported([.volumeUp]), [])
    }

    func testEdgeKeyboardIsOptInAndSaved() throws {
        var settings = try JSONDecoder().decode(AppSettings.self, from: Data("{}".utf8))
        XCTAssertFalse(settings.doubleTapKeyboard)
        settings.doubleTapKeyboard = true
        let saved = try JSONEncoder().encode(settings)
        XCTAssertTrue(try JSONDecoder().decode(AppSettings.self, from: saved).doubleTapKeyboard)
    }

    func testCodeModeDoesNotChangeSavedDeviceAction() throws {
        let computer = SavedDevice(code: "123456", name: "Desk", hostOs: "Windows 11", server: "home:4433")
        let tablet = SavedDevice(code: "345678", name: "Tablet", hostOs: "iPadOS 18", server: "home:4433")
        var settings = AppSettings()
        XCTAssertEqual(settings.codeMode, .control)
        let unknown = try JSONDecoder().decode(AppSettings.self, from: Data(#"{"codeMode":"unknown"}"#.utf8))
        XCTAssertEqual(unknown.codeMode, .control)
        for mode in ConnectMode.allCases {
            settings.codeMode = mode
            settings = try JSONDecoder().decode(AppSettings.self, from: JSONEncoder().encode(settings))
            XCTAssertEqual(settings.codeMode, mode)
            XCTAssertEqual(computer.defaultMode, .control)
            XCTAssertEqual(tablet.defaultMode, .viewOnly)
        }
        for key in ConnectMode.allCases.map(\.rawValue) + ["control_hint", "extension_short", "menu_more"] {
            XCTAssertNotNil(L.zhTable[key], key)
            XCTAssertNotNil(L.enTable[key], key)
        }
    }

    func testAutoPrivacyIsOptInPerDevice() throws {
        let original = SavedDevice(code: "482913", name: "Mac", hostOs: "macOS", server: "home:4433")
        let data = try JSONEncoder().encode(original)
        var device = try JSONDecoder().decode(SavedDevice.self, from: data)
        XCTAssertFalse(device.autoPrivacy)
        device.autoPrivacy = true
        let saved = try JSONEncoder().encode(device)
        XCTAssertEqual(try JSONDecoder().decode(SavedDevice.self, from: saved), device)
    }

    func testAutoHostMuteIsOptInAndIndependentOfPrivacy() throws {
        let original = SavedDevice(code: "482913", name: "Mac", autoPrivacy: true, server: "home:4433")
        var device = try JSONDecoder().decode(SavedDevice.self, from: JSONEncoder().encode(original))
        XCTAssertFalse(device.autoHostMute)
        device.autoPrivacy = false
        device.autoHostMute = true
        let saved = try JSONEncoder().encode(device)
        XCTAssertEqual(try JSONDecoder().decode(SavedDevice.self, from: saved), device)
    }

    func testMenuIsLocalized() {
        let keys = SessionTab.allCases.map(\.rawValue) + ["menu_open", "menu_swap_edge", "menu_pointer", "menu_audio",
            "tips_menu", "double_tap_keyboard", "double_tap_keyboard_desc", "g_menu_keyboard"]
        for key in keys {
            XCTAssertFalse(L.zhTable[key]?.isEmpty ?? true, key)
            XCTAssertFalse(L.enTable[key]?.isEmpty ?? true, key)
        }
    }

    func testSafetyCodeHelpIsLocalized() {
        XCTAssertTrue(L.t("session_safety", "012-345").contains("012-345"))
        for key in ["safety_title", "safety_intro", "safety_peer", "safety_read_peer", "safety_encrypted",
                    "safety_relay", "safety_check", "safety_match", "safety_mismatch", "menu_return"] {
            XCTAssertFalse(L.zhTable[key]?.isEmpty ?? true, key)
            XCTAssertFalse(L.enTable[key]?.isEmpty ?? true, key)
        }
    }

    func testPlaybackGraphNeverOpensInput() throws {
        let player = try AudioPlayer(sync: AvSync(), token: 1) { _, _ in }
        let first = try AudioIO.shared.makeEngine(player: player, mic: nil)
        let reconnect = try AudioIO.shared.makeEngine(player: player, mic: nil)
        XCTAssertFalse(first === reconnect)
        for graph in [first, reconnect] {
            XCTAssertTrue(graph.attachedNodes.contains { $0 is AVAudioSourceNode })
            // 不能为了检查而读 graph.inputNode，读取本身就会打开输入。
            XCTAssertFalse(graph.attachedNodes.contains { $0 is AVAudioInputNode })
        }
    }

    @MainActor
    func testHomeOrientationDoesNotKeepForcedLandscape() {
        for position in [UIDeviceOrientation.portrait, .portraitUpsideDown, .faceUp, .faceDown, .unknown] {
            XCTAssertEqual(SessionPresenter.homeOrientation(for: position), .portrait)
        }
        XCTAssertEqual(SessionPresenter.homeOrientation(for: .landscapeLeft), .landscapeRight)
        XCTAssertEqual(SessionPresenter.homeOrientation(for: .landscapeRight), .landscapeLeft)
    }

    func testPhoneOrientationPreference() throws {
        var settings = try JSONDecoder().decode(AppSettings.self, from: Data("{}".utf8))
        XCTAssertFalse(settings.followPhoneOrientation)
        settings.followPhoneOrientation = true
        let saved = try JSONEncoder().encode(settings)
        XCTAssertTrue(try JSONDecoder().decode(AppSettings.self, from: saved).followPhoneOrientation)
    }

    /// 320×256 Core desktop with one red pixel at the top left, followed by
    /// a 128×128 H.264 video window, a desktop-only edit and a reveal.
    func testRivDesktopAndRetainedVideo() throws {
        guard MTLCreateSystemDefaultDevice() != nil else { throw XCTSkip("requires Metal") }
        let records = [
            "AAAAAAAAACoBQAEAAB4E+Aau1wAAAAEAAAAAAQAAAAEDADSfOSUf6rJk6Ift0EERAAAIhMA9+3fWGD6UAjAoNLFMSWQ54vWnDwwEf6nbgQEAAAA8lFdj",
            "AAAAAgAAAAEGAMAAgACAAIAAAAAAAAAAAAAAAAABZ0LQC4xoIESAeEQjUAAAAAFozjyAAAAAAWW4AAQJ///4eigACCR5MXJycnJycnWLrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrqSuuuuuuv5jEvzQ==",
            "AAAAAwAAAAEGAMAAgACAAIAAAAACAQAAACYAAAACAQAE7+X+FzL3z5KC5cFBEQAAAAFBHfQP6el1gpgVKO61Abwt/oM=",
            "AAAABAAAAAMBAAAAAwAAHDa+iBkU1c8=",
        ]
        var canvas: RivCanvas?
        var units = 0
        for (i, data) in records.enumerated() {
            let p = VideoPacket(seq: UInt32(i + 1), key: i == 0, codec: .riv, width: 320, height: 256,
                                ptsUs: Int64(i) * 40_000, data: try XCTUnwrap(Data(base64Encoded: data)), offset: 0) {}
            if canvas == nil { canvas = RivCanvas(p) }
            let frame = try XCTUnwrap(canvas?.apply(p, mask: 16) { inner in
                units += 1
                XCTAssertEqual(inner.codec, .h264)
                XCTAssertTrue(inner.key)
                XCTAssertEqual(inner.width, 128)
                XCTAssertEqual(inner.height, 128)
                XCTAssertEqual(VideoDecoder.parameterSets(inner).count, 2)
                var result: CVPixelBuffer?
                CVPixelBufferCreate(nil, 128, 128, kCVPixelFormatType_32BGRA, nil, &result)
                return result
            })
            XCTAssertEqual(canvas?.hasVideo, i == 1 || i == 2)
            XCTAssertEqual(CVPixelBufferGetWidth(frame), 320)
            XCTAssertEqual(CVPixelBufferGetHeight(frame), 256)
        }
        XCTAssertEqual(units, 1)
    }

    /// 回到首页只撤下显示层；再打开同一会话时，新画面也要能撤掉等待遮罩。
    @MainActor
    func testFirstFrameAfterReturningHome() throws {
        // 64 × 64 黑色关键帧（libx264 baseline，Annex B，含 SPS / PPS）。
        let data = try XCTUnwrap(Data(base64Encoded: "AAAAAWdCwArZBCbARAAAAwAEAAADAMo8SJkgAAAAAWjLg8sgAAABZYiEBLyYoAA4oycnJ1111111111114A="))
        let decoder = VideoDecoder(sync: AvSync(), requestKeyframe: {}, onTooLarge: { _, _, _ in XCTFail() })
        defer { decoder.release() }
        for seq: UInt32 in 1...2 {
            let ready = expectation(description: "First frame on layer \(seq)")
            decoder.setLayer(AVSampleBufferDisplayLayer()) {
                XCTAssertTrue(Thread.isMainThread)
                ready.fulfill()
            }
            decoder.submit(VideoPacket(seq: seq, key: true, codec: .h264, width: 64, height: 64,
                                       ptsUs: Int64(seq) * 40_000, data: data, offset: 0) {})
            wait(for: [ready], timeout: 5)
            decoder.setLayer(nil)
        }
    }
}
