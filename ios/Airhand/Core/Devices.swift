import Foundation
import Observation

/// 只在本机存储用，协议里仍然传六位码。
func deviceKey(_ server: String, _ code: String) -> String { "\(server.lowercased())/\(code)" }

/// “我的设备”里的一台设备：连接成功时自动保存，下次点一下就连
struct SavedDevice: Codable, Equatable, Identifiable {
    var code: String
    /// 对方报告的名称
    var name: String
    /// 用户起的名字（优先显示）
    var alias: String = ""
    var hostOs: String = ""
    var lastConnected: Double = 0
    /// 重连凭证（32 位十六进制）
    var resume: String = ""
    /// 对方的端到端加密公钥（64 位十六进制）：之后只认它
    var hostKey: String? = nil
    /// 旧版设备记录没有这两项，和关闭一样。只用于新建的远程桌面。
    var autoPrivacy: Bool? = nil
    var autoHostMute: Bool? = nil

    /// 只有旧记录没有服务器；读取时一次性归到升级前的主服务器。
    var server: String?
    var id: String { deviceKey(server ?? "", code) }
    var title: String { !alias.isEmpty ? alias : (!name.isEmpty ? name : Code.format(code)) }
    var os: OsKind { OsKind.of(hostOs) }
}

@Observable
final class DeviceStore {
    private(set) var list: [SavedDevice] = []
    private let file: String

    init(primary: String, file: String = "devices.json") {
        self.file = file
        list = SharedStore.read(file, as: [SavedDevice].self) ?? []
        sort()
        if list.contains(where: { $0.server == nil }) {
            for i in list.indices where list[i].server == nil { list[i].server = primary }
            save()
        }
    }

    func get(_ id: String) -> SavedDevice? { list.first { $0.id == id } }
    func devices(on server: String) -> [SavedDevice] { list.filter { $0.server?.lowercased() == server.lowercased() } }

    /// 开始会话时记下（名称、系统、凭证、对方公钥）
    func connected(server: String, code: String, name: String, os: String, resume: String, hostKey: String?) {
        var d = get(deviceKey(server, code)) ?? SavedDevice(code: code, name: name, server: server)
        if !name.isEmpty { d.name = name }
        if !os.isEmpty { d.hostOs = os }
        if !resume.isEmpty { d.resume = resume }
        if let hostKey, !hostKey.isEmpty { d.hostKey = hostKey }
        d.lastConnected = Date().timeIntervalSince1970
        restore(d)
    }

    func rename(_ id: String, to alias: String) {
        guard let i = list.firstIndex(where: { $0.id == id }) else { return }
        list[i].alias = alias.trimmingCharacters(in: .whitespacesAndNewlines)
        save()
    }

    func setAutoPrivacy(_ id: String, on: Bool) {
        guard let i = list.firstIndex(where: { $0.id == id }) else { return }
        list[i].autoPrivacy = on
        save()
    }

    func setAutoHostMute(_ id: String, on: Bool) {
        guard let i = list.firstIndex(where: { $0.id == id }) else { return }
        list[i].autoHostMute = on
        save()
    }

    func remove(_ id: String) {
        list.removeAll { $0.id == id }
        save()
    }

    func restore(_ d: SavedDevice) {
        list.removeAll { $0.id == d.id }
        list.append(d)
        save()
    }

    func clear() {
        list = []
        save()
    }

    private func sort() { list.sort { $0.lastConnected > $1.lastConnected } }

    private func save() {
        sort()
        SharedStore.write(file, list)
    }
}
