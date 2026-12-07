package com.smallthingz.centeral.livefolder

import com.smallthingz.centeral.network.sameJson

import android.os.CancellationSignal
import android.os.Looper
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.RustBridge
import java.util.concurrent.atomic.AtomicBoolean
import java.util.UUID
import org.json.JSONObject

internal const val SHARED_FOLDERS_APP = "centeral.shared-folders"
internal data class FolderRequesterTarget(val peerAccount: String, val peerDevice: String,
    val resource: SafExportResource, val exportId: String, val exportRevision: Long) {
    init { require(copyHash(peerAccount) && copyHash(peerDevice) && copyId(exportId) && exportRevision>0)
        require(resource.appId==SHARED_FOLDERS_APP) }
    fun json()=JSONObject().put("peer_account",peerAccount).put("peer_device",peerDevice)
        .put("resource",resource.json()).put("export_id",exportId).put("export_revision",exportRevision)
}
internal data class FolderRequesterContext(val owner: SafExportOwner, val peerAccount: String,
    val peerDevice: String, val resource: SafExportResource, val session: String,
    val exportId: String, val exportRevision: Long)
internal data class FolderRequesterReply(val requestId: Long, val results: List<JSONObject>)
internal data class FolderRequesterClosure(val nativeTaskJoined: Boolean, val localSessionClosed: Boolean,
    val durableOperationRetired: Boolean, val remoteWorkersJoined: Boolean = false, val journalSettled: Boolean = false,
    val nativeOwnerAbsent: Boolean = false)
internal class FolderRequesterUncertain(cause: Throwable): IllegalStateException("Original folder requester remains retained",cause)
internal class FolderRequesterRefused(message: String): IllegalStateException(message)

/** Real captured JNI requester, not a current-account lookup adapter. Creation and every command
 * are retained before dispatch. Timeouts/cancellation leave the exact native task and invocation;
 * Stop is an independent original-owner signal, never a task or remote-worker join. */
internal class NativeFolderRequester private constructor(private val application: CenteralApplication,
    val owner: SafExportOwner, private val target: FolderRequesterTarget?) {
    private val binding=JSONObject().put("owner",owner.json()).put("target",target?.json() ?: JSONObject.NULL)
        .put("operation",JSONObject().put("namespace",owner.nonce).put("sequence",1)).toString()
    private val journal=SafRequesterJournal(application,binding)
    private val stopped=AtomicBoolean(false)
    private val captureLock=Any()
    @Volatile private var nativeOpened=false
    @Volatile private var captureEntered=false
    @Volatile private var nativeAbsent=false
    private var nextSequence=1L
    private var pending: String?=null
    private var current: FolderRequesterContext?=null
    private var lastRequest=0L
    private var acknowledged=0L
    private var nativeClosed: FolderRequesterClosure?=null
    private var finalClosure: FolderRequesterClosure?=null
    private var journalFailure: Throwable?=null
    private var lastNativeReceipt: String?=null
    companion object {
        /** One read-only original Provider/device observation for a new owner. Opening the real
         * native owner still revalidates this captured generation and authenticated device. */
        fun captureOwner(application: CenteralApplication, expectedAccount: String,
            accountGeneration: Long): SafExportOwner {
            check(Looper.myLooper()!=Looper.getMainLooper())
            fun current() {
                val state=ProcessAccountOperations.get(application).snapshot()
                check(state.operation==null && state.dashboard.operation==null && state.accountGeneration==accountGeneration && state.identity?.let { it.authenticated && it.publicId==expectedAccount }==true)
            }
            current()
            val raw=RustBridge.nativeLiveFolderRequesterIdentity(expectedAccount,accountGeneration)
            val reply=JSONObject(raw)
            reply.exact("account","account_generation","device","provider_generation","app")
            check(reply.text("account")==expectedAccount && reply.integer("account_generation")==accountGeneration && reply.text("app")==SHARED_FOLDERS_APP)
            val owner=SafExportOwner(expectedAccount,accountGeneration,reply.text("device"),SHARED_FOLDERS_APP,
                reply.text("provider_generation"),UUID.randomUUID().toString().replace("-",""))
            current();return owner
        }
        fun open(application: CenteralApplication, owner: SafExportOwner, target: FolderRequesterTarget,
            deadlineNanos: Long, retain: (NativeFolderRequester)->Unit): NativeFolderRequester {
            require(owner.app==SHARED_FOLDERS_APP)
            val original=NativeFolderRequester(application,owner,target);retain(original)
            original.offMain()
            application.sharedFolderInitialInventory.initializeRequester(original.journal, original::requireCurrent)
            original.openNative()
            val data=original.command(JSONObject().put("command","open"),null,deadlineNanos)
            original.acceptContext(data.getJSONObject("context"))
            original.requireCurrent();check(original.originalAdmissionOpen())
            return original
        }
        fun openCatalog(application: CenteralApplication, owner: SafExportOwner,
            retain: (NativeFolderRequester)->Unit): NativeFolderRequester {
            require(owner.app==SHARED_FOLDERS_APP)
            val original=NativeFolderRequester(application,owner,null);retain(original)
            original.offMain()
            application.sharedFolderInitialInventory.initializeRequester(original.journal, original::requireCurrent)
            original.openNative()
            return original
        }
    }
    private fun offMain() { check(Looper.myLooper()!=Looper.getMainLooper()) }
    private fun requireCurrent() {
        offMain();check(!stopped.get())
        val state=ProcessAccountOperations.get(application).snapshot()
        check(state.operation==null && state.dashboard.operation==null && state.accountGeneration==owner.accountGeneration && state.identity?.let { it.authenticated && it.publicId==owner.account }==true)
    }
    private fun <T> admit(action: ()->T): T {
        // The process owner retains this command before admission and participates in account
        // retirement. Never queue behind the account worker that may be joining this owner.
        requireCurrent();return action()
    }
    private fun openNative() {
        // Admission uses the original process owner's stop barrier; no account-worker wait is
        // held under this lock. Native capture independently binds account/Provider under lifecycle.
        admit { synchronized(captureLock) {
            if (nativeOpened) return@synchronized
            check(!stopped.get() && !nativeAbsent)
            captureEntered=true
            val reply=JSONObject(RustBridge.nativeLiveFolderRequesterOpen(binding))
            reply.exact("binding","captured")
            check(reply.getJSONObject("binding").sameJson(JSONObject(binding)) && reply.getBoolean("captured"))
            nativeOpened=true
        } }
    }
    @Synchronized fun context(): FolderRequesterContext=checkNotNull(current)
    /** Captured native shutdown/admission state only; no endpoint/current-account retarget. */
    fun originalAdmissionOpen(): Boolean {
        if(stopped.get() || !nativeOpened) return false
        val reply=JSONObject(RustBridge.nativeLiveFolderRequesterState(binding))
        reply.exact("binding","admission_open","task_pending","settled")
        check(reply.getJSONObject("binding").sameJson(JSONObject(binding)))
        return reply.getBoolean("admission_open") && !reply.getBoolean("settled")
    }
    private fun acceptContext(value: JSONObject) {
        val target=checkNotNull(target)
        value.exact("owner","peer_account","peer_device","resource","session","export_id","export_revision")
        check(SafExportOwner.parse(value.getJSONObject("owner"))==owner)
        check(value.getJSONObject("resource").sameJson(target.resource.json()))
        check(value.text("peer_account")==target.peerAccount && value.text("peer_device")==target.peerDevice &&
            value.text("export_id")==target.exportId && value.integer("export_revision")==target.exportRevision)
        val session=value.text("session");check(copyId(session))
        val next=FolderRequesterContext(owner,target.peerAccount,target.peerDevice,target.resource,session,target.exportId,target.exportRevision)
        check(current==null || current==next);current=next
    }
    /** Only checked complete task results clear pending. The native actor owns decoded wire framing. */
    private fun validate(action: JSONObject,data: JSONObject) {
        when(action.text("command")) {
            "catalog" -> { check(target==null);FolderCatalogSnapshot.parse(owner,data) }
            "draft_resource" -> {
                data.exact("owner","resource");check(SafExportOwner.parse(data.getJSONObject("owner"))==owner)
                val row=FolderRegisteredResource.parse(owner,data.getJSONObject("resource"))
                check(row.resource.resourceId==action.text("resource_id") && row.label==action.text("label"))
            }
            "draft_groups" -> {
                data.exact("owner","groups");check(SafExportOwner.parse(data.getJSONObject("owner"))==owner)
                val groups=data.getJSONArray("groups");check(groups.length()<=128)
                val parsed=List(groups.length()) { FolderRecipientGroup.parse(owner,groups.getJSONObject(it)) }
                check(parsed.map { it.id }.distinct().size==parsed.size)
            }
            "draft_share" -> {
                data.exact("owner","resource","group_id","reviewed_revision","shared")
                check(SafExportOwner.parse(data.getJSONObject("owner"))==owner)
                FolderRegisteredResource.parse(owner,data.getJSONObject("resource"))
                check(data.text("group_id")==action.text("group_id") && data.text("reviewed_revision")==action.text("revision") && data.getBoolean("shared"))
            }
            "open" -> { data.exact("context");acceptContext(data.getJSONObject("context")) }
            "request" -> {
                data.exact("context","request_id","results");acceptContext(data.getJSONObject("context"))
                check(data.integer("request_id")==lastRequest+1)
                val values=data.getJSONArray("results");check(values.length() in 1..64)
                for(i in 0 until values.length()) values.getJSONObject(i)
            }
            "acknowledge" -> {
                data.exact("context","acknowledged_request");acceptContext(data.getJSONObject("context"))
                check(data.integer("acknowledged_request")==action.integer("request_id") && action.integer("request_id")==lastRequest)
            }
            "settle" -> {
                data.exact("local_session_closed","operation_retired","remote_workers_joined")
                check(data.getBoolean("local_session_closed") && data.getBoolean("operation_retired") && !data.getBoolean("remote_workers_joined"))
            }
            else -> error("Unsupported original requester command")
        }
    }
    @Synchronized private fun command(action: JSONObject,signal: CancellationSignal?,deadlineNanos: Long,cleanup: Boolean=false): JSONObject {
        offMain();check(nativeOpened && pending==null && nativeClosed==null && nextSequence<Long.MAX_VALUE)
        val invocation=JSONObject().put("binding",JSONObject(binding)).put("sequence",nextSequence).put("action",action).toString()
        if(!cleanup || journal.isHealthy()) journal.record("command_pending") { it.put("pending",JSONObject(invocation)) }
        pending=invocation
        return awaitOriginal(signal,deadlineNanos,true,cleanup)
    }
    private fun awaitOriginal(signal: CancellationSignal?,deadlineNanos: Long,dispatch: Boolean,cleanup: Boolean=false): JSONObject {
        val invocation=checkNotNull(pending);val action=JSONObject(invocation).getJSONObject("action")
        var first=dispatch
        try {
            while(true) {
                if(signal?.isCanceled==true || System.nanoTime()>=deadlineNanos) {
                    stopAdmission();error("Original requester deadline/cancellation; task remains retained")
                }
                val raw=if(first) {
                    if(cleanup) RustBridge.nativeLiveFolderRequesterInvoke(invocation)
                    else admit { RustBridge.nativeLiveFolderRequesterInvoke(invocation) }
                } else
                    RustBridge.nativeLiveFolderRequesterPoll(binding,nextSequence)
                first=false
                val reply=JSONObject(raw)
                check(reply.getJSONObject("binding").sameJson(JSONObject(binding)) && reply.integer("sequence")==nextSequence)
                when(reply.text("state")) {
                    "running" -> { reply.exact("binding","sequence","state","task_joined");check(!reply.getBoolean("task_joined"));Thread.sleep(20) }
                    "complete" -> {
                        val ok=reply.getBoolean("ok")
                        reply.exact(*if(ok) arrayOf("binding","sequence","state","task_joined","ok","data") else
                            arrayOf("binding","sequence","state","task_joined","ok","error"))
                        check(reply.getBoolean("task_joined"))
                        val data=if(ok)reply.getJSONObject("data") else JSONObject()
                        if(ok)validate(action,data) else reply.text("error")
                        // A checked native reply resolves its task, independently of a failed local
                        // receipt write. Retain that reply and prohibit new work; original cleanup
                        // can still close/retire the already-durable session operation.
                        lastNativeReceipt=reply.toString()
                        val completedSequence=nextSequence
                        pending=null;nextSequence++
                        if(journal.isHealthy()) try {
                            journal.record(if(ok)"command_complete" else "command_refused") { it.put("pending",JSONObject.NULL).put("last_sequence",completedSequence).put("last_ok",ok) }
                        } catch(failure: Throwable) { journalFailure=failure }
                        if(!cleanup && journalFailure!=null) throw FolderRequesterUncertain(checkNotNull(journalFailure))
                        if(!ok)throw FolderRequesterRefused(reply.text("error"))
                        return data
                    }
                    else -> error("Unrecognized requester task state")
                }
            }
        } catch(failure: FolderRequesterRefused) { throw failure }
        catch(failure: Throwable) { throw FolderRequesterUncertain(failure) }
    }
    @Synchronized fun request(operation: JSONObject,signal: CancellationSignal,deadlineNanos: Long): FolderRequesterReply {
        requireCurrent();check(target!=null && journal.isHealthy() && journalFailure==null && lastRequest==acknowledged)
        val millis=((deadlineNanos-System.nanoTime())/1_000_000).coerceAtMost(30_000);require(millis>0)
        val data=command(JSONObject().put("command","request").put("operation",operation).put("timeout_ms",millis),signal,deadlineNanos)
        requireCurrent();check(originalAdmissionOpen())
        lastRequest=data.integer("request_id")
        val values=data.getJSONArray("results")
        return FolderRequesterReply(lastRequest,List(values.length()) { JSONObject(values.getJSONObject(it).toString()) })
    }
    @Synchronized fun catalogEntries(deadlineNanos: Long): FolderCatalogSnapshot {
        requireCurrent();check(target==null && journal.isHealthy() && journalFailure==null)
        val data=command(JSONObject().put("command","catalog"),null,deadlineNanos)
        requireCurrent();check(originalAdmissionOpen())
        return FolderCatalogSnapshot.parse(owner,data)
    }
    @Synchronized fun registerFolderDraft(label: String,deadlineNanos: Long): FolderRegisteredResource {
        requireCurrent();check(target==null && journal.isHealthy() && journalFailure==null)
        val data=command(JSONObject().put("command","draft_resource").put("resource_id","shared-folder-${owner.nonce}")
            .put("label",label),null,deadlineNanos)
        requireCurrent();check(originalAdmissionOpen())
        return FolderRegisteredResource.parse(owner,data.getJSONObject("resource"))
    }
    @Synchronized fun reviewFolderRecipients(deadlineNanos: Long): FolderRecipientReview {
        requireCurrent();check(target==null && journal.isHealthy() && journalFailure==null)
        val data=command(JSONObject().put("command","draft_groups"),null,deadlineNanos)
        requireCurrent();check(originalAdmissionOpen())
        val rows=data.getJSONArray("groups")
        return FolderRecipientReview(owner,List(rows.length()) { FolderRecipientGroup.parse(owner,rows.getJSONObject(it)) })
    }
    @Synchronized fun shareFolderDraft(review: FolderRecipientReview,group: FolderRecipientGroup,deadlineNanos: Long) {
        requireCurrent();check(target==null && review.owner==owner && journal.isHealthy() && journalFailure==null)
        review.requireOriginal(group)
        command(JSONObject().put("command","draft_share").put("group_id",group.id).put("revision",group.revision),null,deadlineNanos)
        requireCurrent();check(originalAdmissionOpen())
    }
    @Synchronized fun acknowledge(requestId: Long) {
        requireCurrent();check(journal.isHealthy() && journalFailure==null && requestId==lastRequest && requestId>acknowledged)
        command(JSONObject().put("command","acknowledge").put("request_id",requestId),null,System.nanoTime()+10_000_000_000L)
        acknowledged=requestId
    }
    fun stopAdmission() {
        stopped.set(true)
        // No administrative monitor: it must remain callable while awaitOriginal owns it.
        synchronized(captureLock) { if(captureEntered) {
            val reply=JSONObject(RustBridge.nativeLiveFolderRequesterStop(binding))
            reply.exact("binding","captured","admission_closed","task_join_claimed")
            check(reply.getJSONObject("binding").sameJson(JSONObject(binding)) && reply.getBoolean("admission_closed") && !reply.getBoolean("task_join_claimed"))
            if(!reply.getBoolean("captured")) {
                check(!nativeOpened);nativeAbsent=true
            } else nativeOpened=true
        } }
    }
    @Synchronized fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure {
        offMain();stopAdmission()
        if(!captureEntered || nativeAbsent) {
            check(!nativeOpened && pending==null)
            journal.closeWithoutNativeEffect()
            return FolderRequesterClosure(true,false,false,false,journal.noEffectClosureRecorded(),true)
        }
        check(nativeOpened)
        if(pending!=null) {
            // Exact invocation reconciliation after Stop cannot admit new work: native Invoke
            // records a joined refusal for an unadmitted sequence, or joins the original task.
            try { awaitOriginal(null,deadlineNanos,true,true) }
            catch(refused: FolderRequesterRefused) { /* Joined known refusal does not create a new request. */ }
        }
        val closed=nativeClosed ?: run {
            val value=command(JSONObject().put("command","settle"),null,deadlineNanos,true)
            FolderRequesterClosure(true,value.getBoolean("local_session_closed"),value.getBoolean("operation_retired"),false,false)
                .also { nativeClosed=it }
        }
        if(!journal.closureRecorded() && journal.isHealthy()) {
            journal.record("settled") { it.put("local_session_closed",closed.localSessionClosed).put("operation_retired",closed.durableOperationRetired) }
            journal.closeAfterSettled()
        }
        val actual=closed.copy(journalSettled=journal.closureRecorded())
        return finalClosure?.takeIf { it==actual } ?: actual.also { finalClosure=it }
    }
    /** Object identity proves this facade actually observed the original joined/retired receipt;
     * callers cannot construct authority by copying booleans from a UI or durable snapshot. */
    @Synchronized fun requireOriginalClosure(proof: FolderRequesterClosure) {
        check(proof===finalClosure && nativeClosed!=null && pending==null && journal.closureRecorded())
        check(proof.nativeTaskJoined && proof.localSessionClosed && proof.durableOperationRetired && proof.journalSettled &&
            !proof.nativeOwnerAbsent && !proof.remoteWorkersJoined)
    }
    @Synchronized fun snapshot(): JSONObject=JSONObject().put("owner",owner.json()).put("target",target?.json() ?: JSONObject.NULL)
        .put("pending_native",pending!=null).put("stopped",stopped.get()).put("last_request",lastRequest)
        .put("acknowledged_request",acknowledged).put("journal",journal.snapshot() ?: JSONObject.NULL)
        .put("journal_failure",journalFailure?.javaClass?.simpleName ?: JSONObject.NULL)
        .put("last_native_receipt",lastNativeReceipt?.let(::JSONObject) ?: JSONObject.NULL)
}
