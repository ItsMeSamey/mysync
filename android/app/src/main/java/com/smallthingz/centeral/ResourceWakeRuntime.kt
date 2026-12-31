package com.smallthingz.centeral

import android.app.BroadcastOptions
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.os.Build
import androidx.annotation.Keep
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong
import org.json.JSONArray
import org.json.JSONObject

internal const val RESOURCE_CHANGED_ACTION = "com.smallthingz.centeral.RESOURCE_CHANGED"
internal const val OBSERVE_OWN_RESOURCE_METHOD = "observe_own_resource_v1"

internal fun validWakeResourceShortId(id: String): Boolean =
    id.length in 1..128 && id != "." && id != ".." && id.matches(Regex("[a-zA-Z0-9._-]+"))

private fun verifiedWakeReceiver(app: Context, entry: ResourceWakeEntry): Boolean {
    val authorization = entry.authorization
    val principal = authorization.installation.principal
    val info = runCatching { app.packageManager.getReceiverInfo(entry.receiver, 0) }.getOrNull() ?: return false
    return entry.receiver.packageName == principal.packageName &&
        info.packageName == principal.packageName && info.applicationInfo.uid == principal.uid &&
        info.name == entry.receiver.className && info.enabled && info.exported &&
        info.permission == PASSWORDS_PERMISSION && authorization.currentInstallation(app)
}

internal data class ResourceWakeEntry(
    val authorization: ResourceExchangeAuthorization,
    val receiver: ComponentName,
    val resourceId: String? = null,
) {
    fun json() = JSONObject().put("authorization", JSONObject(authorization.json()))
        .put("resource_id", resourceId ?: JSONObject.NULL)
}

/** One foreground owner/collector for all resource change hints. The hint
 * contains no data, app resource name, digest, or peer identifier. */
class ResourceWakeCallback internal constructor(
    private val app: Context, private val original: List<ResourceWakeEntry>,
    private val live: () -> Boolean,
) {
    @Keep fun checkLive(): Boolean = live()
    @Keep fun resourceChanged(index: Int) {
        val entry = original.getOrNull(index) ?: return
        val authorization = entry.authorization
        if (!live() || LocalIntegrationRuntime.owner() != authorization.owner ||
            !PasswordsBrokerRuntime.matches(authorization) || !authorization.currentInstallation(app)) return
        // Exact component and still-installed epoch; receiver requires the
        // signature permission on the sender, never a claimed package extra.
        if (!verifiedWakeReceiver(app, entry) || !live()) return
        val intent = Intent(RESOURCE_CHANGED_ACTION).setComponent(entry.receiver)
        val permission = if (authorization is PasswordsAuthorization) PASSWORDS_PERMISSION else OWN_DATA_PERMISSION
        if (Build.VERSION.SDK_INT >= 34) {
            val options = BroadcastOptions.makeBasic().setShareIdentityEnabled(true)
            app.sendBroadcast(intent, permission, options.toBundle())
        } else app.sendBroadcast(intent, permission)
    }
}

internal object ResourceWakeRuntime {
    private val monitor = Any()
    // One collector with one pending handoff at most. A burst of changes
    // updates the desired epoch, not the executor queue.
    private val worker = ThreadPoolExecutor(0, 1, 15, TimeUnit.SECONDS, LinkedBlockingQueue<Runnable>(1))
    private val reconcile = WakeReconciliation<Session>()
    private var active: Session? = null
    internal class Session(private val app: Context) : AutoCloseable {
        private val sequence = AtomicLong()
        private var account: Pair<String, Long>? = null
        private var reviewedPolicy: Pair<LocalProviderOwner, Long>? = null
        private var reviewedAllowed = true
        private val ordinary = linkedMapOf<Pair<String, String>, ResourceWakeEntry>()
        fun accountChanged(id: String?, generation: Long) = synchronized(monitor) {
            if (active !== this) return@synchronized
            val next = id?.let { it to generation }
            if (account != next) {
                account = next
                reviewedPolicy = null
                reviewedAllowed = true
                ordinary.clear()
                sequence.incrementAndGet()
                ensureLocked()
            }
        }
        internal fun reconsiderLocked(owner: LocalProviderOwner, revision: Long) {
            if (active !== this || account?.first != owner.accountId) return
            val accepted = owner to revision
            if (reviewedPolicy == accepted && reviewedAllowed) return
            reviewedPolicy = accepted
            reviewedAllowed = true
            sequence.incrementAndGet()
            ensureLocked()
        }
        internal fun retireReviewLocked(owner: LocalProviderOwner) {
            if (active !== this || account?.first != owner.accountId || !reviewedAllowed) return
            reviewedAllowed = false
            sequence.incrementAndGet()
            ensureLocked()
        }
        internal fun installationChangedLocked(packageName: String) {
            if (active !== this) return
            val changed = ordinary.entries.removeAll { it.key.first == packageName }
            if (!changed && packageName != PASSWORDS_PACKAGE) return
            sequence.incrementAndGet()
            ensureLocked()
        }
        internal fun changeOrdinaryLocked(entry: ResourceWakeEntry, enabled: Boolean): Boolean {
            val auth = entry.authorization as? OrdinaryResourceAuthorization ?: return false
            val id = entry.resourceId ?: return false
            val principal = auth.installation.principal
            if (active !== this || account != auth.stamp.account || account?.first != auth.owner.accountId) return false
            val key = principal.packageName to id
            val existing = ordinary[key]
            if (existing != null && existing.authorization.installation != auth.installation) return false
            if (enabled) {
                if (ordinary.values.any { it.receiver.packageName == principal.packageName &&
                    (it.receiver != entry.receiver || it.authorization.installation != auth.installation) }) return false
                if (existing != null && existing.receiver == entry.receiver && existing.authorization.owner == auth.owner) return true
                if (ordinary.size >= 127 && existing == null) return false
                ordinary[key] = entry
            } else {
                if (existing == null) return true
                if (existing.receiver != entry.receiver) return false
                ordinary.remove(key)
            }
            sequence.incrementAndGet()
            ensureLocked()
            return true
        }
        internal fun version() = sequence.get()
        internal fun ensureLocked() {
            if (active !== this) return
            val route = account
            // Wake the exact existing collector on changed local owner
            // metadata; the original completion still owns its join barrier.
            reconcile.retireIfChanged(this, if (route != null) sequence.get() else null)?.let {
                RustBridge.nativeRetireResourceWake(it)
            }
            if (route == null) return
            val work = reconcile.begin(this, sequence.get()) ?: return
            val token = work.epoch
            worker.execute {
                fun live() = synchronized(monitor) { active === this && account == route && sequence.get() == token }
                try {
                    if (!live()) return@execute
                    // Current reviewed integration has an existing explicit
                    // permission and receiver contract. No grant is created.
                    val entries = synchronized(monitor) { ordinary.values.toList() }.filter {
                        it.authorization.owner.accountId == route.first && PasswordsBrokerRuntime.matches(it.authorization) && verifiedWakeReceiver(app, it)
                    }.toMutableList()
                    val principal = if (synchronized(monitor) { reviewedAllowed }) runCatching { installedLocalPackage(app, PASSWORDS_PACKAGE) }.getOrNull() else null
                    val installed = principal?.let { verifiedPasswordsInstallation(app, it.packageName, it.uid) }
                    val auth = installed?.let { resourceExchangeAuthorization(app, it) }
                    if (auth != null && auth.owner.accountId == route.first) {
                        val reviewed = ResourceWakeEntry(auth, ComponentName(auth.installation.principal.packageName, "dev.mypass.ResourceChanged"))
                        if (verifiedWakeReceiver(app, reviewed)) entries.add(reviewed)
                    }
                    val owner = LocalIntegrationRuntime.owner() ?: return@execute
                    val current = entries.filter { it.authorization.owner == owner }
                    if (current.isEmpty() || !live()) return@execute
                    val encoded = JSONArray().apply { current.forEach { put(it.json()) } }.toString()
                    val callback = ResourceWakeCallback(app, current, ::live)
                    RustBridge.nativeResourceWakeLoop(owner.accountId, owner.providerGeneration, encoded, callback, work.token)
                } catch (_: Exception) {
                    // Live data still reconciles on actual app open; an
                    // unavailable hint is not a successful delivery receipt.
                } finally {
                    synchronized(monitor) {
                        val latest = active
                        if (reconcile.finish(work, latest, latest?.version())) latest?.ensureLocked()
                    }
                }
            }
        }
        override fun close() = synchronized(monitor) {
            if (active === this) {
                active = null
                reconcile.retireIfChanged(null, null)?.let { RustBridge.nativeRetireResourceWake(it) }
                account = null
                reviewedPolicy = null
                reviewedAllowed = false
                ordinary.clear()
                sequence.incrementAndGet()
            }
        }
    }
    fun start(app: Context): Session = synchronized(monitor) {
        active?.close()
        Session(app.applicationContext).also { active = it }
    }
    // An existing, accepted policy can enable the one observer after FGS
    // startup; this never grants review or interrupts an active observer.
    fun reconsider(owner: LocalProviderOwner, revision: Long) = synchronized(monitor) { active?.reconsiderLocked(owner, revision) }
    fun retireReview(owner: LocalProviderOwner) = synchronized(monitor) { active?.retireReviewLocked(owner) }
    fun installationChanged(packageName: String) = synchronized(monitor) { active?.installationChangedLocked(packageName) }

    /** Caller was independently verified by the .ipc normal own-data
     * boundary. A queued interest is not a native resource grant or reliable
     * delivery receipt. Reconcile on actual sync/open even if unavailable. */
    fun observeOrdinary(app: Context, installation: LocalPackageInstallation, id: String, receiver: String, enabled: Boolean, expectedEpoch: String): Boolean {
        if (!validWakeResourceShortId(id) || receiver.length !in 1..255 || receiver.any(Char::isISOControl)) return false
        if (expectedEpoch.length != 64 || expectedEpoch.any { it !in '0'..'9' && it !in 'a'..'f' }) return false
        val auth = ordinaryResourceAuthorization(app, installation) ?: return false
        if (auth.owner.providerGeneration != expectedEpoch) return false
        val component = ComponentName(installation.principal.packageName, receiver)
        val entry = ResourceWakeEntry(auth, component, "account-only-v1:$id")
        if (!verifiedWakeReceiver(app, entry)) return false
        return synchronized(monitor) {
            if (auth.owner.providerGeneration != expectedEpoch || !PasswordsBrokerRuntime.matches(auth)) false
            else active?.changeOrdinaryLocked(entry, enabled) == true
        }
    }
}
