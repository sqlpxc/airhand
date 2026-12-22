package app.airhand.android

import android.app.Application
import android.app.LocaleManager
import android.app.UiModeManager
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.content.res.Resources
import android.os.Build
import android.os.LocaleList
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.ProcessLifecycleOwner
import app.airhand.android.controller.ControllerClient
import app.airhand.android.controller.RemoteSession
import app.airhand.android.controller.TerminalSession
import app.airhand.android.core.CrashLog
import app.airhand.android.core.ExtensionResolution
import app.airhand.android.core.Native
import app.airhand.android.core.NetworkMode
import app.airhand.android.core.Updater
import app.airhand.android.data.AppLanguage
import app.airhand.android.data.DeviceStore
import app.airhand.android.data.GameStore
import app.airhand.android.data.HostCodeStore
import app.airhand.android.data.PairingStore
import app.airhand.android.data.Settings
import app.airhand.android.data.SettingsStore
import app.airhand.android.data.ShortcutStore
import app.airhand.android.data.primaryRelay
import app.airhand.android.data.relay
import app.airhand.android.data.savedDeviceKey
import app.airhand.android.data.selectedRelay
import app.airhand.android.host.HostService
import app.airhand.android.host.HostState
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

class AirhandApp : Application() {
    lateinit var settings: SettingsStore
        private set
    lateinit var devices: DeviceStore
        private set
    lateinit var hostCodes: HostCodeStore
        private set
    lateinit var pairing: PairingStore
        private set

    /** 游戏按键的方案（控制电脑时叠在画面上的按钮） */
    lateinit var games: GameStore
        private set
    lateinit var shortcuts: ShortcutStore
        private set
    private val controllers = mutableMapOf<String, ControllerClient>()
    private var foreground = false
    /** 远程页选中的连接。会话自己持有启动时的 ControllerClient。 */
    lateinit var controller: ControllerClient
        private set
    lateinit var clipboard: Clipboard
        private set

    /** 自动更新（见 core/Update.kt） */
    lateinit var updater: Updater
        private set

    private val _session = MutableStateFlow<RemoteSession?>(null)

    /** 当前的远程会话（同一时间只有一个） */
    val session: StateFlow<RemoteSession?> = _session.asStateFlow()

    private val _terminal = MutableStateFlow<TerminalSession?>(null)

    /** 最近选择的电脑。其它电脑上的终端继续运行。 */
    val terminal: StateFlow<TerminalSession?> = _terminal.asStateFlow()
    private val _terminals = MutableStateFlow<List<TerminalSession>>(emptyList())
    val terminals = _terminals.asStateFlow()

    override fun onCreate() {
        super.onCreate()
        // 最先装上：之后哪里崩了（包括加载 Rust 库）都记得下来
        CrashLog.install(this)
        instance = this
        Native.init(if (BuildConfig.DEBUG) "debug,quinn=info,rustls=info" else "info,quinn=warn")
        settings = SettingsStore(this)
        restoreLanguage()
        val primary = settings.value.primaryRelay.server
        devices = DeviceStore(this, primary)
        hostCodes = HostCodeStore(this)
        pairing = PairingStore(this)
        games = GameStore(this, primary)
        shortcuts = ShortcutStore(this)
        controller = selectedController()
        clipboard = Clipboard(this)
        updater = Updater(this, settings)

        ProcessLifecycleOwner.get().lifecycle.addObserver(object : DefaultLifecycleObserver {
            override fun onStart(owner: LifecycleOwner) {
                foreground = true
                controller.setForeground(true)
            }
            override fun onStop(owner: LifecycleOwner) {
                foreground = false
                controller.setForeground(false)
            }
        })
    }

    /** Android 13 起只读写系统的应用语言，不能用当前显示的语言推断是否选了「跟随系统」。 */
    var language: AppLanguage
        get() = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            AppLanguage.of(getSystemService(LocaleManager::class.java)!!.applicationLocales[0]?.language)
        } else settings.value.language
        set(value) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                getSystemService(LocaleManager::class.java)!!.applicationLocales = LocaleList.forLanguageTags(value.tag)
            } else {
                settings.update { it.copy(language = value) }
                updateLanguageResources()
                HostService.refreshNotification()
            }
        }

    private fun restoreLanguage() {
        val saved = settings.value.language
        if (saved == AppLanguage.SYSTEM) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            // 系统升级后只迁移一次，系统里已经选过的语言优先。
            if (getSystemService(LocaleManager::class.java)!!.applicationLocales.isEmpty) language = saved
            settings.update { it.copy(language = AppLanguage.SYSTEM) }
        } else {
            updateLanguageResources()
        }
    }

    /** 旧版 Android 只覆盖语言，不固定屏幕方向、字号、深色模式等其它配置。 */
    internal fun languageOverride(): Configuration? {
        val language = settings.value.language
        if (language == AppLanguage.SYSTEM) return null
        return Configuration().apply { setLocales(LocaleList.forLanguageTags(language.tag)) }
    }

    // Activity 外的提示（如终端、文件通知）也使用选中的语言。
    @Volatile private var languageResources: Resources? = null
    override fun getResources(): Resources = languageResources ?: super.getResources()

    private fun updateLanguageResources() {
        languageResources = languageOverride()?.let { createConfigurationContext(it).resources }
    }

    /**
     * 连接一台设备（之前的会话会先关掉）。`pairing`：用户输入的配对码（对方要求配对，或者对方的身份变了、
     * 要重新配对：配对码认的就是对方，连上之后记下对方现在的公钥）
     */
    fun startSession(
        code: String,
        viewOnly: Boolean,
        pairing: String? = null,
        networkMode: NetworkMode = NetworkMode.ONLINE,
        authCode: String? = null,
    ): RemoteSession = startSession(
        code,
        if (viewOnly) RemoteSession.Mode.VIEW_ONLY else RemoteSession.Mode.CONTROL,
        pairing,
        null,
        networkMode,
        authCode,
    )

    fun startSession(
        code: String,
        mode: RemoteSession.Mode,
        pairing: String? = null,
        extension: ExtensionResolution? = null,
        networkMode: NetworkMode = NetworkMode.ONLINE,
        authCode: String? = null,
    ): RemoteSession {
        android.util.Log.i("airhand", "connecting to $code ($mode, ${networkMode.wire})")
        _session.value?.close()
        val address = controller.address
        val saved = devices.get(savedDeviceKey(networkMode, address, code))
        val s = RemoteSession(
            this,
            code,
            mode,
            pairing,
            networkMode,
            authCode ?: saved?.authCode,
            extension,
        )
        _session.value = s
        s.start()
        return s
    }

    fun endSession(s: RemoteSession? = _session.value) {
        s?.close()
        if (s != null && _session.value === s) _session.value = null
    }

    /** 一台电脑一条连接，一条连接可以开多个标签。 */
    fun startTerminal(
        code: String,
        pairing: String? = null,
        networkMode: NetworkMode = NetworkMode.ONLINE,
        authCode: String? = null,
    ): TerminalSession {
        android.util.Log.i("airhand", "opening a terminal on $code (${networkMode.wire})")
        val address = controller.address
        val deviceId = savedDeviceKey(networkMode, address, code)
        _terminals.value.find { it.deviceId == deviceId }?.let { endTerminal(it) }
        val saved = devices.get(deviceId)
        val s = TerminalSession(
            this,
            code,
            pairing,
            networkMode,
            authCode ?: saved?.authCode,
        )
        _terminals.value += s
        _terminal.value = s
        s.start()
        return s
    }

    fun selectTerminal(s: TerminalSession) {
        if (s in _terminals.value) _terminal.value = s
    }

    /** 断开这台电脑，保留被控端的终端，不影响别的电脑。 */
    fun endTerminal(s: TerminalSession) {
        s.close()
        _terminals.value -= s
        if (_terminal.value === s) _terminal.value = null
    }

    /** 忘掉配对过的控制端：在共享就交给 Rust（它改完发回来再保存），没在共享就直接改保存的 */
    fun forgetPaired() {
        if (!HostService.forgetPaired()) pairing.forget()
    }

    private fun selectedController(): ControllerClient {
        val address = settings.value.selectedRelay.server
        return controllers.getOrPut(address) { ControllerClient(settings, address, devices) }
    }

    fun serverInUse(address: String) = _session.value?.server == address || _terminals.value.any { it.server == address } ||
        controllers[address]?.pendingActions?.value?.isNotEmpty() == true

    /** 选中服务器只转移前台连接，仍有会话使用的连接由 acquire/release 保持。 */
    fun updateSettings(f: (Settings) -> Settings) {
        val old = settings.value
        settings.update(f)
        val now = settings.value
        if (old.hostViewOnly != now.hostViewOnly) HostService.setViewOnly(now.hostViewOnly)
        if (old.updateChannel != now.updateChannel || old.updateProxy != now.updateProxy) updater.sourceChanged()
        if (!old.checkUpdates && now.checkUpdates) updater.autoCheck()
        val renamed = old.deviceName != now.deviceName
        if (old.server != now.server) {
            // 取回本机控制码的密钥只能交给当初分配它的主服务器。
            hostCodes.save(null)
            HostState.update { it.copy(code = null) }
        }
        if (renamed || old.primaryRelay.needsRestart(now.primaryRelay)) {
            HostService.restartIfRunning(this)
        }
        if (!renamed && old.primaryRelay == now.primaryRelay && old.relays == now.relays && old.selectedServer == now.selectedServer) return
        for ((address, client) in controllers.toMap()) {
            if (!renamed && old.relay(address)?.needsRestart(now.relay(address)) == false) continue
            _session.value?.takeIf { it.server == address }?.let { endSession(it) }
            _terminals.value.filter { it.server == address }.forEach { endTerminal(it) }
            controllers.remove(address)
            client.dispose()
        }
        val next = selectedController()
        if (controller !== next) {
            controller.setForeground(false)
            controller = next
            if (foreground) next.setForeground(true)
        }
    }

    companion object {
        lateinit var instance: AirhandApp
            private set

        /** 是不是电视（Android TV / Google TV / 电视盒子） */
        fun isTv(context: Context): Boolean {
            val ui = context.getSystemService(Context.UI_MODE_SERVICE) as UiModeManager
            if (ui.currentModeType == Configuration.UI_MODE_TYPE_TELEVISION) return true
            return context.packageManager.hasSystemFeature(PackageManager.FEATURE_LEANBACK)
        }
    }
}

/** 本机剪贴板（Android 10 起只有在前台时才读得到） */
class Clipboard(context: Context) {
    private val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager

    fun read(): String? = runCatching {
        cm.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.text?.toString()
    }.getOrNull()

    fun write(text: String, label: String = "Airhand") {
        runCatching { cm.setPrimaryClip(ClipData.newPlainText(label, text)) }
    }
}
