import AVFoundation
import UIKit
import XCTest
@testable import Airhand

final class SessionTests: XCTestCase {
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
