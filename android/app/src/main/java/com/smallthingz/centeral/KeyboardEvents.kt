package com.smallthingz.centeral

import android.app.BroadcastOptions
import android.content.BroadcastReceiver
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.database.ContentObserver
import android.database.Cursor
import android.net.Uri
import android.os.Build
import android.os.Binder
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import androidx.core.content.ContextCompat
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.CompletableFuture
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicReference
import java.util.concurrent.atomic.AtomicLong

/** Compatibility ContentProvider: no profile, peer, tunnel, proof or operation
 * arguments accepted. Explicit current Binder package/UID/signature/IME checks
 * happen before clearing identity. No generic USE_PROVIDER admission. */
class KeyboardEvents : ContentProvider() {
    override fun onCreate(): Boolean = context != null
    override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
        val app = context?.applicationContext ?: throw SecurityException("Keyboard unavailable")
        val caller = callingPackage
        val uid = Binder.getCallingUid()
        return dispatchKeyboardCaller(method, arg, extras != null, caller, uid,
            enforcePermission = { app.enforceCallingPermission(KEYBOARD_PERMISSION, "Keyboard only") },
            selected = { verifiedSelectedKeyboard(app) }) { selected ->
            val identity = Binder.clearCallingIdentity()
            try { KeyboardBrokerRuntime.call(selected, method) }
            finally { Binder.restoreCallingIdentity(identity) }
        }
    }
    override fun getType(uri: Uri): String? = null
    override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
        selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
    override fun insert(uri: Uri, values: ContentValues?): Uri? = null
    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0
    override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
}

private fun principalJson(principal: LocalPackagePrincipal): JSONObject =
    JSONObject().put("package_name", principal.packageName).put("uid", principal.uid)
        .put("signer_sha256", JSONArray(principal.signerSha256.sorted()))
private fun exactLong(value: Any?, allowZero: Boolean = false): Long {
    require(value is Int || value is Long)
    return (value as Number).toLong().also { require(if (allowZero) it >= 0 else it > 0) }
}

private data class KeyboardLease(
    val selected: SelectedKeyboard, val owner: LocalProviderOwner, val revision: Long,
    val lease: Long, val offerVersion: Long, val epoch: Long,
)
private data class KeyboardAttempt(val selected: SelectedKeyboard, val owner: LocalProviderOwner, val revision: Long, val attempt: Long)
private data class KeyboardWork(val account: Pair<String, Long>, val epoch: Long, val retirement: CompletableFuture<*>?)

/** A single serial selection/listening worker per process. A replacement
 * foreground session queues behind actual original worker completion. A
 * separate serial retirement lane can revoke a blocked native hint wait. */
internal object KeyboardBrokerRuntime {
    private val current = AtomicReference<KeyboardBrokerSession?>()
    private val attempts = AtomicLong(0)
    fun nextAttempt(): Long = attempts.updateAndGet { Math.addExact(it, 1) }
    private val workers = Executors.newSingleThreadExecutor { r -> Thread(r, "Centeral keyboard owner") }
    private val retirements = Executors.newSingleThreadExecutor { r -> Thread(r, "Centeral keyboard retirement") }

    fun start(app: Context): KeyboardBrokerSession? {
        if (app.packageName != KEYBOARD_PROVIDER_PACKAGE) return null
        val next = KeyboardBrokerSession(app.applicationContext, workers, retirements,
            isCurrent = { session -> current.get() === session },
            onClosed = { session -> current.compareAndSet(session, null) })
        current.getAndSet(next)?.close()
        if (!next.start()) { next.close(); return null }
        return next
    }
    fun permissionsChanged() { current.get()?.refresh() }
    /** Called on the original shared descriptor Binder entry after actual
     * selected-IME permission/installation admission, before clearing identity. */
    fun captureDescriptor(admission:KeyboardDescriptorAdmission):KeyboardDescriptorContext =
        (current.get() ?: throw SecurityException("Keyboard unavailable")).captureDescriptor(admission)
    fun call(selected: SelectedKeyboard, method: String): Bundle =
        (current.get() ?: throw SecurityException("Keyboard unavailable")).call(selected, method)
}

internal class KeyboardBrokerSession(
    private val app: Context,
    private val workers: java.util.concurrent.Executor,
    private val retirements: java.util.concurrent.Executor,
    private val isCurrent: (KeyboardBrokerSession) -> Boolean,
    private val onClosed: (KeyboardBrokerSession) -> Unit,
) : AutoCloseable {
    private val lock = Object()
    private var running = true
    private var epoch = 1L
    private var account: Pair<String, Long>? = null
    private var retirement: CompletableFuture<*>? = null
    @Volatile private var active: KeyboardLease? = null
    private val descriptors=KeyboardDescriptorRetirements<KeyboardLease>()
    private var observing = false
    private var packagesRegistered = false
    private var screenRegistered = false
    private val selectionObserver = object : ContentObserver(Handler(Looper.getMainLooper())) {
        override fun onChange(selfChange: Boolean) { refresh() }
    }
    private val packages = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.data?.schemeSpecificPart == KEYBOARD_PACKAGE) refresh()
        }
    }
    private val screen = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) { refresh() }
    }

    fun start(): Boolean = try {
        app.contentResolver.registerContentObserver(Settings.Secure.getUriFor(Settings.Secure.DEFAULT_INPUT_METHOD), false, selectionObserver)
        observing = true
        ContextCompat.registerReceiver(app, packages, IntentFilter().apply {
            addAction(Intent.ACTION_PACKAGE_ADDED); addAction(Intent.ACTION_PACKAGE_REMOVED)
            addAction(Intent.ACTION_PACKAGE_CHANGED); addAction(Intent.ACTION_PACKAGE_REPLACED); addDataScheme("package")
        }, ContextCompat.RECEIVER_NOT_EXPORTED)
        packagesRegistered = true
        ContextCompat.registerReceiver(app, screen, IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF); addAction(Intent.ACTION_USER_PRESENT); addAction(Intent.ACTION_USER_UNLOCKED)
        }, ContextCompat.RECEIVER_NOT_EXPORTED)
        screenRegistered = true
        workers.execute(::work)
        true
    } catch (_: Exception) { false }

    fun accountChanged(accountId: String?, generation: Long) = synchronized(lock) {
        val next = accountId?.let { it to generation }
        if (account != next) { account = next; invalidateLocked() }
    }
    fun refresh() = synchronized(lock) { if (running) invalidateLocked() }

    private fun retire(lease: KeyboardLease) {
        try {
            RustBridge.nativeKeyboardRetire(lease.owner.accountId, lease.owner.providerGeneration,
                principalJson(lease.selected.principal).toString(), lease.lease)
        } catch (_: Exception) { /* Exact old Provider may already be gone. */ }
    }
    private fun invalidateLocked() {
        epoch = Math.addExact(epoch, 1)
        val previous = active
        active = null // close Binder admission immediately, before native join
        if (previous != null) {
            val detached=descriptors.retire(previous)
            // Cancel original descriptor tokens off the broker lock; before
            // native lease retirement, close admission of blocked FD work.
            retirement = CompletableFuture.runAsync({
                detached.forEach { cancel->runCatching { cancel() } }
                retire(previous)
            }, retirements)
        }
        lock.notifyAll()
    }
    private fun invalidate(lease: KeyboardLease) = synchronized(lock) {
        if (active === lease) invalidateLocked()
    }
    private fun owns(work: KeyboardWork): Boolean = synchronized(lock) {
        running && isCurrent(this) && epoch == work.epoch && account == work.account
    }
    private fun currentLease(lease: KeyboardLease): Boolean =
        active === lease && isCurrent(this) && verifiedSelectedKeyboard(app) == lease.selected &&
            LocalIntegrationRuntime.owner() == lease.owner

    private fun descriptorLiveLocked(lease:KeyboardLease):Boolean =
        running && isCurrent(this) && active===lease && epoch==lease.epoch &&
            account?.first==lease.owner.accountId

    /** JNI checkLive may call this, so never perform native owner lookup or
     * policy restoration here. Native verifies its own exact epoch/lease
     * independently; the current Android identity is observed before/after. */
    private fun descriptorCurrent(lease:KeyboardLease,admission:KeyboardDescriptorAdmission):Boolean =
        synchronized(lock){descriptorLiveLocked(lease)} &&
            admission.selected==lease.selected && admission.current(app) &&
            synchronized(lock){descriptorLiveLocked(lease)}

    fun captureDescriptor(admission:KeyboardDescriptorAdmission):KeyboardDescriptorContext {
        val lease=synchronized(lock){active?.takeIf(::descriptorLiveLocked)}
            ?: throw SecurityException("Keyboard unavailable")
        if(!descriptorCurrent(lease,admission))throw SecurityException("Selected keyboard owner changed")
        return KeyboardDescriptorContext(lease.owner,lease.revision,lease.lease,lease.epoch,
            validate={descriptorCurrent(lease,admission)},
            subscribe={cancel->
                if(!descriptorCurrent(lease,admission))null else {
                    val subscription=synchronized(lock){
                        if(descriptorLiveLocked(lease))descriptors.add(lease,cancel) else null
                    }
                    if(subscription==null)null else {
                        if(descriptorCurrent(lease,admission))
                            AutoCloseable { synchronized(lock){descriptors.remove(subscription)} }
                        else {
                            // Invalidation may have already removed and
                            // scheduled this exact idempotent cancel. Either
                            // way the caller cannot expose the new descriptor.
                            synchronized(lock){descriptors.remove(subscription)}
                            null
                        }
                    }
                }
            })
    }

    private fun awaitWork(previous: Long): KeyboardWork? = synchronized(lock) {
        while (running && (epoch == previous || account == null)) lock.wait()
        if (!running) null else KeyboardWork(checkNotNull(account), epoch, retirement)
    }
    private fun retry(work: KeyboardWork, delay: Long) = synchronized(lock) {
        if (running && account == work.account) {
            val observed = epoch
            lock.wait(delay)
            if (running && epoch == observed) { epoch = Math.addExact(epoch, 1); lock.notifyAll() }
        }
    }
    private fun signal(lease: KeyboardLease, event: String) {
        if (!currentLease(lease)) return
        val intent = Intent("dev.mykb.$event").setClassName(KEYBOARD_PACKAGE, "dev.mykb.Wake")
        // Android 14+ receiver verifies the actual sender UID/package.
        // Keep the existing exact destination and signature permission.
        if(Build.VERSION.SDK_INT>=34){
            val options=BroadcastOptions.makeBasic().setShareIdentityEnabled(true)
            app.sendBroadcast(intent,KEYBOARD_PERMISSION,options.toBundle())
        }else app.sendBroadcast(intent,KEYBOARD_PERMISSION)
    }

    private fun work() {
        var seen = 0L
        var delay = 1000L
        while (true) {
            val work = awaitWork(seen) ?: return
            seen = work.epoch
            var lease: KeyboardLease? = null
            var pending: KeyboardAttempt? = null
            var failed = false
            try {
                work.retirement?.join() // prior exact owner retirement before reselection
                if (!owns(work)) continue
                val selected = verifiedSelectedKeyboard(app) ?: continue
                val owner = LocalIntegrationRuntime.owner()
                if (owner == null || owner.accountId != work.account.first) {
                    retry(work, delay); delay = minOf(delay * 2, 30_000L); continue
                }
                val access = LocalIntegrationRuntime.access(app)
                val roster = JSONObject(RustBridge.nativeSnapshot())
                check(roster.getString("local_public_key") == owner.accountId)
                val devices = roster.getJSONArray("devices")
                val peer = (0 until devices.length()).map(devices::getJSONObject).filter {
                    !it.getBoolean("current") && !it.getBoolean("revoked") &&
                        !it.getString("platform").contains("android", ignoreCase = true)
                }.singleOrNull()?.getString("id")
                val policy = access.keyboardAuthorization(selected.principal, owner, restore = true)
                if (peer != null && policy?.connectionRules != listOf(keyboardRule(peer))) {
                    val review = access.review(owner, selected.principal)
                    if (owns(work) && verifiedSelectedKeyboard(app) == selected) {
                        access.confirm(review, setOf(LocalIntegrationScope.KeyboardSync), emptyList(),
                            connectionRules = listOf(keyboardRule(peer)))
                    }
                    continue // Policy change restarts selection under the new revision.
                }
                if (policy == null) {
                    retry(work, delay); delay = minOf(delay * 2, 30_000L); continue
                }
                if (!owns(work) || verifiedSelectedKeyboard(app) != selected || LocalIntegrationRuntime.owner() != owner) continue
                val authorization = JSONObject().put("principal", principalJson(selected.principal))
                    .put("policy", LocalPermissionCodec.policy(policy))
                val attempt = KeyboardBrokerRuntime.nextAttempt()
                pending = KeyboardAttempt(selected, owner, policy.revision, attempt)
                val response = JSONObject(RustBridge.nativeKeyboardSelect(owner.accountId, owner.providerGeneration, authorization.toString(), attempt))
                val issued = KeyboardLease(selected, owner, exactLong(response.get("revision")),
                    exactLong(response.get("lease")), exactLong(response.get("offer_version"), true), work.epoch)
                lease = issued // retain exact native lease before any later check
                if (issued.revision != policy.revision || !owns(work) || verifiedSelectedKeyboard(app) != selected ||
                    LocalIntegrationRuntime.owner() != owner) continue
                synchronized(lock) {
                    if (running && isCurrent(this) && epoch == work.epoch && account == work.account) active = issued
                }
                if (active !== issued) continue
                delay = 1000L
                signal(issued, "Ready")
                var after = issued.offerVersion
                while (currentLease(issued)) {
                    val hint = JSONObject(RustBridge.nativeKeyboardOfferHint(owner.accountId, owner.providerGeneration,
                        principalJson(selected.principal).toString(), issued.revision, issued.lease, after))
                    val version = exactLong(hint.get("version"), true)
                    check(version >= after)
                    val available = hint.getBoolean("available")
                    if (version > after && available) signal(issued, "Offer")
                    after = version
                }
                invalidate(issued)
            } catch (_: Exception) {
                // Fail closed; no account identifiers, proofs or peer error text logged.
                lease?.let(::invalidate)
                failed = true
            } finally {
                // A late selection result after OS/account turnover never becomes
                // an active Android lease, and is retired before another worker.
                lease?.let(::retire)
                pending?.let { original ->
                    // JNI response may have failed after native selection or
                    // contained an undecodable/incorrect lease. Retire original attempt before next
                    // serial selection, never a newer active owner.
                    try { RustBridge.nativeKeyboardAbandon(original.owner.accountId, original.owner.providerGeneration,
                        principalJson(original.selected.principal).toString(), original.revision, original.attempt) }
                    catch (_: Exception) { /* Native original provider may be retired. */ }
                }
            }
            if (failed) { retry(work, delay); delay = minOf(delay * 2, 30_000L) }
        }
    }

    fun call(selected: SelectedKeyboard, method: String): Bundle {
        check(Looper.myLooper() != Looper.getMainLooper()) { "Keyboard Binder call must not block UI" }
        val lease = active ?: throw SecurityException("Keyboard unavailable")
        if (lease.selected != selected || !currentLease(lease)) throw SecurityException("Selected keyboard only")
        val policy = LocalIntegrationRuntime.access(app).keyboardAuthorization(selected.principal, lease.owner, restore = false)
        if (policy?.revision != lease.revision || !currentLease(lease)) throw SecurityException("Keyboard review changed")
        val principal = principalJson(selected.principal).toString()
        return try {
            val result = when (method) {
                "wake" -> JSONObject(RustBridge.nativeKeyboardWake(lease.owner.accountId, lease.owner.providerGeneration,
                    principal, lease.revision, lease.lease))
                "open" -> JSONObject(RustBridge.nativeKeyboardOpen(lease.owner.accountId, lease.owner.providerGeneration,
                    principal, lease.revision, lease.lease))
                else -> throw SecurityException("Keyboard unavailable")
            }
            // Native operation may have completed during OS/owner transition.
            // Discard proof/port before any return if identity/review changed.
            if (!currentLease(lease) ||
                LocalIntegrationRuntime.access(app).keyboardAuthorization(selected.principal, lease.owner, restore = false)?.revision != lease.revision)
                throw SecurityException("Keyboard owner changed")
            Bundle().apply {
                if (method == "wake") {
                    check(result.getBoolean("ok"))
                    putBoolean("ok", true)
                } else {
                    val port = exactLong(result.get("port")).also { require(it in 1..65535) }.toInt()
                    val proof = result.getString("proof")
                    require(proof.matches(Regex("[0-9a-f]{128}")))
                    putInt("port", port); putString("proof", proof)
                }
            }
        } catch (_: Exception) {
            // Unknown native result or failed final check may have created the
            // one-shot listener. Retire only its exact original lease now.
            invalidate(lease); retire(lease)
            throw SecurityException("Keyboard operation unavailable")
        }
    }

    override fun close() {
        synchronized(lock) {
            if (!running) return
            running = false; account = null; invalidateLocked()
        }
        if (observing) { observing = false; try { app.contentResolver.unregisterContentObserver(selectionObserver) } catch (_: Exception) {} }
        if (packagesRegistered) { packagesRegistered = false; try { app.unregisterReceiver(packages) } catch (_: Exception) {} }
        if (screenRegistered) { screenRegistered = false; try { app.unregisterReceiver(screen) } catch (_: Exception) {} }
        onClosed(this)
    }
}
