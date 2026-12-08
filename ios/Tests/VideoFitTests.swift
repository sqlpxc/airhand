import XCTest
@testable import Airhand

/// 按显示的大小向对方要画面（VideoFit.viewMaxShort）：和桌面控制台 client/tests/fit.test.ts 同样的用例
final class VideoFitTests: XCTestCase {
    /// 桌面被控端 encoder::target_size（client/src-tauri/src/host/encoder/mod.rs）：按短边上限缩小，偶数，最大 3840×2160
    private func targetSize(_ srcW: Int, _ srcH: Int, _ maxShort: Int) -> (Int, Int) {
        var w = Double(srcW), h = Double(srcH)
        let short = min(w, h)
        if maxShort > 0, short > Double(maxShort) {
            let f = Double(maxShort) / short
            w *= f
            h *= f
        }
        let (mw, mh) = w >= h ? (3840.0, 2160.0) : (2160.0, 3840.0)
        let f = min(mw / w, mh / h, 1)
        func even(_ v: Double) -> Int { max(64, Int((v * f).rounded()) & ~1) }
        return (even(w), even(h))
    }

    func testViewMaxShort() {
        XCTAssertEqual(VideoFit.viewMaxShort(1920, 1080, 1920, 1080), 0)
        XCTAssertEqual(VideoFit.viewMaxShort(1920, 1080, 2560, 1400), 0)
        XCTAssertEqual(VideoFit.viewMaxShort(1920, 1080, 1919, 1080), 1079)
        XCTAssertEqual(VideoFit.viewMaxShort(2880, 1800, 320, 200), VideoFit.minShort)
        XCTAssertEqual(VideoFit.viewMaxShort(0, 0, 100, 100), 0)
        XCTAssertEqual(VideoFit.viewMaxShort(1920, 1080, 0, 0), 0)
        // 4K 的电脑在 iPad mini（2266×1488 像素）上横着看：要约 1274 而不是 2160
        XCTAssertEqual(VideoFit.viewMaxShort(3840, 2160, 2266, 1488), 1274)
    }

    /// 要来的画面放得进显示区域，而且和它差不多大：按 1:1 显示（不缩放第二次）
    func testRequestedFrameFitsAndShowsOneToOne() {
        let screens = [(3840, 2160), (2560, 1440), (2560, 1600), (3024, 1964), (1920, 1080), (5120, 2880), (1170, 2532)]
        // iPad mini、iPad Pro 13"、iPhone 17 Pro Max，横竖都有
        let views: [(CGFloat, CGFloat)] = [(2266, 1488), (1488, 2266), (2752, 2064), (2064, 2752), (2868, 1320), (1320, 2868)]
        for (w, h) in screens {
            for (vw, vh) in views {
                let ms = VideoFit.viewMaxShort(w, h, vw, vh)
                if ms == 0 {
                    XCTAssertTrue(CGFloat(w) <= vw && CGFloat(h) <= vh, "\(w)x\(h) in \(vw)x\(vh)")
                    continue
                }
                let (fw, fh) = targetSize(w, h, ms)
                XCTAssertLessThanOrEqual(CGFloat(fw), vw, "\(w)x\(h) in \(vw)x\(vh): \(fw)x\(fh)")
                XCTAssertLessThanOrEqual(CGFloat(fh), vh, "\(w)x\(h) in \(vw)x\(vh): \(fw)x\(fh)")
                if ms > VideoFit.minShort {
                    let s = min(vw / CGFloat(fw), vh / CGFloat(fh))
                    XCTAssertLessThan(s, VideoFit.snap, "\(w)x\(h) in \(vw)x\(vh): \(fw)x\(fh) would be scaled by \(s)")
                }
            }
        }
    }
}
