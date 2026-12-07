package com.smallthingz.centeral.transfer

import android.content.ContentResolver
import android.database.Cursor
import android.net.Uri
import android.os.CancellationSignal
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.OpenableColumns
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

internal data class SharedFileDetails(val displayName: String?, val sizeBytes: Long?)

/** Optional metadata only. A provider that ignores cancellation keeps its single worker reservation. */
internal object SharedFileMetadata {
    private val current = AtomicReference<Request?>(null)
    private val reader = worker("centeral-share-metadata")
    private val canceller = worker("centeral-share-metadata-cancel")
    private fun worker(name: String) = ThreadPoolExecutor(
        0, 1, 1, TimeUnit.SECONDS, SynchronousQueue(),
        { command -> Thread(command, name).apply { isDaemon = true } },
        ThreadPoolExecutor.AbortPolicy(),
    )

    fun query(resolver: ContentResolver, uri: Uri, canRead: (Uri) -> Boolean, callback: (Result<SharedFileDetails>) -> Unit): Request {
        require(uri.scheme == "content" && uri.isHierarchical && !uri.authority.isNullOrBlank())
        val request = Request(callback)
        check(current.compareAndSet(null, request)) { "File details are already being read." }
        request.start(resolver, uri, canRead)
        return request
    }

    internal class Request internal constructor(callback: (Result<SharedFileDetails>) -> Unit) {
        private val lock = Any()
        private val main = Handler(Looper.getMainLooper())
        private val signal = CancellationSignal()
        private val deadlineAt = SystemClock.elapsedRealtime() + 5_000L
        private var queryFinished = false
        private var cancellationRequested = false
        private var cancellationFinished = false
        private var presentationFinished = false
        private var released = false
        private var completion: ((Result<SharedFileDetails>) -> Unit)? = callback
        private val deadline = Runnable { expire() }

        val isFinished: Boolean get() = synchronized(lock) { released }

        internal fun start(resolver: ContentResolver, uri: Uri, canRead: (Uri) -> Boolean) {
            main.postDelayed(deadline, 5_000L)
            try {
                reader.execute {
                    val result = try {
                        signal.throwIfCanceled()
                        check(canRead(uri))
                        val details = resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                            null, null, null, signal)?.use { cursor ->
                            if (!cursor.moveToFirst()) SharedFileDetails(null, null)
                            else {
                                val name = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                                val size = cursor.getColumnIndex(OpenableColumns.SIZE)
                                SharedFileDetails(
                                    if (name >= 0 && cursor.getType(name) == Cursor.FIELD_TYPE_STRING) cleanName(cursor.getString(name)) else null,
                                    if (size >= 0 && cursor.getType(size) == Cursor.FIELD_TYPE_INTEGER) cursor.getLong(size).takeIf { it >= 0 } else null,
                                )
                            }
                        } ?: SharedFileDetails(null, null)
                        Result.success(details)
                    } catch (_: Exception) { unavailable() }
                    synchronized(lock) { queryFinished = true }
                    main.post { deliver(result) }
                    releaseIfFinished()
                }
            } catch (_: Exception) {
                synchronized(lock) { queryFinished = true }
                main.post { deliver(unavailable()) }
            }
        }

        /** No Binder cancellation call runs on the caller/UI thread. */
        fun cancel() {
            val schedule = synchronized(lock) {
                if (released || presentationFinished && cancellationRequested) return
                presentationFinished = true
                completion = null
                if (cancellationRequested) false else { cancellationRequested = true; true }
            }
            main.removeCallbacks(deadline)
            if (schedule) scheduleCancellation()
            releaseIfFinished()
        }

        private fun expire() {
            val notify = synchronized(lock) {
                if (released || presentationFinished) null
                else {
                    presentationFinished = true
                    cancellationRequested = true
                    completion.also { completion = null }
                }
            }
            if (notify == null) return
            scheduleCancellation()
            try { notify(unavailable()) } finally { releaseIfFinished() }
        }

        private fun deliver(result: Result<SharedFileDetails>) {
            if (SystemClock.elapsedRealtime() >= deadlineAt) { expire(); return }
            val notify = synchronized(lock) {
                if (released || presentationFinished) null
                else { presentationFinished = true; completion.also { completion = null } }
            }
            if (notify == null) return
            main.removeCallbacks(deadline)
            try { notify(result) } finally { releaseIfFinished() }
        }

        private fun scheduleCancellation() {
            try {
                canceller.execute {
                    try { signal.cancel() } catch (_: Exception) { /* Metadata remains unavailable. */ }
                    finally {
                        synchronized(lock) { cancellationFinished = true }
                        releaseIfFinished()
                    }
                }
            } catch (_: Exception) {
                // No cancellation attempt ran. Keep the reservation until the real query returns.
                synchronized(lock) { cancellationFinished = true }
                releaseIfFinished()
            }
        }

        private fun releaseIfFinished() {
            synchronized(lock) {
                if (!released && queryFinished && presentationFinished && (!cancellationRequested || cancellationFinished)) {
                    current.compareAndSet(this, null)
                    released = true
                }
            }
        }
    }

    private fun unavailable(): Result<SharedFileDetails> = Result.failure(IllegalStateException("File details are unavailable."))

    private fun cleanName(value: String?): String? {
        if (value == null) return null
        val clean = StringBuilder()
        var offset = 0
        var count = 0
        while (offset < value.length && count < 1024) {
            val codePoint = value.codePointAt(offset)
            clean.appendCodePoint(if (Character.isISOControl(codePoint)) 32 else codePoint)
            offset += Character.charCount(codePoint)
            count++
        }
        if (offset < value.length) clean.append('\u2026')
        return clean.toString().trim().takeIf { it.isNotEmpty() }
    }
}
