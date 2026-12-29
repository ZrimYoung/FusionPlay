package com.fusionplay.android.cast

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.Binder
import android.os.IBinder
import androidx.annotation.StringRes
import com.fusionplay.android.BuildConfig
import com.fusionplay.android.R
import com.fusionplay.android.supportsXiaomiCastMode
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject
import rikka.shizuku.Shizuku

data class NativeCastState(
    val supported: Boolean = false,
    val paused: Boolean = false,
    val busy: Boolean = false,
    @StringRes val message: Int = R.string.native_cast_grant,
    val error: String? = null,
)

class NativeCastManager(private val context: Context, private val scope: CoroutineScope) {
    private val mutableState = MutableStateFlow(NativeCastState())
    val state = mutableState.asStateFlow()
    private val mutex = Mutex()
    private val lifetime = Binder()
    private var foreground = false
    private var restoreJob: Job? = null
    private var heartbeatJob: Job? = null
    private val args by lazy {
        Shizuku.UserServiceArgs(ComponentName(context, NativeCastUserService::class.java))
            .daemon(true).processNameSuffix("native_cast_control").debuggable(BuildConfig.DEBUG).version(1)
    }

    // Never send a resume to a different backend if permission changes during a pause.
    private val mode = ControlConnection(local = true)
    private val fallback = ControlConnection(local = false)
    private var owner: ControlConnection? = null
    private var restoreRequested = false
    private var checkedLegacyJournal = false

    private inner class ControlConnection(val local: Boolean) : ServiceConnection {
        var service: INativeCastService? = null
            private set
        private var bound = false
        private var pending: CompletableDeferred<INativeCastService>? = null

        override fun onServiceConnected(name: ComponentName, binder: IBinder) {
            val connected = INativeCastService.Stub.asInterface(binder)
            service = connected
            pending?.complete(connected)
        }

        override fun onServiceDisconnected(name: ComponentName) = disconnected()
        override fun onBindingDied(name: ComponentName) = unbind()
        override fun onNullBinding(name: ComponentName) = unbind()

        fun disconnected() {
            service = null
            pending?.completeExceptionally(IllegalStateException(context.getString(R.string.native_cast_disconnected)))
            if (owner === this) prompt(R.string.native_cast_disconnected)
        }

        fun unbind() {
            if (bound) {
                context.unbindService(this)
                bound = false
            }
            disconnected()
        }

        suspend fun connect(): INativeCastService {
            service?.takeIf { it.asBinder().isBinderAlive }?.let { return it }
            val result = CompletableDeferred<INativeCastService>()
            pending = result
            try {
                if (local) {
                    if (!bound) {
                        bound = context.bindService(
                            Intent(context, NativeModeService::class.java), this, Context.BIND_AUTO_CREATE,
                        )
                        check(bound) { context.getString(R.string.native_cast_disconnected) }
                    }
                } else {
                    Shizuku.bindUserService(args, this)
                }
                return withTimeoutOrNull(10_000) { result.await() } ?: run {
                    if (local) unbind()
                    error(context.getString(R.string.native_cast_disconnected))
                }
            } finally {
                pending = null
            }
        }
    }

    private val received = Shizuku.OnBinderReceivedListener { refreshHint() }
    private val died = Shizuku.OnBinderDeadListener {
        fallback.disconnected()
        refreshHint()
    }
    private val permission = Shizuku.OnRequestPermissionResultListener { code, _ ->
        if (code == PERMISSION_REQUEST) refreshHint()
    }

    init {
        refreshDevice()
    }

    private fun prompt(@StringRes message: Int) {
        mutableState.value = state.value.copy(message = message, error = null)
    }

    private fun refreshHint() {
        if (!state.value.supported || state.value.busy || state.value.paused) return
        prompt(when {
            context.hasCastSettingsGrant() -> R.string.native_cast_authorized
            context.castRecoveryArmed() -> R.string.native_cast_restore_grant
            !Shizuku.pingBinder() -> R.string.native_cast_grant
            Shizuku.checkSelfPermission() != PackageManager.PERMISSION_GRANTED -> R.string.native_cast_shizuku
            else -> R.string.native_cast_ready
        })
    }

    private fun refreshDevice() {
        val supported = context.supportsXiaomiCastMode()
        if (state.value.supported != supported) {
            mutableState.value = state.value.copy(supported = supported)
            if (supported) {
                Shizuku.addBinderReceivedListenerSticky(received)
                Shizuku.addBinderDeadListener(died)
                Shizuku.addRequestPermissionResultListener(permission)
            } else {
                removeListeners()
                heartbeatJob?.cancel()
                owner = null
                mode.unbind()
                mutableState.value = NativeCastState()
            }
        }
        if (!supported || state.value.busy || state.value.paused) return
        refreshHint()
        // Older same-package builds saved a journal without dynamically enabling the receiver.
        if (context.hasCastSettingsGrant() && (!checkedLegacyJournal || context.castRecoveryArmed())) {
            scope.launch { applyPause(paused = false, recovering = true) }
        }
    }

    private fun removeListeners() {
        Shizuku.removeBinderReceivedListener(received)
        Shizuku.removeBinderDeadListener(died)
        Shizuku.removeRequestPermissionResultListener(permission)
    }

    suspend fun setPaused(paused: Boolean) = applyPause(paused, recovering = false)

    private suspend fun applyPause(paused: Boolean, recovering: Boolean) = mutex.withLock {
        // An automatic check must not take over an active lease or ever start Shizuku.
        if (recovering && (owner != null || !context.hasCastSettingsGrant())) return@withLock
        if (!context.supportsXiaomiCastMode()) {
            refreshDevice()
            return@withLock
        }
        if (paused && !foreground) return@withLock
        restoreRequested = !paused
        val controller = owner ?: when {
            recovering || context.hasCastSettingsGrant() || context.castRecoveryArmed() -> mode
            else -> fallback
        }
        mutableState.value = state.value.copy(busy = true)
        try {
            when {
                controller.local && !context.hasCastSettingsGrant() -> {
                    prompt(R.string.native_cast_restore_grant)
                    return@withLock
                }
                !controller.local && !Shizuku.pingBinder() -> {
                    prompt(R.string.native_cast_grant)
                    return@withLock
                }
                !controller.local && Shizuku.checkSelfPermission() != PackageManager.PERMISSION_GRANTED -> {
                    prompt(R.string.native_cast_shizuku)
                    if (foreground) Shizuku.requestPermission(PERMISSION_REQUEST)
                    return@withLock
                }
            }
            val remote = controller.connect()
            if (paused && (!foreground || !context.supportsXiaomiCastMode())) return@withLock
            val data = withContext(Dispatchers.IO) { remote.setPaused(paused, lifetime) }
            accept(controller, data)
            if (recovering) checkedLegacyJournal = true
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            mutableState.value = state.value.copy(error = error.message, message = R.string.native_cast_disconnected)
        } finally {
            mutableState.value = state.value.copy(busy = false)
            if (controller.local && owner == null && mode.service != null) mode.unbind()
            if (recovering && state.value.error == null) refreshHint()
        }
    }

    private fun accept(controller: ControlConnection, raw: String) {
        val data = JSONObject(raw)
        val paused = data.getBoolean("paused")
        val error = data.optString("error").takeUnless { it.isBlank() || it == "null" }
        if (error != null) restoreRequested = true
        owner = if (paused) controller else null
        mutableState.value = state.value.copy(
            paused = paused, error = error,
            message = if (paused) R.string.native_cast_paused else R.string.native_cast_restored,
        )
        if (!paused) {
            if (controller.local) mode.unbind()
            heartbeatJob?.cancel()
            heartbeatJob = null
        } else if (heartbeatJob?.isActive != true) {
            heartbeatJob = scope.launch {
                while (true) {
                    delay(5_000)
                    maintain(controller)
                }
            }
        }
    }

    private suspend fun maintain(controller: ControlConnection) = mutex.withLock {
        if (owner !== controller || !foreground) return@withLock
        if (!context.supportsXiaomiCastMode()) {
            refreshDevice()
            return@withLock
        }
        try {
            val authorized = if (controller.local) context.hasCastSettingsGrant() else
                Shizuku.pingBinder() && Shizuku.checkSelfPermission() == PackageManager.PERMISSION_GRANTED
            if (!authorized) {
                // Never renew a pause after revocation, even if its Binder is still alive.
                restoreRequested = true
                prompt(if (controller.local) R.string.native_cast_restore_grant else R.string.native_cast_shizuku)
                return@withLock
            }
            val remote = controller.connect()
            if (!foreground) return@withLock
            val restore = restoreRequested
            accept(controller, withContext(Dispatchers.IO) {
                if (restore) remote.setPaused(false, lifetime) else remote.heartbeat()
            })
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            restoreRequested = true
            prompt(R.string.native_cast_disconnected)
        }
    }

    fun setForeground(value: Boolean) {
        foreground = value
        restoreJob?.cancel()
        if (value) {
            refreshDevice()
        } else if (state.value.supported && (state.value.paused || state.value.busy)) {
            restoreJob = scope.launch {
                delay(1_000)
                if (!foreground && (state.value.paused || state.value.busy)) setPaused(false)
            }
        }
    }

    fun close() {
        foreground = false
        restoreJob?.cancel()
        heartbeatJob?.cancel()
        if (state.value.supported) removeListeners()
        // The private service also restores on unbind, lifetime death and lease expiry.
        mode.unbind()
        fallback.service?.let { remote ->
            scope.launch(Dispatchers.IO) { runCatching { remote.setPaused(false, lifetime) } }
        }
    }

    companion object { private const val PERMISSION_REQUEST = 7021 }
}
