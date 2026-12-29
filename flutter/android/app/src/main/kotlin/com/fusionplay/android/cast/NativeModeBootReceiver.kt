package com.fusionplay.android.cast

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log
import com.fusionplay.android.supportsXiaomiCastMode

class NativeModeBootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED && intent.action != Intent.ACTION_MY_PACKAGE_REPLACED) return
        if (!context.supportsXiaomiCastMode() || !context.hasCastSettingsGrant()) return
        val result = goAsync()
        Thread {
            try {
                NativeModeService.sharedLease(context).recoverIfIdle()
            } catch (error: Exception) {
                Log.e(NativeModeService.TAG, "boot recovery pending until App opens", error)
            } finally { result.finish() }
        }.start()
    }
}
