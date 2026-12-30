package com.smallthingz.centeral

import android.content.Intent
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat

internal const val LOCAL_NETWORK_PERMISSION = "android.permission.ACCESS_LOCAL_NETWORK"
internal enum class LocalNetworkPairingDecision { Allowed, Request, InternetOnly }
internal fun localNetworkPairingDecision(sdk:Int,granted:Boolean,asked:Boolean):LocalNetworkPairingDecision =
    when {
        sdk<37 || granted -> LocalNetworkPairingDecision.Allowed
        asked -> LocalNetworkPairingDecision.InternetOnly
        else -> LocalNetworkPairingDecision.Request
    }

/** One in-memory original foreground action. No replay on rotation, retirement or duplicate result. */
internal class LocalNetworkConsentGate:AutoCloseable {
    private data class Original(val current:()->Boolean,val result:(Boolean)->Unit)
    private var pending:Original?=null
    private var closed=false
    val waiting get()=pending!=null
    fun begin(current:()->Boolean,result:(Boolean)->Unit):Boolean {
        if(closed||pending!=null||!current())return false
        pending=Original(current,result);return true
    }
    fun finish(granted:Boolean){
        val original=pending?:return
        pending=null
        if(!closed&&original.current())original.result(granted)
    }
    override fun close(){closed=true;pending=null}
}

/** Android 17 OS consent for actual native LAN traffic, never a file or peer grant.
 * The WAN-capable provider remains independently available after denial.
 * Only an explicit foreground action can request permission or open settings. */
internal class LocalNetworkConsent(
    private val activity:ComponentActivity,
    private val changed:()->Unit,
):AutoCloseable {
    private val preferences=activity.getSharedPreferences("local-network-consent-v1",Context.MODE_PRIVATE)
    private val gate=LocalNetworkConsentGate()
    private var closed=false
    val missing:Boolean get()=Build.VERSION.SDK_INT>=37 &&
        ContextCompat.checkSelfPermission(activity,LOCAL_NETWORK_PERMISSION)!=PackageManager.PERMISSION_GRANTED
    val waiting:Boolean get()=gate.waiting
    private val asked get()=preferences.getBoolean("requested",false)
    private val launcher=activity.activityResultRegistry.register(
        "centeral.localNetworkPermission",activity,ActivityResultContracts.RequestPermission()
    ) {
        // Ask the actual OS again, rather than relying on an earlier result or a stale grant.
        gate.finish(!missing)
        AndroidLanDiscovery.permissionChanged()
        changed()
    }

    fun forPairing(current:()->Boolean,result:(Boolean)->Unit){
        if(closed||!current()||waiting)return
        when(localNetworkPairingDecision(Build.VERSION.SDK_INT,!missing,asked)){
            LocalNetworkPairingDecision.Allowed -> result(true)
            LocalNetworkPairingDecision.InternetOnly -> result(false)
            LocalNetworkPairingDecision.Request -> request(current,result)
        }
    }

    fun explicitlyEnable(current:()->Boolean,result:(Boolean)->Unit){
        if(closed||!current()||waiting)return
        if(!missing){result(true);return}
        if(asked&&!activity.shouldShowRequestPermissionRationale(LOCAL_NETWORK_PERMISSION)){
            // Permanently denied (or revoked) permission: the user explicitly
            // chose Settings. Nothing is automatically submitted on return.
            try {
                activity.startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                    Uri.fromParts("package",activity.packageName,null)))
            } catch (_:RuntimeException) { result(false) }
            return
        }
        request(current,result)
    }

    private fun request(current:()->Boolean,result:(Boolean)->Unit){
        if(!gate.begin(current,result))return
        try {
            launcher.launch(LOCAL_NETWORK_PERMISSION)
            if(!asked)preferences.edit().putBoolean("requested",true).apply()
        } catch (_:RuntimeException) {gate.finish(false)}
        changed()
    }
    override fun close(){if(closed)return;closed=true;gate.close();launcher.unregister()}
}

/** Optional single dashboard row; no auto request on mount/refresh. */
internal data class LocalNetworkDeviceAction(
    val missing: Boolean,
    val waiting: Boolean,
    val enable: () -> Unit,
)
