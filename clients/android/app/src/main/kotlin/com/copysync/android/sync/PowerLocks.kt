package com.copysync.android.sync

import android.content.Context
import android.net.wifi.WifiManager
import android.os.PowerManager

/**
 * Doze hardening: a CPU partial wakelock + a high-perf Wi-Fi lock keep the
 * persistent sync socket alive while the screen is off. Held for the service
 * lifetime when the user keeps "화면 꺼짐 중에도 연결 유지" on; released in
 * onDestroy and re-evaluated on ACTION_RESTART. Extracted from SyncService so
 * the lifecycle of the two locks lives in one small, testable place.
 */
class PowerLocks(private val context: Context) {
    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null

    /** Acquire both locks (idempotent) when [enabled]; no-op otherwise. */
    fun acquire(enabled: Boolean) {
        if (!enabled) {
            DebugLog.i("keepAwake off — not holding wake/Wi-Fi locks (socket may sleep with the screen)")
            return
        }
        if (wakeLock?.isHeld == true && wifiLock?.isHeld == true) return
        runCatching {
            val pm = context.getSystemService(PowerManager::class.java)
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "copysync:sync").apply {
                setReferenceCounted(false)
                acquire()
            }
            DebugLog.v("wakelock") { "PARTIAL_WAKE_LOCK acquired (copysync:sync)" }
        }.onFailure { DebugLog.e("wakelock", "wakelock acquire failed", it) }
        runCatching {
            val wm = context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            @Suppress("DEPRECATION")
            val mode = WifiManager.WIFI_MODE_FULL_HIGH_PERF
            wifiLock = wm.createWifiLock(mode, "copysync:wifi").apply {
                setReferenceCounted(false)
                acquire()
            }
            DebugLog.v("wakelock") { "WifiLock acquired (mode=$mode)" }
        }.onFailure { DebugLog.e("wakelock", "WifiLock acquire failed", it) }
    }

    fun release() {
        runCatching { if (wakeLock?.isHeld == true) { wakeLock?.release(); DebugLog.v("wakelock") { "PARTIAL_WAKE_LOCK released" } } }
            .onFailure { DebugLog.e("wakelock", "wakelock release failed", it) }
        runCatching { if (wifiLock?.isHeld == true) { wifiLock?.release(); DebugLog.v("wakelock") { "WifiLock released" } } }
            .onFailure { DebugLog.e("wakelock", "WifiLock release failed", it) }
        wakeLock = null
        wifiLock = null
    }
}
