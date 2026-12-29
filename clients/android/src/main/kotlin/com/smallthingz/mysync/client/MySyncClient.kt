// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import android.content.ComponentName
import android.content.Context
import android.net.Uri
import android.os.Bundle
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants
import java.io.*
import java.util.concurrent.*
import java.util.concurrent.atomic.AtomicBoolean

/** Completion is asynchronous. Use this handle, not the completion stage, to cancel. */
class Call<T> internal constructor(private val state: Pending<T>) {
    val completion: CompletionStage<Result<T>> get() = state.future.thenApply { it }
    fun cancel(): Boolean = state.stop(Result.Cancelled)
}

private val workers = ThreadPoolExecutor(4, 4, 30, TimeUnit.SECONDS,
    ArrayBlockingQueue(64), daemonFactory("mysync-io")).apply { allowCoreThreadTimeOut(true) }
private val closing = Executors.newCachedThreadPool(daemonFactory("mysync-close"))
private val callbacks = Executors.newCachedThreadPool(daemonFactory("mysync-completion"))
private val timer = ScheduledThreadPoolExecutor(1, daemonFactory("mysync-deadline")).apply {
    removeOnCancelPolicy = true
}
private fun daemonFactory(name: String) = ThreadFactory { work -> Thread(work, name).apply { isDaemon = true } }

internal class Pending<T>(val signal: CancellationSignal?) {
    private val lock = Any()
    internal val future = CompletableFuture<Result<T>>()
    private var connection: Closeable? = null
    private var started = false
    private var terminal = false
    private var timeout: ScheduledFuture<*>? = null
    fun installTimeout(value: ScheduledFuture<*>) = synchronized(lock) {
        if (terminal) value.cancel(false) else timeout = value
    }
    fun active() = synchronized(lock) { !terminal }
    fun uncertain() = synchronized(lock) { started }
    fun install(value: Closeable): Boolean = synchronized(lock) {
        if (terminal) false else { connection = value; true }
    }
    fun effect(): Boolean = synchronized(lock) {
        if (terminal) false else { started = true; true }
    }
    fun finish(value: Result<T>): Boolean = end(value, false)
    fun stop(value: Result<Nothing>): Boolean = end(value, true)
    private fun end(value: Result<T>, interrupted: Boolean): Boolean {
        val (socket, result) = synchronized(lock) {
            if (terminal) return false
            terminal = true
            timeout?.cancel(false)
            val actual = if (interrupted && started) Result.Unknown else value
            Pair(connection, actual)
        }
        if (interrupted) closing.execute {
            socket?.close()
            signal?.cancel()
        }
        callbacks.execute { future.complete(result) }
        return true
    }
}

internal class Duplex(private val descriptor: ParcelFileDescriptor) : Closeable {
    private val closed = AtomicBoolean(false)
    private val source = FileInputStream(descriptor.fileDescriptor)
    private val sink = FileOutputStream(descriptor.fileDescriptor)
    val input = DataInputStream(BufferedInputStream(source, 8192))
    val output = DataOutputStream(BufferedOutputStream(sink, 8192))
    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        // Closing a socket descriptor alone need not unblock an in-progress read.
        // Shut down both directions first, then close the original owner.
        try { Os.shutdown(descriptor.fileDescriptor, OsConstants.SHUT_RDWR) }
        catch (_: Exception) { }
        // Do not flush potentially partial requests on a failure/cancellation.
        try { descriptor.close() } catch (_: IOException) { }
        try { source.close() } catch (_: IOException) { }
        try { sink.close() } catch (_: IOException) { }
    }
}
private val exchange by lazy { Uri.parse("content://com.smallthingz.centeral.ipc/resource-exchange/v1") }
private val authority by lazy { Uri.parse("content://com.smallthingz.centeral.ipc") }

private fun <T> submit(timeoutMillis: Long, run: (Pending<T>) -> Result<T>): Call<T> {
    require(timeoutMillis in 1..60_000)
    val pending = Pending<T>(CancellationSignal())
    pending.installTimeout(timer.schedule({ pending.stop(Result.TimedOut) }, timeoutMillis, TimeUnit.MILLISECONDS))
    try {
        workers.execute {
            if (pending.active()) {
                val result = try { run(pending) }
                catch (_: Exception) { if (pending.uncertain()) Result.Unknown else Result.Unavailable }
                pending.finish(result)
            }
        }
    } catch (_: RejectedExecutionException) { pending.finish(Result.Unavailable) }
    return Call(pending)
}
private inline fun <T> socket(context: Context, trust: ProviderTrust, pending: Pending<*>, body: (Duplex) -> Result<T>): Result<T> {
    if (trust.verifyProvider(context) == null || !pending.active()) return Result.Unavailable
    val pfd = context.contentResolver.openFileDescriptor(exchange, "rw", pending.signal)
        ?: return Result.Unavailable
    val connection = try { Duplex(pfd) }
        catch (e: Exception) { try { pfd.close() } catch (_: IOException) { }; throw e }
    connection.use {
        if (!pending.install(it)) return Result.Cancelled
        return body(it)
    }
}
private fun probe(connection: Duplex): Identity {
    val identity = readIdentity(connection.input)
    connection.output.writeByte(0)
    connection.output.flush()
    if (connection.input.read() != -1) throw IOException("Probe trailing data")
    return identity
}

/** A single owner's explicitly retained account and local installation identity.
 * No native library, account token, root or caller-supplied app identifier is used.
 */
class MySyncClient(context: Context, val identity: Identity, private val trust: ProviderTrust) {
    private val app = context.applicationContext
    companion object {
        const val OWN_DATA_PERMISSION = "com.smallthingz.centeral.permission.OWN_DATA"
        const val WAKE_PERMISSION = "com.smallthingz.centeral.permission.SYNC"
        const val WAKE_ACTION = "com.smallthingz.centeral.RESOURCE_CHANGED"

        /** Capture identity on an explicit first binding; do not silently rebind on mismatch. */
        @JvmStatic fun inspect(context: Context, trust: ProviderTrust, timeoutMillis: Long = 5000): Call<Identity> =
            submit(timeoutMillis) { p -> socket(context.applicationContext, trust, p) { Result.Ok(probe(it)) } }
    }
    private fun <T> exchange(bytes: ByteArray, timeout: Long, decode: (ByteArray) -> T): Call<T> =
        submit(timeout) { p ->
            socket(app, trust, p) { io ->
                request(io.input, io.output, identity, bytes, p::effect).map(decode)
            }
        }

    fun register(resource: String, label: String, timeoutMillis: Long = 5000): Call<Unit> =
        exchange(frame(1, resource(resource), textBytes(label, 128)), timeoutMillis) {}
    fun get(resource: String, key: String, timeoutMillis: Long = 5000): Call<ByteArray> =
        exchange(frame(2, resource(resource), textBytes(key, 4096)), timeoutMillis) { it }
    fun put(resource: String, key: String, value: ByteArray, timeoutMillis: Long = 5000): Call<Unit> =
        exchange(frame(3, resource(resource), textBytes(key, 4096), payload(value)), timeoutMillis) {}
    fun delete(resource: String, key: String, timeoutMillis: Long = 5000): Call<Unit> =
        exchange(frame(4, resource(resource), textBytes(key, 4096)), timeoutMillis) {}
    fun seal(resource: String, value: ByteArray, timeoutMillis: Long = 5000): Call<ByteArray> =
        exchange(frame(5, resource(resource), payload(value)), timeoutMillis) { it }
    fun open(resource: String, sealed: ByteArray, timeoutMillis: Long = 5000): Call<ByteArray> =
        exchange(frame(6, resource(resource), payload(sealed, true)), timeoutMillis) { it }
    fun roster(timeoutMillis: Long = 5000): Call<List<String>> =
        exchange(frame(7), timeoutMillis) { roster(it, identity.local) }

    /** Only use after an applied registration. True means queued local interest, not delivery. */
    fun observe(resource: String, receiverClass: String, enabled: Boolean, timeoutMillis: Long = 5000): Call<Boolean> {
        resource(resource)
        require(receiverClass.contains('.') && !receiverClass.startsWith('.'))
        return submit(timeoutMillis) { p ->
            @Suppress("DEPRECATION")
            val component = app.packageManager.getReceiverInfo(ComponentName(app.packageName, receiverClass), 0)
            require(component.exported && component.permission == WAKE_PERMISSION &&
                component.applicationInfo.uid == app.applicationInfo.uid)
            val check = socket(app, trust, p) {
                if (probe(it) == identity) Result.Ok(Unit) else Result.IdentityChanged
            }
            when (check) {
                is Result.Ok -> {
                    if (trust.verifyProvider(app) == null) Result.Unavailable
                    else if (!p.effect()) Result.Cancelled else {
                        val extras = Bundle().apply {
                            putString("resource", resource)
                            putString("receiver", receiverClass)
                            putBoolean("enabled", enabled)
                        }
                        val response = app.contentResolver.call(authority, "observe_own_resource_v1", null, extras)
                        @Suppress("DEPRECATION")
                        val queued = response?.get("queued")
                        if (queued is Boolean) Result.Ok(queued) else Result.Unknown
                    }
                }
                else -> check.map { false }
            }
        }
    }
}
