package app.airhand.android.data

/** `lan` 是原生桥接和本地设备/凭据的保留命名空间，不是中转服务器。 */
object Lan {
    const val SERVER = "lan"
    const val DEFAULT_PORT = 4434
    private const val PREFIX = "airhand://lan/"

    fun port(text: String): Int? {
        if (text.length !in 1..5 || text.any { it !in '0'..'9' }) return null
        return text.toInt().takeIf { it in 1..65535 }
    }

    /** 只复用纯数字 IP 解析和 IPv6 压缩，不查 DNS，不接受区域标识、映射地址或公网地址。 */
    fun address(input: String): String? {
        val raw = input.trim()
        if (raw.length > 64 || '%' in raw) return null
        if (port(raw.substringAfterLast(':')) == null) return null
        val address = Relay.canonicalAddress(raw) ?: return null
        val host = address.substringBeforeLast(':')
        if (host.startsWith('[')) {
            val prefix = host.substring(1).substringBefore(':').toIntOrNull(16) ?: return null
            return address.takeIf { prefix in 0xfc00..0xfdff }
        }
        if (host.any { it !in '0'..'9' && it != '.' }) return null
        val (a, b) = host.split('.').map { it.toInt() }
        return address.takeIf {
            when (a) {
                10 -> true
                100 -> b in 64..127 // RFC 6598 (CGNAT)
                172 -> b in 16..31
                192 -> b == 168
                else -> false
            }
        }
    }

    /** QR 只含规范地址。扫码不接受普通网址、额外路径、参数或携带配对码的内容。 */
    fun qr(target: String): String = PREFIX + requireNotNull(address(target))

    fun scan(payload: String): String? {
        if (!payload.startsWith(PREFIX)) return null
        val raw = payload.substring(PREFIX.length)
        return address(raw)?.takeIf { it == raw }
    }

    /** 手动只输入 IP 时与 Rust 一样使用默认端口；IPv6 自定义端口必须加方括号。 */
    fun input(text: String): String? {
        val raw = text.trim()
        if (raw.startsWith(PREFIX)) return scan(raw)
        if (raw.length !in 1..64) return null
        return when {
            ':' !in raw || raw.endsWith(']') -> address("$raw:$DEFAULT_PORT")
            !raw.startsWith('[') && raw.count { it == ':' } > 1 -> address("[$raw]:$DEFAULT_PORT")
            else -> address(raw)
        }
    }

    /** 中转的完整分享文本也可能包含服务器 IP，不能把它当作一条地址。 */
    fun looksLikeAddress(text: String): Boolean {
        val raw = text.trim()
        return raw.startsWith("airhand://", ignoreCase = true) || raw.startsWith('[') ||
            raw.none { it.isWhitespace() } && (raw.count { it == '.' } >= 3 || raw.count { it == ':' } >= 2)
    }
}
