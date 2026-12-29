import CryptoKit
import Darwin
import Foundation

/// App 和屏幕广播扩展共用的存储：都在 App Group 的共享目录里（没有 App Group 时退回 App 自己的目录，
/// 例如没签名的调试构建；那样扩展读不到，共享本机就用不了）。只有这台设备上 Airhand 自己的两个进程能读，
/// 不备份，卸载应用时系统一并删除。
enum SharedStore {
    static let group: String = (Bundle.main.object(forInfoDictionaryKey: "AirhandAppGroup") as? String)
        .flatMap { $0.isEmpty ? nil : $0 } ?? "group.app.airhand.ios"

    static let dir: URL = {
        let fm = FileManager.default
        let base = fm.containerURL(forSecurityApplicationGroupIdentifier: group)
            ?? fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        let d = base.appendingPathComponent("Airhand", isDirectory: true)
        try? fm.createDirectory(at: d, withIntermediateDirectories: true)
        var u = d
        var v = URLResourceValues()
        v.isExcludedFromBackup = true
        try? u.setResourceValues(v)
        return d
    }()

    static var hasGroup: Bool { FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group) != nil }

    static func url(_ name: String) -> URL { dir.appendingPathComponent(name) }

    static func read<T: Decodable>(_ name: String, as: T.Type) -> T? {
        guard let d = try? Data(contentsOf: url(name)) else { return nil }
        return try? JSONDecoder().decode(T.self, from: d)
    }

    static func write<T: Encodable>(_ name: String, _ v: T) {
        try? put(name, v)
    }

    /// 不把读失败当成初次启动：否则可能恢复已经删掉的编译时服务器，或覆盖已验证的证书。
    static func existing<T: Decodable>(_ name: String, as: T.Type) throws -> T? {
        do {
            return try JSONDecoder().decode(T.self, from: Data(contentsOf: url(name)))
        } catch let e as CocoaError where e.code == .fileReadNoSuchFile {
            return nil
        }
    }

    static func put<T: Encodable>(_ name: String, _ v: T) throws {
        try JSONEncoder().encode(v).write(to: url(name), options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
    }

    /// 原子替换只能保护单次写入。两个进程读、改、写时锁定同一个不被替换的文件。
    private static let profileLock = NSLock()

    static func locked<T>(_ work: () throws -> T) throws -> T {
        profileLock.lock()
        defer { profileLock.unlock() }
        let fd = open(url("profile.lock").path, O_CREAT | O_RDWR | O_CLOEXEC, mode_t(0o600))
        guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        defer { close(fd) }
        while flock(fd, LOCK_EX) != 0 {
            if errno != EINTR { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        }
        defer { flock(fd, LOCK_UN) }
        return try work()
    }

    static func readRaw(_ name: String) -> JSON? {
        guard let d = try? Data(contentsOf: url(name)) else { return nil }
        return Json.parse(d)
    }

    static func writeRaw(_ name: String, _ o: Any) {
        try? Json.string(o).data(using: .utf8)?.write(to: url(name), options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
    }

    static func remove(_ name: String) { try? FileManager.default.removeItem(at: url(name)) }
}

/// 首页输入或粘贴控制码时的连接方式。
enum ConnectMode: String, CaseIterable, Codable {
    case control, viewOnly = "view_only", extend = "extension_mode", terminal
}

/// 设置（App 和扩展都读；只有 App 写）
struct AppSettings: Codable, Equatable {
    var route: RoutePolicy = .auto
    var relays: [Relay] = []
    /// 远程页上次选中的中转地址；切换到局域网时仍保留。
    var selectedServer = "" {
        didSet { selectedServer = relay(selectedServer)?.server ?? relay(oldValue)?.server ?? relays.first?.server ?? "" }
    }
    var useLAN = false
    var controllerServer: String { useLAN || relays.isEmpty ? LANEndpoint.server : selectedServer }
    /// 控制端无需开启共享。下面两个设置仅在系统屏幕直播期间生效。
    var lanEnabled = false
    var lanPort = LANEndpoint.defaultPort
    var sharedServers: [String] {
        (lanEnabled ? [LANEndpoint.server] : []) + relays.filter(\.share).map(\.server)
    }
    var deviceName: String = ""
    var preset: String = Preset.default.rawValue {
        didSet { resolution = Preset.of(preset).resolution }
    }
    var resolution: StreamResolution = .auto
    /// 用户选的编码格式（空 = 自动）
    var codec: String = ""
    /// auto / trackpad / touch
    var touchMode: String = "auto"
    var followPhoneOrientation: Bool = false
    var audio: Bool = true
    var avSync: Bool = false
    var navKeys: Bool = true
    var localCursor: Bool = true
    var doubleTapKeyboard: Bool = false
    var tipsShown: Bool = false
    /// 更新通道：stable（默认）/ prerelease（见 Updater.swift 的 UpdateChannel）
    var updateChannel: String = "stable"
    /// 回到 Airhand 时自动检查更新（最多 6 小时一次）
    var checkUpdates: Bool = true
    /// 远程终端的字号（终端页面的 CSS 像素，8...28）：双指缩放、菜单里改，所有终端共用
    var terminalFont: Int = 13
    var codeMode: ConnectMode = .control

    /// 只有全新安装才放入编译时的服务器。它和后来添加的条目一样可以暂停、编辑、删除。
    init(seed: String = BuildDefaults.server, fingerprint: String = BuildDefaults.fingerprint) {
        guard let address = Relay.canonicalAddress(seed), let pin = Relay.normalizeFp(fingerprint) else { return }
        relays = [Relay(server: address, fingerprint: pin, share: true)]
        selectedServer = address
    }

    private struct Entry: Decodable {
        let relay: Relay?
        init(from decoder: Decoder) { relay = try? Relay(from: decoder) }
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let d = AppSettings(seed: "")
        route = (try? c.decode(RoutePolicy.self, forKey: .route)) ?? d.route
        let entries = try c.decodeIfPresent([Entry].self, forKey: .relays) ?? []
        relays = Relay.validated(entries.compactMap(\.relay))
        let selected = (try? c.decode(String.self, forKey: .selectedServer)).flatMap(Relay.canonicalAddress)
        selectedServer = relays.first { $0.server == selected }?.server ?? relays.first?.server ?? ""
        useLAN = (try? c.decode(Bool.self, forKey: .useLAN)) ?? false
        if let port = try? c.decode(Int.self, forKey: .lanPort), (1...65535).contains(port) {
            lanPort = port
            lanEnabled = (try? c.decode(Bool.self, forKey: .lanEnabled)) ?? false
        }
        deviceName = (try? c.decode(String.self, forKey: .deviceName)) ?? d.deviceName
        preset = (try? c.decode(String.self, forKey: .preset)) ?? d.preset
        resolution = (try? c.decode(StreamResolution.self, forKey: .resolution)) ?? Preset.of(preset).resolution
        codec = (try? c.decode(String.self, forKey: .codec)) ?? d.codec
        touchMode = (try? c.decode(String.self, forKey: .touchMode)) ?? d.touchMode
        followPhoneOrientation = (try? c.decode(Bool.self, forKey: .followPhoneOrientation)) ?? d.followPhoneOrientation
        audio = (try? c.decode(Bool.self, forKey: .audio)) ?? d.audio
        avSync = (try? c.decode(Bool.self, forKey: .avSync)) ?? d.avSync
        navKeys = (try? c.decode(Bool.self, forKey: .navKeys)) ?? d.navKeys
        localCursor = (try? c.decode(Bool.self, forKey: .localCursor)) ?? d.localCursor
        doubleTapKeyboard = (try? c.decode(Bool.self, forKey: .doubleTapKeyboard)) ?? d.doubleTapKeyboard
        tipsShown = (try? c.decode(Bool.self, forKey: .tipsShown)) ?? d.tipsShown
        updateChannel = (try? c.decode(String.self, forKey: .updateChannel)).flatMap { ["stable", "prerelease"].contains($0) ? $0 : nil } ?? d.updateChannel
        checkUpdates = (try? c.decode(Bool.self, forKey: .checkUpdates)) ?? d.checkUpdates
        terminalFont = (try? c.decode(Int.self, forKey: .terminalFont)).flatMap { (8...28).contains($0) ? $0 : nil } ?? d.terminalFont
        codeMode = (try? c.decode(ConnectMode.self, forKey: .codeMode)) ?? d.codeMode
    }

    static func load() -> AppSettings {
        (try? HostStore.shared.transaction { $0.settings }) ?? AppSettings(seed: "")
    }
}

/// 编译时写进 Info.plist 的默认服务器（AIRHAND_SERVER / AIRHAND_SERVER_FP）
enum BuildDefaults {
    static var server: String { plist("AirhandServer") }
    static var fingerprint: String { plist("AirhandServerFingerprint") }

    private static func plist(_ k: String) -> String {
        let v = (Bundle.main.object(forInfoDictionaryKey: k) as? String) ?? ""
        return v.hasPrefix("$(") ? "" : v.trimmingCharacters(in: .whitespaces)
    }
}

/// 仅供控制端。并发启动多条控制连接时，也只生成一次；每个被控端由 Rust 独立生成身份。
enum IdentityStore {
    struct File: Codable { var key: String }

    static func controllerKey() throws -> String {
        try SharedStore.locked {
            let file = "controller-identity.json"
            if let saved = try SharedStore.existing(file, as: File.self) {
                guard saved.key.utf8.count == 64, saved.key.allSatisfy({ $0.isASCII && $0.isHexDigit }) else {
                    throw CocoaError(.fileReadCorruptFile)
                }
                return saved.key
            }
            let key = hexString(Curve25519.KeyAgreement.PrivateKey().rawRepresentation)
            try SharedStore.put(file, File(key: key))
            return key
        }
    }
}

/// 进程之间的通知（Darwin notify）：只是“有变化了，去读文件”
enum IPC {
    static let hostLive = "app.airhand.ios.host.live"
    static let hostCommand = "app.airhand.ios.host.command"

    private final class Box { var f: () -> Void; init(_ f: @escaping () -> Void) { self.f = f } }
    private static var boxes: [String: Box] = [:]
    private static let lock = NSLock()

    static func post(_ name: String) {
        CFNotificationCenterPostNotification(CFNotificationCenterGetDarwinNotifyCenter(), CFNotificationName(name as CFString), nil, nil, true)
    }

    /// 观察一个通知（每个名字一个回调，在主线程上调用）
    static func observe(_ name: String, _ f: @escaping () -> Void) {
        lock.lock()
        defer { lock.unlock() }
        // 保持观察者地址稳定。更换广播时，Darwin 可能还有旧通知正在递送。
        if let old = boxes[name] {
            old.f = f
            return
        }
        let box = Box(f)
        boxes[name] = box
        CFNotificationCenterAddObserver(CFNotificationCenterGetDarwinNotifyCenter(), Unmanaged.passUnretained(box).toOpaque(), { _, observer, _, _, _ in
            guard let observer else { return }
            let box = Unmanaged<Box>.fromOpaque(observer).takeUnretainedValue()
            DispatchQueue.main.async {
                let callback = IPC.lock.withLock { box.f }
                callback()
            }
        }, name as CFString, nil, .deliverImmediately)
    }
}
