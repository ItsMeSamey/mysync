package com.smallthingz.centeral.livefolder

import android.content.Context
import android.os.Looper
import android.system.Os
import android.system.OsConstants
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.NoSuchFileException
import java.nio.file.Path
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.BasicFileAttributes
import org.json.JSONObject

internal enum class SafCopyColdStatus { Pending, Observed, Failed }
internal enum class SafCopyColdKind { Requester, Copy }
internal enum class SafCopyColdReason { Unsettled, Malformed, Unreadable, UncertainWrite, UnsupportedEntry, InventoryLimit }
internal enum class SafCopyColdScope { Inventory, Root, Entry, Record }
internal enum class SafCopyColdStage { Startup, RootAttributes, Enumeration, EntryAttributes, PendingAttributes,
    RecordAttributes, RecordOpen, RecordRead, RecordClose, RecordStability, Decode, Schema, Binding }
internal enum class SafCopyColdFailure { Missing, AccessDenied, Io, SecurityRefused, UnsupportedOperation,
    InvalidShape, Changed, InvalidJson, UnsupportedSchema, InvalidSchema, InvalidBinding, Limit, Unexpected }
internal data class SafCopyColdDiagnostic(val scope: SafCopyColdScope, val stage: SafCopyColdStage, val failure: SafCopyColdFailure)
internal data class SafCopyColdDebt(val kind: SafCopyColdKind, val operationId: String?, val reason: SafCopyColdReason,
    val diagnostic: SafCopyColdDiagnostic? = null)
private class ColdInspectionFailure(val category: SafCopyColdFailure) : Exception()

/** Classification contains no exception message, path, identifier or record value. */
internal fun coldInspectionDiagnostic(scope: SafCopyColdScope, stage: SafCopyColdStage, failure: Exception): SafCopyColdDiagnostic {
    // DirectoryStream wraps iteration I/O failures in this specific API-defined wrapper.
    val actual = if (stage == SafCopyColdStage.Enumeration && failure is java.nio.file.DirectoryIteratorException)
        failure.cause ?: failure else failure
    val category = when (actual) {
        is ColdInspectionFailure -> actual.category
        is java.nio.file.NoSuchFileException -> SafCopyColdFailure.Missing
        is java.nio.file.AccessDeniedException -> SafCopyColdFailure.AccessDenied
        is SecurityException -> SafCopyColdFailure.SecurityRefused
        is java.io.IOException -> SafCopyColdFailure.Io
        is UnsupportedOperationException -> SafCopyColdFailure.UnsupportedOperation
        else -> when (stage) {
            SafCopyColdStage.Decode -> if (actual is org.json.JSONException) SafCopyColdFailure.InvalidJson else SafCopyColdFailure.Unexpected
            SafCopyColdStage.Schema -> if (actual is org.json.JSONException || actual is IllegalArgumentException || actual is IllegalStateException)
                SafCopyColdFailure.InvalidSchema else SafCopyColdFailure.Unexpected
            SafCopyColdStage.Binding -> if (actual is org.json.JSONException || actual is IllegalArgumentException || actual is IllegalStateException)
                SafCopyColdFailure.InvalidBinding else SafCopyColdFailure.Unexpected
            else -> SafCopyColdFailure.Unexpected
        }
    }
    return SafCopyColdDiagnostic(scope, stage, category)
}
internal fun coldInspectionDebt(kind: SafCopyColdKind, operationId: String?, scope: SafCopyColdScope,
    stage: SafCopyColdStage, failure: Exception): SafCopyColdDebt {
    val unreadable = failure is java.io.IOException || failure is SecurityException || failure is UnsupportedOperationException
    val diagnostic = coldInspectionDiagnostic(scope, stage, failure)
    val reason = if (unreadable) SafCopyColdReason.Unreadable else if (diagnostic.failure == SafCopyColdFailure.Limit)
        SafCopyColdReason.InventoryLimit else SafCopyColdReason.Malformed
    return SafCopyColdDebt(kind, operationId, reason, diagnostic)
}
internal fun coldStartupFailure(failure: Exception) = SafCopyColdInventory(SafCopyColdStatus.Failed,
    listOf(SafCopyColdDebt(SafCopyColdKind.Requester, null, SafCopyColdReason.Unreadable,
        coldInspectionDiagnostic(SafCopyColdScope.Inventory, SafCopyColdStage.Startup, failure))), 0)
internal data class SafCopyColdInventory(val status: SafCopyColdStatus, val entries: List<SafCopyColdDebt>, val settledHistoricalRecords: Int) {
    val admissionBlocked: Boolean get() = status != SafCopyColdStatus.Observed || entries.isNotEmpty()
}

/** One application-owned baseline, observed before normal requester factories publish journals.
 * Construction does no I/O. Debt is retained, not rescanned or used as a new Draft admission rule. */
internal class SafCopyInitialInventory(private val context: Context) {
    private data class Root(val path: String, val device: Long, val inode: Long)
    private var root: Root? = null
    private var observed: SafCopyColdInventory? = null
    private var failure: Exception? = null

    private fun currentRoot(): Root {
        val path = context.noBackupFilesDir.toPath().toAbsolutePath().normalize().toString()
        val attributes = Os.lstat(path)
        check(OsConstants.S_ISDIR(attributes.st_mode)) { "Original private inventory root is not a directory" }
        return Root(path, attributes.st_dev, attributes.st_ino)
    }

    @Synchronized fun read(): SafCopyColdInventory {
        check(Looper.myLooper() != Looper.getMainLooper())
        failure?.let { throw it }
        try {
            val current = currentRoot()
            root?.let { check(it == current) { "Original private inventory root changed" } }
            observed?.let { return it }
            root = current
            val initial = try { SafCopyColdInventoryReader.read(context) }
                catch (error: Exception) { coldStartupFailure(error) }
            check(currentRoot() == current) { "Original private inventory root changed during inspection" }
            observed = initial
            return initial
        } catch (error: Exception) {
            failure = error
            throw error
        }
    }

    /** Both normal requester factories retain their facade before entering this ordering boundary. */
    fun initializeRequester(journal: SafRequesterJournal, requireCurrent: () -> Unit) {
        requireCurrent()
        read()
        requireCurrent()
        journal.initialize()
    }
}

/** Read-only startup metadata inventory. No URI, payload, permission, native owner, lock, or
 * recovery action is opened. Historical closure is not current remote-worker verification. */
internal object SafCopyColdInventoryReader {
    private data class HistoricalRequester(val owner: SafExportOwner, val target: FolderRequesterTarget?, val noNative: Boolean)
    fun read(context: Context): SafCopyColdInventory {
        check(Looper.myLooper() != Looper.getMainLooper())
        val debts = mutableListOf<SafCopyColdDebt>()
        val requesters = mutableMapOf<String, HistoricalRequester>()
        var settled = 0
        var failed = false
        var totalBytes = 0L
        var scope = SafCopyColdScope.Inventory
        var stage = SafCopyColdStage.Startup
        fun requireInspection(value: Boolean, category: SafCopyColdFailure) {
            if (!value) throw ColdInspectionFailure(category)
        }
        fun metadata(path: Path, limit: Int): JSONObject {
            scope = SafCopyColdScope.Record; stage = SafCopyColdStage.RecordAttributes
            val before = attributes(path)
            requireInspection(before.isRegularFile && !before.isSymbolicLink && before.size() in 1..limit.toLong(), SafCopyColdFailure.InvalidShape)
            totalBytes += before.size()
            requireInspection(totalBytes <= 16L * 1024 * 1024, SafCopyColdFailure.Limit)
            stage = SafCopyColdStage.RecordOpen
            val bytes = Files.newInputStream(path, StandardOpenOption.READ, LinkOption.NOFOLLOW_LINKS).use { input ->
                stage = SafCopyColdStage.RecordRead
                val output = java.io.ByteArrayOutputStream()
                val buffer = ByteArray(4096)
                while (true) {
                    val count = input.read(buffer)
                    if (count < 0) break
                    requireInspection(count > 0 && output.size() + count <= limit, SafCopyColdFailure.InvalidShape)
                    output.write(buffer, 0, count)
                }
                output.toByteArray().also {
                    requireInspection(it.size.toLong() == before.size(), SafCopyColdFailure.Changed)
                    stage = SafCopyColdStage.RecordClose
                }
            }
            stage = SafCopyColdStage.RecordStability
            val after = attributes(path)
            requireInspection(after.fileKey() == before.fileKey() && after.size() == before.size() && after.lastModifiedTime() == before.lastModifiedTime(), SafCopyColdFailure.Changed)
            stage = SafCopyColdStage.Decode
            return JSONObject(bytes.toString(Charsets.UTF_8))
        }
        fun scan(kind: SafCopyColdKind, rootName: String, consume: (String, JSONObject) -> Boolean) {
            scope = SafCopyColdScope.Root; stage = SafCopyColdStage.RootAttributes
            val root = context.noBackupFilesDir.toPath().resolve(rootName)
            val rootAttributes = try { attributes(root) } catch (_: NoSuchFileException) { return }
            catch (failure: Exception) { failed = true; debts += SafCopyColdDebt(kind, null, SafCopyColdReason.Unreadable,
                coldInspectionDiagnostic(scope, stage, failure)); return }
            if (!rootAttributes.isDirectory || rootAttributes.isSymbolicLink) {
                failed = true; debts += SafCopyColdDebt(kind, null, SafCopyColdReason.UnsupportedEntry,
                    SafCopyColdDiagnostic(scope, stage, SafCopyColdFailure.InvalidShape)); return
            }
            try {
                stage = SafCopyColdStage.Enumeration
                Files.newDirectoryStream(root).use { stream ->
                    var count = 0
                    for (entry in stream) {
                        if (++count > 4096 || totalBytes > 16L * 1024 * 1024) {
                            failed = true; debts += SafCopyColdDebt(kind, null, SafCopyColdReason.InventoryLimit,
                                SafCopyColdDiagnostic(SafCopyColdScope.Root, SafCopyColdStage.Enumeration, SafCopyColdFailure.Limit)); break
                        }
                        val rawName = entry.fileName.toString()
                        val id = rawName.takeIf { it.matches(Regex("[0-9a-f]{32}")) }
                        try {
                            scope = SafCopyColdScope.Entry; stage = SafCopyColdStage.EntryAttributes
                            val info = attributes(entry)
                            if (id == null || !info.isDirectory || info.isSymbolicLink) {
                                debts += SafCopyColdDebt(kind, id, SafCopyColdReason.UnsupportedEntry,
                                    SafCopyColdDiagnostic(scope, stage, SafCopyColdFailure.InvalidShape)); continue
                            }
                            stage = SafCopyColdStage.PendingAttributes
                            val temporary = try { attributes(entry.resolve("receipt.next")); true } catch (_: NoSuchFileException) { false }
                            if (temporary) { debts += SafCopyColdDebt(kind, id, SafCopyColdReason.UncertainWrite); continue }
                            val receipt = metadata(entry.resolve("receipt.json"), if (kind == SafCopyColdKind.Requester) 65536 else 32768)
                            stage = SafCopyColdStage.Schema
                            val version = receipt.integer(if (kind == SafCopyColdKind.Requester) "version" else "schema")
                            requireInspection(version > 0, SafCopyColdFailure.InvalidSchema)
                            requireInspection(version == 1L, SafCopyColdFailure.UnsupportedSchema)
                            stage = SafCopyColdStage.Binding
                            if (consume(id, receipt)) settled++ else debts += SafCopyColdDebt(kind, id, SafCopyColdReason.Unsettled)
                        } catch (failure: Exception) {
                            val debt = coldInspectionDebt(kind, id, scope, stage, failure)
                            if (debt.reason == SafCopyColdReason.Unreadable) failed = true
                            debts += debt
                        } finally { scope = SafCopyColdScope.Root; stage = SafCopyColdStage.Enumeration }
                    }
                }
            } catch (failure: Exception) { failed = true; debts += SafCopyColdDebt(kind, null, SafCopyColdReason.Unreadable,
                coldInspectionDiagnostic(SafCopyColdScope.Root, SafCopyColdStage.Enumeration, failure)) }
        }
        scan(SafCopyColdKind.Requester, "shared-folders-requesters-v1") { id, record ->
            val binding = record.getJSONObject("binding")
            binding.exact("owner", "target", "operation")
            val owner = SafExportOwner.parse(binding.getJSONObject("owner"))
            check(owner.nonce == id && owner.app == SHARED_FOLDERS_APP)
            val operation = binding.getJSONObject("operation")
            operation.exact("namespace", "sequence")
            check(operation.text("namespace") == id && operation.integer("sequence") == 1L)
            val target = if (binding.isNull("target")) null else target(binding.getJSONObject("target"))
            val phase = record.text("phase")
            val noNative = phase == "no_native_effect"
            val historical = record.has("pending") && record.isNull("pending") &&
                (phase == "settled" && record.get("local_session_closed") == true && record.get("operation_retired") == true ||
                    noNative && record.get("local_session_closed") == false && record.get("operation_retired") == false)
            if (historical) requesters[id] = HistoricalRequester(owner, target, noNative)
            historical
        }
        scan(SafCopyColdKind.Copy, "live-folder-copy") { id, record ->
            check(record.text("phase") in setOf("picker_pending", "picker_cancelled", "result_received", "grant_pending", "selected",
                "open_pending", "receiving", "source_verified", "write_pending", "output_closed", "readback_verified",
                "output_closed_unverified", "interrupted", "worker_joined", "source_settlement_pending", "source_settled"))
            val binding = record.getJSONObject("binding")
            binding.exact("owner", "peer_account", "peer_device", "resource", "session", "export_id", "export_revision", "item", "operation")
            val owner = SafExportOwner.parse(binding.getJSONObject("owner"))
            val resource = SafExportResource.parse(binding.getJSONObject("resource"))
            val copy = SafCopyBinding(owner, binding.text("peer_account"), binding.text("peer_device"), resource,
                binding.text("session"), binding.text("export_id"), binding.integer("export_revision"), binding.text("item"), binding.text("operation"))
            check(copy.operation == id && owner.nonce == id && owner.app == SHARED_FOLDERS_APP)
            val historical = requesters[id]
            val marker = record.opt("process_cleanup_complete") as? JSONObject
            if (historical == null || marker == null) false else {
                marker.exact("requester_nonce", "native_owner_absent", "copy_worker_absent", "worker_joined", "descriptor_close_debt", "worker_ownership_retired", "foreground_released")
                check(marker.text("requester_nonce") == id && marker.get("native_owner_absent") == historical.noNative)
                val target = FolderRequesterTarget(copy.peerAccount, copy.peerDevice, copy.resource, copy.exportId, copy.exportRevision)
                check(historical.owner == owner && historical.target == target)
                val joinedOrAbsent = if (marker.get("copy_worker_absent") == true) {
                    marker.get("worker_joined") == false && !flag(record, "open_entered") && !flag(record, "worker_joined")
                } else marker.get("copy_worker_absent") == false && marker.get("worker_joined") == true &&
                    flag(record, "worker_joined") && record.integer("descriptor_close_debt") == 0L
                joinedOrAbsent && marker.integer("descriptor_close_debt") == 0L &&
                    marker.get("worker_ownership_retired") == true && marker.get("foreground_released") == true
            }
        }
        return SafCopyColdInventory(if (failed) SafCopyColdStatus.Failed else SafCopyColdStatus.Observed, debts.toList(), settled)
    }
    private fun attributes(path: Path): BasicFileAttributes = Files.readAttributes(path, BasicFileAttributes::class.java, LinkOption.NOFOLLOW_LINKS)
    private fun flag(value: JSONObject, key: String): Boolean {
        if (!value.has(key)) return false
        return (value.get(key) as? Boolean) ?: error("Invalid historical flag")
    }
    private fun target(value: JSONObject): FolderRequesterTarget {
        value.exact("peer_account", "peer_device", "resource", "export_id", "export_revision")
        return FolderRequesterTarget(value.text("peer_account"), value.text("peer_device"),
            SafExportResource.parse(value.getJSONObject("resource")), value.text("export_id"), value.integer("export_revision"))
    }
}
