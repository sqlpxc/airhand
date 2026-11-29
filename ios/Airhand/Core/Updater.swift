import Foundation
import Observation
import UIKit

// 检查更新（iOS）：从 GitHub Releases 查新版本，规则和桌面版（client/src-tauri/src/update/）、Android（core/Update.kt）一样：
//
// * 更新源：构建时的 AIRHAND_UPDATE_REPO（Info.plist 的 AirhandUpdateRepo）。发布流程设成仓库自己；
//   自己构建、没有设置的不检查更新（发布的 IPA 里编译进去的是发布者的中转服务器）；
// * 通道：正式版（默认）只看正式发布的版本；预发布版也看 Pre-release（-rc.N），哪个新用哪个。只往新版本升级；
// * 打开了"自动检查更新"（默认打开）时，回到 Airhand 时检查（最多 6 小时一次），找到了提示一次；
// * iOS 不允许 App 自己安装别的 App：发布的 IPA 也没有正式签名，要用 Sideloadly、AltStore 或自己的证书重新签名才能装。
//   所以找到了新版本只打开发布页面，不下载。
//
// 现在的版本取 Info.plist 的 AirhandVersion（完整的 X.Y.Z-rc.N；CFBundleShortVersionString 只能是 X.Y.Z，
// 装着 rc 版时比不出来）。

/// 更新通道（设置里存的是 rawValue）
enum UpdateChannel: String, CaseIterable, Identifiable {
    /// 只升级到正式版（默认）
    case stable
    /// 也升级到预发布版（-rc.N）
    case prerelease

    var id: String { rawValue }
}

/// 版本号（`X.Y.Z`、`X.Y.Z-rc.N`），按语义化版本比较：rc.10 比 rc.9 新，正式版比同一版本的 rc 新
struct AppVersion: Comparable, CustomStringConvertible {
    var major: Int
    var minor: Int
    var patch: Int
    var pre: [String]

    var prerelease: Bool { !pre.isEmpty }

    init(major: Int, minor: Int, patch: Int, pre: [String] = []) {
        (self.major, self.minor, self.patch, self.pre) = (major, minor, patch, pre)
    }

    init?(_ text: String) {
        var s = Substring(text.trimmingCharacters(in: .whitespaces))
        if s.hasPrefix("v") { s = s.dropFirst() }
        // 构建信息（+xxx）不参与比较
        if let plus = s.firstIndex(of: "+") { s = s[..<plus] }
        var pre: [String] = []
        if let dash = s.firstIndex(of: "-") {
            pre = s[s.index(after: dash)...].split(separator: ".", omittingEmptySubsequences: false).map(String.init)
            guard !pre.isEmpty, pre.allSatisfy({ !$0.isEmpty && $0.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") } }) else { return nil }
            s = s[..<dash]
        }
        let nums = s.split(separator: ".", omittingEmptySubsequences: false)
        guard nums.count == 3, nums.allSatisfy({ !$0.isEmpty && $0.allSatisfy { $0.isASCII && $0.isNumber } }),
              let a = Int(nums[0]), let b = Int(nums[1]), let c = Int(nums[2]) else { return nil }
        self.init(major: a, minor: b, patch: c, pre: pre)
    }

    var description: String { "\(major).\(minor).\(patch)" + (pre.isEmpty ? "" : "-" + pre.joined(separator: ".")) }

    static func < (a: AppVersion, b: AppVersion) -> Bool { compare(a, b) < 0 }
    static func == (a: AppVersion, b: AppVersion) -> Bool { compare(a, b) == 0 }

    private static func compare(_ a: AppVersion, _ b: AppVersion) -> Int {
        for (x, y) in [(a.major, b.major), (a.minor, b.minor), (a.patch, b.patch)] where x != y { return x < y ? -1 : 1 }
        // 没有预发布部分的比有的新
        if a.pre.isEmpty || b.pre.isEmpty { return (b.pre.isEmpty ? 0 : 1) - (a.pre.isEmpty ? 0 : 1) }
        for (x, y) in zip(a.pre, b.pre) where x != y {
            switch (Int(x), Int(y)) {
            case let (i?, j?): return i < j ? -1 : 1
            // 数字比文字小
            case (_?, nil): return -1
            case (nil, _?): return 1
            default: return x < y ? -1 : 1
            }
        }
        return a.pre.count == b.pre.count ? 0 : (a.pre.count < b.pre.count ? -1 : 1)
    }
}

/// 找到的新版本
struct UpdateRelease: Equatable {
    var version: String
    var prerelease: Bool
    /// 发布页面（更新说明、下载）
    var page: String
}

/// 选版本（纯函数，测试见 Tests/UpdateTests.swift）
enum UpdateCheck {
    /// 发布里的 IPA 叫 `Airhand_<版本>_ios-unsigned.ipa`（见 release.yml）
    static let assetSuffix = "ios-unsigned.ipa"

    /// 从 GitHub API 回答的发布列表里挑出这个通道上比 `current` 新、有 IPA 的最新版本。文件必须在 `repo` 的下载地址下面
    static func pick(_ releases: [JSON], channel: UpdateChannel, current: AppVersion, repo: String, suffix: String = assetSuffix) -> UpdateRelease? {
        let download = "https://github.com/\(repo)/releases/download/"
        let pages = "https://github.com/\(repo)/releases/"
        var best: (AppVersion, UpdateRelease)?
        for r in releases where !r.bool("draft") {
            guard let tag = r.str("tag_name"), tag.hasPrefix("v"), let v = AppVersion(tag) else { continue }
            let pre = r.bool("prerelease") || v.prerelease
            if (channel == .stable && pre) || v <= current { continue }
            if let b = best, v <= b.0 { continue }
            let name = "Airhand_\(v)_\(suffix)"
            let assets = (r["assets"] as? [JSON]) ?? []
            guard assets.contains(where: { $0.str("name") == name && ($0.str("browser_download_url") ?? "").hasPrefix(download) }) else { continue }
            let html = r.str("html_url") ?? ""
            best = (v, UpdateRelease(version: v.description, prerelease: pre,
                                     page: html.hasPrefix(pages) ? html : "https://github.com/\(repo)/releases/tag/\(tag)"))
        }
        return best?.1
    }

    /// `owner/repo`
    static func validRepo(_ s: String) -> Bool {
        let parts = s.split(separator: "/", omittingEmptySubsequences: false)
        return parts.count == 2 && parts.allSatisfy { p in
            !p.isEmpty && p.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || "-_.".contains($0)) }
        }
    }
}

/// 检查更新的状态（设置页显示），见文件开头
@Observable
final class Updater {
    enum State: Equatable {
        case idle, checking, upToDate
        case available(UpdateRelease)
        /// 没能检查（技术信息，英文）
        case failed(String)

        var release: UpdateRelease? { if case .available(let r) = self { return r } else { return nil } }
    }

    private(set) var state: State = .idle

    /// 上次自动检查的时间；已经提示过的新版本
    @ObservationIgnored private var lastAuto: Date?
    @ObservationIgnored private var announced: String?

    /// 更新源：构建时的 AIRHAND_UPDATE_REPO，没有设置（或者格式不对）时为 nil：不检查更新
    static let repo: String? = {
        let v = ((Bundle.main.object(forInfoDictionaryKey: "AirhandUpdateRepo") as? String) ?? "").trimmingCharacters(in: .whitespaces)
        return UpdateCheck.validRepo(v) ? v : nil
    }()

    static var current: AppVersion { AppVersion(AppModel.version) ?? AppVersion(major: 0, minor: 0, patch: 0) }

    var enabled: Bool { Updater.repo != nil }

    private var channel: UpdateChannel { UpdateChannel(rawValue: AppModel.shared.settings.updateChannel) ?? .stable }

    /// 回到 Airhand 时调用：打开了自动检查、离上次自动检查超过 6 小时才检查
    func autoCheck() {
        guard enabled, AppModel.shared.settings.checkUpdates else { return }
        if let last = lastAuto, Date().timeIntervalSince(last) < 6 * 3600 { return }
        lastAuto = Date()
        check(manual: false, auto: true)
    }

    /// 换了通道：检查过（或者打开了自动检查）的话按新的通道再查一次
    func channelChanged() {
        guard enabled, state != .checking else { return }
        if state != .idle || AppModel.shared.settings.checkUpdates { check(manual: false) }
    }

    /// 检查。`manual`：用户点的，失败了要说（不是的话失败了不打扰，之前的结果留着）；
    /// `auto`：定时的自动检查，找到了新版本提示一次
    func check(manual: Bool = true, auto: Bool = false) {
        guard let repo = Updater.repo, state != .checking else { return }
        let before = state
        let channel = self.channel
        state = .checking
        Task {
            let result: Result<UpdateRelease?, Error>
            do {
                let list = try await Updater.releases(repo, channel)
                result = .success(UpdateCheck.pick(list, channel: channel, current: Updater.current, repo: repo))
            } catch {
                result = .failure(error)
            }
            await MainActor.run { self.finish(result, before: before, manual: manual, auto: auto, channel: channel) }
        }
    }

    private func finish(_ result: Result<UpdateRelease?, Error>, before: State, manual: Bool, auto: Bool, channel: UpdateChannel) {
        // 检查期间换了通道：按新的通道再查一次
        if channel != self.channel {
            state = before
            check(manual: manual, auto: auto)
            return
        }
        switch result {
        case .success(let found?):
            state = .available(found)
            if auto, announced != found.version {
                announced = found.version
                AppModel.shared.show(L.t("update_found", found.version), action: L.t("update_view")) { [weak self] in self?.openPage() }
            }
        case .success(nil):
            state = .upToDate
        case .failure(let e):
            let keep = !manual && (before.release != nil || before == .upToDate)
            state = keep ? before : .failed(Updater.describe(e))
        }
    }

    /// 在 Safari 里打开发布页面（找到了新版本时是它的页面）：iOS 上只能从那里下载、重新签名后安装
    func openPage() {
        guard let repo = Updater.repo, let url = URL(string: state.release?.page ?? "https://github.com/\(repo)/releases") else { return }
        UIApplication.shared.open(url)
    }

    // ───────────── 网络 ─────────────

    private enum UpdateError: Error {
        case http(Int)
        case format
    }

    private static func describe(_ e: Error) -> String {
        switch e {
        case UpdateError.http(let c) where c == 403 || c == 429: return "GitHub refused the request (HTTP \(c), rate limited?), try again later"
        case UpdateError.http(let c): return "GitHub answered HTTP \(c)"
        case UpdateError.format: return "unexpected answer from GitHub"
        default: return e.localizedDescription
        }
    }

    /// 这个通道上的发布：正式版问 GitHub 标成"最新"的那一个，预发布版要最近的 30 个
    private static func releases(_ repo: String, _ channel: UpdateChannel) async throws -> [JSON] {
        let api = "https://api.github.com/repos/\(repo)/releases"
        var req = URLRequest(url: URL(string: channel == .stable ? "\(api)/latest" : "\(api)?per_page=30")!)
        req.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        req.setValue("Airhand/\(AppModel.version) (ios)", forHTTPHeaderField: "User-Agent")
        req.timeoutInterval = 30
        let (data, resp) = try await URLSession.shared.data(for: req)
        let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
        // 还没有正式版
        if channel == .stable && code == 404 { return [] }
        guard (200..<300).contains(code) else { throw UpdateError.http(code) }
        let obj = try? JSONSerialization.jsonObject(with: data)
        if let one = obj as? JSON { return [one] }
        if let list = obj as? [JSON] { return list }
        throw UpdateError.format
    }
}
