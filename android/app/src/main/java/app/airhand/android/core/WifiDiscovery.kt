package app.airhand.android.core

import android.content.Context
import android.net.wifi.WifiManager

internal fun acquireDiscoveryLock(context: Context, tag: String): WifiManager.MulticastLock? = runCatching {
    context.applicationContext.getSystemService(WifiManager::class.java)?.createMulticastLock(tag)?.apply {
        setReferenceCounted(false)
        acquire()
    }
}.getOrNull()

internal fun WifiManager.MulticastLock.releaseDiscoveryLock() {
    runCatching { if (isHeld) release() }
}
