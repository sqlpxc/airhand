package app.airhand.android.data

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class LanTest {
    @Test fun lateTerminalGrantAndUndoCannotRestoreADeletedIdentity() {
        var file = "[]"
        val store = DeviceStore(file) { file = it }
        val address = "10.0.0.7:4434"
        val id = deviceKey(Lan.SERVER, address)
        fun grant(key: String, active: Boolean) =
            store.connected(Lan.SERVER, address, "Desk", "Linux", null, key) { active }
        grant("ab".repeat(32), true)
        val old = store.get(id)!!
        store.delete(id)
        grant(old.hostKey!!, false)
        assertNull(store.get(id))
        grant("cd".repeat(32), true)
        store.restore(old)
        assertEquals("cd".repeat(32), store.get(id)?.hostKey)
        store.clear()
        grant(old.hostKey, false)
        assertNull(DeviceStore(file) {}.get(id))
    }

    @Test fun canonicalDestinationsMatchTheNativeLanParser() {
        for ((input, expected) in mapOf(
            "192.168.0.14" to "192.168.0.14:4434",
            " 10.0.0.1:65535 " to "10.0.0.1:65535",
            "172.16.0.1:04434" to "172.16.0.1:4434",
            "172.31.255.254:1" to "172.31.255.254:1",
            "100.64.0.0" to "100.64.0.0:4434",
            "100.127.255.255:5555" to "100.127.255.255:5555",
            "airhand://lan/100.101.102.103:4434" to "100.101.102.103:4434",
            "fdab:0::5" to "[fdab::5]:4434",
            "[fdab::5]" to "[fdab::5]:4434",
            "[FC00:0:0:0:0:0:0:9]:1234" to "[fc00::9]:1234",
            "[fdff:0:0:2:0:0:0:1]:4434" to "[fdff:0:0:2::1]:4434",
            "airhand://lan/[fd00::1]:4434" to "[fd00::1]:4434",
        )) {
            assertEquals(input, expected, Lan.input(input))
            assertEquals(expected, Lan.address(expected))
            assertTrue(input, Lan.looksLikeAddress(input))
        }
        assertFalse(Lan.looksLikeAddress("Airhand control code: 123 456\nServer: 192.168.0.1:4433"))
        assertFalse(Lan.looksLikeAddress("123-456"))
    }

    @Test fun onlyNumericUnscopedLanDestinationsAndValidPortsAreAccepted() {
        for (bad in listOf(
            "", "lan", "123456", "10.0.1", "10.0.0.01:123", "10.0.0.256:123", "10.0.0.1:0", "10.0.0.1:-1",
            "10.0.0.1:65536", "10.0.0.1:+5", "10.0.0.1:４４３４", "localhost:4434", "192.168.example.com:1",
            "10.0.0.1.evil:4434", "user@192.168.0.2:1", "https://10.0.0.1:4434", "10.0.0.1:4434?code=123456",
            "10.0.0.1:99/path", "10.0.0.1:4434\nsecret", "10.0.0.1:4434#secret", "127.0.0.1", "169.254.169.254",
            "100.63.255.255", "100.128.0.0", "100.64.0.1:0", "[::ffff:100.64.0.1]:4434",
            "0.0.0.0", "8.8.8.8:123", "172.15.255.255", "172.32.0.1", "192.169.1.2", "224.0.0.1",
            "[::1]:1", "ff02::1", "fe80::1", "2001:db8::1", "[fd00::1%3]:4444", "[fd00::1%0]:4444",
            "[::ffff:127.0.0.1]:4434", "[::ffff:10.0.0.1]:4434", "[fd00::1::1]:1", "[fd00::g]:1", "[fd00::1]:",
            "[fd::1]:1", "[fbff::1]:1", "[fe00::1]:1", "fc00::1%eth0", "x".repeat(1000),
        )) assertNull(bad, Lan.input(bad))
        for (bad in listOf("", "0", "00000", "65536", "99999999", "0x10", " +1", "１")) assertNull(Lan.port(bad))
    }

    @Test fun savedLanPinsAreScopedByCanonicalAddressAndNeverKeepRelayTokens() {
        var file = "[]"
        val desk = "[fd00::1]:4434"
        val other = "[fd00::1]:4435"
        val relay = "10.0.0.1:4434"
        val key = "ab".repeat(32)
        val token = "cd".repeat(16)
        val store = DeviceStore(file) { file = it }
        store.connected(relay, "123456", "Relay", "Mac", token, "ef".repeat(32))
        store.connected("lan", "[FD00:0::1]:4434", "LAN", "Mac", token, key)
        store.rename(deviceKey("lan", desk), "Office")
        store.connected("lan", desk, "", "", null, null)
        store.connected("lan", other, "Other", "Linux", null, "11".repeat(32))
        store.connected("lan", "123456", "", "", null, key)
        val corrupted = JSONArray(file)
            .put(SavedDevice("8.8.8.8:4434", "lan", hostKey = key).toJson())
            .put(SavedDevice("123456", "lan", hostKey = key).toJson())
            .put(SavedDevice("192.168.2.2:4434", "lan", hostKey = key, resume = token).toJson())
        val loaded = DeviceStore(corrupted.toString()) {}
        assertEquals(4, loaded.flow.value.size)
        val saved = loaded.get(deviceKey("lan", "[FD00::1]:04434"))!!
        assertEquals("lan/$desk", saved.id)
        assertEquals("Office", saved.title())
        assertEquals(key, saved.hostKey)
        assertTrue(loaded.flow.value.filter { it.server == "lan" }.all { it.resume == null })
        assertEquals("11".repeat(32), loaded.get(deviceKey("lan", other))?.hostKey)
        assertEquals(token, loaded.get(deviceKey(relay, "123456"))?.resume)
        assertEquals("ef".repeat(32), loaded.get(deviceKey(relay, "123456"))?.hostKey)
    }

    @Test fun controlWorksWithoutRelaysAndCannotEnableTheListener() {
        val empty = Settings.parse(JSONObject())
        assertEquals("lan", empty.controllerServer)
        assertFalse(empty.lanEnabled)
        assertEquals(4434, empty.lanPort)
        assertNull(Relay.canonicalAddress("lan"))
        val relay = empty.withRelay(null, "home:4433", "")
        val lan = relay.copy(lanControl = true)
        val saved = Settings.parse(lan.toJson())
        assertEquals("lan", saved.controllerServer)
        assertEquals(relay.relays, saved.relays)
        assertFalse(saved.lanEnabled)
        assertEquals(relay, saved.selectRelay("home:4433"))
        assertEquals("home:4433", relay.copy(lanEnabled = true).controllerServer)
        assertEquals("lan", relay.withoutRelay("home:4433").controllerServer)
        for (bad in listOf(0, -1, 65536, "4434", 100.2, JSONObject.NULL)) {
            val loaded = Settings.parse(lan.toJson().put("lanEnabled", true).put("lanPort", bad))
            assertFalse(loaded.lanEnabled)
            assertEquals(4434, loaded.lanPort)
        }
        assertFalse(Settings.parse(lan.toJson().put("lanEnabled", "true")).lanEnabled)
    }
}
