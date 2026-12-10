package app.airhand.android.core

import org.json.JSONArray
import java.security.MessageDigest
import kotlin.math.ln
import kotlin.math.pow
import kotlin.math.roundToInt

const val DEFAULT_LAN_PORT = 4434
const val MIN_BITRATE_KBPS = 500
const val MAX_RELAY_BITRATE_KBPS = 100_000
const val MAX_LAN_BITRATE_KBPS = 500_000
const val LAN_ULTRA_KBPS = 150_000

data class LanPeer(val addr: String, val hostName: String, val hostOs: String, val hostKeyHash: String) {
    fun matchesHostKey(key: String?): Boolean {
        if (key == null || !publicKey.matches(key)) return false
        val digest = MessageDigest.getInstance("SHA-256")
        digest.update("airhand-lan-key-v1".toByteArray(Charsets.US_ASCII))
        val bytes = ByteArray(32) { key.substring(it * 2, it * 2 + 2).toInt(16).toByte() }
        return hostKeyHash.equals(hex(digest.digest(bytes).copyOf(16)), ignoreCase = true)
    }

    companion object {
        private val publicKey = Regex("[0-9a-fA-F]{64}")

        fun parseList(arr: JSONArray?): List<LanPeer> = List(arr?.length() ?: 0) { arr?.optJSONObject(it) }
            .mapNotNull { peer ->
                peer ?: return@mapNotNull null
                val addr = parseLanAddr(peer.optString("addr")) ?: return@mapNotNull null
                LanPeer(addr, peer.optString("hostName"), peer.optString("hostOs"), peer.optString("hostKeyHash"))
            }
    }
}

private val bracketed = Regex("""\[([^\]]+)](?::([0-9]+))?""")
private val ipv4Target = Regex("""([0-9.]+)(?::([0-9]+))?""")
private val ipv4Octet = Regex("""0|[1-9][0-9]{0,2}""")
private val ipv6Group = Regex("[0-9a-fA-F]{1,4}")
private val digits = Regex("[0-9]+")

fun parseLanPort(input: String): Int? {
    val port = input.trim()
    return port.takeIf(digits::matches)?.toIntOrNull()?.takeIf { it in 1..65535 }
}

private fun ipv4(input: String): List<Int>? {
    val parts = input.split('.')
    if (parts.size != 4 || parts.any { !ipv4Octet.matches(it) || it.toInt() > 255 }) return null
    return parts.map(String::toInt)
}

/** Parse and compress IPv6 groups without calling a DNS-capable address API. */
private fun ipv6(input: String): String? {
    if (':' !in input) return null
    val tail = input.substringAfterLast(':')
    val expanded = if ('.' in tail) {
        val v4 = ipv4(tail) ?: return null
        val high = (v4[0] shl 8) or v4[1]
        val low = (v4[2] shl 8) or v4[3]
        input.substringBeforeLast(':') + ":" + high.toString(16) + ":" + low.toString(16)
    } else input

    val halves = expanded.split("::")
    if (halves.size > 2) return null
    fun groups(half: String): List<Int>? {
        if (half.isEmpty()) return emptyList()
        val parts = half.split(':')
        if (!parts.all(ipv6Group::matches)) return null
        return parts.map { it.toInt(16) }
    }

    val left = groups(halves[0]) ?: return null
    val right = if (halves.size == 2) groups(halves[1]) ?: return null else emptyList()
    val missing = 8 - left.size - right.size
    if ((halves.size == 1 && missing != 0) || (halves.size == 2 && missing < 1)) return null
    val words = left + List(missing) { 0 } + right

    if (words.take(5).all { it == 0 } && words[5] == 0xffff) {
        return "::ffff:${words[6] shr 8}.${words[6] and 255}.${words[7] shr 8}.${words[7] and 255}"
    }
    var bestStart = 0
    var bestLength = 1
    var start = 0
    while (start < words.size) {
        if (words[start] != 0) {
            start++
            continue
        }
        var end = start + 1
        while (end < words.size && words[end] == 0) end++
        if (end - start > bestLength) {
            bestLength = end - start
            bestStart = start
        }
        start = end
    }
    val parts = words.map { it.toString(16) }
    if (bestLength == 1) return parts.joinToString(":")
    return parts.take(bestStart).joinToString(":") + "::" +
        parts.drop(bestStart + bestLength).joinToString(":")
}

/** An explicit IPv6 port requires brackets. Rust accepts numeric scope IDs on bracketed socket addresses. */
fun parseLanAddr(input: String, defaultPort: Int = DEFAULT_LAN_PORT): String? {
    val value = input.trim()
    val fallback = defaultPort.takeIf { it in 1..65535 }
    bracketed.matchEntire(value)?.let { match ->
        val explicit = match.groups[2]?.value
        val port = (if (explicit == null) fallback else parseLanPort(explicit)) ?: return null
        val host = match.groupValues[1].split('%')
        val ip = ipv6(host[0]) ?: return null
        val scope = when (host.size) {
            1 -> 0L
            2 -> host[1].takeIf { explicit != null && digits.matches(it) }?.toLongOrNull()
                ?.takeIf { it in 0..0xffff_ffffL } ?: return null
            else -> return null
        }
        return "[$ip${if (scope == 0L) "" else "%$scope"}]:$port"
    }
    ipv4Target.matchEntire(value)?.let { match ->
        val ip = match.groupValues[1]
        if (ipv4(ip) == null) return null
        val explicit = match.groups[2]?.value
        val port = (if (explicit == null) fallback else parseLanPort(explicit)) ?: return null
        return "$ip:$port"
    }
    val ip = ipv6(value) ?: return null
    return "[$ip]:${fallback ?: return null}"
}

fun isLanTarget(target: String): Boolean = parseLanAddr(target) != null

fun formatTarget(target: String): String = Code.parse(target)?.let(Code::format) ?: target

fun maxBitrateKbps(lan: Boolean): Int = if (lan) MAX_LAN_BITRATE_KBPS else MAX_RELAY_BITRATE_KBPS

fun clampBitrateKbps(kbps: Int, lan: Boolean): Int = kbps.coerceIn(MIN_BITRATE_KBPS, maxBitrateKbps(lan))

fun bitrateToSlider(kbps: Int, lan: Boolean): Float {
    val ratio = clampBitrateKbps(kbps, lan).toDouble() / MIN_BITRATE_KBPS
    return (ln(ratio) / ln(maxBitrateKbps(lan).toDouble() / MIN_BITRATE_KBPS)).toFloat()
}

fun sliderToBitrate(pos: Float, lan: Boolean): Int {
    if (pos.isNaN() || pos <= 0f) return MIN_BITRATE_KBPS
    if (pos >= 1f) return maxBitrateKbps(lan)
    val kbps = MIN_BITRATE_KBPS * (maxBitrateKbps(lan).toDouble() / MIN_BITRATE_KBPS).pow(pos.toDouble())
    val step = when {
        kbps >= 100_000 -> 5_000
        kbps >= 10_000 -> 1_000
        else -> 100
    }
    return clampBitrateKbps((kbps / step).roundToInt() * step, lan)
}

fun formatBitrate(kbps: Int): String {
    if (kbps < 1000) return "$kbps kbps"
    val remainder = kbps % 1000
    val decimal = if (remainder == 0) "" else "." + remainder.toString().padStart(3, '0').trimEnd('0')
    return "${kbps / 1000}$decimal Mbps"
}
