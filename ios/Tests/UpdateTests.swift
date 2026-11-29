import XCTest
@testable import Airhand

/// 检查更新选版本的规则（和桌面版 client/src-tauri/src/update/mod.rs、Android 的 UpdateCheckTest 是同一套）
final class UpdateTests: XCTestCase {
    private let repo = "sqlpxc/airhand"

    private func v(_ s: String) -> AppVersion { AppVersion(s)! }

    private func release(_ tag: String, prerelease: Bool, ipa: Bool = true, draft: Bool = false) -> JSON {
        let ver = tag.hasPrefix("v") ? String(tag.dropFirst()) : tag
        var assets: [JSON] = [["name": "SHA256SUMS.txt", "browser_download_url": "https://github.com/\(repo)/releases/download/\(tag)/SHA256SUMS.txt"]]
        if ipa {
            assets.append([
                "name": "Airhand_\(ver)_ios-unsigned.ipa",
                "browser_download_url": "https://github.com/\(repo)/releases/download/\(tag)/Airhand_\(ver)_ios-unsigned.ipa",
            ])
        }
        return ["tag_name": tag, "draft": draft, "prerelease": prerelease,
                "html_url": "https://github.com/\(repo)/releases/tag/\(tag)", "assets": assets]
    }

    private var list: [JSON] {
        [release("v0.4.1-rc.4", prerelease: true), release("v0.4.1-rc.10", prerelease: true), release("v0.4.0", prerelease: false),
         release("v0.4.0-rc.5", prerelease: true), release("v0.3.1", prerelease: false)]
    }

    private func picked(_ l: [JSON], _ c: UpdateChannel, _ current: String) -> String? {
        UpdateCheck.pick(l, channel: c, current: v(current), repo: repo)?.version
    }

    func testVersions() {
        XCTAssertGreaterThan(v("0.4.1"), v("0.4.1-rc.10"))
        XCTAssertGreaterThan(v("0.4.1-rc.10"), v("0.4.1-rc.9"))
        XCTAssertGreaterThan(v("0.4.1-rc.1"), v("0.4.0"))
        XCTAssertGreaterThan(v("0.10.0"), v("0.9.9"))
        XCTAssertLessThan(v("1.0.0-alpha"), v("1.0.0-alpha.1"))
        XCTAssertLessThan(v("1.0.0-alpha.1"), v("1.0.0-beta"))
        XCTAssertLessThan(v("1.0.0-2"), v("1.0.0-rc"))
        XCTAssertEqual(v("v0.4.0"), v("0.4.0"))
        XCTAssertEqual(v("0.4.1-rc.4").description, "0.4.1-rc.4")
        XCTAssertTrue(v("0.4.1-rc.4").prerelease)
        XCTAssertNil(AppVersion("nightly"))
        XCTAssertNil(AppVersion("0.4"))
    }

    func testStableChannelOnlyTakesReleases() {
        XCTAssertEqual(picked(list, .stable, "0.3.1"), "0.4.0")
        XCTAssertNil(picked(list, .stable, "0.4.0"))
        // 装着预发布版、换回了正式版：不降级
        XCTAssertNil(picked(list, .stable, "0.4.1-rc.4"))
    }

    func testPrereleaseChannelTakesTheNewest() {
        XCTAssertEqual(picked(list, .prerelease, "0.4.0"), "0.4.1-rc.10")
        XCTAssertNil(picked(list, .prerelease, "0.4.1-rc.10"))
        XCTAssertEqual(picked(list + [release("v0.4.1", prerelease: false)], .prerelease, "0.4.1-rc.10"), "0.4.1")
    }

    func testSkipsDraftsOddTagsAndReleasesWithoutTheIpa() {
        let l = [
            release("v0.5.0", prerelease: false, draft: true),
            // 版本号带 -rc 却没标成 Pre-release 的也算预发布
            release("v0.4.2-rc.1", prerelease: false),
            release("nightly", prerelease: false),
            release("v0.4.3", prerelease: false, ipa: false),
            release("v0.4.1", prerelease: false),
        ]
        XCTAssertEqual(picked(l, .stable, "0.4.0"), "0.4.1")
    }

    func testIpaMustComeFromTheRepo() {
        var r = release("v0.4.1", prerelease: false)
        var assets = r["assets"] as! [JSON]
        assets[1]["browser_download_url"] = "https://example.com/Airhand.ipa"
        r["assets"] = assets
        XCTAssertNil(picked([r], .stable, "0.4.0"))
    }

    func testPickedReleaseDetails() {
        let r = UpdateCheck.pick([release("v0.4.1-rc.2", prerelease: true)], channel: .prerelease, current: v("0.4.0"), repo: repo)!
        XCTAssertTrue(r.prerelease)
        XCTAssertEqual(r.page, "https://github.com/\(repo)/releases/tag/v0.4.1-rc.2")
    }

    func testRepoNames() {
        XCTAssertTrue(UpdateCheck.validRepo("sqlpxc/airhand"))
        for bad in ["", "airhand", "/airhand", "sqlpxc/", "a/b/c", "a b/c"] { XCTAssertFalse(UpdateCheck.validRepo(bad), bad) }
    }

    /// 更新的设置：默认正式版、自动检查；旧的设置文件里没有也读得出；认不出来的通道当作正式版
    func testSettings() throws {
        let def = try JSONDecoder().decode(AppSettings.self, from: Data("{}".utf8))
        XCTAssertEqual(def.updateChannel, "stable")
        XCTAssertTrue(def.checkUpdates)
        var s = AppSettings()
        s.updateChannel = "prerelease"
        s.checkUpdates = false
        let back = try JSONDecoder().decode(AppSettings.self, from: JSONEncoder().encode(s))
        XCTAssertEqual(back.updateChannel, "prerelease")
        XCTAssertFalse(back.checkUpdates)
        let odd = try JSONDecoder().decode(AppSettings.self, from: Data(#"{"updateChannel":"beta"}"#.utf8))
        XCTAssertEqual(odd.updateChannel, "stable")
    }
}
