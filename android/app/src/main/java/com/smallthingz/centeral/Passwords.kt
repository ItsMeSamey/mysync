package com.smallthingz.centeral

import android.content.BroadcastReceiver
import android.content.Intent
import android.content.IntentFilter
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.os.Binder
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.system.Os
import android.system.OsConstants.SHUT_RDWR
import androidx.annotation.Keep
import androidx.core.content.ContextCompat
import org.json.JSONObject
import java.io.FileNotFoundException
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

private const val TIMEOUT_MS = 62_000L
private const val CHUNK = 16 * 1024

internal data class PasswordsAuthorization(
    val owner: LocalProviderOwner, val grant: LocalIntegrationGrant,
    val stamp: PasswordsBrokerRuntime.Stamp,
) {
    fun json() = JSONObject().put("principal", passwordsPrincipalJson(grant.principal))
        .put("policy", LocalPermissionCodec.policy(grant)).toString()
}

/** Historical authority, no child CLI, generic SDK request, arbitrary path,
 * alias bootstrap or request to export a device-bound session. */
class Passwords : ContentProvider() {
    override fun onCreate() = context != null

    private fun authorize(): Pair<Context, LocalPackagePrincipal> {
        val app = context?.applicationContext ?: throw SecurityException("Passwords unavailable")
        val caller = callingPackage
        val uid = Binder.getCallingUid()
        app.enforceCallingPermission(PASSWORDS_PERMISSION, "MyPass only")
        val principal = verifiedPasswordsPrincipal(app, caller, uid)
            ?: throw SecurityException("MyPass only")
        return app to principal
    }

    private fun authorization(app: Context, principal: LocalPackagePrincipal): PasswordsAuthorization? {
        // A stopped/uninitialized owner cannot authorize an exchange.
        // Avoid touching JNI or the permission journal in that state.
        // capture()/matches() below still fence concurrent owner changes.
        if (!PasswordsBrokerRuntime.hasActiveAccount()) return null
        val owner = LocalIntegrationRuntime.owner() ?: return null
        val stamp = PasswordsBrokerRuntime.capture(owner) ?: return null
        val grant = LocalIntegrationRuntime.access(app).passwordsPolicy(owner, principal, restore = true)
            ?: return null
        val authorization = PasswordsAuthorization(owner, grant, stamp)
        if (!PasswordsBrokerRuntime.matches(authorization)) return null
        return authorization
    }

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle? {
        val (app, principal) = authorize()
        when (passwordsCallKind(method, arg, extras != null)) {
            PasswordsCallKind.Identity -> Unit
            // Old screen nonce was tied to retired PeerService; no substitute/export.
            PasswordsCallKind.ResumeUnavailable -> return null
            // Old synthetic probes are not production authorization.
            PasswordsCallKind.ProbeUnavailable -> throw SecurityException("Passwords probe unavailable")
            null -> throw SecurityException("Passwords request unavailable")
        }
        val identity = Binder.clearCallingIdentity()
        try {
            val auth = authorization(app, principal) ?: return Bundle()
            val account = RustBridge.nativePasswordsDialogue(auth.owner.accountId, auth.owner.providerGeneration, auth.json(), null)
            return Bundle().apply { if (account == auth.owner.accountId && PasswordsBrokerRuntime.matches(auth)) putString("account", account) }
        } finally { Binder.restoreCallingIdentity(identity) }
    }

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        val (app, principal) = authorize()
        val account = passwordsSyncAccount(uri, mode) ?: throw FileNotFoundException("Passwords unavailable")
        val identity = Binder.clearCallingIdentity()
        try {
            val auth = authorization(app, principal) ?: throw FileNotFoundException("Passwords review required")
            if (auth.owner.accountId != account) throw FileNotFoundException("Passwords account changed")
            return PasswordsBrokerRuntime.open(app, auth)
        } finally { Binder.restoreCallingIdentity(identity) }
    }

    override fun getType(uri: Uri): String? = null
    override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0
    override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
}

internal object PasswordsBrokerRuntime {
    private val active = AtomicReference<PasswordsSocket?>(null)
    private val ownerLock = Any()
    private var current: Session? = null

    /** FGS startup owns the exact account observer. A stale old callback
     * or close never clears a successor service or revises its route. */
    internal data class Stamp(val session: Session, val account: Pair<String, Long>,
        val owner: LocalProviderOwner)

    internal class Session(private val app: Context?) : AutoCloseable {
        internal var account: Pair<String, Long>? = null
        internal val policyFence = PasswordsAdmissionFence()
        fun accountChanged(id: String?, generation: Long): Unit = synchronized(ownerLock) {
            if (current !== this) return@synchronized
            val next = id?.let { it to generation }
            if (account != next) {
                active.get()?.takeIf { it.session === this }?.cancel()
                policyFence.reset()
                account = next
            }
            Unit
        }
        private var receiver: BroadcastReceiver? = null
        fun observePackage() {
            val context = app ?: return
            val candidate = object : BroadcastReceiver() {
                override fun onReceive(context: Context, intent: Intent) {
                    if (intent.data?.schemeSpecificPart != PASSWORDS_PACKAGE) return
                    val socket = active.get()?.takeIf { it.session === this@Session } ?: return
                    // Check exact captured socket off the UI thread, not any successor.
                    deadlines.execute { if (!socket.checkLive()) socket.cancel() }
                }
            }
            val filter = IntentFilter().apply {
                addAction(Intent.ACTION_PACKAGE_ADDED)
                addAction(Intent.ACTION_PACKAGE_REMOVED)
                addAction(Intent.ACTION_PACKAGE_REPLACED)
                addDataScheme("package")
            }
            ContextCompat.registerReceiver(context, candidate, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
            receiver = candidate
        }
        override fun close(): Unit = synchronized(ownerLock) {
            if (current === this) {
                current = null
                account = null
                policyFence.reset()
                active.get()?.takeIf { it.session === this }?.cancel()
            }
            receiver?.let { r -> app?.let { runCatching { it.unregisterReceiver(r) } } }
            receiver = null
            Unit
        }
    }

    fun start(app: Context? = null): Session = synchronized(ownerLock) {
        current?.close()
        Session(app?.applicationContext).also { session ->
            current = session
            // Failed package observer does not interrupt unrelated Provider features.
            if (runCatching { session.observePackage() }.isFailure) session.close()
        }
    }

    fun capture(owner: LocalProviderOwner): Stamp? = synchronized(ownerLock) {
        val session = current ?: return@synchronized null
        val route = session.account?.takeIf { it.first == owner.accountId } ?: return@synchronized null
        Stamp(session, route, owner)
    }
    fun hasActiveAccount(): Boolean = synchronized(ownerLock) { current?.account != null }
    fun permitsAccount(account: String): Boolean = synchronized(ownerLock) { current?.account?.first == account }

    private fun permitsLocked(auth: PasswordsAuthorization): Boolean {
        val stamp = auth.stamp
        return current === stamp.session && current?.account == stamp.account &&
            stamp.owner == auth.owner && auth.grant.accountId == auth.owner.accountId &&
            stamp.session.policyFence.allows(auth.owner, auth.grant.revision)
    }

    fun matches(auth: PasswordsAuthorization): Boolean = synchronized(ownerLock) { permitsLocked(auth) }

    fun matches(socket: PasswordsSocket): Boolean = synchronized(ownerLock) {
        permitsLocked(socket.authorization) && active.get() === socket
    }

    private val worker = Executors.newSingleThreadExecutor()
    private val deadlines = Executors.newSingleThreadScheduledExecutor()

    // Integrate with original policy revision, provider retirement,
    // account and package invalidation callbacks. Cancellation only ever
    // affects the exact old owner; stale cleanup cannot close a successor.
    fun retirePolicy(owner: LocalProviderOwner, policy: LocalIntegrationGrant) = synchronized(ownerLock) {
        if (policy.accountId != owner.accountId || policy.principal.packageName != PASSWORDS_PACKAGE) return@synchronized
        val session = current?.takeIf { it.account?.first == owner.accountId } ?: return@synchronized
        session.policyFence.retire(owner, policy.revision)
        active.get()?.takeIf { it.session === session &&
            !session.policyFence.allows(it.authorization.owner, it.authorization.grant.revision) }?.cancel()
        Unit
    }

    fun acknowledgePolicy(owner: LocalProviderOwner, policy: LocalIntegrationGrant) = synchronized(ownerLock) {
        if (policy.accountId != owner.accountId || policy.principal.packageName != PASSWORDS_PACKAGE || policy.revoked) return@synchronized
        current?.takeIf { it.account?.first == owner.accountId }?.policyFence?.acknowledged(owner, policy.revision)
        Unit
    }

    fun open(app: Context, auth: PasswordsAuthorization): ParcelFileDescriptor {
        // Fast refusal before allocating a socket; the locked admission below
        // repeats the check to cover a concurrent transition during allocation.
        if (!matches(auth)) throw FileNotFoundException("Passwords synchronization unavailable")
        val pair = ParcelFileDescriptor.createSocketPair()
        val socket = try {
            synchronized(ownerLock) {
                if (!permitsLocked(auth)) throw IOException("Provider or permission changed")
                if (active.get() != null) throw IOException("Passwords synchronization busy")
                PasswordsSocket(app, auth, auth.stamp.session, auth.stamp.account, pair[1]).also { active.set(it) }
            }
        } catch (_: Exception) {
            runCatching { pair[0].close() }
            runCatching { pair[1].close() }
            throw FileNotFoundException("Passwords synchronization unavailable")
        }
        try {
            val timer = deadlines.schedule({ socket.cancel() }, TIMEOUT_MS, TimeUnit.MILLISECONDS)
            try {
                worker.execute {
                    try {
                        if (socket.checkLive()) RustBridge.nativePasswordsDialogue(
                            auth.owner.accountId, auth.owner.providerGeneration, auth.json(), socket)
                    } catch (_: Exception) { /* fail closed: caller observes EOF */ }
                    finally {
                        timer.cancel(false)
                        socket.close()
                        active.compareAndSet(socket, null)
                    }
                }
            } catch (e: Exception) {
                timer.cancel(false)
                throw e
            }
            return pair[0]
        } catch (_: Exception) {
            runCatching { pair[0].close() }
            socket.close()
            active.compareAndSet(socket, null)
            throw FileNotFoundException("Passwords synchronization unavailable")
        }
    }
}

/** The JNI callback receives only this owned private socket. Never recurse
 * into native owner lookup from a callback on the worker's runtime block_on.
 * Native independently rechecks its grant/roster at the admission points. */
@Keep
class PasswordsSocket internal constructor(
    private val app: Context,
    internal val authorization: PasswordsAuthorization,
    internal val session: PasswordsBrokerRuntime.Session,
    internal val accountGeneration: Pair<String, Long>,
    private val socket: ParcelFileDescriptor,
) {
    private val principal = authorization.grant.principal
    private val deadline = SystemClock.elapsedRealtime() + TIMEOUT_MS
    private val lock = Any()
    @Volatile private var retired = false
    private var closed = false
    private val input = FileInputStream(socket.fileDescriptor)
    private val output = FileOutputStream(socket.fileDescriptor)

    @Keep fun checkLive(): Boolean = !retired && SystemClock.elapsedRealtime() < deadline &&
        PasswordsBrokerRuntime.matches(this) && verifiedPasswordsPrincipal(app, principal.packageName, principal.uid) == principal

    private fun requireOpen() {
        if (retired || SystemClock.elapsedRealtime() >= deadline) throw IOException("Passwords dialogue closed")
    }

    @Keep fun readChunk(bytes: ByteArray): Int {
        require(bytes.size in 1..CHUNK)
        requireOpen()
        return try { input.read(bytes).also { requireOpen() } }
        catch (_: IOException) { throw IOException("Passwords dialogue closed") }
    }

    @Keep fun writeChunk(bytes: ByteArray) {
        require(bytes.size in 1..CHUNK)
        requireOpen()
        try { output.write(bytes); requireOpen() }
        catch (_: IOException) { throw IOException("Passwords dialogue closed") }
    }

    @Keep fun flush() {
        requireOpen()
        try { output.flush() } catch (_: IOException) { throw IOException("Passwords dialogue closed") }
    }

    // Do not close/reuse the descriptor while the IO thread is blocked.
    // Shutdown unblocks it; only that owner finally closes it. Timer
    // and close are serialized against descriptor reuse.
    fun cancel() = synchronized(lock) {
        retired = true
        if (!closed) runCatching { Os.shutdown(socket.fileDescriptor, SHUT_RDWR) }
        Unit
    }

    fun close() = synchronized(lock) {
        retired = true
        if (!closed) {
            closed = true
            runCatching { socket.close() }
        }
    }
}
