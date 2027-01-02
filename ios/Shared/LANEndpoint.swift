import Darwin
import Foundation

/// `lan` 是独立的设备和密钥命名空间，不是服务器地址。只接受私网或 CGNAT 数字地址，绝不查 DNS。
struct LANEndpoint: Equatable, Identifiable {
    static let server = "lan"
    static let defaultPort = 4434
    private static let prefix = "airhand://lan/"

    let host: String
    let port: Int
    var address: String { host.contains(":") ? "[\(host)]:\(port)" : "\(host):\(port)" }
    var id: String { address }
    var qrPayload: String { Self.prefix + address }

    static func parsePort(_ text: String) -> Int? {
        guard (1...5).contains(text.utf8.count), text.utf8.allSatisfy({ (48...57).contains($0) }),
              let value = UInt16(text), value > 0 else { return nil }
        return Int(value)
    }

    init?(_ text: String) {
        guard text.utf8.count <= 64, let split = text.lastIndex(of: ":"),
              let port = Self.parsePort(String(text[text.index(after: split)...])) else { return nil }
        self.port = port
        let literal = text[..<split]
        if literal.first == "[", literal.last == "]" {
            let ip = String(literal.dropFirst().dropLast())
            guard ip.allSatisfy({ $0.isASCII && ($0.isHexDigit || $0 == ":") }) else { return nil }
            var value = in6_addr()
            var output = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
            guard inet_pton(AF_INET6, ip, &value) == 1,
                  inet_ntop(AF_INET6, &value, &output, socklen_t(INET6_ADDRSTRLEN)) != nil else { return nil }
            host = String(cString: output)
            // fc00::/7。不能只比较文本前缀：fc::1 和 fd1::1 的高字节都不是 fc/fd。
            guard host.prefix(while: { $0 != ":" }).count == 4, host.hasPrefix("fc") || host.hasPrefix("fd") else { return nil }
        } else {
            let parts = literal.split(separator: ".", omittingEmptySubsequences: false)
            guard parts.count == 4, parts.allSatisfy({ part in
                guard let octet = UInt8(part) else { return false }
                return String(octet) == part
            }),
                  let first = UInt8(parts[0]), let second = UInt8(parts[1]) else { return nil }
            switch (first, second) {
            case (10, _), (100, 64...127), (172, 16...31), (192, 168):
                host = String(literal)
            default:
                return nil
            }
        }
    }

    /// 扫码不能带参数、配对码或任何额外文本；只认与本机生成格式完全一致的内容。
    static func scanned(_ payload: String) -> Self? {
        guard payload.utf8.count <= prefix.utf8.count + 64, payload.hasPrefix(prefix),
              let endpoint = Self(String(payload.dropFirst(prefix.count))),
              endpoint.qrPayload == payload else { return nil }
        return endpoint
    }

    static func pasted(_ text: String) -> Self? {
        guard text.utf8.count <= 200 else { return nil }
        let value = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if let target = Self(value) ?? scanned(value) { return target }
        // 手动输入可省略默认端口。裸 IPv6 的最后一组始终属于地址，不猜测端口。
        guard value.utf8.count <= 64 else { return nil }
        if value.contains(":"), value.first != "[" { return Self("[\(value)]:\(defaultPort)") }
        return Self("\(value):\(defaultPort)")
    }

    /// URL 在交给 onOpenURL 之前可能已由系统转义了 IPv6 方括号。不要对路径做通用解码。
    static func opened(_ url: URL) -> Self? {
        scanned(url.absoluteString.replacingOccurrences(of: "%5B", with: "[").replacingOccurrences(of: "%5D", with: "]"))
    }
}
