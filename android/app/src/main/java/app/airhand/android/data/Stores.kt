package app.airhand.android.data

import android.content.Context
import android.os.Build
import android.provider.Settings as SystemSettings
import android.util.AtomicFile
import android.util.Log
import app.airhand.android.core.Codec
import app.airhand.android.core.Preset
import app.airhand.android.core.Quality
import app.airhand.android.core.RoutePolicy
import app.airhand.android.core.UpdateChannel
import app.airhand.android.core.UpdateProxy
import app.airhand.android.core.optStringOrNull
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.IOException

/**
 * 应用的全部数据：都是 JSON 文件，放在应用自己的数据目录（`filesDir`）里。
 * 没有别的地方存东西：卸载时系统把这个目录整个删掉；清单里也关掉了备份和设备迁移。
 */
internal object JsonFile {
    fun read(file: File): String? = try {
        // Let AtomicFile restore its backup before deciding this is a new install.
        String(AtomicFile(file).readFully(), Charsets.UTF_8)
    } catch (e: Exception) {
        if (e is java.io.FileNotFoundException && !file.exists()) null else {
            Log.w("airhand", "can't read ${file.name}: $e")
            "" // Invalid data, not permission to re-enable the build-time relay.
        }
    }

    fun write(file: File, text: String) {
        try {
            commit(file, text)
        } catch (e: Exception) {
            Log.w("airhand", "can't write ${file.name}: $e")
        }
    }

    fun commit(file: File, text: String) {
        val af = AtomicFile(file)
        val bytes = text.toByteArray(Charsets.UTF_8)
        val out = af.startWrite()
        try {
            out.write(bytes)
        } catch (e: Exception) {
            af.failWrite(out)
            throw e
        }
        af.finishWrite(out)
        // Some Android versions only log a failed rename in finishWrite.
        if (!af.readFully().contentEquals(bytes)) throw IOException("save not committed")
    }
}

/** Called under the owning store's lock. Retry serializes the latest state,
 * never a snapshot from before an intervening revocation or deletion. */
private class JsonCommit(private val write: (String) -> Unit) {
    private val failed = MutableStateFlow(false)
    val unsaved = failed.asStateFlow()

    fun save(text: String) {
        failed.value = try {
            write(text)
            false
        } catch (e: Exception) {
            Log.w("airhand", "Storage unavailable: ${e.javaClass.simpleName}")
            true
        }
    }
}

/** 与 res/xml/locales_config.xml 一致。空标签表示跟随系统，不是固定用系统当前的语言。 */
enum class AppLanguage(val tag: String) {
    SYSTEM(""), ENGLISH("en"), CHINESE("zh-CN");

    companion object {
        fun of(tag: String?) = when (tag?.substringBefore('-')) {
            "en" -> ENGLISH
            "zh" -> CHINESE
            else -> SYSTEM
        }
    }
}

/** 操作方式：自动（电脑用触控板，手机用触屏）/ 触控板 / 触屏 */
enum class TouchMode(val id: String) {
    AUTO("auto"), TRACKPAD("trackpad"), TOUCH("touch");

    companion object {
        fun of(id: String?) = entries.firstOrNull { it.id == id } ?: AUTO
    }
}

/** 电视上画面怎样放进屏幕：自动裁黑边 / 完整显示 / 铺满（保持比例，裁掉超出的部分）/ 拉伸 */
enum class ScaleMode(val id: String) {
    AUTO("auto"), FIT("fit"), FILL("fill"), STRETCH("stretch");

    companion object {
        fun of(id: String?) = entries.firstOrNull { it.id == id } ?: AUTO
    }
}

/** 外接鼠标滚轮怎么换算：自适应（慢滚一格只走一半、连着快滚加速到两倍，贴近 macOS 的手感）/ 固定（每格一样远） */
enum class WheelMode(val id: String) {
    ADAPTIVE("adaptive"), LINEAR("linear");

    companion object {
        fun of(id: String?) = entries.firstOrNull { it.id == id } ?: ADAPTIVE
    }
}

/** 首页输入或粘贴控制码时的连接方式。 */
enum class CodeMode(val id: String) {
    CONTROL("control"), VIEW_ONLY("viewOnly"), EXTENSION("extension"), TERMINAL("terminal");

    companion object {
        fun of(id: String?) = entries.firstOrNull { it.id == id } ?: CONTROL
    }
}

data class Settings(
    val relays: List<Relay> = Relay.seed(),
    /** 最近选中的中转服务器。切换到局域网时保留。 */
    val selectedServer: String = relays.firstOrNull()?.server.orEmpty(),
    val route: RoutePolicy = RoutePolicy.AUTO,
    /** 告诉对方的本机名称，空字符串表示用系统里的设备名称 */
    val deviceName: String = "",
    /** Android 12 及以下的界面语言；Android 13 起由系统保存。 */
    val language: AppLanguage = AppLanguage.SYSTEM,
    val fps: Int = Preset.DEFAULT.fps,
    val kbps: Int = Preset.DEFAULT.kbps,
    val maxShort: Int = Preset.DEFAULT.maxShort,
    val autoResolution: Boolean = true,
    val adaptive: Boolean = true,
    val touchMode: TouchMode = TouchMode.AUTO,
    /** 连接后播放对方的声音 */
    val audio: Boolean = true,
    /** 看视频时让画面与声音对齐，关闭时优先操作延迟。 */
    val avSync: Boolean = false,
    /** 视频编码格式：空字符串表示自动（优先 RIV），否则是 `Codec.wire` */
    val codec: String = "",
    /** 电视上画面的缩放方式 */
    val tvScale: ScaleMode = ScaleMode.AUTO,
    /** 控制手机时显示返回 / 主页 / 最近任务按钮 */
    val navKeys: Boolean = true,
    /** 远程画面上方显示状态信息（走的路、编码格式、帧率、分辨率、码率、解码器、解码耗时、延迟、抖动、卡顿帧） */
    val showStats: Boolean = false,
    /** 手机上的远程画面跟着手机的方向（重力感应）横 / 竖；关掉时跟着对方的画面走。菜单里都可以手动换 */
    val autoRotate: Boolean = true,
    /** 双击侧边线直接呼出或收起虚拟键盘（单击仍打开菜单） */
    val doubleTapKeyboard: Boolean = false,
    /**
     * 对方把光标画进了画面里时（拖动、缩放窗口等）也画本机的光标：跟手，只是和画面里的那个一起有两个。
     * 关掉时只看画面里的（见 [app.airhand.android.ui.session.RemoteView]）
     */
    val localCursor: Boolean = true,
    /** 外接鼠标的滚轮反过来滚（屏幕上的双指滑动不变） */
    val reverseWheel: Boolean = false,
    /** 外接鼠标滚轮的速度：百分比，[WHEEL_SPEED_MIN]..[WHEEL_SPEED_MAX] */
    val wheelSpeed: Int = 100,
    /** 外接鼠标滚轮怎么换算 */
    val wheelMode: WheelMode = WheelMode.ADAPTIVE,
    /** 外接鼠标平滑滚动：每一格拆成几小步、约 16 ms 一步发出去（加起来不变），控制 Mac 时更像触控板 */
    val smoothWheel: Boolean = false,
    /**
     * 屏幕上双指滑动的速度：百分比，100 是每 dp 1.5（见 Gestures.WHEEL_PER_DP），[TOUCH_SCROLL_MIN] 起，
     * 最多到按 dp 换算之前的速度（每像素 3），能设到多少要看屏幕密度（Gestures.maxScrollPercent）
     */
    val touchScrollSpeed: Int = 100,
    /** 屏幕上双指滑动松手后接着滚一会儿（惯性） */
    val touchScrollFling: Boolean = false,
    /** 已经看过的手势说明（trackpad / touch / tv） */
    val tipsSeen: Set<String> = emptySet(),
    /** 控制端的端到端加密身份，不作被控端使用。 */
    internal val controllerIdentity: String = "",
    /** 被控端的身份和配对按地址独立。和列表一起原子写入，移除后不会留下可复用的密钥。 */
    internal val hosts: Map<String, HostCredentials> = emptyMap(),
    /** 更新通道：正式版（默认）/ 预发布版（见 core/Update.kt） */
    val updateChannel: UpdateChannel = UpdateChannel.STABLE,
    /** 检查和下载更新用的 HTTPS 前缀；空串表示直连。 */
    val updateProxy: String = "",
    /** 打开 Airhand 时自动检查更新（最多 6 小时一次） */
    val checkUpdates: Boolean = true,
    /** 远程终端的字号（终端页面的 CSS 像素，[TERMINAL_FONT_MIN]..[TERMINAL_FONT_MAX]）：双指缩放、菜单里改，所有终端共用 */
    val terminalFont: Int = TERMINAL_FONT_DEFAULT,
    val terminalAutoKeyboard: Boolean = false,
    val terminalHaptics: Boolean = true,
    val codeMode: CodeMode = CodeMode.CONTROL,
    /** 共享本机时只允许观看，与作为控制端时的连接偏好无关。 */
    val hostViewOnly: Boolean = false,
    /** 控制端选局域网和本机开放监听是两个独立的选择。 */
    val lanControl: Boolean = false,
    val lanEnabled: Boolean = false,
    val lanPort: Int = Lan.DEFAULT_PORT,
) {
    val controllerServer get() = if (lanControl || relays.isEmpty()) Lan.SERVER else selectedRelay.server

    fun quality(effective: Codec = Codec.fromWire(codec) ?: Codec.RIV) =
        Quality(fps, kbps, maxShort, adaptive, effective, autoResolution = autoResolution)

    /** 只存用户设置，不把协商结果、自动回退或屏幕缩放写成偏好。 */
    fun withQuality(q: Quality) = copy(
        fps = q.fps, kbps = q.kbps, maxShort = q.maxShort, adaptive = q.adaptive, autoResolution = q.autoResolution,
    )

    fun toJson(): JSONObject = JSONObject()
        .put("route", route.wire)
        .put("relays", JSONArray(relays.map { it.toJson() }))
        .put("selectedServer", selectedServer)
        .put("lanControl", lanControl)
        .put("lanEnabled", lanEnabled)
        .put("lanPort", lanPort)
        .put("deviceName", deviceName)
        .put("language", language.tag.ifEmpty { null })
        .put("fps", fps)
        .put("bitrateKbps", kbps)
        .put("maxShort", maxShort)
        .put("autoResolution", autoResolution)
        .put("adaptive", adaptive)
        .put("touchMode", touchMode.id)
        .put("audio", audio)
        .put("avSync", avSync)
        .put("codec", codec)
        .put("tvScale", tvScale.id)
        .put("navKeys", navKeys)
        .put("showStats", showStats)
        .put("autoRotate", autoRotate)
        .put("doubleTapKeyboard", doubleTapKeyboard)
        .put("localCursor", localCursor)
        .put("reverseWheel", reverseWheel)
        .put("wheelSpeed", wheelSpeed)
        .put("wheelMode", wheelMode.id)
        .put("smoothWheel", smoothWheel)
        .put("touchScrollSpeed", touchScrollSpeed)
        .put("touchScrollFling", touchScrollFling)
        .put("tipsSeen", JSONArray(tipsSeen.toList()))
        .put("controllerIdentity", controllerIdentity)
        .put("hosts", JSONObject().apply {
            for (relay in relays) hosts[relay.server]?.let { put(relay.server, it.toJson()) }
            hosts[Lan.SERVER]?.let { put(Lan.SERVER, it.toJson()) }
        })
        .put("updateChannel", updateChannel.id)
        .put("updateProxy", updateProxy)
        .put("checkUpdates", checkUpdates)
        .put("terminalFont", terminalFont)
        .put("terminalAutoKeyboard", terminalAutoKeyboard)
        .put("terminalHaptics", terminalHaptics)
        .put("codeMode", codeMode.id)
        .put("hostViewOnly", hostViewOnly)

    companion object {
        const val WHEEL_SPEED_MIN = 5
        const val WHEEL_SPEED_MAX = 200
        const val WHEEL_SPEED_STEP = 5
        const val TOUCH_SCROLL_MIN = 5
        const val TOUCH_SCROLL_STEP = 5

        /** 存着的双指滑动速度认到多少（屏幕密度 5 的上限）；这台能设到多少见 Gestures.maxScrollPercent */
        const val TOUCH_SCROLL_MAX = 1000

        /** 远程终端的字号（dp） */
        const val TERMINAL_FONT_MIN = 8
        const val TERMINAL_FONT_MAX = 28
        const val TERMINAL_FONT_DEFAULT = 13

        fun parse(o: JSONObject): Settings {
            val d = Settings(relays = emptyList())
            val tips = o.optJSONArray("tipsSeen")
            val relays = Relay.parseList(o.optJSONArray("relays"))
            val selected = Relay.canonicalAddress(o.optString("selectedServer"))
            val lanPort = (o.opt("lanPort") as? Int)?.takeIf { it in 1..65535 }
            val identity = validIdentity(o.optString("controllerIdentity")).orEmpty()
            val savedShort = o.optInt("maxShort", -1).takeIf(Quality::validShort)
            return Settings(
                relays = relays,
                selectedServer = relays.firstOrNull { it.server == selected }?.server ?: relays.firstOrNull()?.server.orEmpty(),
                lanControl = o.opt("lanControl") == true,
                lanEnabled = o.opt("lanEnabled") == true && lanPort != null,
                lanPort = lanPort ?: Lan.DEFAULT_PORT,
                route = RoutePolicy.of(o.optStringOrNull("route")),
                deviceName = o.optString("deviceName", ""),
                language = AppLanguage.of(o.optStringOrNull("language")),
                fps = o.optInt("fps", d.fps).takeIf { it in Quality.FPS } ?: d.fps,
                kbps = o.optInt("bitrateKbps", d.kbps).takeIf { it in Quality.KBPS } ?: d.kbps,
                maxShort = savedShort ?: d.maxShort,
                // 旧设置只有固定上限，不能把用户保存的原始分辨率 (0) 解释成自动。
                autoResolution = o.optBoolean("autoResolution", savedShort == null),
                adaptive = o.optBoolean("adaptive", d.adaptive),
                touchMode = TouchMode.of(o.optStringOrNull("touchMode")),
                audio = o.optBoolean("audio", d.audio),
                avSync = o.optBoolean("avSync", d.avSync),
                codec = o.optString("codec", d.codec).takeIf { Codec.fromWire(it) in Codec.ANDROID } ?: d.codec,
                tvScale = ScaleMode.of(o.optStringOrNull("tvScale")),
                navKeys = o.optBoolean("navKeys", d.navKeys),
                showStats = o.optBoolean("showStats", d.showStats),
                autoRotate = o.optBoolean("autoRotate", d.autoRotate),
                doubleTapKeyboard = o.optBoolean("doubleTapKeyboard", d.doubleTapKeyboard),
                localCursor = o.optBoolean("localCursor", d.localCursor),
                reverseWheel = o.optBoolean("reverseWheel", d.reverseWheel),
                wheelSpeed = o.optInt("wheelSpeed", d.wheelSpeed).takeIf { it in WHEEL_SPEED_MIN..WHEEL_SPEED_MAX } ?: d.wheelSpeed,
                wheelMode = WheelMode.of(o.optStringOrNull("wheelMode")),
                smoothWheel = o.optBoolean("smoothWheel", d.smoothWheel),
                touchScrollSpeed = o.optInt("touchScrollSpeed", d.touchScrollSpeed).takeIf { it in TOUCH_SCROLL_MIN..TOUCH_SCROLL_MAX } ?: d.touchScrollSpeed,
                touchScrollFling = o.optBoolean("touchScrollFling", d.touchScrollFling),
                tipsSeen = if (tips == null) emptySet() else (0 until tips.length()).map { tips.getString(it) }.toSet(),
                controllerIdentity = identity,
                hosts = HostCredentials.parse(o.optJSONObject("hosts"), relays, identity),
                updateChannel = UpdateChannel.of(o.optStringOrNull("updateChannel")),
                updateProxy = UpdateProxy.normalize(o.optString("updateProxy", "")).orEmpty(),
                checkUpdates = o.optBoolean("checkUpdates", d.checkUpdates),
                terminalFont = o.optInt("terminalFont", d.terminalFont)
                    .takeIf { it in TERMINAL_FONT_MIN..TERMINAL_FONT_MAX } ?: d.terminalFont,
                terminalAutoKeyboard = o.optBoolean("terminalAutoKeyboard", d.terminalAutoKeyboard),
                terminalHaptics = o.optBoolean("terminalHaptics", d.terminalHaptics),
                codeMode = CodeMode.of(o.optStringOrNull("codeMode")),
                hostViewOnly = o.optBoolean("hostViewOnly", d.hostViewOnly),
            )
        }
    }
}

class SettingsStore internal constructor(text: String?, private val systemName: String, write: (String) -> Unit) {
    constructor(context: Context) : this(File(context.filesDir, "settings.json"), defaultDeviceName(context))
    private constructor(file: File, name: String) : this(JsonFile.read(file), name, { JsonFile.commit(file, it) })

    private val commit = JsonCommit(write)
    val unsaved = commit.unsaved

    @Synchronized
    fun retrySave() {
        if (unsaved.value) commit.save(value.toJson().toString())
    }

    private val _flow = MutableStateFlow(load(text))
    val flow: StateFlow<Settings> = _flow.asStateFlow()
    val value: Settings get() = _flow.value

    private fun load(text: String?): Settings {
        if (text == null) return Settings()
        // 文件损坏不代表用户同意在构建时预置的服务器上共享。
        return runCatching { Settings.parse(JSONObject(text)) }.getOrElse { Settings(relays = emptyList()) }
    }

    @Synchronized
    fun update(f: (Settings) -> Settings): Pair<Settings, Settings> {
        val old = value
        val next = f(old)
        if (next != old) {
            commit.save(next.toJson().toString())
            _flow.value = next
        }
        return old to next
    }

    /** 控制和共享可能同时首次连接。后到的证书必须与先记下的一致，不能让两条连接各信一张。 */
    fun learnTrust(server: String, fp: String): Boolean {
        val learned = Relay.normalizeFp(fp)?.ifEmpty { null } ?: return false
        val saved = update { it.withTrust(server, learned) }.second.relay(server) ?: return false
        return saved.fingerprint.ifEmpty { saved.remembered } == learned
    }

    /** 告诉对方的本机名称 */
    fun deviceName(): String = value.deviceName.trim().ifEmpty { systemName }

    /** 在启动各自的连接前先保存身份，避免快速停用后错过 identity 事件。 */
    @Synchronized
    fun controllerIdentity(): String {
        value.controllerIdentity.takeIf { it.isNotEmpty() }?.let { return it }
        val key = newIdentity()
        update { it.copy(controllerIdentity = key) }
        return key
    }

    internal fun hostSettings(): Settings = update { it.withHostIdentities() }.second

    companion object {
        fun defaultDeviceName(context: Context): String {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N_MR1) {
                runCatching {
                    SystemSettings.Global.getString(context.contentResolver, SystemSettings.Global.DEVICE_NAME)
                }.getOrNull()?.takeIf { it.isNotBlank() }?.let { return it }
            }
            val model = Build.MODEL ?: ""
            val maker = Build.MANUFACTURER ?: ""
            return if (model.startsWith(maker, ignoreCase = true)) model
            else "${maker.replaceFirstChar { it.uppercase() }} $model".trim()
        }
    }
}

/** 中转用服务器和控制码；局域网独立按规范 IP:端口记住公钥。 */
fun deviceKey(server: String, code: String) = if (server == Lan.SERVER) {
    "${Lan.SERVER}/${Lan.address(code) ?: code}"
} else "${Relay.canonicalAddress(server) ?: server.trim().lowercase()}/$code"

/** 连接过的设备 */
data class SavedDevice(
    /** 中转的 6 位控制码或局域网的 IP:端口 */
    val code: String,
    val server: String,
    /** 用户起的名字，null 表示用对方的设备名 */
    val alias: String? = null,
    val hostName: String = "",
    val hostOs: String = "",
    /** 重连凭证（32 位十六进制）：对方不在线时可以等它上线，不算猜码 */
    val resume: String? = null,
    val lastUsed: Long = 0,
    /** 对方的端到端加密公钥（64 位十六进制，第一次连上时记下）：之后只认它 */
    val hostKey: String? = null,
    /** 控制这台 Mac 时互换外接键盘的 Ctrl 和 ⌘（会话菜单的快捷键页里开关，和桌面控制台一样按设备记住） */
    val swapCtrlCommand: Boolean = false,
    /** 只在新建远程控制会话时请求防窥。 */
    val autoPrivacy: Boolean = false,
    /** 新建远程控制会话时请求静音对方的默认输出。 */
    val autoHostMute: Boolean = false,
) {
    val id get() = deviceKey(server, code)

    fun title(): String = alias?.takeIf { it.isNotBlank() } ?: hostName.takeIf { it.isNotBlank() } ?: ""

    fun toJson(): JSONObject = JSONObject()
        .put("server", server)
        .put("code", code)
        .put("alias", alias ?: JSONObject.NULL)
        .put("hostName", hostName)
        .put("hostOs", hostOs)
        .put("resume", resume ?: JSONObject.NULL)
        .put("lastUsed", lastUsed)
        .put("hostKey", hostKey ?: JSONObject.NULL)
        .put("swapCtrlCommand", swapCtrlCommand)
        .put("autoPrivacy", autoPrivacy)
        .put("autoHostMute", autoHostMute)

    companion object {
        fun parse(o: JSONObject): SavedDevice {
            val server = o.optString("server")
            val lan = server == Lan.SERVER
            val code = o.getString("code")
            return SavedDevice(
                code = if (lan) requireNotNull(Lan.address(code)) else code,
                server = if (lan) Lan.SERVER else requireNotNull(Relay.canonicalAddress(server)),
                alias = o.optStringOrNull("alias"),
                hostName = o.optString("hostName"),
                hostOs = o.optString("hostOs"),
                resume = if (lan) null else o.optStringOrNull("resume"),
                lastUsed = o.optLong("lastUsed"),
                hostKey = o.optStringOrNull("hostKey"),
                swapCtrlCommand = o.optBoolean("swapCtrlCommand"),
                autoPrivacy = o.opt("autoPrivacy") == true,
                autoHostMute = o.opt("autoHostMute") == true,
            )
        }
    }
}

class DeviceStore internal constructor(text: String?, write: (String) -> Unit) {
    constructor(context: Context) : this(File(context.filesDir, "devices.json"))
    private constructor(file: File) : this(JsonFile.read(file), { JsonFile.commit(file, it) })

    private val commit = JsonCommit(write)
    val unsaved = commit.unsaved

    @Synchronized
    fun retrySave() {
        if (unsaved.value) commit.save(JSONArray(_flow.value.map { it.toJson() }).toString())
    }

    private val _flow = MutableStateFlow(load(text))
    val flow: StateFlow<List<SavedDevice>> = _flow.asStateFlow()

    private fun load(text: String?): List<SavedDevice> {
        if (text == null) return emptyList()
        return runCatching {
            val a = JSONArray(text)
            (0 until a.length()).mapNotNull { runCatching { SavedDevice.parse(a.getJSONObject(it)) }.getOrNull() }
        }.getOrDefault(emptyList()).sortedByDescending { it.lastUsed }.distinctBy { it.id }
    }

    @Synchronized
    private fun set(list: List<SavedDevice>) {
        val counts = mutableMapOf<String, Int>()
        val sorted = list.sortedByDescending { it.lastUsed }.distinctBy { it.id }.filter {
            val server = it.server.lowercase()
            val count = counts.getOrDefault(server, 0) + 1
            counts[server] = count
            count <= MAX
        }
        _flow.value = sorted
        commit.save(JSONArray(sorted.map { it.toJson() }).toString())
    }

    fun get(id: String): SavedDevice? = _flow.value.firstOrNull { it.id == id }

    /** 连上了：记下（或者更新）这台设备。`hostKey` 是这次确认过的对方公钥（第一次连上、或者用户信任了新的身份） */
    @Synchronized
    fun connected(server: String, code: String, hostName: String, hostOs: String, resume: String?, hostKey: String?,
                  active: () -> Boolean = { true }) {
        // close() sets the connection's volatile cancellation flag before
        // delete/clear takes this lock. A late grant must not recreate it.
        if (!active()) return
        val target = if (server == Lan.SERVER) Lan.address(code) ?: return else code
        val old = get(deviceKey(server, target))
        val d = (old ?: SavedDevice(target, server = server)).copy(
            hostName = hostName.ifBlank { old?.hostName ?: "" },
            hostOs = hostOs.ifBlank { old?.hostOs ?: "" },
            resume = if (server == Lan.SERVER) null else resume,
            lastUsed = System.currentTimeMillis(),
            hostKey = hostKey?.takeIf { it.isNotBlank() } ?: old?.hostKey,
        )
        set(_flow.value.filter { it.id != d.id } + d)
    }

    @Synchronized
    fun rename(id: String, alias: String?) {
        set(_flow.value.map { if (it.id == id) it.copy(alias = alias?.trim()?.ifEmpty { null }) else it })
    }

    @Synchronized
    fun setSwapCtrlCommand(id: String, on: Boolean) {
        set(_flow.value.map { if (it.id == id) it.copy(swapCtrlCommand = on) else it })
    }

    @Synchronized
    fun setAutoPrivacy(id: String, on: Boolean) {
        set(_flow.value.map { if (it.id == id) it.copy(autoPrivacy = on) else it })
    }

    @Synchronized
    fun setAutoHostMute(id: String, on: Boolean) {
        set(_flow.value.map { if (it.id == id) it.copy(autoHostMute = on) else it })
    }

    @Synchronized
    fun delete(id: String) = set(_flow.value.filter { it.id != id })

    /** 撤销删除 */
    @Synchronized
    fun restore(d: SavedDevice) {
        if (get(d.id) == null) set(_flow.value + d)
    }

    @Synchronized
    fun clear() = set(emptyList())

    companion object {
        const val MAX = 50
    }
}

/** 配对过的一个控制端（`key`：它在端到端握手里的公钥；`since`：配对的时间，Unix 毫秒） */
data class PairedDevice(val key: String, val name: String, val since: Long)

/**
 * 本机作为被控端的配对状态：配对码、有人多次输错之后暂停了没有、配对过的控制端。
 * JSON 的格式和 Rust 的 `airhand_link::host::PairingState` 一样：规则都在 Rust 那边，这里只保存和显示
 */
data class Pairing(val code: String, val locked: Boolean, val paired: List<PairedDevice>) {
    fun toJson(): JSONObject = JSONObject()
        .put("code", code)
        .put("locked", locked)
        .put("paired", JSONArray(paired.map { JSONObject().put("key", it.key).put("name", it.name).put("since", it.since) }))

    companion object {
        fun parse(o: JSONObject): Pairing {
            val list = o.optJSONArray("paired") ?: JSONArray()
            return Pairing(
                code = o.optString("code"),
                locked = o.optBoolean("locked"),
                paired = (0 until list.length()).mapNotNull { i ->
                    list.optJSONObject(i)?.let { PairedDevice(it.optString("key"), it.optString("name"), it.optLong("since")) }
                },
            )
        }
    }
}
