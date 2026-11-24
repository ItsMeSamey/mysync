package com.smallthingz.centeral.livefolder

import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.managedsync.ManagedRootBackend
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock

internal data class SafExportsClosure(val exports: List<SafExportRuntimeView>, val coldReservations: List<String>) {
    val joined: Boolean get() = coldReservations.isEmpty() && exports.all {
        it.status == SafExportStatus.Settled && it.localIoJoined && it.hostPumpJoined && it.copyOwnersJoined &&
            (it.providerJoined || it.providerClosureKind == SafProviderClosureKind.NoNativeOwner) &&
            it.reservationSettled && it.foregroundReleased && !it.pendingNativeInvocation
    }
}
internal data class SafExportProcessView(val revision: Long, val exports: List<SafExportRuntimeView>,
    val coldReservations: List<String>, val reservationsObserved: Boolean, val issue: String?)

/** Application-lifetime holder. No Activity destruction, timeout, missing runtime, or account change
 * discards an export reservation. Cold records have no captured Provider capability and stay blocked. */
internal class SafExportProcessOwner(private val application: CenteralApplication, private val roots: ManagedRootBackend) {
    private val monitor = Any()
    private val control = Mutex()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val owners = linkedMapOf<String, SafExportRuntime>()
    private var foreground: TransferForegroundSession? = null
    private var retirement: CompletableFuture<SafExportsClosure>? = null
    private var accountTransition = false
    private val observers=CopyOnWriteArrayList<(SafExportProcessView)->Unit>()
    private val dirty=AtomicLong(0)
    private val publishing=AtomicBoolean(false)
    @Volatile private var published=0L
    @Volatile private var view=SafExportProcessView(0,emptyList(),emptyList(),false,null)

    fun currentView(): SafExportProcessView = view
    fun getPolicyOriginal(id: String, expected: SafExportOwner): CompletableFuture<SafExportRuntimeView> =
        policyOriginal(id, expected, null, null, false)
    fun previewPolicyOriginal(id: String, expected: SafExportOwner, revision: Long, policy: FolderPolicy): CompletableFuture<SafExportRuntimeView> =
        policyOriginal(id, expected, revision, policy, false)
    fun applyPolicyOriginal(id: String, expected: SafExportOwner, revision: Long): CompletableFuture<SafExportRuntimeView> =
        policyOriginal(id, expected, revision, null, true)
    private fun policyOriginal(id: String, expected: SafExportOwner, revision: Long?, policy: FolderPolicy?, apply: Boolean): CompletableFuture<SafExportRuntimeView> {
        val result = CompletableFuture<SafExportRuntimeView>()
        val original = try { owned(id, expected) } catch (failure: Throwable) { result.completeExceptionally(failure); return result }
        scope.launch {
            try { control.withLock { result.complete(original.policy(revision, policy, apply)) } }
            catch (failure: Throwable) { result.completeExceptionally(failure) }
            finally { publishSoon() }
        }
        return result
    }
    fun subscribe(observer: (SafExportProcessView)->Unit): AutoCloseable {
        observers.add(observer);runCatching { observer(view) };publishSoon()
        return AutoCloseable { observers.remove(observer) }
    }
    private fun publishSoon() {
        dirty.incrementAndGet()
        if(!publishing.compareAndSet(false,true))return
        scope.launch {
            try {
                do {
                    val wanted=dirty.get()
                    val next=control.withLock {
                        val rows=synchronized(monitor){owners.values.toList()}.map { it.snapshot() }
                        try {
                            val live=rows.map { it.record.id }.toSet()
                            val cold=roots.exportSnapshot().filter { it.id !in live }.map { it.reservationId }
                            SafExportProcessView(view.revision+1,rows.toList(),cold.toList(),true,null)
                        } catch(failure: Throwable) {
                            SafExportProcessView(view.revision+1,rows.toList(),view.coldReservations,false,failure.javaClass.simpleName)
                        }
                    }
                    view=next;published=wanted
                    observers.forEach { observer -> runCatching { observer(next) } }
                } while(dirty.get()!=published)
            } finally {
                publishing.set(false)
                if(dirty.get()!=published)publishSoon()
            }
        }
    }

    /** Stop or reconcile only the retained original export; the returned view may still have debt. */
    fun stopOriginal(id: String,expected: SafExportOwner): CompletableFuture<SafExportRuntimeView> {
        val result=CompletableFuture<SafExportRuntimeView>()
        val original=try { owned(id,expected) } catch(failure: Throwable) { result.completeExceptionally(failure);return result }
        original.closeAdmission()
        scope.launch {
            try { control.withLock { result.complete(original.stopAndSettle(5_000)) } }
            catch(failure: Throwable) { result.completeExceptionally(failure) }
            finally { publishSoon() }
        }
        return result
    }

    fun foregroundStarted(session: TransferForegroundSession) = synchronized(monitor) {
        check(session.isActive())
        check(foreground == null || foreground === session || foreground?.isActive() == false)
        foreground = session
        // Reopening is allowed only after actual successful service-only cleanup. A pending account
        // transition owns its barrier until the account coordinator explicitly completes it.
        val done = retirement
        if (!accountTransition && done != null && done.isDone && !done.isCompletedExceptionally &&
            !done.isCancelled && done.getNow(null)?.joined == true) {
            retirement = null;owners.clear()
        }
    }
    fun foregroundLost(session: TransferForegroundSession) {
        synchronized(monitor) { if (foreground !== session) return;foreground = null }
        retire(false)
    }
    fun review(row: SafExportRecord, retained: (SafExportRuntime)->Unit = {}): CompletableFuture<Pair<SafExportRuntime, SafExportReview>> {
        val result = CompletableFuture<Pair<SafExportRuntime, SafExportReview>>()
        scope.launch {
            try {
                control.withLock {
                    val session = synchronized(monitor) {
                        check(retirement == null && owners.size < 16 && !owners.containsKey(row.id))
                        checkNotNull(foreground?.takeIf { it.isActive() })
                    }
                    // Retained original runtime is registered before the first storage/native effect.
                    val pair = SafExportRuntime.reserve(application, roots, session, row) { runtime ->
                        runtime.observeChanges { publishSoon() }
                        synchronized(monitor) {
                            check(retirement == null && foreground === session)
                            check(owners.putIfAbsent(row.id, runtime) == null)
                            retained(runtime)
                        }
                    }
                    synchronized(monitor) {
                        if (retirement != null || foreground !== session || !session.isActive()) {
                            pair.first.closeAdmission();error("Original foreground export review retired")
                        }
                    }
                    result.complete(pair)
                }
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
            finally { publishSoon() }
        }
        return result
    }
    fun owned(id: String, expected: SafExportOwner): SafExportRuntime = synchronized(monitor) {
        val owner = checkNotNull(owners[id]);check(owner.snapshot().record.owner == expected);owner
    }
    fun retire(): CompletableFuture<SafExportsClosure> = retire(true)
    private fun retire(forAccount: Boolean): CompletableFuture<SafExportsClosure> = synchronized(monitor) {
        if (forAccount) accountTransition = true
        owners.values.forEach { it.closeAdmission() }
        retirement?.let { return@synchronized it }
        val result = CompletableFuture<SafExportsClosure>();retirement = result
        settle(result);result
    }
    private fun settle(result: CompletableFuture<SafExportsClosure>) {
        scope.launch {
            try {
                control.withLock {
                    val retained = synchronized(monitor) { owners.values.toList() }
                    // Continue independent cleanup after one failure, retaining every original error.
                    var failure: Throwable? = null
                    retained.forEach {
                        try { it.stopAndSettle(5_000) }
                        catch (current: Throwable) { if (failure == null) failure = current else failure!!.addSuppressed(current) }
                    }
                    if (failure != null) throw checkNotNull(failure)
                    val views = retained.map { it.snapshot() }
                    val liveIds = views.map { it.record.id }.toSet()
                    val cold = roots.exportSnapshot().filter { it.id !in liveIds }.map { it.reservationId }
                    result.complete(SafExportsClosure(views, cold))
                }
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
            finally { publishSoon() }
        }
    }
    fun retryCleanup(expected: CompletableFuture<SafExportsClosure>): CompletableFuture<SafExportsClosure> = synchronized(monitor) {
        check(retirement === expected && expected.isDone && !expected.isCancelled)
        owners.values.forEach { it.closeAdmission() }
        val result = CompletableFuture<SafExportsClosure>();retirement = result;settle(result);result
    }
    fun transitionCompleted(expected: CompletableFuture<SafExportsClosure>): CompletableFuture<Unit> {
        val result = CompletableFuture<Unit>()
        scope.launch {
            try {
                control.withLock { synchronized(monitor) {
                    check(retirement === expected && expected.isDone && !expected.isCompletedExceptionally && !expected.isCancelled)
                    check(expected.getNow(null)?.joined == true)
                    owners.clear();retirement = null;accountTransition = false
                } }
                result.complete(Unit)
            } catch (failure: Throwable) { result.completeExceptionally(failure) }
        }
        return result
    }
    fun snapshots(): List<SafExportRuntimeView> = synchronized(monitor) { owners.values.map { it.snapshot() } }
}
