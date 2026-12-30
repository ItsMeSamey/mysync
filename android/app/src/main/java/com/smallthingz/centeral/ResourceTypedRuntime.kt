// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.Uri
import android.os.Binder
import android.os.ParcelFileDescriptor
import androidx.annotation.Keep
import androidx.core.content.ContextCompat
import org.json.JSONObject
import java.io.FileNotFoundException
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

/** Optional additional specialized owner captured from the actual original
 * Android Binder/selected-service context, never from app request fields. */
internal interface ResourceTypedOwnerGuard {
    val owner:LocalProviderOwner
    fun current():Boolean
    /** Register exact original lifecycle retirement; null means already retired. */
    fun onRetired(cancel:()->Unit):AutoCloseable?
}

/** Native specialized JNI accepts LocalPackageAuthorization, not the
 * bare principal. Every exact local owner has no caller-supplied policy. */
internal fun typedResourceAuthorizationJson(principal:LocalPackagePrincipal):String =
    JSONObject().put("principal",passwordsPrincipalJson(principal))
        .put("policy",JSONObject.NULL).toString()

/** Shared original Android FGS/installation/PFD owner lifecycle for specialized
 * installed-service APIs. Every instance has separate bounded worker slots;
 * native owns confirmation, frame deadlines and per-operation authorization.
 * No app-provided identity, paths or caller data can select another runtime. */
internal class ResourceTypedRuntime(
    private val packageName:String,
    private val permissions:List<String>,
    private val maxShort:Int,
    private val verifyInstallation:(Context,String?,Int)->LocalPackageInstallation?,
    private val nativeExchange:(String,String,String,String,ResourceTypedSocket,ResourceTypedOwnerGuard?)->Unit,
    private val nativeRetire:(String)->Unit,
    private val captureGuard:((Context,String?,Int,LocalPackageInstallation)->ResourceTypedOwnerGuard?)?=null,
) {
    companion object {
        fun startAll(app:Context,runtimes:List<ResourceTypedRuntime>):List<Session>{
            val owners=ArrayList<Session>(runtimes.size)
            try { runtimes.forEach { owners.add(it.start(app)) };return owners }
            catch(e:Exception){owners.asReversed().forEach { runCatching { it.close() } };throw e}
        }
    }
    private val lock = Any()
    private val slots = ResourceTypedFdOwners<ResourceTypedSocket>(maxShort)
    private var current: Session? = null
    private val workers = ThreadPoolExecutor(0, maxShort + 1,
        15, TimeUnit.SECONDS, SynchronousQueue<Runnable>())
    internal inner class Session(private val app: Context) : AutoCloseable {
        internal var account: Pair<String, Long>? = null
        private var receiver: BroadcastReceiver? = null
        fun accountChanged(id: String?, generation: Long) {
            val old = synchronized(lock) {
                if (current !== this) return
                val next = id?.let { it to generation }
                if (account == next) return
                account = next
                slots.snapshot().filter { it.owner === this }
            }
            old.forEach(ResourceTypedSocket::cancel)
        }
        internal fun observe() {
            val candidate = object : BroadcastReceiver() {
                override fun onReceive(context: Context, intent: Intent) {
                    if (intent.data?.schemeSpecificPart != packageName) return
                    val old = synchronized(lock) { slots.snapshot().filter { it.owner === this@Session } }
                    // A replaced package never inherits the predecessor FD.
                    old.forEach(ResourceTypedSocket::cancel)
                }
            }
            val filter = IntentFilter().apply {
                addAction(Intent.ACTION_PACKAGE_ADDED)
                addAction(Intent.ACTION_PACKAGE_REMOVED)
                addAction(Intent.ACTION_PACKAGE_REPLACED)
                addDataScheme("package")
            }
            ContextCompat.registerReceiver(app, candidate, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
            receiver = candidate
        }
        override fun close() {
            val old = synchronized(lock) {
                if (current === this) current = null
                account = null
                slots.snapshot().filter { it.owner === this }
            }
            old.forEach(ResourceTypedSocket::cancel)
            receiver?.let { runCatching { app.unregisterReceiver(it) } }
            receiver = null
        }
    }
    fun start(app: Context): Session {
        val session = Session(app.applicationContext)
        // Existing service starts one observer; if replaced, retire only the original.
        val previous = synchronized(lock) { current.also { current = session } }
        previous?.close()
        try { session.observe() } catch (e: Exception) { session.close(); throw e }
        return session
    }
    private fun ownerLive(socket: ResourceTypedSocket) =
        current === socket.owner && socket.owner.account == socket.accountGeneration && slots.contains(socket)
    internal fun matches(socket: ResourceTypedSocket): Boolean = synchronized(lock) { ownerLive(socket) }
    internal fun retain(socket: ResourceTypedSocket): Boolean = synchronized(lock) {
        ownerLive(socket) && slots.beginRetained(socket)
    }

    internal fun verifyCurrent(app:Context,installation:LocalPackageInstallation):Boolean =
        verifyInstallation(app,installation.principal.packageName,installation.principal.uid)==installation
    internal fun retire(token:String){nativeRetire(token)}

    /** Call on actual ContentProvider Binder entry, before clearCallingIdentity. */
    fun open(app: Context, caller: String?, uid: Int, uri: Uri, mode: String): ParcelFileDescriptor {
        if (!resourceExchangeUri(uri, mode)) throw FileNotFoundException("Typed resource exchange unavailable")
        if(caller!=packageName)throw SecurityException("Typed resource caller unavailable")
        permissions.forEach { app.enforceCallingPermission(it,"Typed resource exchange unavailable") }
        val installed = verifyInstallation(app, caller, uid)
            ?: throw SecurityException("Typed resource exchange unavailable")
        val guard=captureGuard?.invoke(app,caller,uid,installed)
        if(captureGuard!=null && guard==null)throw SecurityException("Typed resource selected owner unavailable")
        val identity = Binder.clearCallingIdentity()
        try {
            val provider = LocalIntegrationRuntime.owner() ?: throw FileNotFoundException("Typed resource owner unavailable")
            if(guard!=null&&(guard.owner!=provider||!guard.current()))throw FileNotFoundException("Typed resource selected owner changed")
            val (owner, generation) = synchronized(lock) {
                val session = current ?: throw FileNotFoundException("Typed resource foreground owner unavailable")
                val account = session.account?.takeIf { it.first == provider.accountId }
                    ?: throw FileNotFoundException("Typed resource account unavailable")
                if (!slots.available()) throw FileNotFoundException("Typed resource exchange busy")
                session to account
            }
            if (verifyInstallation(app, caller, uid) != installed ||
                LocalIntegrationRuntime.owner() != provider) throw FileNotFoundException("Typed resource owner changed")
            val pair = ParcelFileDescriptor.createSocketPair()
            val socket = try {
                synchronized(lock) {
                    if (current !== owner || owner.account != generation || !slots.available())
                        throw FileNotFoundException("Typed resource owner changed")
                    ResourceTypedSocket(this@ResourceTypedRuntime,app, owner, generation,installed, guard,pair[1]).also {
                        check(slots.add(it))
                    }
                }
            } catch (e: Exception) {
                pair.forEach { runCatching { it.close() } }; throw e
            }
            try {
                if(!socket.bindGuard())throw FileNotFoundException("Typed resource selected owner changed")
                workers.execute {
                    try {
                        if (socket.checkLive()) nativeExchange(
                            provider.accountId, provider.providerGeneration,
                            typedResourceAuthorizationJson(installed.principal), socket.token, socket,guard)
                    } catch (_: Exception) { /* native framed failures are authoritative; EOF is not success */ }
                    finally {
                        socket.close()
                        synchronized(lock) { slots.remove(socket) }
                    }
                }
                return pair[0]
            } catch (e: Exception) {
                runCatching { pair[0].close() }; socket.close()
                synchronized(lock) { slots.remove(socket) }; throw e
            }
        } finally { Binder.restoreCallingIdentity(identity) }
    }
}

/** Shared JNI callback object. Native takes the original descriptor once and
 * uses its own exact token, source epoch and retained frame deadlines. */
@Keep
class ResourceTypedSocket internal constructor(
    private val runtime:ResourceTypedRuntime,
    private val app: Context,
    internal val owner:ResourceTypedRuntime.Session,
    internal val accountGeneration: Pair<String, Long>,
    private val installation: LocalPackageInstallation,
    private val guard:ResourceTypedOwnerGuard?,
    private val socket: ParcelFileDescriptor,
) {
    internal val token = java.util.UUID.randomUUID().toString().replace("-", "")
    private val lock = Any()
    private val transfer = ResourceTypedFdTransfer()
    private var closed = false
    private var guardSubscription:AutoCloseable?=null

    internal fun bindGuard():Boolean {
        val captured=guard?:return true
        val subscription=captured.onRetired(::cancel)?:return false
        val keep=synchronized(lock){if(!transfer.live()||closed)false else{guardSubscription=subscription;true}}
        if(!keep){subscription.close();return false}
        return checkLive()
    }
    @Keep fun checkLive(): Boolean {
        if (!synchronized(lock) { transfer.live() }) return false
        // Native owns the exact captured provider epoch and rechecks it at
        // every effect. Do not recurse into Rust owner lookup from this JNI
        // callback; the existing runtime would deadlock on nested block_on.
        return runtime.matches(this) && runtime.verifyCurrent(app,installation) && (guard?.current()!=false)
    }
    @Keep fun beginRetained(): Boolean =
        checkLive() && runtime.retain(this) && checkLive()

    /** Sole JNI worker handoff; a missing native entry cannot leak a raw fd.
     * Native must own the returned fd immediately and register the original
     * token before rechecking checkLive(), closing a raced cancellation. */
    @Keep fun takeFd(): Int {
        if(guard?.current()==false)return -1
        return synchronized(lock){transfer.take(socket::detachFd)}
    }

    internal fun cancel() {
        val retire = synchronized(lock) { transfer.cancel() }
        // Only exact old token. Native closes admission/shuts down its owned
        // descriptor without waiting for the worker or entering a new owner.
        if (retire) runCatching { runtime.retire(token) }
    }

    internal fun close() {
        val subscription=synchronized(lock){
            transfer.cancel()
            if(!closed){closed=true;if(transfer.closeLocal())runCatching{socket.close()}}
            guardSubscription.also{guardSubscription=null}
        }
        subscription?.let { runCatching { it.close() } }
    }
}
