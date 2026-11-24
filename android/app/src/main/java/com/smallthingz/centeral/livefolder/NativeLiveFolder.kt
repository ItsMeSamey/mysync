package com.smallthingz.centeral.livefolder

import com.smallthingz.centeral.network.sameJson

import com.smallthingz.centeral.RustBridge
import com.smallthingz.centeral.managedsync.ValidatedSafRoot
import com.smallthingz.centeral.managedsync.SafRootAccess
import android.provider.DocumentsContract
import android.net.Uri
import org.json.JSONObject

internal interface LiveFolderNativeCalls {
    fun open(binding: String): String
    fun invoke(invocation: String): String
    fun requestHostStop(binding: String): String = throw UnsupportedOperationException("Host Stop requires the concrete original JNI owner")
}
internal object LiveFolderJniCalls : LiveFolderNativeCalls {
    override fun open(binding: String) = RustBridge.nativeLiveFolderOpen(binding)
    override fun invoke(invocation: String) = RustBridge.nativeLiveFolderInvoke(invocation)
    override fun requestHostStop(binding: String) = RustBridge.nativeLiveFolderHostStop(binding)
}
internal class FolderNativeUncertain(val original: NativeLiveFolder, cause: Throwable) :
    IllegalStateException("Original shared-folder native command needs reconciliation", cause)
internal class FolderNativeRefused(message: String) : IllegalStateException(message)
internal sealed interface FolderNativeRetirement {
    data class Acknowledged(val exportId: String, val revision: Long, val session: String, val through: Long) : FolderNativeRetirement
    data class EpochRetired(val exportId: String, val revision: Long) : FolderNativeRetirement
}

/** Original Provider owner and exact command sequence. No lookup/rebind after opening.
 * Every exception before a checked reply retains the original invocation; never auto-retry it. */
internal class NativeLiveFolder private constructor(val binding: SafExportOwner, private val calls: LiveFolderNativeCalls) {
    @Volatile private var instance: String? = null
    private var opened = false
    private var nextSequence = 1L
    @Volatile private var pending: String? = null
    private var released = false
    private var completedClosure: FolderNativeClosure? = null
    private var expectedIdentity: String? = null
    private val originalTickets = linkedMapOf<String, String>()
    private var policyPreview: FolderPolicyPreview? = null
    val providerInstance: String get() = checkNotNull(instance)
    companion object {
        fun open(binding: SafExportOwner, calls: LiveFolderNativeCalls = LiveFolderJniCalls,
            retain: (NativeLiveFolder) -> Unit): NativeLiveFolder {
            val owner = NativeLiveFolder(binding, calls)
            retain(owner) // Retain before the native effect, including an uncertain open reply.
            owner.reconcileOpen()
            return owner
        }
    }
    @Synchronized fun reconcileOpen() {
        check(pending == null && !released)
        try {
            val reply = JSONObject(calls.open(binding.json().toString()))
            reply.exact("binding", "provider_instance", "closed")
            check(SafExportOwner.parse(reply.getJSONObject("binding")) == binding)
            val value = reply.text("provider_instance")
            check(value.isNotBlank() && value.length <= 256 && (instance == null || instance == value))
            check(!reply.getBoolean("closed")) { "Original native owner already stopped" }
            instance = value
            opened = true
        } catch (failure: Throwable) { throw FolderNativeUncertain(this, failure) }
    }
    fun pendingInvocation(): String? = pending
    @Synchronized fun ensureOriginalOpenForCleanup() { if (!opened) reconcileOpen() }
    @Synchronized fun reconcileRelease() {
        val action = JSONObject(checkNotNull(pending)).getJSONObject("action")
        action.exact("command");check(action.text("command") == "release")
        val value = reconcile();value.exact("released", "provider_outputs_sessions_joined")
        check(value.getBoolean("released"));released = true
    }
    @Synchronized private fun command(action: JSONObject): JSONObject {
        check(opened && !released && pending == null && nextSequence < Long.MAX_VALUE)
        pending = JSONObject().put("binding", binding.json()).put("sequence", nextSequence).put("action", action).toString()
        return reconcile()
    }
    @Synchronized fun reconcile(): JSONObject {
        val original = checkNotNull(pending)
        val data: JSONObject
        val ok: Boolean
        val message: String?
        try {
            val reply = JSONObject(calls.invoke(original))
            check(SafExportOwner.parse(reply.getJSONObject("binding")) == binding && reply.integer("sequence") == nextSequence &&
                reply.text("provider_instance") == providerInstance)
            ok = reply.getBoolean("ok")
            reply.exact(*if (ok) arrayOf("ok", "data", "binding", "sequence", "provider_instance") else arrayOf("ok", "error", "binding", "sequence", "provider_instance"))
            data = if (ok) reply.getJSONObject("data") else JSONObject()
            message = if (ok) null else reply.text("error")
            if (ok) validatePayload(JSONObject(original).getJSONObject("action"), data)
        } catch (failure: Throwable) { throw FolderNativeUncertain(this, failure) }
        pending = null
        nextSequence += 1
        if (!ok) throw FolderNativeRefused(checkNotNull(message))
        return data
    }
    /** Command-specific checks are part of accepting the original reply, before its invocation is
     * cleared. A malformed success cannot erase reconciliation authority after a native effect. */
    private fun validatePayload(action: JSONObject, value: JSONObject) {
        fun identity() { check(value.getJSONObject("identity").sameJson(JSONObject(checkNotNull(expectedIdentity)))) }
        fun ticket(): JSONObject {
            val item = value.getJSONObject("ticket")
            item.exact("id", "export_id", "export_revision", "session_id", "request_id", "operation",
                "admission", "next_sequence", "completed", "outputs", "provider_outputs_settled", "filesystem_workers")
            val expected = JSONObject(checkNotNull(expectedIdentity))
            check(item.text("export_id") == expected.text("id") && item.integer("export_revision") == expected.integer("revision"))
            check(item.text("id").matches(Regex("[A-Za-z0-9_-]{1,128}")) && item.integer("request_id") > 0)
            check(item.text("session_id").matches(Regex("[A-Za-z0-9_-]{1,128}")) && item.integer("next_sequence") > 0)
            check(item.text("admission") in setOf("open", "closed") && item.text("filesystem_workers") == "not_observed")
            item.getBoolean("completed");item.getBoolean("provider_outputs_settled");item.getJSONArray("outputs")
            if (action.has("ticket")) {
                check(item.text("id") == action.text("ticket"))
                val prior = JSONObject(checkNotNull(originalTickets[item.text("id")]))
                for (key in listOf("id", "export_id", "export_revision", "session_id", "request_id")) check(item.get(key) == prior.get(key))
                check(item.getJSONObject("operation").sameJson(prior.getJSONObject("operation")))
            }
            return item
        }
        when (action.text("command")) {
            "wait_host_events" -> { parseHostBatch(value,action.integer("after_sequence")) }
            "accept_session", "reject_session", "close_session" -> {
                val flag=when(action.text("command")){"accept_session"->"accepted";"reject_session"->"rejected";else->"closed"}
                value.exact("session",flag)
                val id=if(action.has("requested"))action.getJSONObject("requested").text("id") else action.text("session")
                check(value.text("session")==id && value.getBoolean(flag))
            }
            "prepare" -> { value.exact("identity", "reviewed", "audience");identity();check(value.getBoolean("reviewed"));FolderExportAudience.parse(value.getJSONObject("identity"),value.getJSONObject("audience")) }
            "review_policy" -> {
                value.exact("identity", "preview", "audience");identity()
                FolderPolicyPreview.parse(value.getJSONObject("identity"), value.getJSONObject("preview"))
                FolderExportAudience.parse(value.getJSONObject("identity"), value.getJSONObject("audience"))
            }
            "clear_policy_preview" -> {
                value.exact("identity", "audience");identity()
                FolderExportAudience.parse(value.getJSONObject("identity"), value.getJSONObject("audience"))
            }
            "get_policy", "apply_policy" -> {
                value.exact("identity", "policy");identity()
                FolderPolicyState.parse(value.getJSONObject("identity"), value.getJSONObject("policy"))
            }
            "preview_policy" -> {
                value.exact("identity", "preview");identity()
                FolderPolicyPreview.parse(value.getJSONObject("identity"), value.getJSONObject("preview"))
            }
            "approve" -> { value.exact("identity", "approved");identity();check(value.getBoolean("approved")) }
            "publish" -> { value.exact("identity","published","remote_notification_acknowledged");identity();check(value.getBoolean("published") && !value.getBoolean("remote_notification_acknowledged")) }
            "recover_approval" -> { value.exact("identity", "cleanup_only");identity();check(value.getBoolean("cleanup_only")) }
            "begin" -> {
                value.exact("ticket");val item = ticket()
                check(item.text("session_id") == action.text("session") && item.integer("request_id") == action.integer("request_id"))
                check(item.getJSONObject("operation").sameJson(action.getJSONObject("operation")))
                val prior = originalTickets[item.text("id")]
                check(prior == null || JSONObject(prior).sameJson(item))
                originalTickets[item.text("id")] = item.toString()
            }
            "admit_io", "watch_io" -> {
                val flag = if (action.text("command") == "admit_io") "io_admitted" else "io_current"
                value.exact("ticket", flag);ticket();check(value.getBoolean(flag))
            }
            "get", "close", "output" -> { value.exact("ticket");ticket() }
            "finish_io", "inspect_io", "join_output" -> {
                val flag = when (action.text("command")) { "finish_io" -> "platform_acknowledged";"inspect_io" -> "platform_io_retained";else -> "output_joined" }
                value.exact("ticket_id", flag);check(value.text("ticket_id") == action.text("ticket"))
                val observed = value.getBoolean(flag);if (flag != "platform_io_retained") check(observed)
            }
            "stop" -> { value.exact("admission_closed", "platform_io_pending");check(value.getBoolean("admission_closed") && value.integer("platform_io_pending") >= 0) }
            "stop_and_join", "stop_unapproved" -> {
                value.exact("identity", "provider_instance", "provider_outputs_sessions_joined", "kotlin_io_acknowledged", "approval_entered")
                identity();check(value.text("provider_instance") == providerInstance && value.getBoolean("provider_outputs_sessions_joined") && value.getBoolean("kotlin_io_acknowledged"))
                val entered = value.getBoolean("approval_entered")
                if (action.text("command") == "stop_unapproved") check(!entered)
            }
            "release" -> { value.exact("released", "provider_outputs_sessions_joined");check(value.getBoolean("released"));value.getBoolean("provider_outputs_sessions_joined") }
            "retire" -> {
                val expected = JSONObject(checkNotNull(expectedIdentity))
                when (value.text("outcome")) {
                    "acknowledged" -> {
                        value.exact("outcome", "record");val record = value.getJSONObject("record")
                        record.exact("export_id", "export_revision", "session_id", "through_request")
                        check(record.text("export_id") == expected.text("id") && record.integer("export_revision") == expected.integer("revision"))
                        check(record.text("session_id") == action.text("session") && record.integer("through_request") == action.integer("through"))
                        originalTickets.entries.removeAll { (_,raw) ->
                            val ticket=JSONObject(raw)
                            ticket.text("session_id")==record.text("session_id") && ticket.integer("request_id")<=record.integer("through_request")
                        }
                    }
                    "epoch_retired" -> {
                        value.exact("outcome", "export_id", "export_revision")
                        check(value.text("export_id") == expected.text("id") && value.integer("export_revision") == expected.integer("revision"))
                    }
                    else -> error("Unrecognized original retirement outcome")
                }
            }
            else -> error("Unrecognized original typed folder command")
        }
    }
    private fun checkedIdentity(value: JSONObject, row: SafExportRecord) {
        check(value.sameJson(row.identityJson())) { "Original native export identity changed" }
        check(row.owner == binding)
    }
    private fun parseHostBatch(value: JSONObject,after: Long): FolderHostBatch {
        value.exact("after_sequence","events","stopped")
        val next=value.integer("after_sequence");check(next>=after)
        val events=value.getJSONArray("events");check(events.length()<=128)
        if(value.getBoolean("stopped"))check(next==after && events.length()==0)
        val decoded=List(events.length()){index->
            val event=events.getJSONObject(index)
            fun session():String=event.text("session").also { check(it.matches(Regex("[A-Za-z0-9_-]{1,128}"))) }
            when(event.text("kind")){
                "requested"->{event.exact("kind","record");FolderHostEvent.Requested(FolderHostSession.fromNative(this,event.getJSONObject("record")))}
                "request"->{event.exact("kind","session","request_id","operation");val id=event.integer("request_id");check(id>0);FolderHostEvent.Request(session(),id,event.getJSONObject("operation"))}
                "acknowledged"->{event.exact("kind","session","through");val through=event.integer("through");check(through>0);FolderHostEvent.Acknowledged(session(),through)}
                "closed"->{event.exact("kind","session");FolderHostEvent.Closed(session())}
                "unsupported"->{event.exact("kind","session");FolderHostEvent.Unsupported(session())}
                else->error("Unknown original host event")
            }
        }
        return FolderHostBatch(next,decoded)
    }
    fun waitHostEvents(afterSequence: Long,limit: Int,timeoutMillis: Long): FolderHostBatch {
        require(afterSequence>=0 && limit in 1..32 && timeoutMillis in 1..1000)
        val value=command(JSONObject().put("command","wait_host_events").put("after_sequence",afterSequence).put("limit",limit).put("timeout_ms",timeoutMillis))
        val batch=parseHostBatch(value,afterSequence)
        if(value.getBoolean("stopped"))throw FolderHostStopped()
        return batch
    }
    fun acceptSession(session: FolderHostSession) {
        session.requireOriginal(this);command(JSONObject().put("command","accept_session").put("requested",session.record()))
    }
    fun rejectSession(session: FolderHostSession) {
        session.requireOriginal(this);command(JSONObject().put("command","reject_session").put("requested",session.record()))
    }
    fun closeSession(session: String) {
        require(session.matches(Regex("[A-Za-z0-9_-]{1,128}")))
        command(JSONObject().put("command","close_session").put("session",session))
    }
    /** Independent signal: must not wait on this object's command monitor while WaitEvents owns it. */
    fun requestHostStop() {
        val reply=JSONObject(calls.requestHostStop(binding.json().toString()))
        reply.exact("binding","provider_instance","admission_closed","join_claimed")
        check(SafExportOwner.parse(reply.getJSONObject("binding"))==binding && reply.text("provider_instance")==providerInstance)
        check(reply.getBoolean("admission_closed") && !reply.getBoolean("join_claimed"))
    }
    fun prepare(row: SafExportRecord, observed: ValidatedSafRoot? = null): FolderExportAudience {
        check(row.owner == binding && row.phase == SafExportPhase.Reserved)
        check(expectedIdentity == null)
        expectedIdentity = row.identityJson().toString()
        val action = JSONObject().put("command", "prepare").put("identity", row.identityJson())
        observed?.let {
            val selected = Uri.parse(row.tree)
            check(it.access == SafRootAccess.ReadOnly && selected.authority == it.identity.authority &&
                DocumentsContract.getTreeDocumentId(selected) == it.identity.documentId)
            check(DocumentsContract.getTreeDocumentId(it.treeUri) == it.identity.documentId &&
                DocumentsContract.getDocumentId(it.documentUri) == it.identity.documentId)
            // ManagedRootBackend supplies this only after the actual provider query and retained READ checks.
            action.put("policy_root", JSONObject().put("authority", it.identity.authority)
                .put("tree_document_id", it.identity.documentId).put("root_document_id", it.identity.documentId))
        }
        val value = command(action)
        value.exact("identity", "reviewed", "audience");checkedIdentity(value.getJSONObject("identity"), row);check(value.getBoolean("reviewed"))
        return FolderExportAudience.parse(value.getJSONObject("identity"),value.getJSONObject("audience"))
    }
    fun reviewPolicy(row: SafExportRecord, policy: FolderPolicy): Pair<FolderPolicyPreview, FolderExportAudience> {
        check(JSONObject(checkNotNull(expectedIdentity)).sameJson(row.identityJson()))
        val value = command(JSONObject().put("command", "review_policy").put("policy", policy.json()))
        return FolderPolicyPreview.parse(value.getJSONObject("identity"), value.getJSONObject("preview")) to
            FolderExportAudience.parse(value.getJSONObject("identity"), value.getJSONObject("audience"))
    }
    fun clearPolicyPreview(row: SafExportRecord): FolderExportAudience {
        check(JSONObject(checkNotNull(expectedIdentity)).sameJson(row.identityJson()))
        val value = command(JSONObject().put("command", "clear_policy_preview"))
        return FolderExportAudience.parse(value.getJSONObject("identity"), value.getJSONObject("audience"))
    }
    fun getPolicy(row: SafExportRecord): FolderPolicyState {
        check(JSONObject(checkNotNull(expectedIdentity)).sameJson(row.identityJson()));policyPreview = null
        val value = command(JSONObject().put("command", "get_policy"))
        return FolderPolicyState.parse(value.getJSONObject("identity"), value.getJSONObject("policy"))
    }
    fun previewPolicy(row: SafExportRecord, policy: FolderPolicy): FolderPolicyPreview {
        check(JSONObject(checkNotNull(expectedIdentity)).sameJson(row.identityJson()));policyPreview = null
        val value = command(JSONObject().put("command", "preview_policy").put("policy", policy.json()))
        return FolderPolicyPreview.parse(value.getJSONObject("identity"), value.getJSONObject("preview")).also { policyPreview = it }
    }
    fun applyPolicy(row: SafExportRecord, preview: FolderPolicyPreview): FolderPolicyState {
        check(JSONObject(checkNotNull(expectedIdentity)).sameJson(row.identityJson()) && policyPreview === preview)
        policyPreview = null // A failed or uncertain Apply cannot replay the review as a fresh action.
        val value = command(JSONObject().put("command", "apply_policy").put("update", preview.updateJson()))
        return FolderPolicyState.parse(value.getJSONObject("identity"), value.getJSONObject("policy"))
    }
    fun approve(row: SafExportRecord) {
        check(JSONObject(checkNotNull(expectedIdentity)).sameJson(row.identityJson()))
        val value = command(JSONObject().put("command", "approve"))
        value.exact("identity", "approved");checkedIdentity(value.getJSONObject("identity"), row);check(value.getBoolean("approved"))
    }
    fun publish(row: SafExportRecord) {
        check(JSONObject(checkNotNull(expectedIdentity)).sameJson(row.identityJson()))
        val value=command(JSONObject().put("command","publish"))
        value.exact("identity","published","remote_notification_acknowledged")
        checkedIdentity(value.getJSONObject("identity"),row)
        check(value.getBoolean("published") && !value.getBoolean("remote_notification_acknowledged"))
    }
    fun recoverApprovalForCleanup(row: SafExportRecord) {
        val value = command(JSONObject().put("command", "recover_approval"))
        value.exact("identity", "cleanup_only")
        checkedIdentity(value.getJSONObject("identity"), row)
        check(value.getBoolean("cleanup_only"))
    }
    fun begin(row: SafExportRecord, session: String, requestId: Long, operation: JSONObject): FolderNativeTicket {
        require(requestId > 0 && session.isNotBlank() && session.length <= 128)
        val value = command(JSONObject().put("command", "begin").put("session", session).put("request_id", requestId).put("operation", operation))
        value.exact("ticket")
        return FolderNativeTicket.parse(this, row, value.getJSONObject("ticket")).also {
            check(it.session == session && it.requestId == requestId && it.operation.sameJson(operation))
        }
    }
    private fun ticketCommand(kind: String, ticket: FolderNativeTicket): JSONObject {
        ticket.requireOriginal(this)
        return command(JSONObject().put("command", kind).put("ticket", ticket.id))
    }
    fun admit(ticket: FolderNativeTicket) {
        val value = ticketCommand("admit_io", ticket)
        value.exact("ticket", "io_admitted");ticket.check(value.getJSONObject("ticket"));check(value.getBoolean("io_admitted"))
    }
    fun requireCurrent(ticket: FolderNativeTicket) {
        val value = ticketCommand("watch_io", ticket)
        value.exact("ticket", "io_current");ticket.check(value.getJSONObject("ticket"));check(value.getBoolean("io_current"))
    }
    fun finishIo(ticket: FolderNativeTicket) {
        val value = ticketCommand("finish_io", ticket)
        value.exact("ticket_id", "platform_acknowledged");check(value.text("ticket_id") == ticket.id && value.getBoolean("platform_acknowledged"))
    }
    fun ioRetained(ticket: FolderNativeTicket): Boolean {
        val value = ticketCommand("inspect_io", ticket)
        value.exact("ticket_id", "platform_io_retained");check(value.text("ticket_id") == ticket.id)
        return value.getBoolean("platform_io_retained")
    }
    fun output(ticket: FolderNativeTicket, sequence: Long, result: JSONObject) {
        ticket.requireOriginal(this)
        val value = command(JSONObject().put("command", "output").put("ticket", ticket.id).put("sequence", sequence).put("result", result))
        value.exact("ticket");ticket.check(value.getJSONObject("ticket"))
    }
    fun close(ticket: FolderNativeTicket) { val value = ticketCommand("close", ticket);value.exact("ticket");ticket.check(value.getJSONObject("ticket")) }
    fun joinOutput(ticket: FolderNativeTicket) {
        val value = ticketCommand("join_output", ticket);value.exact("ticket_id", "output_joined")
        check(value.text("ticket_id") == ticket.id && value.getBoolean("output_joined"))
    }
    fun stop() {
        val value = command(JSONObject().put("command", "stop"));value.exact("admission_closed", "platform_io_pending")
        check(value.getBoolean("admission_closed") && value.integer("platform_io_pending") >= 0)
    }
    fun stopAndJoin(row: SafExportRecord): FolderNativeClosure {
        val value = command(JSONObject().put("command", "stop_and_join"))
        value.exact("identity", "provider_instance", "provider_outputs_sessions_joined", "kotlin_io_acknowledged", "approval_entered")
        checkedIdentity(value.getJSONObject("identity"), row)
        check(value.text("provider_instance") == providerInstance && value.getBoolean("provider_outputs_sessions_joined") && value.getBoolean("kotlin_io_acknowledged"))
        return FolderNativeClosure.joined(this, row, value.toString()).also { completedClosure = it }
    }
    fun stopUnapproved(row: SafExportRecord): FolderNativeClosure {
        check(row.owner == binding)
        val identity = row.identityJson()
        check(expectedIdentity == null || JSONObject(checkNotNull(expectedIdentity)).sameJson(identity))
        expectedIdentity = identity.toString()
        val value = command(JSONObject().put("command", "stop_unapproved").put("identity", identity))
        checkedIdentity(value.getJSONObject("identity"), row)
        check(!value.getBoolean("approval_entered"))
        return FolderNativeClosure.joined(this, row, value.toString()).also { completedClosure = it }
    }
    @Synchronized fun requireClosure(value: FolderNativeClosure) { check(completedClosure === value) }
    fun release() {
        val value = command(JSONObject().put("command", "release"));value.exact("released", "provider_outputs_sessions_joined")
        check(value.getBoolean("released"));released = true
    }
    fun retire(session: String, through: Long): FolderNativeRetirement {
        require(session.matches(Regex("[A-Za-z0-9_-]{1,128}")) && through > 0)
        val value = command(JSONObject().put("command", "retire").put("session", session).put("through", through))
        return if (value.text("outcome") == "acknowledged") {
            val record = value.getJSONObject("record")
            FolderNativeRetirement.Acknowledged(record.text("export_id"), record.integer("export_revision"), record.text("session_id"), record.integer("through_request"))
        } else FolderNativeRetirement.EpochRetired(value.text("export_id"), value.integer("export_revision"))
    }
}

/** Immutable original operation binding. The actual full native record is retained for diagnostics;
 * mutable admission/output status is never treated as platform worker closure. */
internal class FolderNativeTicket private constructor(private val owner: NativeLiveFolder,
    val export: SafExportRecord, val id: String, val session: String, val requestId: Long,
    private val operationText: String) {
    val operation: JSONObject get() = JSONObject(operationText)
    fun requireOriginal(value: NativeLiveFolder) { check(owner === value && value.binding == export.owner) }
    fun check(value: JSONObject) {
        check(value.text("id") == id && value.text("export_id") == export.id && value.integer("export_revision") == export.exportRevision &&
            value.text("session_id") == session && value.integer("request_id") == requestId && value.getJSONObject("operation").sameJson(operation))
    }
    companion object {
        fun parse(owner: NativeLiveFolder, row: SafExportRecord, value: JSONObject): FolderNativeTicket {
            check(row.owner == owner.binding)
            val result = FolderNativeTicket(owner, row, value.text("id"), value.text("session_id"), value.integer("request_id"), value.getJSONObject("operation").toString())
            check(result.id.isNotBlank() && result.id.length <= 128 && result.session.isNotBlank() && result.session.length <= 128 && result.requestId > 0)
            result.check(value)
            return result
        }
    }
}
internal class FolderNativeClosure private constructor(private val owner: NativeLiveFolder,
    private val row: SafExportRecord, private val receipt: String) {
    fun requireOriginal(value: NativeLiveFolder, expected: SafExportRecord) {
        value.requireClosure(this)
        val actual = JSONObject(receipt)
        check(owner === value && row.sameExport(expected) && expected.providerInstance == value.providerInstance)
        check(actual.text("provider_instance") == value.providerInstance && actual.getBoolean("provider_outputs_sessions_joined"))
    }
    companion object {
        // Only NativeLiveFolder.stopAndJoin calls this after the actual controller join receipt.
        internal fun joined(owner: NativeLiveFolder, row: SafExportRecord, receipt: String) = FolderNativeClosure(owner, row, receipt)
    }
}
