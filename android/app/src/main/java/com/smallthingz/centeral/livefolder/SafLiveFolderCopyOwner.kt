package com.smallthingz.centeral.livefolder

import android.os.Looper
import android.os.OperationCanceledException
import android.os.ParcelFileDescriptor
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean

internal data class SafCopyDescriptor(val token: String, val item: String, val version: String, val size: Long)
internal data class SafCopyCompletion(val token: String, val version: String, val size: Long, val sha256: String, val eof: Boolean)
internal sealed interface SafCopyResult {
    data class Opened(val descriptor: SafCopyDescriptor) : SafCopyResult
    data class Bytes(val offset: Long, val data: ByteArray) : SafCopyResult
    data class Completed(val completion: SafCopyCompletion) : SafCopyResult
    data class Closed(val token: String) : SafCopyResult
    data class Failed(val problem: SafLiveFolderProblem) : SafCopyResult
}

/** One Copy token per original Session adapter. Retains the actual READ descriptor across
 * sequential requests; metadata is a checked bound, not an immutable filesystem snapshot.
 * Provider output fencing and native ticket/session joins remain the runtime's responsibility. */
internal class SafLiveFolderCopyOwner(private val adapter: SafLiveFolderAdapter) {
    private val lock = Any()
    private var active: Request? = null
    private var stopped = false
    @Volatile private var copy: Copy? = null
    private class Held(val descriptor: ParcelFileDescriptor) {
        private val closing = AtomicBoolean(false)
        @Volatile var closed = false
        @Volatile var failure: Throwable? = null
        fun close() {
            if (!closing.compareAndSet(false, true)) return
            try { descriptor.close();closed = true }
            catch (problem: Throwable) { failure = problem }
        }
        fun joined() = closed && failure == null
    }
    private class Copy(val descriptor: SafCopyDescriptor,
        val observed: SafLiveFolderAdapter.CopyObservation, val held: Held,
        val digest: MessageDigest) {
        var offset = 0L
        var failed = false
        var completion: SafCopyCompletion? = null
    }
    private class Problem(val value: SafLiveFolderProblem) : IllegalStateException()
    private fun fail(value: SafLiveFolderProblem): Nothing = throw Problem(value)

    fun start(permit: SafLiveFolderPermit, operation: SafLiveFolderOperation): Request = synchronized(lock) {
        check(!stopped && active == null) { "Original Copy operation must join before another request" }
        require(operation is SafLiveFolderOperation.OpenCopy || operation is SafLiveFolderOperation.ReadCopy ||
            operation is SafLiveFolderOperation.FinishCopy || operation is SafLiveFolderOperation.CloseCopy)
        launch { scope -> execute(scope, permit, operation) }
    }
    private fun launch(action: (SafLiveFolderIo.Scope) -> SafCopyResult): Request {
        val request = Request(action)
        active = request
        try { request.worker.start() } catch (problem: Throwable) { request.startFailure = problem }
        return request
    }
    /** Stop retains a real cleanup worker even when the descriptor is idle between requests. */
    fun stop(): Request? = synchronized(lock) {
        stopped = true
        active?.let { it.cancel();return@synchronized it }
        if (copy == null || copy!!.held.joined()) return@synchronized null
        launch {
            closeRetained()
            SafCopyResult.Failed(SafLiveFolderProblem.Cancelled)
        }
    }
    fun isStoppedAndJoined(): Boolean = synchronized(lock) {
        stopped && active == null && (copy == null || copy!!.held.joined())
    }
    private fun closeRetained() { copy?.held?.close() }

    inner class Request internal constructor(action: (SafLiveFolderIo.Scope) -> SafCopyResult) {
        private val scope = SafLiveFolderIo.Scope()
        @Volatile private var output: SafCopyResult? = null
        @Volatile internal var startFailure: Throwable? = null
        @Volatile private var cancellationFailure: Throwable? = null
        private var canceller: Thread? = null
        private var joined = false
        private val cancelled = AtomicBoolean(false)
        internal val worker = Thread({
            try {
                scope.check();output = action(scope);scope.check()
            } catch (_: OperationCanceledException) { output = SafCopyResult.Failed(SafLiveFolderProblem.Cancelled) }
            catch (_: SecurityException) { output = SafCopyResult.Failed(SafLiveFolderProblem.AuthorityLost) }
            catch (problem: SafLiveFolderAdapter.Problem) { output = SafCopyResult.Failed(problem.problem) }
            catch (problem: Problem) { output = SafCopyResult.Failed(problem.value) }
            catch (_: Throwable) { output = SafCopyResult.Failed(SafLiveFolderProblem.ProviderFailure) }
            finally {
                scope.closeOwned()
                if (output is SafCopyResult.Failed || scope.closeFailure != null || cancelled.get()) {
                    copy?.failed = true
                    closeRetained()
                }
            }
        }, "Centeral-live-folder-copy")

        fun cancel() = synchronized(lock) {
            if (joined || canceller != null) return@synchronized
            cancelled.set(true);scope.requestCancellation()
            val thread = Thread({
                // Close the retained descriptor independently of a blocked read; if an Open
                // returns later its worker retains and closes that late descriptor itself.
                try { try { closeRetained() } finally { scope.cancel() } }
                catch (problem: Throwable) { cancellationFailure = problem }
            }, "Centeral-live-folder-copy-cancel")
            canceller = thread
            try { thread.start() } catch (problem: Throwable) { startFailure = problem }
        }
        fun awaitJoined(timeoutMillis: Long): Boolean {
            check(Looper.myLooper() != Looper.getMainLooper())
            require(timeoutMillis in 0..60_000)
            val end = System.nanoTime() + timeoutMillis * 1_000_000
            fun join(thread: Thread) {
                val left = end - System.nanoTime()
                if (thread.isAlive && left > 0) thread.join((left / 1_000_000).coerceAtLeast(1))
            }
            join(worker)
            val cancellation = synchronized(lock) { canceller }
            cancellation?.let(::join)
            return synchronized(lock) {
                if (joined) true
                else if (worker.isAlive || cancellation !== canceller || canceller?.isAlive == true ||
                    startFailure != null || cancellationFailure != null || !scope.settled() || copy?.held?.failure != null ||
                    ((cancelled.get() || output is SafCopyResult.Failed || stopped) && copy?.held?.joined() == false)) false
                else { check(active === this);active = null;joined = true;true }
            }
        }
        fun result(): SafCopyResult = synchronized(lock) {
            check(joined)
            if (cancelled.get()) SafCopyResult.Failed(SafLiveFolderProblem.Cancelled) else checkNotNull(output)
        }
    }

    private fun requireCopy(token: String): Copy {
        require(token.matches(Regex("[A-Za-z0-9_-]{1,128}")))
        return copy?.takeIf { it.descriptor.token == token } ?: fail(SafLiveFolderProblem.UnknownHandle)
    }
    private fun current(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit,
        operation: SafLiveFolderOperation, original: Copy) {
        adapter.copyFence(scope, permit, operation)
        if (adapter.copyObservation(scope, permit, operation, original.descriptor.item) != original.observed)
            fail(SafLiveFolderProblem.Changed)
        val descriptorSize = original.held.descriptor.statSize
        if (descriptorSize >= 0 && descriptorSize != original.descriptor.size) fail(SafLiveFolderProblem.Changed)
        adapter.copyFence(scope, permit, operation)
    }
    private fun execute(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit,
        operation: SafLiveFolderOperation): SafCopyResult {
        adapter.copyFence(scope, permit, operation)
        return when (operation) {
            is SafLiveFolderOperation.OpenCopy -> open(scope, permit, operation)
            is SafLiveFolderOperation.ReadCopy -> read(scope, permit, operation)
            is SafLiveFolderOperation.FinishCopy -> finish(scope, permit, operation)
            is SafLiveFolderOperation.CloseCopy -> {
                val original = requireCopy(operation.token)
                original.held.close()
                if (!original.held.joined()) fail(SafLiveFolderProblem.ProviderFailure)
                scope.check();adapter.copyFence(scope, permit, operation)
                check(copy === original);copy = null
                SafCopyResult.Closed(operation.token)
            }
            else -> error("Not a Copy operation")
        }
    }
    private fun open(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit,
        operation: SafLiveFolderOperation.OpenCopy): SafCopyResult {
        check(copy == null) { "Close the preceding original Copy token first" }
        val observation = adapter.copyObservation(scope, permit, operation, operation.handle)
        val size = observation.size ?: fail(SafLiveFolderProblem.UnsupportedRange)
        require(size >= 0)
        val descriptor = SafCopyDescriptor(UUID.randomUUID().toString(), operation.handle, UUID.randomUUID().toString(), size)
        val digest = MessageDigest.getInstance("SHA-256")
        adapter.openCopyDescriptor(scope, permit, operation, operation.handle) { fd ->
            copy = Copy(descriptor, observation, Held(fd), digest)
        }
        val original = checkNotNull(copy)
        try {
            if (Os.lseek(original.held.descriptor.fileDescriptor, 0, OsConstants.SEEK_SET) != 0L)
                fail(SafLiveFolderProblem.UnsupportedRange)
        } catch (problem: ErrnoException) {
            if (problem.errno != OsConstants.ESPIPE) throw problem
        }
        current(scope, permit, operation, original)
        return SafCopyResult.Opened(descriptor)
    }
    private fun read(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit,
        operation: SafLiveFolderOperation.ReadCopy): SafCopyResult {
        val original = requireCopy(operation.token)
        if (original.failed || original.completion != null || operation.offset != original.offset ||
            operation.length !in 1..262_144 || operation.offset < 0 ||
            operation.length.toLong() > original.descriptor.size - operation.offset)
            fail(SafLiveFolderProblem.UnsupportedRange)
        current(scope, permit, operation, original)
        val bytes = ByteArray(operation.length)
        var count = 0
        while (count < bytes.size) {
            adapter.copyFence(scope, permit, operation)
            val amount = try { Os.read(original.held.descriptor.fileDescriptor, bytes, count, minOf(8192, bytes.size - count)) }
            catch (problem: ErrnoException) {
                if (problem.errno == OsConstants.EINTR) { scope.check();continue }
                throw problem
            }
            if (amount == 0) { original.held.descriptor.checkError();fail(SafLiveFolderProblem.Changed) }
            if (amount < 0) fail(SafLiveFolderProblem.ProviderFailure)
            count += amount
        }
        current(scope, permit, operation, original)
        original.digest.update(bytes)
        original.offset += count
        return SafCopyResult.Bytes(operation.offset, bytes)
    }
    private fun finish(scope: SafLiveFolderIo.Scope, permit: SafLiveFolderPermit,
        operation: SafLiveFolderOperation.FinishCopy): SafCopyResult {
        val original = requireCopy(operation.token)
        original.completion?.let { return SafCopyResult.Completed(it) }
        if (original.failed || original.offset != original.descriptor.size) fail(SafLiveFolderProblem.UnsupportedRange)
        current(scope, permit, operation, original)
        val probe = ByteArray(1)
        while (true) {
            adapter.copyFence(scope, permit, operation)
            val amount = try { Os.read(original.held.descriptor.fileDescriptor, probe, 0, 1) }
            catch (problem: ErrnoException) {
                if (problem.errno == OsConstants.EINTR) { scope.check();continue }
                throw problem
            }
            if (amount != 0) fail(SafLiveFolderProblem.Changed)
            original.held.descriptor.checkError()
            break
        }
        current(scope, permit, operation, original)
        val digest = original.digest.digest().joinToString("") { "%02x".format(it.toInt() and 255) }
        original.held.close()
        if (!original.held.joined()) fail(SafLiveFolderProblem.ProviderFailure)
        adapter.copyFence(scope, permit, operation)
        val descriptor = original.descriptor
        val completion = SafCopyCompletion(descriptor.token, descriptor.version, descriptor.size, digest, true)
        original.completion = completion
        return SafCopyResult.Completed(completion)
    }
}
