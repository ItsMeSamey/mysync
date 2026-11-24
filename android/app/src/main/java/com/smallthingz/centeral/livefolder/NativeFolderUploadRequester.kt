package com.smallthingz.centeral.livefolder

import android.os.CancellationSignal
import android.os.Looper
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.RustBridge
import com.smallthingz.centeral.network.sameJson
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong
import org.json.JSONObject

internal data class FolderUploadContext(val owner: SafExportOwner, val target: FolderRequesterTarget, val session: String,
    val profile: SafUploadProfile = SafUploadProfile.Legacy)
internal data class FolderUploadCursor(val nextRequestId: Long?, val uncertainOperation: Long?)
internal data class FolderUploadReply(val requestId: Long, val reply: JSONObject?, val failure: String?, val cursor: FolderUploadCursor,
    val sdkEntered: Boolean = true)

/** A distinct upload session. Cleanup commands may use original authority after local admission
 * stops; Close is a separate original-client operation, never a remote-join/Forget receipt. */
internal interface SafUploadOriginalRequester {
    val owner: SafExportOwner
    val target: FolderRequesterTarget
    fun context(): FolderUploadContext
    fun inspect(deadlineNanos: Long): FolderUploadCursor
    fun request(command: JSONObject, signal: CancellationSignal?, deadlineNanos: Long, cleanup: Boolean = false): FolderUploadReply
    fun chunk(operation: Long, offset: Long, bytes: ByteArray, deadlineNanos: Long): FolderUploadReply
    fun reconcile(deadlineNanos: Long): FolderUploadReply?
    fun originalAdmissionOpen(): Boolean
    fun stopAdmission()
    fun independentClose()
    fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure
    fun journalEntered(): Boolean = true
    fun snapshot(): JSONObject
}

internal class NativeFolderUploadRequester private constructor(private val application: CenteralApplication,
    override val owner: SafExportOwner, override val target: FolderRequesterTarget) : SafUploadOriginalRequester {
    private val captureSerial = captureSerials.getAndUpdate { value -> check(value in 1 until Long.MAX_VALUE); value+1 }
    private lateinit var binding: String
    private lateinit var journal: SafUploadNativeJournal
    @Volatile private var starting = true
    @Volatile private var journalInitializationEntered = false
    @Volatile private var nativeReleased = false
    @Volatile private var nativeReleaseRecorded = false
    private val stopped = AtomicBoolean(false)
    private val captureLock = Any()
    @Volatile private var captureEntered = false
    @Volatile private var nativeOpened = false
    @Volatile private var nativeAbsent = false
    private var nextSequence = 1L
    private var pending: String? = null
    private var pendingBytes: ByteArray? = null
    private var selectedProfile: SafUploadProfile? = null
    private var current: FolderUploadContext? = null
    private var cursor: FolderUploadCursor? = null
    private var lastRequestReceipt: FolderUploadReply? = null
    private var nativeClosed: FolderRequesterClosure? = null
    private var journalFailure: Throwable? = null
    private var lastNativeReceipt: String? = null

    companion object {
        private val captureSerials = AtomicLong(1)
        fun open(application: CenteralApplication, owner: SafExportOwner, target: FolderRequesterTarget,
            deadlineNanos: Long, retain: (SafUploadOriginalRequester) -> Unit): NativeFolderUploadRequester {
            require(owner.app == SHARED_FOLDERS_APP)
            val original = NativeFolderUploadRequester(application,owner,target)
            try {
                retain(original)
                original.requireCurrent()
                val operation=SafUploadSessionAllocator.allocate(application,owner)
                original.requireCurrent()
                original.binding=JSONObject().put("capture_serial",original.captureSerial).put("owner",owner.json()).put("target",target.json())
                    .put("operation",JSONObject().put("namespace",operation.namespace).put("sequence",operation.sequence)).toString()
                original.journal=SafUploadNativeJournal(application,original.binding)
                original.journalInitializationEntered=true
                original.journal.initialize(); original.openNative()
                original.command(JSONObject().put("command","select_profile"),null,deadlineNanos)
                original.command(JSONObject().put("command","open"),null,deadlineNanos)
                original.requireCurrent(); check(original.originalAdmissionOpen())
                return original
            } finally { original.starting=false }
        }
    }
    private fun offMain() = check(Looper.myLooper()!=Looper.getMainLooper())
    private fun requireCurrent() {
        offMain(); check(!stopped.get())
        val state = ProcessAccountOperations.get(application).snapshot()
        check(state.operation==null && state.dashboard.operation==null && state.accountGeneration==owner.accountGeneration &&
            state.identity?.let { it.authenticated && it.publicId==owner.account }==true)
    }
    private fun openNative() {
        requireCurrent()
        synchronized(captureLock) {
            check(!stopped.get() && !nativeAbsent && !nativeOpened)
            captureEntered = true
            val reply = JSONObject(RustBridge.nativeLiveFolderUploadOpen(binding))
            reply.exact("binding","captured")
            check(reply.getJSONObject("binding").sameJson(JSONObject(binding)) && reply.getBoolean("captured"))
            nativeOpened = true
        }
    }
    override fun originalAdmissionOpen(): Boolean {
        if (stopped.get() || !nativeOpened) return false
        val reply = JSONObject(RustBridge.nativeLiveFolderUploadState(binding))
        reply.exact("binding","admission_open","task_pending","settled")
        check(reply.getJSONObject("binding").sameJson(JSONObject(binding)))
        return reply.getBoolean("admission_open") && !reply.getBoolean("settled")
    }
    @Synchronized override fun context() = checkNotNull(current)
    private fun acceptContext(value: JSONObject) {
        value.exact("owner","target","session","profile","limits")
        check(SafExportOwner.parse(value.getJSONObject("owner"))==owner && value.getJSONObject("target").sameJson(target.json()))
        val session=value.text("session"); check(copyId(session))
        val profile=SafUploadProfile.parse(value.getJSONObject("profile"));check(profile==selectedProfile)
        check(profile.limits().sameJson(value.getJSONObject("limits")))
        val next=FolderUploadContext(owner,target,session,profile)
        check(current==null || current==next); current=next
    }
    private fun parseCursor(value: JSONObject): FolderUploadCursor {
        value.exact("next_request_id","uncertain_operation")
        fun number(key: String): Long? = if(value.isNull(key)) null else value.integer(key).also { check(it>0) }
        return FolderUploadCursor(number("next_request_id"),number("uncertain_operation"))
    }
    private fun validate(action: JSONObject, data: JSONObject) {
        when(action.text("command")) {
            "select_profile" -> {
                data.exact("profile","limits");val profile=SafUploadProfile.parse(data.getJSONObject("profile"))
                check(profile.limits().sameJson(data.getJSONObject("limits")) && (selectedProfile==null || selectedProfile==profile))
                journal.selectProfile(profile);selectedProfile=profile
            }
            "open", "inspect" -> {
                data.exact("context","cursor"); acceptContext(data.getJSONObject("context")); cursor=parseCursor(data.getJSONObject("cursor"))
            }
            "request", "chunk" -> {
                data.exact("context","request_id","reply","failure","cursor","sdk_entered")
                acceptContext(data.getJSONObject("context"))
                val id=data.integer("request_id"); check(id>0 && id==action.integer("expected_request_id"))
                val body=if(data.isNull("reply")) null else data.getJSONObject("reply")
                val failure=if(data.isNull("failure")) null else data.text("failure")
                check((body==null)!=(failure==null))
                val entered=data.getBoolean("sdk_entered")
                if(!entered)check(body==null && failure!=null)
                if(body!=null) validateReply(if(action.text("command")=="chunk") JSONObject().put("kind","chunk").put("operation",action.integer("operation")) else action.getJSONObject("operation"),id,body)
                val next=parseCursor(data.getJSONObject("cursor"))
                check(next.nextRequestId==null || next.nextRequestId>=id)
                lastRequestReceipt=FolderUploadReply(id,body?.let { JSONObject(it.toString()) },failure,next,entered)
                cursor=next
            }
            "settle" -> {
                data.exact("local_session_closed","operation_retired","remote_workers_joined")
                check(data.getBoolean("local_session_closed") && data.getBoolean("operation_retired") && !data.getBoolean("remote_workers_joined"))
            }
            else -> error("Unknown original upload command")
        }
    }
    private fun validateReply(command: JSONObject, id: Long, body: JSONObject) {
        val kind=body.text("kind")
        fun positive(key: String)=body.integer(key).also { check(it>0) }
        when(kind) {
            "capabilities" -> {
                body.exact("kind","max_file_bytes","max_chunk_bytes","new_file_only")
                check(command.text("kind")==kind)
                SafUploadCapabilities.parse(body,checkNotNull(selectedProfile))
            }
            "directory" -> { body.exact("kind","page");check(command.text("kind")=="list");body.getJSONObject("page") }
            "state" -> {
                body.exact("kind","receipt")
                val receipt=body.getJSONObject("receipt");receipt.exact("operation","intent","bytes","sha256","phase")
                val operation=receipt.integer("operation");check(operation>0)
                check(operation==if(command.text("kind")=="begin")id else command.integer("operation"))
                val intent=receipt.getJSONObject("intent");intent.exact("parent","name","size","sha256")
                check(copyId(intent.text("parent")) && intent.text("name").isNotEmpty() && intent.integer("size") in 0..checkNotNull(selectedProfile).maxFileBytes && copyHash(intent.text("sha256")))
                check(receipt.integer("bytes") in 0..intent.integer("size") && copyHash(receipt.text("sha256")))
                val phase=receipt.text("phase");check(phase in setOf("receiving","committed","cancelled","conflict","recovery_required"))
                if(phase=="committed")check(receipt.integer("bytes")==intent.integer("size") && receipt.text("sha256")==intent.text("sha256"))
                if(command.text("kind")=="begin")check(intent.sameJson(command.getJSONObject("intent")))
            }
            "forgotten" -> { body.exact("kind","operation");check(command.text("kind")=="forget" && positive("operation")==command.getJSONObject("receipt").integer("operation")) }
            "not_admitted" -> {
                body.exact("kind","operation","code");check(command.text("kind") in setOf("begin","get"))
                check(positive("operation")==if(command.text("kind")=="begin")id else command.integer("operation"));failureCode(body)
            }
            "failed" -> { body.exact("kind","code");failureCode(body) }
            else -> error("Unsupported upload reply")
        }
    }
    private fun failureCode(body: JSONObject) { check(body.text("code") in setOf("permission_lost","changed","invalid","capacity","unavailable")) }
    @Synchronized private fun command(action: JSONObject, signal: CancellationSignal?, deadlineNanos: Long, cleanup: Boolean=false, payload: ByteArray?=null): JSONObject {
        offMain();check(nativeOpened && pending==null && nativeClosed==null && nextSequence<Long.MAX_VALUE)
        val invocation=JSONObject().put("binding",JSONObject(binding)).put("sequence",nextSequence).put("action",action).toString()
        if(!cleanup || journal.isHealthy())journal.record("command_pending") { it.put("pending",JSONObject(invocation)) }
        pendingBytes=payload?.copyOf();pending=invocation
        return awaitOriginal(signal,deadlineNanos,cleanup)
    }
    private fun awaitOriginal(signal: CancellationSignal?, deadlineNanos: Long, cleanup: Boolean): JSONObject {
        val invocation=checkNotNull(pending);val action=JSONObject(invocation).getJSONObject("action")
        var first=true
        try {
            while(true) {
                if(signal?.isCanceled==true || System.nanoTime()>=deadlineNanos) {
                    stopAdmission();error("Original upload command remains retained")
                }
                val raw=if(first) {
                    if(!cleanup)requireCurrent()
                    if(action.text("command")=="chunk")RustBridge.nativeLiveFolderUploadChunk(invocation,checkNotNull(pendingBytes))
                    else RustBridge.nativeLiveFolderUploadInvoke(invocation)
                } else RustBridge.nativeLiveFolderUploadPoll(binding,nextSequence)
                first=false
                val reply=JSONObject(raw)
                check(reply.getJSONObject("binding").sameJson(JSONObject(binding)) && reply.integer("sequence")==nextSequence)
                when(reply.text("state")) {
                    "running" -> { reply.exact("binding","sequence","state","task_joined");check(!reply.getBoolean("task_joined"));Thread.sleep(20) }
                    "complete" -> {
                        val ok=reply.getBoolean("ok")
                        reply.exact(*if(ok)arrayOf("binding","sequence","state","task_joined","ok","data") else arrayOf("binding","sequence","state","task_joined","ok","error"))
                        check(reply.getBoolean("task_joined"))
                        val data=if(ok)reply.getJSONObject("data") else JSONObject()
                        if(ok)validate(action,data) else reply.text("error")
                        lastNativeReceipt=reply.toString()
                        val completed=nextSequence;pending=null;pendingBytes=null;nextSequence++
                        if(journal.isHealthy())try { journal.record(if(ok)"command_complete" else "command_refused") {
                            it.put("pending",JSONObject.NULL).put("last_sequence",completed).put("last_ok",ok)
                        } } catch(caught: Throwable) { journalFailure=caught }
                        if(!cleanup && journalFailure!=null)throw FolderRequesterUncertain(checkNotNull(journalFailure))
                        if(!ok)throw FolderRequesterRefused(reply.text("error"))
                        return data
                    }
                    else -> error("Unrecognized original upload task state")
                }
            }
        } catch(known: FolderRequesterRefused) { throw known }
        catch(caught: Throwable) { throw FolderRequesterUncertain(caught) }
    }
    @Synchronized override fun inspect(deadlineNanos: Long): FolderUploadCursor {
        command(JSONObject().put("command","inspect"),null,deadlineNanos,true)
        return checkNotNull(cursor)
    }
    @Synchronized override fun request(command: JSONObject,signal: CancellationSignal?,deadlineNanos: Long,cleanup: Boolean): FolderUploadReply {
        offMain();check(nativeOpened && pending==null && nativeClosed==null)
        val originalCursor=checkNotNull(cursor)
        val requestId=checkNotNull(originalCursor.nextRequestId)
        fun notEntered(): FolderUploadReply = FolderUploadReply(requestId,null,
            "Original upload stopped before SDK entry",originalCursor,false).also { lastRequestReceipt=it }
        if(cleanup)check(command.text("kind") in setOf("get","cancel","forget"))
        else try { requireCurrent() } catch(_: Exception) { return notEntered() }
        if(!journal.isHealthy() || journalFailure!=null)return notEntered()
        val millis=((deadlineNanos-System.nanoTime())/1_000_000).coerceAtMost(30_000)
        if(millis<=0)return notEntered()
        val beforeSequence=nextSequence
        try {
            this.command(JSONObject().put("command","request").put("operation",JSONObject(command.toString())).put("timeout_ms",millis)
                .put("expected_request_id",requestId),signal,deadlineNanos,cleanup)
        } catch(caught: Throwable) {
            // A failed write before pending is installed cannot have dispatched this invocation.
            if(pending==null && nextSequence==beforeSequence)return notEntered()
            throw caught
        }
        return checkNotNull(lastRequestReceipt).let { it.copy(reply=it.reply?.let { value -> JSONObject(value.toString()) }) }
    }
    @Synchronized override fun chunk(operation: Long, offset: Long, bytes: ByteArray, deadlineNanos: Long): FolderUploadReply {
        offMain();check(nativeOpened && pending==null && nativeClosed==null)
        val profile=checkNotNull(selectedProfile)
        require(operation>0 && offset>=0 && bytes.size in 1..profile.maxChunkBytes && offset<=profile.maxFileBytes-bytes.size)
        val held=bytes.copyOf()
        val before=checkNotNull(cursor);val requestId=checkNotNull(before.nextRequestId)
        fun notEntered()=FolderUploadReply(requestId,null,"Original upload stopped before SDK entry",before,false).also { lastRequestReceipt=it }
        try { requireCurrent() } catch(_: Exception) { return notEntered() }
        if(!journal.isHealthy() || journalFailure!=null)return notEntered()
        val millis=((deadlineNanos-System.nanoTime())/1_000_000).coerceAtMost(30_000);if(millis<=0)return notEntered()
        val sequence=nextSequence
        val digest=MessageDigest.getInstance("SHA-256").digest(held).joinToString("") { "%02x".format(it.toInt() and 255) }
        try {
            command(JSONObject().put("command","chunk").put("operation",operation).put("offset",offset)
                .put("length",held.size).put("sha256",digest).put("expected_request_id",requestId).put("timeout_ms",millis),
                null,deadlineNanos,payload=held)
        } catch(caught: Throwable) {
            if(pending==null && nextSequence==sequence)return notEntered()
            throw caught
        }
        return checkNotNull(lastRequestReceipt).let { it.copy(reply=it.reply?.let { v -> JSONObject(v.toString()) }) }
    }
    @Synchronized override fun reconcile(deadlineNanos: Long): FolderUploadReply? {
        offMain()
        if(pending!=null)try { awaitOriginal(null,deadlineNanos,true) } catch(_: FolderRequesterRefused) { }
        return lastRequestReceipt?.let { it.copy(reply=it.reply?.let { value -> JSONObject(value.toString()) }) }
    }
    override fun stopAdmission() {
        stopped.set(true)
        if(nativeReleased || nativeReleaseRecorded)return
        synchronized(captureLock) {
            if(captureEntered) {
                val reply=JSONObject(RustBridge.nativeLiveFolderUploadStop(binding))
                reply.exact("binding","captured","admission_closed","task_join_claimed")
                check(reply.getJSONObject("binding").sameJson(JSONObject(binding)) && reply.getBoolean("admission_closed") && !reply.getBoolean("task_join_claimed"))
                if(!reply.getBoolean("captured")) { check(!nativeOpened);nativeAbsent=true } else nativeOpened=true
            }
        }
    }
    override fun independentClose() {
        stopAdmission()
        if(nativeOpened && !nativeReleased && !nativeReleaseRecorded)closeObservation()
    }
    private fun closeObservation(): Boolean {
        val value=JSONObject(RustBridge.nativeLiveFolderUploadClose(binding))
        value.exact("binding","close_task_joined","close_accepted","remote_workers_joined")
        check(value.getJSONObject("binding").sameJson(JSONObject(binding)) && !value.getBoolean("remote_workers_joined"))
        return value.getBoolean("close_task_joined")
    }
    @Synchronized override fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure {
        offMain();stopAdmission()
        check(!starting) { "Original upload construction remains owned" }
        if(!captureEntered || nativeAbsent) {
            check(!nativeOpened && pending==null)
            if(journalInitializationEntered)journal.closeWithoutNativeEffect()
            return FolderRequesterClosure(true,false,false,false,!journalInitializationEntered || journal.noEffectClosureRecorded(),true)
        }
        check(nativeOpened)
        if(nativeReleased)return checkNotNull(nativeClosed).copy(journalSettled=journal.closureRecorded())
        if(nativeReleaseRecorded) {
            acknowledgeNativeRelease()
            return checkNotNull(nativeClosed).copy(journalSettled=journal.closureRecorded())
        }
        independentClose()
        if(pending!=null)reconcile(deadlineNanos)
        while(!closeObservation()) { check(System.nanoTime()<deadlineNanos);Thread.sleep(20) }
        val closed=nativeClosed ?: run {
            val value=command(JSONObject().put("command","settle"),null,deadlineNanos,true)
            FolderRequesterClosure(true,value.getBoolean("local_session_closed"),value.getBoolean("operation_retired"),false,false).also { nativeClosed=it }
        }
        if(!journal.closureRecorded() && journal.isHealthy()) {
            journal.record("settled") { it.put("local_session_closed",closed.localSessionClosed).put("operation_retired",closed.durableOperationRetired) }
            if(!nativeReleaseRecorded) {
                val proof=JSONObject(RustBridge.nativeLiveFolderUploadRelease(JSONObject().put("binding",JSONObject(binding)).put("acknowledged",false).toString()))
                proof.exact("binding","released","memory_only")
                check(proof.getJSONObject("binding").sameJson(JSONObject(binding)) && proof.getBoolean("released") && !proof.getBoolean("memory_only"))
                journal.record("settled") { it.put("native_release_recorded",true) }
                nativeReleaseRecorded=true
            }
            acknowledgeNativeRelease()
        }
        return closed.copy(journalSettled=journal.closureRecorded())
    }
    private fun acknowledgeNativeRelease() {
        check(nativeReleaseRecorded && nativeClosed!=null && pending==null)
        val acknowledged=JSONObject(RustBridge.nativeLiveFolderUploadRelease(JSONObject().put("binding",JSONObject(binding)).put("acknowledged",true).toString()))
        acknowledged.exact("binding","acknowledged","memory_only")
        check(acknowledged.getJSONObject("binding").sameJson(JSONObject(binding)) && acknowledged.getBoolean("acknowledged") && acknowledged.getBoolean("memory_only"))
        journal.closeAfterSettled();nativeReleased=true
    }
    @Synchronized override fun snapshot(): JSONObject = JSONObject().put("owner",owner.json()).put("target",target.json())
        .put("pending_native",pending!=null).put("stopped",stopped.get()).put("journal",if(journalInitializationEntered)journal.snapshot() ?: JSONObject.NULL else JSONObject.NULL)
        .put("native_journal_entered",journalInitializationEntered).put("starting",starting).put("native_released",nativeReleased)
        .put("last_native_receipt",lastNativeReceipt?.let(::JSONObject) ?: JSONObject.NULL)
        .put("journal_failure",journalFailure?.javaClass?.simpleName ?: JSONObject.NULL)
    override fun journalEntered() = journalInitializationEntered
}
