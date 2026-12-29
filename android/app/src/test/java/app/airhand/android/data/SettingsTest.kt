package app.airhand.android.data

import app.airhand.android.core.Codec
import app.airhand.android.core.Preset
import app.airhand.android.core.Quality
import app.airhand.android.core.RoutePolicy
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SettingsTest {
    @Test fun autoResolutionIsLocalAndDistinctFromExplicitNative() {
        assertTrue(Settings.parse(JSONObject()).autoResolution)
        for (cap in listOf(0, 938)) {
            val fixed = Settings.parse(JSONObject().put("maxShort", cap))
            assertFalse(fixed.autoResolution)
            val auto = fixed.copy(autoResolution = true)
            assertEquals(auto, Settings.parse(auto.toJson()))
            assertFalse(auto.quality().toJson().has("autoResolution"))
        }
        assertTrue(Preset.HD.quality(Codec.RIV).autoResolution)
        assertFalse(Preset.NATIVE.quality(Codec.RIV).autoResolution)
    }

    @Test fun routePreferenceDefaultsAndRoundTrips() {
        assertEquals(RoutePolicy.AUTO, Settings.parse(JSONObject()).route)
        assertEquals(RoutePolicy.AUTO, Settings.parse(JSONObject().put("route", "unknown")).route)
        for (route in RoutePolicy.entries) {
            assertEquals(route, Settings.parse(Settings(route = route).toJson()).route)
        }
    }

    @Test fun languageFollowsSystemUnlessExplicitlyChosen() {
        assertEquals(AppLanguage.SYSTEM, Settings.parse(JSONObject()).language)
        assertEquals(AppLanguage.SYSTEM, Settings.parse(JSONObject().put("language", "unknown")).language)
        assertEquals(AppLanguage.ENGLISH, AppLanguage.of("en-US"))
        assertEquals(AppLanguage.CHINESE, AppLanguage.of("zh"))
        assertEquals(AppLanguage.CHINESE, AppLanguage.of("zh-CN"))
        for (language in AppLanguage.entries) {
            val saved = Settings(language = language).toJson()
            assertEquals(language, Settings.parse(saved).language)
            assertEquals(language != AppLanguage.SYSTEM, saved.has("language"))
        }
    }

    @Test fun qualityUsesExplicitValuesAndPreservesCodecPreference() {
        val native = Settings(codec = Codec.AV1.wire).withQuality(Preset.NATIVE.quality(Codec.AV1))
        assertEquals(Preset.NATIVE.quality(Codec.AV1), Settings.parse(native.toJson()).quality())
        assertFalse(native.toJson().has("preset"))
        assertEquals(Settings(relays = emptyList()), Settings.parse(JSONObject().put("preset", "native").put("codec", "AV1")))
        val custom = native.withQuality(Quality(47, 10751, 938, false, Codec.H264))
        assertEquals(native.codec, custom.codec)
        assertEquals(custom, Settings.parse(custom.toJson()))
        assertEquals(null, Preset.match(native.quality().copy(adaptive = false)))
        val bad = JSONObject().put("fps", 121).put("maxShort", -10).put("bitrateKbps", 100001)
        assertEquals(Settings().quality(), Settings.parse(bad).quality())
    }

    @Test fun unsupportedCodecPreferenceFallsBackToAuto() {
        assertEquals("riv", Settings.parse(JSONObject().put("codec", "riv")).codec)
        for (codec in listOf("av1High", "unsupported")) {
            val settings = Settings.parse(JSONObject().put("codec", codec))
            assertEquals("", settings.codec)
            assertEquals(Settings().quality(), settings.quality())
        }
    }

    @Test fun bitrateRoundTripsAtKbpsPrecision() {
        for (kbps in listOf(100, 501, 1001, 37250, 99999, 100000)) {
            assertEquals(kbps, Quality.parseMbps(Quality.mbps(kbps)))
        }
        assertEquals(1500, Quality.parseMbps("1,5"))
        for (bad in listOf("", "-1", "0.099", "1.0012", "1e9", "100.001", "NaN")) {
            assertEquals(null, Quality.parseMbps(bad))
        }
    }

    @Test
    fun viewOnlyIsOptInAndRemembered() {
        assertEquals(CodeMode.CONTROL, Settings.parse(JSONObject()).codeMode)
        val viewer = Settings(codeMode = CodeMode.VIEW_ONLY)
        assertEquals(viewer, Settings.parse(viewer.toJson()))
        assertFalse(viewer.hostViewOnly)
        val host = Settings(hostViewOnly = true)
        assertEquals(host, Settings.parse(host.toJson()))
        assertEquals(CodeMode.CONTROL, host.codeMode)
    }

    @Test
    fun tvDefaultsToAutoCropAndKeepsSavedModes() {
        assertEquals(ScaleMode.AUTO, Settings().tvScale)
        assertEquals(ScaleMode.AUTO, Settings.parse(JSONObject()).tvScale)
        assertEquals(ScaleMode.AUTO, Settings.parse(JSONObject().put("tvScale", "unknown")).tvScale)
        assertEquals(ScaleMode.FIT, Settings.parse(JSONObject().put("tvScale", "fit")).tvScale)
        for (mode in ScaleMode.entries) {
            assertEquals(mode, Settings.parse(Settings(tvScale = mode).toJson()).tvScale)
        }
    }

    /** 拖动窗口时显示本地光标：默认打开（保存的设置里没有这一项也是打开），关掉之后记得住 */
    @Test
    fun localCursorIsOnByDefaultAndRemembered() {
        assertTrue(Settings().localCursor)
        assertTrue(Settings.parse(JSONObject().put("navKeys", false)).localCursor)
        val off = Settings(localCursor = false)
        assertFalse(Settings.parse(off.toJson()).localCursor)
        assertEquals(off, Settings.parse(off.toJson()))
    }

    /** 外接鼠标滚轮与双指滑动偏好：默认值、范围校验与持久化 */
    @Test
    fun wheelPreferences() {
        val old = Settings.parse(JSONObject())
        assertFalse(old.reverseWheel)
        assertEquals(100, old.wheelSpeed)
        assertEquals(WheelMode.ADAPTIVE, old.wheelMode)
        assertFalse(old.smoothWheel)
        assertEquals(100, old.touchScrollSpeed)
        assertFalse(old.touchScrollFling)
        val custom = Settings(
            reverseWheel = true,
            wheelSpeed = 5,
            wheelMode = WheelMode.LINEAR,
            smoothWheel = true,
            touchScrollSpeed = 10,
            touchScrollFling = true,
        )
        assertEquals(custom, Settings.parse(custom.toJson()))
        assertEquals(100, Settings.parse(JSONObject().put("wheelSpeed", 0)).wheelSpeed)
        assertEquals(100, Settings.parse(JSONObject().put("touchScrollSpeed", 1)).touchScrollSpeed)
        // 双指滚动能设到按 dp 换算之前的速度（密度 3 的手机是 600%）
        assertEquals(600, Settings.parse(JSONObject().put("touchScrollSpeed", 600)).touchScrollSpeed)
    }

    /** 顶部状态浮窗、自动旋转与双击侧边线开关键盘：默认值与持久化 */
    @Test
    fun displayAndInteractionPreferences() {
        val def = Settings()
        assertFalse(def.showStats)
        assertTrue(def.autoRotate)
        assertFalse(def.doubleTapKeyboard)
        val parsedEmpty = Settings.parse(JSONObject())
        assertFalse(parsedEmpty.showStats)
        assertTrue(parsedEmpty.autoRotate)
        assertFalse(parsedEmpty.doubleTapKeyboard)
        val custom = Settings(showStats = true, autoRotate = false, doubleTapKeyboard = true)
        assertEquals(custom, Settings.parse(custom.toJson()))
    }
}
