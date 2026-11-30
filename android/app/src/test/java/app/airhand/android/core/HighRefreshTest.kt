package app.airhand.android.core

import app.airhand.android.controller.Commands
import org.junit.Assert.*
import org.junit.Test

class HighRefreshTest {
    @Test fun highRefreshPresetsSurviveSettingsAndWireRoundTrip() {
        for (preset in listOf(Preset.FAST120, Preset.HD120, Preset.NATIVE120)) {
            assertEquals(preset, Preset.of(preset.id))
            for (codec in listOf(Codec.H264, Codec.H265)) {
                val q = preset.quality(codec)
                assertEquals(preset, Preset.match(q))
                val json = q.toJson()
                assertEquals(120, json.getInt("fps"))
                assertEquals(codec.wire, json.getString("codec"))
                assertTrue(json.getBoolean("adaptive"))
                assertTrue(json.getInt("bitrateKbps") in 100..100000)
                assertEquals(preset.maxShort, json.getInt("maxShort"))
                val cmd = Commands.settings(7, q)
                assertEquals(120, cmd.getJSONObject("settings").getInt("fps"))
            }
        }
    }
    @Test fun oldSavedSelectionsKeepTheirMeaning() {
        assertEquals(60, Preset.of("hd").fps)
        assertEquals(60, Preset.of("native").fps)
        assertEquals(Preset.BALANCED, Preset.of("unknown"))
        assertEquals(0, Preset.NATIVE120.maxShort)
    }
}
