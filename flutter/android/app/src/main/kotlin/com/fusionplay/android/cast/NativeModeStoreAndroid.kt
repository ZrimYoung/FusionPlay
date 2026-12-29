package com.fusionplay.android.cast

import android.Manifest
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.provider.Settings
import com.fusionplay.android.supportsXiaomiCastMode

internal fun Context.hasCastSettingsGrant() =
    checkSelfPermission(Manifest.permission.WRITE_SECURE_SETTINGS) == PackageManager.PERMISSION_GRANTED

internal fun Context.castRecoveryArmed() = packageManager.getComponentEnabledSetting(
    ComponentName(this, NativeModeBootReceiver::class.java),
) == PackageManager.COMPONENT_ENABLED_STATE_ENABLED

internal class NativeModeStoreAndroid(private val context: Context) : NativeModeStore {
    private val journal = context.getSharedPreferences("native_cast_mode_recovery", Context.MODE_PRIVATE)
    private fun armRecovery(enabled: Boolean) {
        context.packageManager.setComponentEnabledSetting(
            ComponentName(context, NativeModeBootReceiver::class.java),
            if (enabled) PackageManager.COMPONENT_ENABLED_STATE_ENABLED else PackageManager.COMPONENT_ENABLED_STATE_DEFAULT,
            PackageManager.DONT_KILL_APP,
        )
    }

    override fun readMode(): String? = Settings.Secure.getString(context.contentResolver, KEY)
    override fun readControlMode(): String? = Settings.Secure.getString(context.contentResolver, "control_square_mode")
    override fun writeMode(value: String?) {
        check(context.supportsXiaomiCastMode() && context.hasCastSettingsGrant()) { "请核对电视投屏组件和电脑授权" }
        check(Settings.Secure.putString(context.contentResolver, KEY, value)) { "无法修改原生投屏配置，请核对一次授权" }
    }
    override fun notifyModeChanged() {
        context.sendBroadcast(Intent(ACTION).setPackage(NativeCastLease.PACKAGE))
    }
    override fun hasJournal() = journal.getBoolean("pending", false)
    override fun originalMode(): String? = journal.getString("original", null)
    override fun saveJournal(original: String?) {
        check(journal.edit().putString("original", original).putBoolean("pending", true).commit()) {
            "无法保存原生投屏恢复配置"
        }
        // Arm after saving, but before any system change. The manifest defaults to disabled.
        armRecovery(true)
    }
    override fun clearJournal() {
        armRecovery(false)
        check(journal.edit().clear().commit()) { "无法保存原生投屏恢复结果" }
    }
    companion object {
        const val KEY = "touping_square_mode"
        const val ACTION = "com.xiaomi.mitv.settings.SQUARE_MODE_CHANGE"
    }
}
