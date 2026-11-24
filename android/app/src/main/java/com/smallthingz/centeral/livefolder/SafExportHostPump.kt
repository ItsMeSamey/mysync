package com.smallthingz.centeral.livefolder

import com.smallthingz.centeral.network.sameJson

import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.runBlocking
import org.json.JSONObject

/** An original native SessionRecord, not caller-supplied metadata or I/O authority. */
internal class FolderHostSession private constructor(
    private val owner: NativeLiveFolder,
    private val original: String,
    val id: String,
) {
    fun requireOriginal(value: NativeLiveFolder) { check(owner === value) }
    fun record(): JSONObject = JSONObject(original)
    fun sameOriginal(other: FolderHostSession): Boolean =
        owner === other.owner && JSONObject(original).sameJson(JSONObject(other.original))
    companion object {
        internal fun fromNative(owner: NativeLiveFolder, record: JSONObject): FolderHostSession {
            val id = record.text("id")
            require(id.matches(Regex("[A-Za-z0-9_-]{1,128}")))
            return FolderHostSession(owner, record.toString(), id)
        }
    }
}

/** Rust owns CLQ1 framing and exact original-session/export validation. These events alone
 * never authorize SAF access: start still requires native begin plus once-only admit_io. */
internal sealed interface FolderHostEvent {
    data class Requested(val session: FolderHostSession) : FolderHostEvent
    class Request(val session: String, val requestId: Long, operation: JSONObject) : FolderHostEvent {
        private val originalOperation = operation.toString()
        val operation: JSONObject get() = JSONObject(originalOperation)
    }
    data class Acknowledged(val session: String, val through: Long) : FolderHostEvent
    data class Closed(val session: String) : FolderHostEvent
    data class Unsupported(val session: String) : FolderHostEvent
}
internal class FolderHostBatch(val afterSequence: Long, events: List<FolderHostEvent>) {
    val events: List<FolderHostEvent> = events.toList()
}
internal class FolderHostStopped : IllegalStateException("Original folder host stop observed")

/** One actual worker for one captured runtime. The caller retains this object before launch
 * and cannot settle the export until this worker and the runtime's real SAF operations join. */
internal class SafExportHostPump private constructor(
    private val port: Port,
    initialSequence: Long,
) {
    internal interface Port {
        fun requireCurrent()
        fun waitEvents(afterSequence: Long, limit: Int, timeoutMillis: Long): FolderHostBatch
        fun accept(session: FolderHostSession)
        fun reject(session: FolderHostSession)
        suspend fun close(session: String)
        suspend fun start(session: String, requestId: Long, operation: SafLiveFolderOperation): String
        suspend fun finish(ticket: String, timeoutMillis: Long): Boolean
        suspend fun retire(session: String, through: Long)
        fun closeAdmission()
        fun requestHostStop()
    }
    private class Session(val original: FolderHostSession) {
        var accepted = false
        var completed = 0L
        var acknowledged = 0L
    }
    private val stop = AtomicBoolean(false)
    private val sessions = linkedMapOf<String, Session>()
    @Volatile private var cursor = initialSequence
    @Volatile private var failure: Throwable? = null
    @Volatile private var stopFailure: Throwable? = null
    @Volatile private var launchFailure: Throwable? = null
    private val worker = Thread({ run() }, "Centeral-live-folder-host")

    companion object {
        fun launch(runtime: SafExportRuntime, native: NativeLiveFolder, afterSequence: Long,
            retain: (SafExportHostPump) -> Unit): SafExportHostPump = launch(object : Port {
            override fun requireCurrent() = runtime.requireHostOwner(native)
            override fun waitEvents(afterSequence: Long, limit: Int, timeoutMillis: Long) =
                native.waitHostEvents(afterSequence, limit, timeoutMillis)
            override fun accept(session: FolderHostSession) = native.acceptSession(session)
            override fun reject(session: FolderHostSession) = native.rejectSession(session)
            override suspend fun close(session: String) = runtime.closeHostSession(native, session)
            override suspend fun start(session: String, requestId: Long, operation: SafLiveFolderOperation) =
                runtime.start(session, requestId, operation)
            override suspend fun finish(ticket: String, timeoutMillis: Long): Boolean {
                val view = runtime.finish(ticket, timeoutMillis)
                check(view.activeTicket == null || view.activeTicket == ticket)
                return view.activeTicket == null && view.localIoJoined && view.status == SafExportStatus.Active
            }
            override suspend fun retire(session: String, through: Long) =
                runtime.retireHostPrefix(native, session, through)
            override fun closeAdmission() = runtime.closeAdmission()
            override fun requestHostStop() = native.requestHostStop()
        }, afterSequence, retain)

        internal fun launch(port: Port, afterSequence: Long,
            retain: (SafExportHostPump) -> Unit): SafExportHostPump {
            require(afterSequence >= 0)
            val pump = SafExportHostPump(port, afterSequence)
            retain(pump)
            try { pump.worker.start() }
            catch (failure: Throwable) {
                pump.launchFailure = failure
                pump.requestStop()
                throw failure
            }
            return pump
        }
    }

    /** First-wins prevents recursion when runtime.closeAdmission forwards here. No thread
     * interrupt or guessed join is used; native Stop wakes the original lease wait. */
    fun requestStop() {
        if (!stop.compareAndSet(false, true)) return
        try { port.closeAdmission() } catch (failure: Throwable) { stopFailure = failure }
        try { port.requestHostStop() } catch (failure: Throwable) {
            val prior = stopFailure
            if (prior == null) stopFailure = failure else prior.addSuppressed(failure)
        }
    }
    fun isJoined(): Boolean = worker.state == Thread.State.TERMINATED ||
        (launchFailure != null && worker.state == Thread.State.NEW)
    fun awaitJoined(timeoutMillis: Long): Boolean {
        require(timeoutMillis in 0..60_000)
        check(Thread.currentThread() !== worker)
        if (!isJoined() && timeoutMillis > 0) worker.join(timeoutMillis)
        return isJoined()
    }
    fun failure(): Throwable? = failure ?: launchFailure ?: stopFailure
    fun stopFailure(): Throwable? = stopFailure
    fun afterSequence(): Long = cursor

    private fun run() {
        try {
            runBlocking {
                while (!stop.get()) {
                    port.requireCurrent()
                    val batch = port.waitEvents(cursor, 32, 250)
                    if (stop.get()) break
                    check(batch.afterSequence >= cursor && batch.events.size <= 128)
                    port.requireCurrent()
                    for (event in batch.events) {
                        if (stop.get()) break
                        port.requireCurrent()
                        dispatch(event)
                    }
                    if (!stop.get()) cursor = batch.afterSequence
                }
            }
        } catch (stopped: FolderHostStopped) {
            if (!stop.get()) failure = stopped
        } catch (problem: Throwable) {
            // An uncertain command is retained by the original native owner. Never retry
            // accept, begin, output, or an event batch from this failure path.
            failure = problem
        } finally { requestStop() }
    }

    private suspend fun dispatch(event: FolderHostEvent) {
        when (event) {
            is FolderHostEvent.Requested -> {
                val prior = sessions[event.session.id]
                if (prior != null) {
                    check(prior.original.sameOriginal(event.session))
                    return
                }
                if (sessions.size >= 16) { port.reject(event.session);return }
                // Retain before accept: a lost Open reply may already own a native claim.
                val session = Session(event.session)
                sessions[event.session.id] = session
                port.accept(event.session)
                session.accepted = true
            }
            is FolderHostEvent.Request -> {
                val session = checkNotNull(sessions[event.session])
                check(session.accepted && event.requestId > session.completed && event.requestId > 0)
                val operation = browseOperation(event.operation)
                if (operation == null) { port.close(event.session);sessions.remove(event.session);return }
                port.requireCurrent()
                if (stop.get()) return
                val ticket = port.start(event.session, event.requestId, operation)
                while (!stop.get()) {
                    if (port.finish(ticket, 250)) {
                        session.completed = event.requestId
                        break
                    }
                }
            }
            is FolderHostEvent.Acknowledged -> {
                val session = checkNotNull(sessions[event.session])
                check(session.accepted && event.through > 0 && event.through <= session.completed &&
                    event.through >= session.acknowledged)
                if (event.through > session.acknowledged) {
                    port.retire(event.session, event.through)
                    session.acknowledged = event.through
                }
            }
            is FolderHostEvent.Closed -> close(event.session)
            is FolderHostEvent.Unsupported -> close(event.session)
        }
    }
    private suspend fun close(id: String) {
        // No maximum-seen request is invented as a peer acknowledgement. Unacknowledged
        // tickets remain with the original native owner for its real Stop/join cleanup.
        if (sessions.containsKey(id)) { port.close(id);sessions.remove(id) }
    }

    private fun browseOperation(value: JSONObject): SafLiveFolderOperation? = when (value.text("kind")) {
        "list" -> {
            value.exact("kind", "directory", "cursor")
            if (!value.isNull("cursor")) null else SafLiveFolderOperation.ListDirectory(handle(value, "directory"))
        }
        "stat" -> { value.exact("kind", "item");SafLiveFolderOperation.Stat(handle(value, "item")) }
        "read_range" -> {
            value.exact("kind", "item", "offset", "length")
            val offset = value.integer("offset");val length = value.integer("length")
            require(offset >= 0 && length in 1..262_144 && offset <= Long.MAX_VALUE - length)
            SafLiveFolderOperation.Read(handle(value, "item"), offset, length.toInt())
        }
        "open_copy" -> { value.exact("kind","item");SafLiveFolderOperation.OpenCopy(handle(value,"item")) }
        "read_copy" -> {
            value.exact("kind","token","offset","length")
            val offset=value.integer("offset");val length=value.integer("length")
            require(offset>=0 && length in 1..262_144 && offset<=Long.MAX_VALUE-length)
            SafLiveFolderOperation.ReadCopy(handle(value,"token"),offset,length.toInt())
        }
        "finish_copy" -> { value.exact("kind","token");SafLiveFolderOperation.FinishCopy(handle(value,"token")) }
        "close_copy" -> { value.exact("kind","token");SafLiveFolderOperation.CloseCopy(handle(value,"token")) }
        else -> null
    }
    private fun handle(value: JSONObject, key: String): String = value.text(key).also {
        require(it.matches(Regex("[A-Za-z0-9_-]{1,128}")))
    }
}
