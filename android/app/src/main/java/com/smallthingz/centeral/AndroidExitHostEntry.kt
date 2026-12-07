package com.smallthingz.centeral

import android.content.Context
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnOwner
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow

internal data class AndroidExitHostEntryError(private val owner: VpnOwner, private val device: String) {
    fun forChoices(choices: InternetChoices?): String? =
        if (choices != null && choices.owner == owner && choices.localDevice == device) {
            "Internet sharing could not start. Check the active VPN and try again."
        } else null
}

private class AndroidExitHostEntryFailures {
    private var latest: Any? = null
    private val mutableError = MutableStateFlow<AndroidExitHostEntryError?>(null)
    val error = mutableError.asStateFlow()

    @Synchronized fun begin(): Any = Any().also { attempt ->
        latest = attempt
        mutableError.value = null
    }

    @Synchronized fun fail(attempt: Any, error: AndroidExitHostEntryError) {
        if (latest === attempt) mutableError.value = error
    }
}

/** App-local user opt-in; Android VPN consent and preparation belong to client roles. */
internal object AndroidExitHostEntry {
    private val failures = AndroidExitHostEntryFailures()
    val error = failures.error

    fun enable(context: Context, choices: InternetChoices) {
        val local = choices.localDevice ?: return
        val attempt = failures.begin()
        runCatching {
            CenteralVpnController.startExitHost(context, choices.owner, local) { account, device ->
                choices.devices.singleOrNull { it.account == account && it.device == device }?.name ?: "Device $device"
            }
        }.onFailure {
            failures.fail(attempt, AndroidExitHostEntryError(choices.owner, local))
        }
    }
}
