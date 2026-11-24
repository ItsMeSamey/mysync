package com.smallthingz.centeral.livefolder

import android.os.CancellationSignal
import java.util.concurrent.CancellationException
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/** Retained owner of one actual thread. Cancellation is a request, not join/close evidence.
 * A blocking DocumentsProvider can outlive the deadline; await then returns null and this owner
 * remains retained, preventing replacement. No detach, retry, force-close or destination deletion. */
internal class SafCopyWorker private constructor(
    private val destination: SafCopyDestination,
    private val source: SafCopySource,
    private val current: () -> Boolean,
    durationMillis: Long,
) {
    private val cancelled = AtomicBoolean(false)
    private val signal = CancellationSignal()
    private val deadline = Math.addExact(System.nanoTime(), TimeUnit.MILLISECONDS.toNanos(durationMillis))
    @Volatile private var failure: Throwable? = null
    @Volatile private var completion: SafCopyComplete? = null
    @Volatile private var destinationEvidence: SafCopyDestinationEvidence? = null
    @Volatile private var opened: SafCopyOpened? = null
    @Volatile private var finishReply: SafCopyReply<SafCopyComplete>? = null
    @Volatile private var openEntered = false
    private var joined: SafCopyJoined? = null
    private var settlement: SafCopySettlement? = null
    private var settlementEntered = false
    private var lastRequest = 0L
    private val thread = Thread({ work() }, "live-folder-copy")
    private val key = destination.directory.canonicalPath
    private val destinationKey = destination.snapshot().getString("uri")

    private fun checkActive() {
        if (cancelled.get() || Thread.currentThread().isInterrupted) throw CancellationException("Copy cancelled")
        check(System.nanoTime() < deadline) { "Copy deadline expired" }
        check(current() && source.binding == destination.binding) { "Copy owner changed" }
        signal.throwIfCanceled()
    }
    private fun <T> correlate(reply: SafCopyReply<T>): SafCopyReply<T> {
        check(reply.requestId > lastRequest) { "Copy reply order changed" }
        lastRequest = reply.requestId
        return reply
    }
    private fun work() {
        try {
            checkActive()
            openEntered = true
            destination.record("open_pending") { it.put("open_entered", true) }
            val first = correlate(source.open(signal, deadline))
            check(first.value.item == destination.binding.item)
            opened = first.value
            checkActive()
            // opened() requires selected; open_pending is retained until the actual reply arrives.
            destination.record("selected")
            destination.opened(first.value)
            checkActive()
            source.acknowledge(first.requestId)
            var offset = 0L
            while (offset < first.value.size) {
                checkActive()
                val length = minOf(SAF_COPY_READ_BYTES.toLong(), first.value.size - offset).toInt()
                val reply = correlate(source.read(first.value.token, offset, length, signal, deadline))
                checkActive()
                check(reply.value.offset == offset && reply.value.bytes.size == length) { "Copy range differs" }
                destination.append(offset, reply.value.bytes)
                checkActive()
                source.acknowledge(reply.requestId)
                offset += length
            }
            checkActive()
            val finished = correlate(source.finish(first.value.token, signal, deadline))
            checkActive()
            check(finished.value.matches(first.value)) { "Source completion differs" }
            finishReply = finished
            destination.verifySource(first.value, finished.value, ::checkActive)
            completion = finished.value
            destinationEvidence = destination.writeSelected(finished.value, signal, ::checkActive)
        } catch (caught: Throwable) {
            failure = caught
            try {
                destination.record("interrupted") {
                    it.put("failure_class", caught.javaClass.simpleName)
                        .put("open_entered", openEntered).put("cancel_requested", cancelled.get())
                    opened?.let { descriptor -> it.put("opened", descriptor.json()) }
                }
            } catch (receiptFailure: Throwable) { caught.addSuppressed(receiptFailure) }
        }
    }

    fun cancel() {
        if (!cancelled.compareAndSet(false, true)) return
        var caught: Throwable? = null
        try { signal.cancel() } catch (error: Throwable) { caught = error }
        try { source.cancel() } catch (error: Throwable) { if (caught == null) caught = error else caught.addSuppressed(error) }
        thread.interrupt()
        if (caught != null) throw caught
    }

    /** Call away from the UI thread. A timeout retains the same owner and all cleanup debt. */
    @Synchronized fun await(timeoutMillis: Long): SafCopyJoined? {
        require(timeoutMillis > 0)
        joined?.let { return it }
        thread.join(timeoutMillis)
        if (thread.isAlive) return null
        var result = SafCopyJoined(destination.binding, destinationEvidence, completion, failure?.javaClass?.simpleName, cancelled.get(),
            false, destination.descriptorCloseDebt)
        try {
            destination.record("worker_joined") {
                it.put("worker_joined", true).put("destination_closed", result.destination?.outputClosed == true)
                    .put("destination_readback", result.destination?.readbackMatched == true)
                    .put("source_verified", result.sourceComplete != null)
                    .put("open_entered", openEntered).put("descriptor_close_debt", result.descriptorCloseDebt)
            }
            result = result.copy(joinReceiptDurable = true)
        } catch (receiptFailure: Throwable) {
            result = result.copy(failureClass = result.failureClass ?: receiptFailure.javaClass.simpleName)
        }
        joined = result
        if (result.descriptorCloseDebt == 0) destinations.remove(destinationKey, this)
        return result
    }

    @Synchronized fun closeRetainedDescriptors() {
        val prior = checkNotNull(joined) { "Original worker has not joined" }
        destination.closeRetainedDescriptors()
        val remaining = destination.descriptorCloseDebt
        destination.record("worker_joined") { it.put("descriptor_close_debt", remaining) }
        joined = prior.copy(descriptorCloseDebt = remaining)
        if (remaining == 0) {
            destinations.remove(destinationKey, this)
            if (!openEntered || settlement?.closeAcknowledged == true) owners.remove(key, this)
        }
    }

    /** Once-only reconciliation after actual join. Adapter acknowledgment failures remain unknown;
     * they are never replayed by invoking this method again. CloseCopy may use original cleanup
     * authority after read revocation; its reply is NOT proof that the remote session has joined. */
    @Synchronized fun settleSource(timeoutMillis: Long): SafCopySettlement {
        require(timeoutMillis > 0)
        val cleanupDeadline = Math.addExact(System.nanoTime(), TimeUnit.MILLISECONDS.toNanos(timeoutMillis))
        check(joined != null) { "Destination worker has not joined" }
        settlement?.let { return it }
        check(!settlementEntered) { "Source settlement outcome is unknown" }
        settlementEntered = true
        var acknowledged = false
        var closed = false
        var problem: Throwable? = null
        try {
            destination.record("source_settlement_pending")
            val finish = finishReply
            if (failure == null && joined?.joinReceiptDurable == true && destinationEvidence != null && completion != null && finish != null) {
                check(current() && source.binding == destination.binding) { "Copy owner changed before acknowledgment" }
                source.acknowledge(finish.requestId)
                acknowledged = true
            }
        } catch (caught: Throwable) { problem = caught }
        val original = opened
        if (original != null) {
            try { closed = source.closeCopy(original.token, cleanupDeadline) }
            catch (caught: Throwable) { if (problem == null) problem = caught else problem.addSuppressed(caught) }
        }
        val result = SafCopySettlement(acknowledged, closed, problem?.javaClass?.simpleName)
        settlement = result
        destination.record("source_settled") {
            it.put("finish_acknowledged", acknowledged).put("close_acknowledged", closed)
                .put("remote_worker_join_unobserved", true)
                .put("source_cleanup_unknown", openEntered && !closed)
        }
        if ((!openEntered || closed) && destination.descriptorCloseDebt == 0) owners.remove(key, this)
        return result
    }

    fun ownershipRetired(): Boolean = owners[key] !== this

    /** The original native owner may settle after the once-only CopyClosed receipt was lost.
     * Retire local retention only; never rewrite source acknowledgment or destination evidence. */
    @Synchronized fun retireAfterOriginalClosure(proof: NativeSafCopySource.RetirementProof) {
        proof.requireOriginal(source, destination.binding)
        val actual = checkNotNull(joined) { "Original worker has not joined" }
        check(!thread.isAlive && actual.joinReceiptDurable && actual.descriptorCloseDebt == 0 && destination.descriptorCloseDebt == 0)
        destination.record(destination.snapshot().getString("phase")) {
            it.put("original_local_owner_retired", true).put("remote_worker_join_unobserved", true)
        }
        owners.remove(key, this)
    }

    companion object {
        private val owners = ConcurrentHashMap<String, SafCopyWorker>()
        private val destinations = ConcurrentHashMap<String, SafCopyWorker>()
        fun start(destination: SafCopyDestination, source: SafCopySource, current: () -> Boolean, durationMillis: Long): SafCopyWorker {
            require(durationMillis > 0)
            check(destination.binding == source.binding && destination.snapshot().getString("phase") == "selected")
            check(current()) { "Copy owner changed" }
            val worker = SafCopyWorker(destination, source, current, durationMillis)
            check(owners.putIfAbsent(worker.key, worker) == null) { "Original copy worker is retained" }
            if (destinations.putIfAbsent(worker.destinationKey, worker) != null) {
                owners.remove(worker.key, worker)
                error("Original destination worker has not joined")
            }
            try { worker.thread.start() } catch (failure: Throwable) {
                destinations.remove(worker.destinationKey, worker)
                owners.remove(worker.key, worker)
                throw failure
            }
            return worker
        }
    }
}
