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
    private var interruptedOwner: AtomicBoolean? = null
    private var started = false
    private var terminal = false
    private var timeout: ScheduledFuture<*>? = null
    private var deadlineOwner:Any?=null
    /** Replace an exact pending operation's phase deadline using the one
     * existing scheduler. A predecessor timer already in flight cannot
     * retire this operation after a successful replacement. */
    fun armTimeout(timeoutMillis:Long):Boolean=armTimeoutBounded(timeoutMillis,60_000)
    fun armControlHeadTimeout():Boolean=armTimeoutBounded(CONTROL_HEAD_CLIENT_TIMEOUT_MS,CONTROL_HEAD_CLIENT_TIMEOUT_MS)
    private fun armTimeoutBounded(timeoutMillis:Long, max:Long):Boolean=synchronized(lock) {
        require(timeoutMillis in 1..max)
        if(terminal)false else{
            timeout?.cancel(false)
            val owner=Any()
            deadlineOwner=owner
            timeout=timer.schedule({end(Result.TimedOut,true,owner)},timeoutMillis,TimeUnit.MILLISECONDS)
            true
        }
    }
    fun active() = synchronized(lock) { !terminal }
    fun uncertain() = synchronized(lock) { started }
    fun install(value: Closeable, onInterrupted:AtomicBoolean?=null): Boolean = synchronized(lock) {
        if (terminal) false else { connection = value; interruptedOwner=onInterrupted; true }
    }
    fun effect(): Boolean = synchronized(lock) {
        if (terminal) false else { started = true; true }
    }
    fun finish(value: Result<T>): Boolean = end(value, false)
    fun stop(value: Result<Nothing>): Boolean = end(value, true)
    private fun end(value: Result<T>, interrupted: Boolean, deadline:Any?=null): Boolean {
        val (socket, owner, result) = synchronized(lock) {
            if (terminal || (deadline!=null && deadlineOwner!==deadline)) return false
            terminal = true
            deadlineOwner=null
            timeout?.cancel(false)
            timeout=null
            val actual = if (interrupted && started) Result.Unknown else value
            Triple(connection.also { connection = null },interruptedOwner.also { interruptedOwner=null },actual)
        }
        if (interrupted) {
            // Retire a retained owner synchronously before delivering Unknown
            // or Cancelled; physical close runs off the callback/UI thread.
            owner?.set(true)
            closing.execute { socket?.close(); signal?.cancel() }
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
    fun isClosed(): Boolean = closed.get()
    fun shutdownWrite() { output.flush(); Os.shutdown(descriptor.fileDescriptor, OsConstants.SHUT_WR) }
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

internal fun <T> submit(timeoutMillis: Long?, controlHeadWait:Boolean=false, run: (Pending<T>) -> Result<T>): Call<T> {
    require(if(controlHeadWait) timeoutMillis==CONTROL_HEAD_CLIENT_TIMEOUT_MS else timeoutMillis == null || timeoutMillis in 1..60_000)
    val pending = Pending<T>(CancellationSignal())
    if(controlHeadWait) pending.armControlHeadTimeout() else timeoutMillis?.let { pending.armTimeout(it) }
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
internal fun ownedSocket(context: Context, trust: ProviderTrust, pending: Pending<*>): Result<Duplex> {
    if (trust.verifyProvider(context) == null || !pending.active()) return Result.Unavailable
    val pfd = context.contentResolver.openFileDescriptor(exchange, "rw", pending.signal)
        ?: return Result.Unavailable
    val connection = try { Duplex(pfd) }
        catch (e: Exception) { try { pfd.close() } catch (_: IOException) { }; throw e }
    if (!pending.install(connection)) { connection.close(); return Result.Cancelled }
    return Result.Ok(connection)
}
internal inline fun <T> socket(context: Context, trust: ProviderTrust, pending: Pending<*>, body: (Duplex) -> Result<T>): Result<T> =
    when (val opened = ownedSocket(context, trust, pending)) {
        is Result.Ok -> opened.value.use(body)
        else -> opened.map { error("Unreachable successful resource socket") }
    }
private fun probe(connection: Duplex): Identity = inspectWire(connection.input, connection.output)

/** A single sync pass with explicitly retained account, local installation and provider epoch.
 * No native library, account token, root or caller-supplied app identifier is used.
 */
class MySyncClient(context: Context, val identity: Identity, private val trust: ProviderTrust) {
    private val app = context.applicationContext
    companion object {
        const val OWN_DATA_PERMISSION = "com.smallthingz.centeral.permission.OWN_DATA"
        const val WAKE_PERMISSION = "com.smallthingz.centeral.permission.SYNC"
        const val WAKE_ACTION = "com.smallthingz.centeral.RESOURCE_CHANGED"
        @JvmStatic fun available(context:Context,trust:ProviderTrust):Boolean =
            context.checkSelfPermission(OWN_DATA_PERMISSION)==android.content.pm.PackageManager.PERMISSION_GRANTED && trust.verifyProvider(context)!=null

        /** Capture a fresh pass identity; compare account/local against the persisted owner before use. */
        @JvmStatic fun inspect(context: Context, trust: ProviderTrust, timeoutMillis: Long = 5000): Call<Identity> =
            submit(timeoutMillis) { p -> socket(context.applicationContext, trust, p) { Result.Ok(probe(it)) } }
    }
    private fun <T> exchange(bytes: ByteArray, timeout: Long, decode: (ByteArray) -> T): Call<T> =
        submit(timeout) { p ->
            socket(app, trust, p) { io ->
                request(io.input, io.output, identity, bytes, p::effect).map(decode)
            }
        }

    private fun <T> mailExchange(request:MailFrame, timeout:Long, decode:(ByteArray)->T):Call<T> =
        submit(timeout) { p ->
            socket(app, trust, p) { io ->
                requestMode(io.input,io.output,identity,MAIL_MODE,request.bytes,p::effect,
                    request.allowApplied,request.allowValue,request.allowAbsent,request.maxReply)
                    .map { decode(request.validate(it)) }
            }
        }

    /** Historical MyMail resources and typed owner metadata only. Provider
     * checks actual installed app identity and original local review. */
    fun mailRegisterApp(timeoutMillis:Long=5000):Call<Unit> =
        mailExchange(MailFrame.registerApp(),timeoutMillis){}
    fun mailRegisterResource(resource:MailResource,timeoutMillis:Long=5000):Call<Unit> =
        mailExchange(MailFrame.registerResource(resource),timeoutMillis){}
    fun mailGet(resource:MailResource,key:String,timeoutMillis:Long=5000):Call<ByteArray> =
        mailExchange(MailFrame.get(resource,key),timeoutMillis){it}
    fun mailPut(resource:MailResource,key:String,value:ByteArray,timeoutMillis:Long=5000):Call<Unit> {
        if(resource==MailResource.Credentials) require(key=="vault-device-v2:"+identity.local)
        return mailExchange(MailFrame.put(resource,key,value),timeoutMillis){}
    }
    /** Explicit reviewed first seed. The actual provider atomically
     * checks original owner and empty historical credential history. */
    fun mailSeedCredentials(key:String,value:ByteArray,timeoutMillis:Long=5000):Call<Unit> {
        require(key=="vault-device-v2:"+identity.local)
        return mailExchange(MailFrame.seedCredentials(key,value),timeoutMillis){}
    }
    fun mailSeal(value:ByteArray,timeoutMillis:Long=5000):Call<ByteArray> =
        mailExchange(MailFrame.seal(value),timeoutMillis){it}
    fun mailOpen(sealed:ByteArray,timeoutMillis:Long=5000):Call<ByteArray> =
        mailExchange(MailFrame.open(sealed),timeoutMillis){it}
    fun mailDevices(kind:MailDeviceList,timeoutMillis:Long=5000):Call<ByteArray> =
        mailExchange(MailFrame.devices(kind),timeoutMillis){it}
    fun mailSession(id:String,timeoutMillis:Long=5000):Call<ByteArray> =
        mailExchange(MailFrame.session(id),timeoutMillis){it}
    fun mailSessionPeer(id:String,timeoutMillis:Long=5000):Call<ByteArray> =
        mailExchange(MailFrame.sessionPeer(id),timeoutMillis){it}

    /** Read-only family evidence for this pass. Does not create or register a resource. */
    fun describeResource(resource: String, timeoutMillis: Long = 5000): Call<OwnerDescription> =
        exchange(frame(8, resource(resource)), timeoutMillis) { decodeDescription(it, resource) }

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
                mismatch(probe(it), identity) ?: Result.Ok(Unit)
            }
            when (check) {
                is Result.Ok -> {
                    if (trust.verifyProvider(app) == null) Result.Unavailable
                    else if (!p.effect()) Result.Cancelled else {
                        val extras = Bundle().apply {
                            putString("resource", resource)
                            putString("receiver", receiverClass)
                            putBoolean("enabled", enabled)
                            putString("expectedEpoch", identity.epoch)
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



/** Shared retained original PFD ownership. This never reconnects. A typed
 * codec controls its own effect boundary and exact terminal receipt; the
 * common owner serializes commands and cancels only their original socket.
 * A null deadline is internal-only for genuine idle receive, not poll loops.
 */
internal class RetainedResourceSession(private val io:Duplex):Closeable {
    private val busy=AtomicBoolean(false)
    private val retired=AtomicBoolean(false)
    internal fun <T> command(timeoutMillis:Long?,controlHeadWait:Boolean=false,run:(Duplex,Pending<T>)->Pair<Result<T>,Boolean>):Call<T> =
        submit(timeoutMillis,controlHeadWait) { pending ->
            if(retired.get()||io.isClosed()||!busy.compareAndSet(false,true))return@submit Result.Unavailable
            try {
                if(!pending.install(io,retired))return@submit Result.Cancelled
                val(reply,keep)=run(io,pending)
                if(!keep||io.isClosed()||!pending.active())close()
                reply
            }catch(_:Exception){
                close();if(pending.uncertain())Result.Unknown else Result.Unavailable
            }finally{busy.set(false)}
        }
    override fun close(){retired.set(true);io.close()}
}
internal fun <R,T> openRetained(context:Context,trust:ProviderTrust,timeoutMillis:Long,
    bind:(Duplex,Pending<T>)->Result<R>,build:(R,RetainedResourceSession)->T):Call<T> =
    submit(timeoutMillis){pending->
        when(val opened=ownedSocket(context.applicationContext,trust,pending)){
            is Result.Ok->{
                val connection=opened.value
                var transferred=false
                try{
                    when(val receipt=bind(connection,pending)){
                        is Result.Ok->{val result=build(receipt.value,RetainedResourceSession(connection));transferred=true;Result.Ok(result)}
                        else->receipt.map{error("Unreachable successful retained bind")}
                    }
                }finally{if(!transferred)connection.close()}
            }
            else->opened.map{error("Unreachable successful resource socket")}
        }
    }

/** One actual installed-provider Control portable session. No app ID or
 * resource argument, no bundled JNI, no fallback to ordinary mode2 or RPC.
 * Every command has a new Call cancellation owner; uncertainty retires this
 * exact retained connection. Explicit close drops the original descriptor.
 */
class ControlPortableSession private constructor(
    val identity:Identity,
    val activeDevices:List<String>,
    private val retained:RetainedResourceSession,
):Closeable {
    companion object {
        const val CHUNK_BYTES=CONTROL_CHUNK_BYTES
        @JvmStatic fun writerFor(key:String):String?=try{controlWriter(key)}catch(_:IllegalArgumentException){null}
        @JvmStatic fun open(context:Context,trust:ProviderTrust,expected:Identity,timeoutMillis:Long=40_000):Call<ControlPortableSession> =
            openRetained(context,trust,timeoutMillis,
                { io,pending -> startControl(io.input,io.output,expected,pending::effect) },
                { roster,retained -> ControlPortableSession(expected,roster.toList(),retained) })
    }
    private fun <T> command(op:ControlOp,key:String?,bytes:ByteArray?,timeout:Long,decode:(ByteArray)->T):Call<T> =
        retained.command(timeout,op==ControlOp.WAIT_HEADS){io,pending->
            val reply=exchangeControl(io.input,io.output,op,key,bytes,pending::effect)
            Pair(reply.map(decode),op!=ControlOp.CLOSE && (reply is Result.Ok || reply==Result.Absent))
        }
    fun read(key:String,timeoutMillis:Long=40_000):Call<ByteArray>{
        require(controlWriter(key) in activeDevices)
        return command(ControlOp.READ,key,null,timeoutMillis){it}
    }
    /** Keep [value] immutable until the returned call completes. No whole-chunk copy is made. */
    fun write(key:String,value:ByteArray,timeoutMillis:Long=40_000):Call<Unit>{
        require(controlWriter(key)==identity.local && value.size<=CHUNK_BYTES)
        return command(ControlOp.WRITE,key,value,timeoutMillis){}
    }
    /** Use a separate local session from reads/writes; first event requires
     * a complete snapshot, subsequent events coalesce durable remote heads.
     * Cancel/close on owner change, then open a fresh session and snapshot. */
    fun waitHeads():Call<ControlHeadEvent> = command(ControlOp.WAIT_HEADS,null,null,CONTROL_HEAD_CLIENT_TIMEOUT_MS){ControlHeadEvent.decode(it)}
    fun finish(timeoutMillis:Long=40_000):Call<Unit> = command(ControlOp.CLOSE,null,null,timeoutMillis){}
    override fun close()=retained.close()
}
