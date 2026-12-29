package com.fusionplay.android

import android.app.UiModeManager
import android.content.Context
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.os.Build
import com.fusionplay.android.cast.NativeCastLease

/** TV layout and D-pad navigation are independent of the casting component. */
@Suppress("DEPRECATION") // Older TV firmware may only advertise FEATURE_TELEVISION.
internal fun Context.isTelevisionDevice(): Boolean =
    getSystemService(UiModeManager::class.java)?.currentModeType == Configuration.UI_MODE_TYPE_TELEVISION ||
        packageManager.hasSystemFeature(PackageManager.FEATURE_LEANBACK) ||
        packageManager.hasSystemFeature(PackageManager.FEATURE_TELEVISION)

private val xiaomiBrands = setOf("xiaomi", "redmi", "mi", "mitv", "mi tv")

internal fun supportsXiaomiCastMode(
    television: Boolean,
    manufacturer: String,
    brand: String,
    model: String,
    enabledSystemReceiver: () -> Boolean,
): Boolean {
    if (!television) return false
    val xiaomi = manufacturer.trim().lowercase() in xiaomiBrands ||
        brand.trim().lowercase() in xiaomiBrands || model.startsWith("MiTV-", ignoreCase = true)
    return xiaomi && enabledSystemReceiver()
}

internal fun isEnabledSystemReceiver(enabled: Boolean, flags: Int): Boolean {
    val systemFlags = ApplicationInfo.FLAG_SYSTEM or ApplicationInfo.FLAG_UPDATED_SYSTEM_APP
    return enabled && (flags and systemFlags) != 0
}

internal fun Context.supportsXiaomiCastMode(): Boolean = supportsXiaomiCastMode(
    isTelevisionDevice(), Build.MANUFACTURER, Build.BRAND, Build.MODEL,
) {
    try {
        val receiver = packageManager.getApplicationInfo(NativeCastLease.PACKAGE, 0)
        isEnabledSystemReceiver(receiver.enabled, receiver.flags)
    } catch (_: PackageManager.NameNotFoundException) {
        false
    } catch (_: SecurityException) {
        false
    }
}
