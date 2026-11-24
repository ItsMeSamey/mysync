package com.smallthingz.centeral.livefolder

import android.content.ContentResolver
import android.net.Uri
import android.os.CancellationSignal
import android.os.Looper
import android.os.OperationCanceledException
import android.os.ParcelFileDescriptor
import java.io.InputStream
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicBoolean

internal const val SAF_UPLOAD_MAX_BYTES = 64 * 1024 * 1024
internal const val SAF_UPLOAD_CHUNK_BYTES = 65_503

/** Local picker lineage only. The upload facade must separately authenticate this exact session. */
internal data class SafUploadSourceClaim(
    val owner: SafExportOwner,
    val target: FolderRequesterTarget,
    val session: String,
    val pickerId: String,
) {
    init {
        require(owner.app == SHARED_FOLDERS_APP && target.resource.appId == owner.app)
        require(copyId(session) && copyId(pickerId))
    }
}

/** Immutable retained readonly FD, not a promise that the mutable SAF document was a snapshot. */
internal class SafUploadCapturedSource private constructor(
    val claim: SafUploadSourceClaim,
    private val stage: SafUploadSourceStage,
    val size: Long,
    val sha256: String,
) {
    fun chunk(offset: Long, length: Int): ByteArray = stage.chunk(offset, length)

    companion object {
        internal fun read(claim: SafUploadSourceClaim, input: SafUploadInput,
            stage: SafUploadSourceStage, limit: Long, checkActive: () -> Unit): SafUploadCapturedSource {
            val digest = MessageDigest.getInstance("SHA-256")
            var size = 0L
            var buffer = ByteArray(64 * 1024)
            while (true) {
                checkActive()
                // One actual byte beyond the bound detects excess; metadata is never trusted.
                val nextSize = minOf(buffer.size.toLong(), limit - size + 1).toInt()
                if (buffer.size != nextSize) buffer = ByteArray(nextSize)
                val count = input.read(buffer)
                checkActive()
                if (count == -1) {
                    input.checkError()
                    checkActive()
                    break
                }
                check(count in 1..buffer.size) { "Source made no bounded read progress" }
                check(count.toLong() <= limit - size) { "Source exceeds the live upload limit" }
                stage.append(buffer, count)
                digest.update(buffer, 0, count)
                size += count
            }
            checkActive()
            stage.seal(size)
            checkActive()
            return SafUploadCapturedSource(claim, stage, size,
                digest.digest().joinToString("") { "%02x".format(it.toInt() and 255) })
        }
    }
}

internal interface SafUploadInput : AutoCloseable {
    fun read(buffer: ByteArray): Int
    fun checkError()
}

internal fun interface SafUploadInputOpener {
    fun open(signal: CancellationSignal): SafUploadInput
}

/** One real source worker plus an independently retained canceller. The process owner retains this
 * object before start and keeps the original transient READ grant alive until joined. No global
 * persisted grant is acquired/released here, and this object never performs an upload mutation. */
internal class SafUploadSourceCapture private constructor(
    val claim: SafUploadSourceClaim,
    private val opener: SafUploadInputOpener,
    private val stage: SafUploadSourceStage,
    private val limit: Long,
    private val current: () -> Boolean,
    private val deadlineNanos: Long,
) {
    private val lock = Any()
    private val closeLock = Any()
    private val cancelled = AtomicBoolean(false)
    private val signal = CancellationSignal()
    private var input: SafUploadInput? = null
    private var closeDebt = false
    private var closeFailure: Throwable? = null
    private var cancellationFailure: Throwable? = null
    private var startFailure: Throwable? = null
    private var startResolved = false
    private var canceller: Thread? = null
    private var joined = false
    private var workersJoined = false
    private var captured: SafUploadCapturedSource? = null
    private var failure: Throwable? = null
    private var disposalFailure: Throwable? = null
    private val worker = Thread({ work() }, "Centeral-upload-source")

    private fun checkActive() {
        if (cancelled.get() || Thread.currentThread().isInterrupted) throw OperationCanceledException()
        check(System.nanoTime() < deadlineNanos) { "Source capture deadline expired" }
        check(current()) { "Original upload owner changed" }
        signal.throwIfCanceled()
    }

    private fun closeInput() {
        synchronized(closeLock) {
            val original = synchronized(lock) { input.takeIf { closeDebt } } ?: return
            try {
                original.close()
                synchronized(lock) { closeDebt = false }
            } catch (caught: Throwable) {
                synchronized(lock) {
                    if (closeFailure == null) closeFailure = caught
                    else if (closeFailure !== caught) closeFailure!!.addSuppressed(caught)
                }
            }
        }
    }

    private fun work() {
        try {
            checkActive()
            stage.prepare()
            checkActive()
            val original = opener.open(signal)
            // Even a provider returning after cancellation transfers its descriptor to this owner.
            synchronized(lock) { check(input == null); input = original; closeDebt = true }
            checkActive()
            val value = SafUploadCapturedSource.read(claim, original, stage, limit, ::checkActive)
            checkActive()
            captured = value
        } catch (caught: Throwable) {
            failure = caught
        } finally { closeInput() }
    }

    /** Nonblocking request. Provider cancellation and descriptor close run on an owned thread. */
    fun cancel() = synchronized(lock) {
        cancelled.set(true)
        if (joined || canceller != null) return@synchronized
        val thread = Thread({
            try { signal.cancel() }
            catch (caught: Throwable) { synchronized(lock) { cancellationFailure = caught } }
            finally { closeInput() }
        }, "Centeral-upload-source-cancel")
        workersJoined = false
        canceller = thread
        try { thread.start() }
        catch (caught: Throwable) { startFailure = caught }
    }

    /** A blocked worker or canceller remains retained. False never means closed or safe to forget. */
    fun awaitJoined(timeoutMillis: Long): Boolean {
        check(Looper.myLooper() != Looper.getMainLooper())
        require(timeoutMillis in 0..60_000)
        val end = System.nanoTime() + timeoutMillis * 1_000_000
        fun join(thread: Thread) {
            val remaining = end - System.nanoTime()
            if (thread.isAlive && remaining > 0) thread.join((remaining / 1_000_000).coerceAtLeast(1))
        }
        join(worker)
        val cancellation = synchronized(lock) { canceller }
        cancellation?.let(::join)
        return synchronized(lock) {
            if (joined) true
            else if (!startResolved || worker.isAlive || cancellation !== canceller || canceller?.isAlive == true || startFailure != null) false
            else {
                workersJoined = true
                if (closeDebt || closeFailure != null || cancellationFailure != null) false
                else { joined = true; true }
            }
        }
    }

    /** The caller journals the actual size/digest and Begin request ID before any remote mutation. */
    fun result(): SafUploadCapturedSource {
        check(current()) { "Original upload owner changed" }
        return synchronized(lock) {
            check(joined) { "Original source worker is not joined" }
            check(!cancelled.get() && !stage.isDisposed()) { "Original upload admission closed" }
            failure?.let { throw it }
            checkNotNull(captured)
        }
    }

    /** Original process command ordering must also prove the sender joined. Actual thread
     * joins may permit independent stage disposal even when input-close debt keeps awaitJoined
     * false. This never clears that original input/cancellation debt or opens admission. */
    fun disposeAfterJoined(): Boolean {
        check(Looper.myLooper() != Looper.getMainLooper())
        if (!synchronized(lock) { workersJoined && startResolved && !worker.isAlive && canceller?.isAlive != true }) return false
        return try { stage.dispose() }
        catch (caught: Throwable) {
            synchronized(lock) {
                val prior = disposalFailure
                if (prior == null) disposalFailure = caught else if (prior !== caught) prior.addSuppressed(caught)
            }
            false
        }
    }

    fun isDisposed(): Boolean = stage.isDisposed()

    companion object {
        fun start(resolver: ContentResolver, uri: Uri, claim: SafUploadSourceClaim,
            stage: SafUploadSourceStage, liveMaxFileBytes: Long, deadlineNanos: Long, current: () -> Boolean,
            retain: (SafUploadSourceCapture) -> Unit): SafUploadSourceCapture {
            require(uri.scheme == "content" && !uri.authority.isNullOrBlank())
            val opener = SafUploadInputOpener { signal ->
                val descriptor = checkNotNull(resolver.openFileDescriptor(uri, "r", signal))
                object : SafUploadInput {
                    private var stream: InputStream? = null
                    private var closed = false
                    override fun read(buffer: ByteArray): Int {
                        val original = synchronized(this) {
                            check(!closed)
                            stream ?: ParcelFileDescriptor.AutoCloseInputStream(descriptor).also { stream = it }
                        }
                        return original.read(buffer)
                    }
                    override fun checkError() = descriptor.checkError()
                    override fun close() = synchronized(this) {
                        if (!closed) {
                            val original = stream
                            if (original == null) descriptor.close() else original.close()
                            closed = true
                        }
                    }
                }
            }
            return startOwned(claim, opener, stage, liveMaxFileBytes, deadlineNanos, current, retain)
        }

        internal fun startOwned(claim: SafUploadSourceClaim, opener: SafUploadInputOpener,
            stage: SafUploadSourceStage, liveMaxFileBytes: Long, deadlineNanos: Long, current: () -> Boolean,
            retain: (SafUploadSourceCapture) -> Unit): SafUploadSourceCapture {
            require(liveMaxFileBytes in 0..SAF_UPLOAD_MAX_BYTES.toLong())
            require(stage.claim == claim && stage.maxBytes == liveMaxFileBytes)
            val original = SafUploadSourceCapture(claim, opener, stage, liveMaxFileBytes, current, deadlineNanos)
            try { retain(original) }
            catch (caught: Throwable) {
                synchronized(original.lock) { original.failure = caught; original.startResolved = true }
                throw caught
            }
            synchronized(original.lock) {
                try { original.worker.start() }
                catch (caught: Throwable) { original.startFailure = caught }
                finally { original.startResolved = true }
            }
            return original
        }
    }
}
