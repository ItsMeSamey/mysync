// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PermissionInfo
import android.os.Build

/** Opaque verified local install/selected-IME observation. It is not a remote
 * privilege or a peer selector. A new owner requires fresh capture and bind. */
class KeyboardInstallationOwner private constructor(
    internal val trust:ProviderTrust,internal val observed:KeyboardInstallations,
) {
    fun current(context:Context):Boolean=KeyboardProviderTrust(trust).capture(context)==observed
    fun sameInstallation(other:KeyboardInstallationOwner):Boolean =
        trust.packageName==other.trust.packageName &&
            trust.certificateSha256==other.trust.certificateSha256 && observed==other.observed
    /** Existing selected broker Ready/Offer are hints only. Actual sender
     * disclosure on modern Android is checked against this exact provider. */
    fun verifyWake(context:Context,receiver:BroadcastReceiver,intent:Intent):Boolean {
        if(intent.action!="dev.mykb.Ready" && intent.action!="dev.mykb.Offer")return false
        if(!current(context))return false
        return try {
            val pm=context.packageManager
            @Suppress("DEPRECATION")
            val info=pm.getReceiverInfo(ComponentName(context,receiver.javaClass),0)
            if(!info.exported || info.permission!=MySyncClient.WAKE_PERMISSION ||
                info.applicationInfo.uid!=context.applicationInfo.uid)return false
            val permission=pm.getPermissionInfo(MySyncClient.WAKE_PERMISSION,0)
            @Suppress("DEPRECATION")
            val base=permission.protectionLevel and PermissionInfo.PROTECTION_MASK_BASE
            if(permission.packageName!=trust.packageName || base!=PermissionInfo.PROTECTION_SIGNATURE)return false
            if(Build.VERSION.SDK_INT>=34)
                receiver.sentFromUid==observed.provider.uid && receiver.sentFromPackage==trust.packageName
            else true
        }catch(_:Exception){false}
    }
    companion object {
        @JvmStatic fun capture(context:Context,trust:ProviderTrust):KeyboardInstallationOwner?=
            KeyboardProviderTrust(trust).capture(context)?.let { KeyboardInstallationOwner(trust,it) }
    }
}

/** One explicit account/local/provider-epoch bind for the actual selected IME.
 * No automatic rebind, untyped resource access, raw port, raw fd or fallback. */
class KeyboardClient private constructor(
    context:Context,private val installation:KeyboardInstallationOwner,val identity:Identity,
) {
    private val app=context.applicationContext
    private val original=KeyboardOriginal(installation.observed,identity)
    private fun current()=KeyboardProviderTrust(installation.trust).capture(app)

    companion object {
        const val KEYBOARD_PERMISSION="com.smallthingz.centeral.permission.KEYBOARD_EVENTS"
        @JvmStatic fun bind(context:Context,owner:KeyboardInstallationOwner,
                            timeoutMillis:Long=5000):Call<KeyboardClient> =
            submit(timeoutMillis) { pending ->
                val app=context.applicationContext
                if(!owner.current(app))return@submit Result.OwnerChanged
                socket(app,owner.trust,pending) { io ->
                    val id=inspectWire(io.input,io.output)
                    if(!pending.active())Result.Cancelled
                    else if(!owner.current(app))Result.OwnerChanged
                    else Result.Ok(KeyboardClient(app,owner,id))
                }
            }
    }

    private fun confirm(io:Duplex,fence:KeyboardEffectFence):Result<Unit> {
        var gate:Result<Nothing>?=null
        // Shared mode confirmation reads and verifies the original actual
        // account+device+epoch before the local selected-owner/effect gate.
        val confirmed=confirmResourceMode(io.input,io.output,identity,KEYBOARD_MODE) {
            gate=fence.beginControl(identity,current())
            gate==null
        }
        return gate ?: confirmed
    }
    private fun terminal(fence:KeyboardEffectFence,payload:Boolean):Result<Unit> =
        fence.acceptTerminal(identity,current(),payload,confirmed=true)

    fun wake(timeoutMillis:Long=35000):Call<Unit> =
        submit(timeoutMillis) { pending ->
            if(current()!=installation.observed)return@submit Result.OwnerChanged
            socket(app,installation.trust,pending) { io ->
                val fence=KeyboardEffectFence(original,pending)
                when(val ok=confirm(io,fence)){
                    !is Result.Ok -> ok
                    else -> {
                        io.output.writeByte(KEYBOARD_WAKE)
                        // Only Wake is a bounded one-shot request. Server
                        // requires EOF before effect and actual native ACK.
                        io.shutdownWrite()
                        val reply=keyboardWakeReply(io.input)
                        when(val end=terminal(fence,payload=false)) {
                            is Result.Ok -> reply
                            else -> end
                        }
                    }
                }
            }
        }

    /** Prepare the app request after genuine TLS authentication, then admit
     * exactly one external write. The app validates its nonce-bound JSON/ACK
     * in accept; a thrown/unknown/retired result is never retried or adopted.
     * The callback runs on the existing common bounded client worker, not UI. */
    fun <Prepared,T> exchange(
        timeoutMillis:Long=25000,
        prepare:(nonce:String)->Pair<Prepared,ByteArray>,
        admitWrite:()->Boolean,
        accept:(Prepared,ByteArray)->T,
    ):Call<T> = submit(timeoutMillis) { pending ->
        if(current()!=installation.observed)return@submit Result.OwnerChanged
        socket(app,installation.trust,pending) { io ->
            val fence=KeyboardEffectFence(original,pending)
            val header=confirm(io,fence)
            if(header !is Result.Ok)return@socket header.map{error("Unreachable keyboard confirmation")}
            io.output.writeByte(KEYBOARD_OPEN_RAW);io.output.flush()
            // Do not half-close the request: successful receipt leads to TLS
            // on these same buffered streams, and nothing else is appended.
            val response=keyboardOpenReply(io.input)
            if(response !is Result.Ok) {
                val end=terminal(fence,payload=false)
                return@socket if(end is Result.Ok)response.map{error("Unreachable keyboard receipt")}
                    else end.map{error("Unreachable retired receipt")}
            }
            if(!pending.active() || current()!=installation.observed)return@socket Result.Unknown
            if(!pending.armTimeout(4500))return@socket Result.Unknown
            val tls=KeyboardTls.pinned(response.value,io.input,io.output)
            tls.handshake()
            if(!pending.armTimeout(4500))return@socket Result.Unknown
            val prepared=prepare(response.value.substring(64))
            val bytes=prepared.second
            require(bytes.isNotEmpty() && bytes.size<KeyboardTls.MAX_PAYLOAD)
            val gate=fence.beginPayload(identity,current(),admitWrite)
            if(gate!=null)return@socket gate
            tls.writeRequest(bytes)
            val reply=tls.readReply()
            // Standard TLS close_notify has already been sent. Half-close
            // only now; it is valid duplex EOF, not selected-owner retirement.
            io.shutdownWrite()
            if(!pending.active() || current()!=installation.observed)return@socket Result.Unknown
            val value=accept(prepared.first,reply)
            // Application accept is the only actual authenticated ACK. No
            // additional native transport status exists after TLS.
            when(val done=terminal(fence,payload=true)){
                is Result.Ok -> Result.Ok(value)
                else -> done.map{error("Unreachable retired keyboard result")}
            }
        }
    }
}
