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
import java.io.FileDescriptor
import java.io.FileNotFoundException
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.net.InetAddress
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.ScheduledThreadPoolExecutor
import java.util.concurrent.TimeUnit

private const val TIMEOUT_MS = 62_000L
private const val CHUNK = 16 * 1024
// Linux/Android NDK sys/socket.h: these per-send flags are not public OsConstants.
// Os.sendto with null destination uses the already-connected original socket.
private const val LOCAL_RESUME_SEND_FLAGS = 0x4040 // MSG_DONTWAIT | MSG_NOSIGNAL

internal fun sendLocalResumeReceipt(
    fd: FileDescriptor, receipt: ByteArray,
    send: (FileDescriptor, ByteArray, Int, Int, Int, InetAddress?, Int) -> Int =
        { socket, bytes, offset, length, flags, address, port ->
            Os.sendto(socket, bytes, offset, length, flags, address, port)
        },
) {
    require(receipt.size == 33)
    if (send(fd, receipt, 0, receipt.size, LOCAL_RESUME_SEND_FLAGS, null, 0) != receipt.size)
        throw IOException("Local resume receipt incomplete")
}

internal sealed interface ResourceExchangeAuthorization {
    val owner: LocalProviderOwner
    val stamp: PasswordsBrokerRuntime.Stamp
    val installation: LocalPackageInstallation
    fun json(): String
    fun currentInstallation(app: Context): Boolean
}

internal data class PasswordsAuthorization(
    override val owner: LocalProviderOwner, val grant: LocalIntegrationGrant,
    override val stamp: PasswordsBrokerRuntime.Stamp,
    override val installation: LocalPackageInstallation,
) : ResourceExchangeAuthorization {
    override fun currentInstallation(app: Context) = verifiedPasswordsInstallation(app,
        installation.principal.packageName, installation.principal.uid) == installation
    override fun json() = JSONObject().put("principal", passwordsPrincipalJson(grant.principal))
        .put("policy", LocalPermissionCodec.policy(grant)).toString()
}

/** Neutral MyPass local identity and resume are independent from the
 * optional exact peer-resource review. Only mode 1 uses that grant. */
internal data class PasswordsLocalAuthorization(
    override val owner: LocalProviderOwner,
    override val stamp: PasswordsBrokerRuntime.Stamp,
    override val installation: LocalPackageInstallation,
    val reviewed: LocalIntegrationGrant?,
) : ResourceExchangeAuthorization {
    override fun json() = JSONObject().put("principal", passwordsPrincipalJson(installation.principal))
        .put("policy", reviewed?.let(LocalPermissionCodec::policy) ?: JSONObject.NULL).toString()
    override fun currentInstallation(app: Context) = verifiedPasswordsInstallation(app,
        installation.principal.packageName, installation.principal.uid) == installation
}

internal data class OrdinaryResourceAuthorization(
    override val owner: LocalProviderOwner,
    override val stamp: PasswordsBrokerRuntime.Stamp,
    override val installation: LocalPackageInstallation,
    // Process-local exact cancellation correlation, not an external grant.
    val token: String = java.util.UUID.randomUUID().toString().replace("-", ""),
) : ResourceExchangeAuthorization {
    override fun json() = JSONObject().put("principal", passwordsPrincipalJson(installation.principal))
        .put("policy", JSONObject.NULL).toString()
    override fun currentInstallation(app: Context) = verifiedOrdinaryInstallation(app,
        installation.principal.packageName, installation.principal.uid) == installation
}

/** All data exchange routes share the original provider and exact typed descriptor.
 * A URI does not provide authority or select an arbitrary resource. */
internal fun authorizeResourceExchange(app: Context, caller: String?, uid: Int): LocalPackageInstallation {
    app.enforceCallingPermission(PASSWORDS_PERMISSION, "Resource exchange access required")
    return verifiedPasswordsInstallation(app, caller, uid)
        ?: throw SecurityException("Resource exchange access required")
}

internal fun resourceExchangeAuthorization(app: Context, installation: LocalPackageInstallation): PasswordsAuthorization? {
    if (!PasswordsBrokerRuntime.hasActiveAccount()) return null
    val owner = LocalIntegrationRuntime.owner() ?: return null
    val stamp = PasswordsBrokerRuntime.capture(owner) ?: return null
    val grant = LocalIntegrationRuntime.access(app).passwordsPolicy(owner, installation.principal, restore = true)
        ?: return null
    val authorization = PasswordsAuthorization(owner, grant, stamp, installation)
    if (grant.principal != installation.principal || !PasswordsBrokerRuntime.matches(authorization) ||
        verifiedPasswordsInstallation(app, installation.principal.packageName, installation.principal.uid) != installation) return null
    return authorization
}

internal fun openResourceExchange(app: Context, caller: String?, uid: Int, uri: Uri, mode: String): ParcelFileDescriptor {
    // Known specialized applications cannot fall through to ordinary mode2,
    // even if their fixed principal is absent or invalid.
    if(caller==CONTROL_PACKAGE)return ControlPortableResourceRuntime.runtime.open(app,caller,uid,uri,mode)
    if(caller==MYFM_UPLOAD_PACKAGE)return MyFmFolderResourceRuntime.runtime.open(app,caller,uid,uri,mode)
    if(caller==MAIL_OWNER_PACKAGE)return MailOwnerResourceRuntime.runtime.open(app,caller,uid,uri,mode)
    if(caller==KEYBOARD_PACKAGE)return KeyboardTypedResourceOwner.runtime.open(app,caller,uid,uri,mode)
    // Privileged typed descriptor never falls back to ordinary admission.
    val typed = caller == PASSWORDS_PACKAGE || (caller != null && requiresTypedPasswords(caller))
    val installation = if (typed) authorizeResourceExchange(app, caller, uid) else {
        app.enforceCallingPermission(OWN_DATA_PERMISSION, "Application data access required")
        verifiedOrdinaryInstallation(app, caller, uid) ?: throw SecurityException("Application data access required")
    }
    if (!resourceExchangeUri(uri, mode)) throw FileNotFoundException("Resource exchange unavailable")
    val identity = Binder.clearCallingIdentity()
    try {
        val auth: ResourceExchangeAuthorization? = if (typed) localPasswordsAuthorization(app, installation)
        else ordinaryResourceAuthorization(app, installation)
        return PasswordsBrokerRuntime.open(app, auth ?: throw FileNotFoundException("Resource exchange unavailable"), neutral = true)
    } finally { Binder.restoreCallingIdentity(identity) }
}

private fun localPasswordsAuthorization(app: Context, installation: LocalPackageInstallation): PasswordsLocalAuthorization? {
    if (!PasswordsBrokerRuntime.hasActiveAccount()) return null
    val owner = LocalIntegrationRuntime.owner() ?: return null
    val stamp = PasswordsBrokerRuntime.capture(owner) ?: return null
    // Optional actual typed review metadata, no credential read. A peer
    // absence/review mismatch cannot deny local identity or resume.
    val reviewed = runCatching {
        LocalIntegrationRuntime.access(app).passwordsPolicy(owner, installation.principal, restore = true)
    }.getOrNull()?.takeIf { it.principal == installation.principal && it.accountId == owner.accountId }
    val auth = PasswordsLocalAuthorization(owner, stamp, installation, reviewed)
    return auth.takeIf { PasswordsBrokerRuntime.matches(it) && it.currentInstallation(app) }
}

internal fun ordinaryResourceAuthorization(app: Context, installation: LocalPackageInstallation): OrdinaryResourceAuthorization? {
    if (!PasswordsBrokerRuntime.hasActiveAccount()) return null
    val owner = LocalIntegrationRuntime.owner() ?: return null
    val stamp = PasswordsBrokerRuntime.capture(owner) ?: return null
    val auth = OrdinaryResourceAuthorization(owner, stamp, installation)
    return auth.takeIf { PasswordsBrokerRuntime.matches(it) && it.currentInstallation(app) }
}

/** Historical authority, no child CLI, generic SDK request, arbitrary path,
 * alias bootstrap or request to export a device-bound session. */
class Passwords : ContentProvider() {
    override fun onCreate() = context != null

    private fun authorize(): Pair<Context, LocalPackageInstallation> {
        val app = context?.applicationContext ?: throw SecurityException("Resource exchange unavailable")
        return app to authorizeResourceExchange(app, callingPackage, Binder.getCallingUid())
    }

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle? {
        val (app, installation) = authorize()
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
            val auth = resourceExchangeAuthorization(app, installation) ?: return Bundle()
            val account = RustBridge.nativePasswordsDialogue(auth.owner.accountId, auth.owner.providerGeneration, auth.json(), null)
            return Bundle().apply { if (account == auth.owner.accountId && PasswordsBrokerRuntime.matches(auth) &&
                    verifiedPasswordsInstallation(app, installation.principal.packageName, installation.principal.uid) == installation) putString("account", account) }
        } finally { Binder.restoreCallingIdentity(identity) }
    }

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        val (app, installation) = authorize()
        val account = passwordsSyncAccount(uri, mode) ?: throw FileNotFoundException("Passwords unavailable")
        val identity = Binder.clearCallingIdentity()
        try {
            val auth = resourceExchangeAuthorization(app, installation) ?: throw FileNotFoundException("Passwords review required")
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
    private val active = ResourceFdSlots<PasswordsSocket>()
    private val ownerLock = Any()
    private var current: Session? = null

    /** FGS startup owns the exact account observer. A stale old callback
     * or close never clears a successor service or revises its route. */
    internal data class Stamp(val session: Session, val account: Pair<String, Long>,
        val owner: LocalProviderOwner)

    internal class Session(private val app: Context?) : AutoCloseable {
        internal var account: Pair<String, Long>? = null
        internal val policyFence = PasswordsAdmissionFence()
        internal var resume: LocalVolatileResume? = null
        internal var resumeOwner: LocalProviderOwner? = null
        fun accountChanged(id: String?, generation: Long): Unit = synchronized(ownerLock) {
            if (current !== this) return@synchronized
            val next = id?.let { it to generation }
            if (account != next) {
                active.snapshot().filter { it.session === this }.forEach { it.cancel() }
                policyFence.reset()
                resume?.invalidate()
                resumeOwner = null
                account = next
            }
            Unit
        }
        private var receiver: BroadcastReceiver? = null
        fun observePackage() {
            val context = app ?: return
            val candidate = object : BroadcastReceiver() {
                override fun onReceive(context: Context, intent: Intent) {
                    // The existing package event retires the exact ordinary
                    // install subscription; no per-app watcher or package poll.
                    intent.data?.schemeSpecificPart?.let(ResourceWakeRuntime::installationChanged)
                    if (intent.data?.schemeSpecificPart == PASSWORDS_PACKAGE) synchronized(ownerLock) {
                        if (current === this@Session) resume?.invalidate()
                    }
                    val sockets = synchronized(ownerLock) { active.snapshot().filter {
                        it.session === this@Session && intent.data?.schemeSpecificPart == it.authorization.installation.principal.packageName
                    } }
                    // Check exact captured sockets off the UI thread, not successors.
                    sockets.forEach { socket -> deadlines.execute { if (!socket.checkLive()) socket.cancel() } }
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
            // Missing screen observer disables only local resume, not sync.
            resume = runCatching { LocalVolatileResume(context) }.getOrNull()
        }
        override fun close(): Unit = synchronized(ownerLock) {
            if (current === this) {
                current = null
                account = null
                policyFence.reset()
                active.snapshot().filter { it.session === this }.forEach { it.cancel() }
            }
            receiver?.let { r -> app?.let { runCatching { it.unregisterReceiver(r) } } }
            receiver = null
            resume?.let { runCatching { it.close() } }
            resume = null
            resumeOwner = null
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

    private fun permitsLocked(auth: ResourceExchangeAuthorization): Boolean {
        val stamp = auth.stamp
        if (current !== stamp.session || current?.account != stamp.account || stamp.owner != auth.owner ||
            !auth.installation.validEpoch()) return false
        return when (auth) {
            is PasswordsAuthorization -> auth.grant.accountId == auth.owner.accountId &&
                auth.grant.principal == auth.installation.principal &&
                stamp.session.policyFence.allows(auth.owner, auth.grant.revision)
            is PasswordsLocalAuthorization -> true
            is OrdinaryResourceAuthorization -> true
        }
    }

    fun matches(auth: ResourceExchangeAuthorization): Boolean = synchronized(ownerLock) { permitsLocked(auth) }

    private fun reviewed(socket: PasswordsSocket): LocalIntegrationGrant? = when (val auth = socket.authorization) {
        is PasswordsAuthorization -> auth.grant
        is PasswordsLocalAuthorization -> auth.reviewed
        is OrdinaryResourceAuthorization -> null
    }

    fun matches(socket: PasswordsSocket): Boolean = synchronized(ownerLock) {
        permitsLocked(socket.authorization) && active.contains(socket) &&
            (!socket.reviewedMode || reviewed(socket)?.let { socket.session.policyFence.allows(socket.authorization.owner, it.revision) } == true)
    }

    fun enterReviewedMode(socket: PasswordsSocket): Boolean = synchronized(ownerLock) {
        if (socket.authorization !is PasswordsLocalAuthorization || !matches(socket)) return@synchronized false
        val review = reviewed(socket) ?: return@synchronized false
        if (!socket.session.policyFence.allows(socket.authorization.owner, review.revision)) return@synchronized false
        socket.reviewedMode = true
        socket.checkLive()
    }

    fun emitResume(socket: PasswordsSocket, write: (ByteArray) -> Unit): Boolean = synchronized(ownerLock) {
        if (socket.authorization !is PasswordsLocalAuthorization || socket.reviewedMode || !socket.checkLive()) return@synchronized false
        // The actor performs only a nonblocking 33-byte terminal send under
        // this original owner/screen gate; no arbitrary I/O or JNI reentry.
        if (socket.session.resumeOwner != socket.authorization.owner) {
            socket.session.resume?.invalidate()
            socket.session.resumeOwner = socket.authorization.owner
        }
        socket.session.resume?.emit(write) == true
    }

    // Ordinary short exchanges cannot starve the exclusive reviewed owner.
    // No queued socket/buffer backlog and no permanent idle worker threads.
    private fun pool(limit: Int) = ThreadPoolExecutor(0, limit, 15, TimeUnit.SECONDS, SynchronousQueue<Runnable>())
    private val ordinaryWorkers = pool(ResourceFdSlots.MAX_ORDINARY)
    private val reviewedWorkers = pool(1)
    private val deadlines = ScheduledThreadPoolExecutor(1).apply { removeOnCancelPolicy = true }

    // Integrate with original policy revision, provider retirement,
    // account and package invalidation callbacks. Cancellation only ever
    // affects the exact old owner; stale cleanup cannot close a successor.
    fun retirePolicy(owner: LocalProviderOwner, policy: LocalIntegrationGrant) = synchronized(ownerLock) {
        if (policy.accountId != owner.accountId || policy.principal.packageName != PASSWORDS_PACKAGE) return@synchronized
        val session = current?.takeIf { it.account?.first == owner.accountId } ?: return@synchronized
        session.policyFence.retire(owner, policy.revision)
        active.snapshot().filter { socket ->
            val review = reviewed(socket)
            socket.session === session && socket.reviewedMode && review != null &&
                !session.policyFence.allows(socket.authorization.owner, review.revision)
        }.forEach { it.cancel() }
        Unit
    }

    fun acknowledgePolicy(owner: LocalProviderOwner, policy: LocalIntegrationGrant) = synchronized(ownerLock) {
        if (policy.accountId != owner.accountId || policy.principal.packageName != PASSWORDS_PACKAGE || policy.revoked) return@synchronized
        current?.takeIf { it.account?.first == owner.accountId }?.policyFence?.acknowledged(owner, policy.revision)
        Unit
    }

    fun open(app: Context, auth: ResourceExchangeAuthorization, neutral: Boolean = false): ParcelFileDescriptor {
        // Fast refusal before allocating a socket; the locked admission below
        // repeats the check to cover a concurrent transition during allocation.
        if (!matches(auth)) throw FileNotFoundException("Passwords synchronization unavailable")
        val pair = ParcelFileDescriptor.createSocketPair()
        val socket = try {
            synchronized(ownerLock) {
                if (!permitsLocked(auth)) throw IOException("Provider or permission changed")
                val ordinary = auth is OrdinaryResourceAuthorization
                if (!active.available(ordinary)) throw IOException("Resource exchange busy")
                PasswordsSocket(app, auth, auth.stamp.session, auth.stamp.account, pair[1]).also {
                    check(active.add(it, ordinary))
                }
            }
        } catch (_: Exception) {
            runCatching { pair[0].close() }
            runCatching { pair[1].close() }
            throw FileNotFoundException("Passwords synchronization unavailable")
        }
        try {
            val timer = deadlines.schedule({ socket.cancel() }, TIMEOUT_MS, TimeUnit.MILLISECONDS)
            try {
                val worker = if (auth is OrdinaryResourceAuthorization) ordinaryWorkers else reviewedWorkers
                worker.execute {
                    try {
                        if (socket.checkLive()) RustBridge.nativePasswordsDialogue(
                            auth.owner.accountId, auth.owner.providerGeneration, auth.json(), socket, neutral,
                            (auth as? OrdinaryResourceAuthorization)?.token)
                    } catch (_: Exception) { /* fail closed: caller observes EOF */ }
                    finally {
                        timer.cancel(false)
                        socket.close()
                        synchronized(ownerLock) { active.remove(socket) }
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
            synchronized(ownerLock) { active.remove(socket) }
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
    internal val authorization: ResourceExchangeAuthorization,
    internal val session: PasswordsBrokerRuntime.Session,
    internal val accountGeneration: Pair<String, Long>,
    private val socket: ParcelFileDescriptor,
) {
    private val deadline = SystemClock.elapsedRealtime() + TIMEOUT_MS
    private val lock = Any()
    @Volatile private var retired = false
    @Volatile internal var reviewedMode = authorization is PasswordsAuthorization
    private var closed = false
    private val input = FileInputStream(socket.fileDescriptor)
    private val output = FileOutputStream(socket.fileDescriptor)

    @Keep fun checkLive(): Boolean = !retired && SystemClock.elapsedRealtime() < deadline &&
        PasswordsBrokerRuntime.matches(this) && authorization.currentInstallation(app)

    @Keep fun enterReviewedMode(): Boolean = PasswordsBrokerRuntime.enterReviewedMode(this)

    @Keep fun writeLocalResumeReceipt(): Boolean = PasswordsBrokerRuntime.emitResume(this) { receipt ->
        requireOpen()
        // Terminal response only. No blocking write while holding the actual
        // account/screen owner gate; this is the original socket, not a new FD.
        sendLocalResumeReceipt(socket.fileDescriptor, receipt)
    }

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
        (authorization as? OrdinaryResourceAuthorization)?.let { auth ->
            // Exact old token only; no current-owner lookup, no join on UI.
            runCatching { RustBridge.nativeRetireOwnedResource(auth.token) }
        }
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
