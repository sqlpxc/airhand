package app.airhand.android.core

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class LanTest {
    @Test
    fun parsesAndNormalizesIpLiterals() {
        val addresses = mapOf(
            " 192.168.1.10 " to "192.168.1.10:4434",
            "192.168.1.10:1234" to "192.168.1.10:1234",
            "2001:0DB8:0:0:0:0:0:1" to "[2001:db8::1]:4434",
            "2001:db8::4434" to "[2001:db8::4434]:4434",
            "[::1]" to "[::1]:4434",
            "[::1]:65535" to "[::1]:65535",
            "[fe80::1%2]:4444" to "[fe80::1%2]:4444",
            "[::ffff:c000:201]:4434" to "[::ffff:192.0.2.1]:4434",
            "::FFFF:192.0.2.1" to "[::ffff:192.0.2.1]:4434",
        )
        addresses.forEach { (input, expected) -> assertEquals(input, expected, parseLanAddr(input)) }
        assertEquals("[::1]:1234", parseLanAddr("[::1]", 1234))
        assertNull(parseLanAddr("127.0.0.1", 0))
    }

    @Test
    fun rejectsDomainsAndMalformedAddresses() {
        for (bad in listOf(
            "", "123456", "localhost", "host.example:4434", "127.1", "012.0.0.1", "256.0.0.1",
            "127.0.0.1:0", "127.0.0.1:+1", "127.0.0.1:65536", "127.0.0.1:1/extra",
            "[127.0.0.1]", "[127.0.0.1]:4434", "[::1]:", "[::1]:0", "[::1",
            ":::", "2001::db8::1", "1:2:3:4:5:6:7", "1:2:3:4:5:6:7::8",
            "[::ffff:192.01.2.1]:4434", "[fe80::1%en0]:4434", "[fe80::1%2]", "fe80::1%2",
        )) {
            assertNull(bad, parseLanAddr(bad))
        }
    }

    @Test
    fun formatsControlCodesAndKeepsLanTargetsAsEntered() {
        assertTrue(isLanTarget("127.0.0.1"))
        assertTrue(isLanTarget("[::1]:4434"))
        assertFalse(isLanTarget("123456"))
        assertEquals("123 456", formatTarget("123456"))
        assertEquals("[::1]:4434", formatTarget("[::1]:4434"))
        assertEquals("::FFFF", formatTarget("::FFFF"))
    }

    @Test
    fun bitrateScaleUsesTheSessionLimitAndLogarithmicSteps() {
        for ((lan, max) in listOf(false to 100_000, true to 500_000)) {
            assertEquals(max, maxBitrateKbps(lan))
            assertEquals(500, sliderToBitrate(-1f, lan))
            assertEquals(max, sliderToBitrate(2f, lan))
            assertEquals(0f, bitrateToSlider(0, lan), 0f)
            assertEquals(1f, bitrateToSlider(Int.MAX_VALUE, lan), 0f)
            assertEquals(500, clampBitrateKbps(200, lan))
            assertEquals(max, clampBitrateKbps(600_000, lan))
            assertEquals(8000, sliderToBitrate(bitrateToSlider(8000, lan), lan))
            assertTrue(sliderToBitrate(0.5f, lan) < max / 10)
        }
        assertEquals(150_000, sliderToBitrate(bitrateToSlider(LAN_ULTRA_KBPS, true), true))
        assertEquals("500 kbps", formatBitrate(500))
        assertEquals("1.2 Mbps", formatBitrate(1200))
        assertEquals("8 Mbps", formatBitrate(8000))
        assertEquals("150 Mbps", formatBitrate(LAN_ULTRA_KBPS))
        assertEquals("500 Mbps", formatBitrate(MAX_LAN_BITRATE_KBPS))
    }

    @Test
    fun parsesDiscoveryPeersAndSkipsInvalidAddresses() {
        val entry = JSONObject().put("addr", "[::1]").put("hostName", "PC").put("hostOs", "Linux").put("hostKeyHash", "ab")
        val invalid = JSONObject().put("addr", "host.example")
        assertEquals(emptyList<LanPeer>(), LanPeer.parseList(null))
        assertEquals(listOf(LanPeer("[::1]:4434", "PC", "Linux", "ab")), LanPeer.parseList(JSONArray().put(entry).put(invalid).put(0)))
        val known = LanPeer("[::1]:4434", "PC", "Linux", "56af1e2bfd7d0d624f2a5f8bfbd02811")
        assertTrue(known.matchesHostKey("ab".repeat(32)))
        assertFalse(known.matchesHostKey("cd".repeat(32)))
        assertFalse(known.matchesHostKey("invalid"))
    }
}
