package com.example.velora

import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import android.util.Log

// Wi-Fi power saving delivers packets in bursts, which shows up as stutter.
// Held from Start receiving until the session stops. Android only honours the
// low latency mode while this app is in the foreground with the screen on.
internal class StreamWifiLock(context: Context) {
    private val lock: WifiManager.WifiLock? = runCatching {
        @Suppress("DEPRECATION")
        val mode = if (Build.VERSION.SDK_INT >= 29) WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            else WifiManager.WIFI_MODE_FULL_HIGH_PERF
        (context.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager)
            .createWifiLock(mode, "Velora:stream").apply { setReferenceCounted(false) }
    }.getOrNull()

    // A device that refuses the lock can still stream, so failures are only logged.
    fun acquire() {
        runCatching { lock?.acquire() }.onFailure { Log.w("Velora", "Wi-Fi lock unavailable", it) }
    }

    fun release() {
        runCatching { if (lock?.isHeld == true) lock.release() }
            .onFailure { Log.w("Velora", "Wi-Fi lock release failed", it) }
    }
}
