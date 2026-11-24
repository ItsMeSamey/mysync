package com.smallthingz.centeral.livefolder

import android.content.Context
import android.os.Looper
import android.system.Os
import com.smallthingz.centeral.transfer.transferPrivateRoot
import com.smallthingz.centeral.transfer.syncPrivateDirectory
import com.smallthingz.centeral.network.sameJson
import java.io.File
import java.io.FileOutputStream
import java.nio.channels.FileChannel
import java.nio.channels.FileLock
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.NoSuchFileException
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.BasicFileAttributes
import org.json.JSONObject

/** Durable local intent before source/picker/native admission. Unknown writes poison this owner;
 * no overwrite, reconstructed session, source reopen, or mutation replay is a recovery action. */
internal class SafUploadProcessJournal(private val context: Context, val owner: SafExportOwner,
    val target: FolderRequesterTarget) {
    private val root by lazy { File(transferPrivateRoot(context), ROOT) }
    private val directory by lazy { File(root, owner.nonce) }
    private var channel: FileChannel? = null
    private var held: FileLock? = null
    private var state: JSONObject? = null
    private var uncertain = false
    private var closed = false
    private var directoryKey: Any? = null
    @Synchronized fun initialize() {
        check(state == null && channel == null && !uncertain && !closed)
        if (!root.exists()) { check(root.mkdir()); syncPrivateDirectory(root.parentFile!!) }
        check(root.isDirectory && !Files.isSymbolicLink(root.toPath()))
        check(!directory.exists()); Files.createDirectory(directory.toPath()); syncPrivateDirectory(root)
        directoryKey = Files.readAttributes(directory.toPath(), BasicFileAttributes::class.java, LinkOption.NOFOLLOW_LINKS).fileKey()
        channel = FileChannel.open(File(directory, "owner.lock").toPath(), StandardOpenOption.CREATE_NEW, StandardOpenOption.WRITE)
        held = checkNotNull(channel!!.tryLock())
        save(JSONObject().put("version", 1).put("owner", owner.json()).put("target", target.json())
            .put("phase", "prepared").put("session", JSONObject.NULL).put("pending", JSONObject.NULL)
            .put("remote_operation", JSONObject.NULL).put("intent", JSONObject.NULL).put("receipt", JSONObject.NULL)
            .put("remote_not_admitted", false).put("receipt_forgotten", false).put("cleanup_complete", false)
            .put("source_storage", "anonymous_stage_v1").put("local_source_retired", true))
    }
    @Synchronized fun healthy() = state != null && !uncertain && !closed && held?.isValid == true
    @Synchronized fun snapshot(): JSONObject? = state?.let { JSONObject(it.toString()) }
    @Synchronized fun record(phase: String, update: (JSONObject) -> Unit = {}) {
        val next = JSONObject(checkNotNull(state).toString()).put("phase", phase); update(next); save(next)
    }
    fun stageJournal(claim: SafUploadSourceClaim): SafUploadStageJournal = object : SafUploadStageJournal {
        override val claim = claim
        override val directory: File get() = this@SafUploadProcessJournal.directory
        override fun checkHeld() = checkStageOwner(claim)
        override fun creating(leaf: String, maxBytes: Long) = synchronized(this@SafUploadProcessJournal) {
            checkStageOwner(claim);require(leaf=="source-stage-${claim.pickerId}.tmp" && maxBytes in 0..SAF_UPLOAD_MAX_BYTES.toLong())
            check(state?.has("source_stage") != true)
            record("source_stage_creating") { it.put("local_source_retired",false).put("source_stage",JSONObject()
                .put("picker_id",claim.pickerId).put("leaf",leaf).put("max_bytes",maxBytes).put("detached",false).put("disposed",false)) }
        }
        override fun detached() = synchronized(this@SafUploadProcessJournal) {
            checkStageOwner(claim)
            record("source_stage_detached") { it.getJSONObject("source_stage").put("detached",true) }
        }
        override fun disposed() = synchronized(this@SafUploadProcessJournal) {
            checkStageOwner(claim)
            record("source_stage_disposed") { it.put("local_source_retired",true)
                it.optJSONObject("source_stage")?.put("disposed",true) }
        }
    }
    @Synchronized private fun checkStageOwner(claim: SafUploadSourceClaim) {
        check(!closed && held?.isValid==true && claim.owner==owner && claim.target==target)
        val j=checkNotNull(state);check(j.text("session")==claim.session)
        val picker=j.getJSONObject("picker");check(picker.text("picker_id")==claim.pickerId && picker.getJSONObject("owner").sameJson(owner.json()))
        val attrs=Files.readAttributes(directory.toPath(),BasicFileAttributes::class.java,LinkOption.NOFOLLOW_LINKS)
        check(attrs.isDirectory && !attrs.isSymbolicLink && directoryKey!=null && attrs.fileKey()==directoryKey)
    }
    private fun save(next: JSONObject) {
        check(!uncertain && !closed && held?.isValid == true)
        val bytes = next.toString().toByteArray(Charsets.UTF_8); check(bytes.size <= 65536)
        val pending = File(directory, "receipt.next"); check(!Files.isSymbolicLink(pending.toPath()))
        uncertain = true
        FileOutputStream(pending).use { it.write(bytes); it.fd.sync() }
        Os.rename(pending.path, File(directory, "receipt.json").path); syncPrivateDirectory(directory)
        state = next; uncertain = false
    }
    @Synchronized fun finish(closure: FolderRequesterClosure, nativeRetained: Boolean, sourceAbsent: Boolean, sourceJoined: Boolean,
        foregroundReleased: Boolean, remoteClear: Boolean, localSourceRetired: Boolean = sourceAbsent || sourceJoined) {
        if (closed) return
        check(healthy() && foregroundReleased && remoteClear && (sourceAbsent || sourceJoined) && localSourceRetired)
        check(state?.opt("local_source_retired")==true)
        check(nativeRetained || closure.nativeOwnerAbsent)
        check(closure.nativeTaskJoined && closure.journalSettled &&
            (closure.nativeOwnerAbsent || closure.localSessionClosed && closure.durableOperationRetired))
        record("settled") {
            it.put("pending", JSONObject.NULL).put("cleanup_complete", true)
                .put("source_absent", sourceAbsent).put("source_joined", sourceJoined).put("local_source_retired",localSourceRetired)
                .put("foreground_released", true).put("native_retained", nativeRetained).put("native_owner_absent", closure.nativeOwnerAbsent)
                .put("native_task_joined", closure.nativeTaskJoined).put("native_journal_settled", closure.journalSettled)
                .put("local_session_closed", closure.localSessionClosed).put("operation_retired", closure.durableOperationRetired)
        }
        held?.release(); held = null; channel?.close(); channel = null; closed = true
    }
    @Synchronized fun settled() = closed && !uncertain && state?.opt("cleanup_complete") == true

    companion object {
        const val ROOT = "shared-folders-upload-process-v1"
        /** Inventory only. No lock/native/source/payload access, deletion or replay. */
        fun inventory(context: Context): SafUploadColdInventory {
            check(Looper.myLooper() != Looper.getMainLooper())
            fun attrs(path: java.nio.file.Path) = Files.readAttributes(path, BasicFileAttributes::class.java, LinkOption.NOFOLLOW_LINKS)
            val debts = mutableListOf<String>(); var unknown = 0; var total = 0L
            val records = mutableMapOf<String, JSONObject>()
            val natives = mutableMapOf<String, JSONObject>()
            fun metadata(path: java.nio.file.Path): JSONObject {
                val before = attrs(path); check(before.isRegularFile && !before.isSymbolicLink && before.size() in 1..65536)
                total += before.size(); check(total <= 16L * 1024 * 1024)
                val bytes = Files.newInputStream(path, StandardOpenOption.READ, LinkOption.NOFOLLOW_LINKS).use { input ->
                    val out = java.io.ByteArrayOutputStream(); val buffer = ByteArray(4096)
                    while (true) { val n = input.read(buffer); if (n < 0) break
                        check(n > 0 && out.size() + n <= 65536); out.write(buffer, 0, n) }
                    out.toByteArray()
                }
                val after = attrs(path)
                check(before.fileKey() == after.fileKey() && before.size() == bytes.size.toLong() && after.size() == before.size() && before.lastModifiedTime() == after.lastModifiedTime())
                return JSONObject(bytes.toString(Charsets.UTF_8))
            }
            try {
                val privateRoot = transferPrivateRoot(context)
                val root = File(privateRoot, ROOT).toPath()
                fun scan(directoryRoot: java.nio.file.Path, into: MutableMap<String, JSONObject>) {
                val info = try { attrs(directoryRoot) } catch (_: NoSuchFileException) { return }
                check(info.isDirectory && !info.isSymbolicLink)
                Files.newDirectoryStream(directoryRoot).use { rows ->
                    var count = 0
                    for (directory in rows) {
                        if (++count > 4096) { unknown++; break }
                        val id = directory.fileName.toString()
                        try {
                            require(id.matches(Regex("[0-9a-f]{32}")))
                            val di = attrs(directory); check(di.isDirectory && !di.isSymbolicLink)
                            val nextExists = try { attrs(directory.resolve("receipt.next")); true } catch (_: NoSuchFileException) { false }
                            check(!nextExists)
                            Files.newDirectoryStream(directory).use { contents ->
                                var children=0
                                for(child in contents) { check(++children<=2 && child.fileName.toString() in setOf("owner.lock","receipt.json")) }
                            }
                            into[id] = metadata(directory.resolve("receipt.json"))
                        } catch (_: Exception) { if (id.matches(Regex("[0-9a-f]{32}"))) debts += id else unknown++ }
                    }
                }
                }
                scan(root, records)
                scan(File(privateRoot, "shared-folders-upload-native-v1").toPath(), natives)
                for ((id, record) in records) {
                    if (!runCatching { historicallySettled(id, record) && nativeMatches(record, natives[id]) }.getOrDefault(false)) debts += id
                }
                debts += natives.keys.filter { it !in records }
                return SafUploadColdInventory(SafUploadInventoryStatus.Observed, debts.distinct(), unknown, SafUploadSessionAllocator.inventory(context))
            } catch (_: Exception) { return SafUploadColdInventory(SafUploadInventoryStatus.Failed, debts, unknown + 1) }
        }
        internal fun nativeMatches(process: JSONObject, native: JSONObject?): Boolean {
            val retained = process.get("native_retained") as? Boolean ?: return false
            if (!retained) return native == null && process.opt("native_owner_absent") == true
            if (native == null || native.integer("version") != 1L || !native.has("pending") || !native.isNull("pending")) return false
            val binding = native.getJSONObject("binding"); binding.exact("capture_serial", "owner", "target", "operation")
            require(binding.integer("capture_serial") > 0)
            if (!binding.getJSONObject("owner").sameJson(process.getJSONObject("owner")) || !binding.getJSONObject("target").sameJson(process.getJSONObject("target"))) return false
            val profile=if(process.has("upload_profile")) SafUploadProfile.parse(process.getJSONObject("upload_profile")) else SafUploadProfile.Legacy
            val nativeProfile=if(native.has("upload_profile")) SafUploadProfile.parse(native.getJSONObject("upload_profile")) else SafUploadProfile.Legacy
            if(profile!=nativeProfile)return false
            if(process.has("upload_profile") && !profile.limits().sameJson(process.getJSONObject("upload_limits")))return false
            if(native.has("upload_profile") && !profile.limits().sameJson(native.getJSONObject("upload_limits")))return false
            val operation = binding.getJSONObject("operation"); operation.exact("namespace", "sequence")
            require(operation.text("namespace").matches(Regex("[0-9a-f]{32}")) && operation.integer("sequence") > 0)
            return if (process.opt("native_owner_absent") == true) native.text("phase") == "no_native_effect"
                && native.opt("local_session_closed") == false && native.opt("operation_retired") == false
            else native.text("phase") == "settled" && native.opt("local_session_closed") == true && native.opt("operation_retired") == true && native.opt("native_release_recorded") == true
        }
        internal fun historicallySettled(id: String, j: JSONObject): Boolean {
            check(j.integer("version") == 1L)
            val owner = SafExportOwner.parse(j.getJSONObject("owner")); check(owner.nonce == id && owner.app == SHARED_FOLDERS_APP)
            val target = j.getJSONObject("target"); target.exact("peer_account", "peer_device", "resource", "export_id", "export_revision")
            FolderRequesterTarget(target.text("peer_account"), target.text("peer_device"), SafExportResource.parse(target.getJSONObject("resource")), target.text("export_id"), target.integer("export_revision"))
            if (j.text("phase") != "settled" || j.opt("cleanup_complete") != true || !j.has("pending") || !j.isNull("pending")) return false
            if(j.has("source_storage")) {
                check(j.text("source_storage")=="anonymous_stage_v1")
                if(j.opt("local_source_retired")!=true)return false
                j.optJSONObject("source_stage")?.let { stage ->
                    stage.exact("picker_id","leaf","max_bytes","detached","disposed")
                    check(copyId(stage.text("picker_id")) && stage.text("leaf")=="source-stage-${stage.text("picker_id")}.tmp")
                    check(stage.integer("max_bytes") in 0..SAF_UPLOAD_MAX_BYTES.toLong() && stage.opt("disposed")==true)
                }
            }
            val source = j.opt("source_absent") == true && j.opt("source_joined") == false || j.opt("source_absent") == false && j.opt("source_joined") == true
            val native = j.opt("native_task_joined") == true && j.opt("native_journal_settled") == true &&
                (j.opt("native_owner_absent") == true || j.opt("local_session_closed") == true && j.opt("operation_retired") == true)
            if (!source || !native || j.opt("foreground_released") != true) return false
            if (j.isNull("remote_operation")) return j.isNull("intent") && j.isNull("receipt")
            val operation = j.integer("remote_operation"); val intent = SafUploadIntent.parse(j.getJSONObject("intent"))
            val profile=if(j.has("upload_profile")) SafUploadProfile.parse(j.getJSONObject("upload_profile")) else SafUploadProfile.Legacy
            check(intent.size<=profile.maxFileBytes)
            if (j.has("local_begin_not_entered")) {
                val proof = j.getJSONObject("local_begin_not_entered")
                proof.exact("request_id", "next_request_id", "intent")
                return operation > 0 && proof.integer("request_id") == operation && proof.integer("next_request_id") == operation &&
                    SafUploadIntent.parse(proof.getJSONObject("intent")) == intent && j.isNull("receipt") &&
                    j.opt("remote_not_admitted") == false && j.opt("receipt_forgotten") == false
            }
            if (j.opt("remote_not_admitted") == true) return operation > 0 && j.isNull("receipt")
            val receipt = SafUploadReceipt.parse(j.getJSONObject("receipt"))
            return receipt.operation == operation && receipt.intent == intent && receipt.terminal && j.opt("receipt_forgotten") == true
        }
    }
}
