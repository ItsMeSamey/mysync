package com.smallthingz.centeral.managedsync

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.database.sqlite.SQLiteDatabase
import android.net.Uri
import android.provider.DocumentsContract
import com.smallthingz.centeralsync.NativeSyncRootReservations
import com.smallthingz.centeralsync.SyncFeatureHost
import com.smallthingz.centeralsync.SyncProviderTransport
import com.smallthingz.centeralsync.SyncRootReservationBackend
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import java.io.File
import java.io.FileOutputStream
import java.nio.channels.OverlappingFileLockException
import java.util.UUID
import java.util.concurrent.Callable
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = ManagedAttachmentStoreTest.Host::class,
    manifest = Config.NONE, packageName = "com.smallthingz.centeral.qa",
    shadows = [ManagedStoreDirectoryShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class ManagedAttachmentStoreTest {
    class Host : Application(), SyncFeatureHost {
        var ownedRoot: File? = null
        internal lateinit var roots: ManagedRootBackend
        override fun getNoBackupFilesDir(): File = ownedRoot ?: super.getNoBackupFilesDir()
        override val syncRootReservations: SyncRootReservationBackend get() = roots
        override val syncProviderTransport = SyncProviderTransport { _, _ -> error("No Provider request belongs in root storage") }
    }

    @Test fun lookupChecksTheRequestedIdentity() = fixture { f ->
        val row = pending()
        f.store.reserve(row)
        assertEquals(row, f.store.find(row.attachmentId))
        val other = "e".repeat(32)
        assertNull(f.store.find(other))
        f.database(SQLiteDatabase.OPEN_READWRITE) { db ->
            db.execSQL("UPDATE attachments SET attachment_id=?", arrayOf(other))
        }
        assertThrows(IllegalStateException::class.java) { f.store.find(other) }
    }

    @Test fun reservationPersistsFullRequestAndCannotBeDuplicatedOrRebound() = fixture { f ->
        val row = pending()
        f.store.reserve(row)
        assertEquals(listOf(row), f.store.snapshot())
        assertEquals(row, f.diskRow(row.attachmentId))
        assertThrows(IllegalStateException::class.java) { f.store.reserve(row) }
        assertThrows(IllegalStateException::class.java) { f.store.reserve(row.copy(attachmentId = "e".repeat(32))) }
        val anotherRequest = request(row.request.toJson().apply {
            getJSONObject("operation_id").put("sequence", 2)
        })
        assertThrows(IllegalStateException::class.java) { f.store.reserve(row.copy(attachmentId = "e".repeat(32), request = anotherRequest)) }
        assertEquals(listOf(row), f.store.snapshot())
    }

    @Test fun legacyRowsHaveNoInventedSuccessAndCompletedTimestampSurvivesReload() = fixture { f ->
        val first = pending()
        f.store.reserve(first)
        val legacy = first.toJson().apply { remove("last_completed_sync_ms") }
        f.database(SQLiteDatabase.OPEN_READWRITE) { db ->
            db.execSQL("UPDATE attachments SET body=? WHERE attachment_id=?", arrayOf(legacy.toString(), first.attachmentId))
        }
        assertEquals(first, f.store.snapshot().single())
        assertNull(f.diskRow(first.attachmentId)!!.lastCompletedSyncMs)
        val active = approved(first)
        f.store.update(first, active)
        val completed = active.copy(version = active.version + 1, lastCompletedSyncMs = 1_700_000_000_000L)
        f.store.update(active, completed)
        assertEquals(completed, f.diskRow(first.attachmentId))
        assertEquals(completed, f.store.snapshot().single())
        for (invalid in listOf<Any>(0L, -1L, 1.5, "1700000000000")) {
            assertThrows(IllegalArgumentException::class.java) {
                ManagedAttachment.fromJson(completed.toJson().put("last_completed_sync_ms", invalid))
            }
        }
        assertThrows(IllegalArgumentException::class.java) {
            ManagedAttachment.fromJson(legacy.put("unexpected", true))
        }
        assertThrows(IllegalArgumentException::class.java) {
            f.store.reserve(first.copy(lastCompletedSyncMs = completed.lastCompletedSyncMs))
        }
    }

    @Test fun compareAndSetRejectsStaleStateAndEveryImmutableLocalOrRemoteBindingChange() = fixture { f ->
        val first = pending()
        f.store.reserve(first)
        val approved = approved(first)
        f.store.update(first, approved)
        assertThrows(IllegalStateException::class.java) { f.store.update(first, approved) }
        val revision = approved.version + 1
        val changedIntent = approved.request.toJson().apply {
            getJSONObject("intent").getJSONArray("expected_bundle").getJSONObject(0).put("public_key", "f".repeat(64))
        }
        val changes = listOf(
            approved.copy(treeUri = tree("other").toString(), version = revision),
            approved.copy(localName = "Changed name", version = revision),
            approved.copy(phase = ManagedLocalPhase.Paused, request = request(changedIntent), version = revision),
            approved.copy(phase = ManagedLocalPhase.Paused, request = request(approved.request.toJson().apply {
                getJSONObject("operation_id").put("sequence", 2)
            }), version = revision),
            approved.copy(phase = ManagedLocalPhase.Paused, request = request(approved.request.toJson().apply {
                getJSONObject("intent").put("expected_account", "e".repeat(64))
            }), version = revision),
            approved.copy(mode = ManagedSyncMode.SendOnly, phase = ManagedLocalPhase.Paused,
                request = request(approved.request.toJson().put("revision", 2).put("selected_mode", "send_only")), version = revision),
        )
        changes.forEach { changed -> assertThrows(IllegalArgumentException::class.java) { f.store.update(approved, changed) } }
        assertEquals(approved, f.diskRow(first.attachmentId))
    }

    @Test fun sameNativeRevisionCannotChangeApprovalAndLaterRevisionCannotEraseBinding() = fixture { f ->
        val first = pending()
        f.store.reserve(first)
        val approved = approved(first)
        f.store.update(first, approved)
        val sameRevision = request(approved.request.toJson().put("status", "paused"))
        assertThrows(IllegalArgumentException::class.java) {
            f.store.update(approved, approved.copy(request = sameRevision, phase = ManagedLocalPhase.Paused, version = 3))
        }
        val lostBinding = request(approved.request.toJson().put("revision", 2).put("status", "pending")
            .put("attachment_id", JSONObject.NULL).put("selected_mode", JSONObject.NULL))
        assertThrows(IllegalArgumentException::class.java) {
            f.store.update(approved, approved.copy(request = lostBinding, phase = ManagedLocalPhase.NeedsReview, version = 3))
        }
        val metadataOnly = approved.copy(phase = ManagedLocalPhase.Paused, version = 3, lastSyncError = "Paused locally")
        f.store.update(approved, metadataOnly)
        assertEquals(metadataOnly, f.diskRow(first.attachmentId))
    }

    @Test fun cycleReceiptSurvivesPauseAndStopUntilExactAcknowledgementThenRemoval() = fixture { f ->
        val first = pending()
        f.store.reserve(first)
        val active = approved(first)
        f.store.update(first, active)
        val cycle = cycle(active)
        f.store.retainCycle(active, cycle)
        f.store.retainCycle(active, cycle) // Exact retained begin reply is idempotent.
        val alternatives = listOf(cycle.copy(nonce = "e".repeat(32)), cycle.copy(providerInstance = "e".repeat(32)))
        alternatives.forEach { other ->
            assertThrows(IllegalStateException::class.java) { f.store.retainCycle(active, other) }
            assertThrows(IllegalStateException::class.java) { f.store.acknowledgeCycle(other) }
        }
        val stopped = active.copy(request = request(active.request.toJson().put("status", "stopped").put("revision", 2)),
            phase = ManagedLocalPhase.Stopping, version = 3)
        f.store.update(active, stopped)
        f.store.retainCycle(stopped, cycle) // External Stop advanced the request; its original cycle is still exact.
        assertEquals(cycle, f.store.cycle(first.attachmentId))
        assertThrows(IllegalStateException::class.java) { f.store.removeStopped(stopped) }
        assertEquals(stopped, f.diskRow(first.attachmentId))
        f.store.acknowledgeCycle(cycle)
        assertNull(f.store.cycle(first.attachmentId))
        assertEquals(cycle, f.store.pendingAcknowledgement(first.attachmentId))
        assertThrows(IllegalStateException::class.java) { f.store.removeStopped(stopped) }
        alternatives.forEach { other ->
            assertThrows(IllegalStateException::class.java) { f.store.clearAcknowledged(other) }
        }
        f.store.clearAcknowledged(cycle)
        assertNull(f.store.pendingAcknowledgement(first.attachmentId))
        f.store.removeStopped(stopped)
        assertTrue(f.store.snapshot().isEmpty())
    }

    @Test fun cycleMustMatchFullAttachmentAccountApplicationOperationModeAndRevision() = fixture { f ->
        val first = pending()
        f.store.reserve(first)
        val active = approved(first)
        f.store.update(first, active)
        val cycle = cycle(active)
        val changes = listOf(cycle.copy(appId = "other.app"), cycle.copy(account = "e".repeat(64)),
            cycle.copy(operationId = cycle.operationId.copy(sequence = 2)), cycle.copy(approvalRevision = 2),
            cycle.copy(selectedMode = ManagedSyncMode.SendOnly), cycle.copy(attachmentId = "e".repeat(32)))
        changes.forEach { changed -> assertThrows(IllegalArgumentException::class.java) { f.store.retainCycle(active, changed) } }
        assertNull(f.store.cycle(active.attachmentId))
        assertEquals(active, f.diskRow(active.attachmentId))
    }

    @Test fun actualCommitWithLostReturnKeepsDurableRootAndPoisonsBackendAdmissionsAndSettlement() = fixture { f ->
        val row = pending()
        f.grant(TREE)
        f.app.roots.stage(row)
        f.store.afterCommitForTest = {
            f.store.afterCommitForTest = null
            error("Synthetic lost commit return")
        }
        try {
            assertThrows(IllegalStateException::class.java) { f.reserve(row) }
            assertEquals(row, f.diskRow(row.attachmentId))
            assertEquals(listOf(row), f.store.snapshot())
            assertThrows(IllegalStateException::class.java) { f.app.roots.retainedRoots() }
            assertThrows(IllegalStateException::class.java) { f.app.roots.validateNativeRoot(tree("native"), emptyList()) }
            assertThrows(IllegalStateException::class.java) { f.settle(row.attachmentId) }
            assertThrows(IllegalStateException::class.java) { f.app.roots.discardUnreserved(row.attachmentId) }
            assertEquals(listOf(Triple(TREE, true, true)), f.grants())
        } finally { f.store.afterCommitForTest = null }
    }

    @Test fun backendValidatesRealRetainedSafGrantAndPreservesUnknownApprovalRoot() = fixture { f ->
        val unopened = ManagedRootBackend(f.app)
        assertThrows(IllegalStateException::class.java) { unopened.retainedRoots() }
        assertThrows(IllegalStateException::class.java) { unopened.validateNativeRoot(TREE, emptyList()) }
        val row = pending()
        f.app.roots.stage(row)
        assertThrows(SafRootValidationException::class.java) { f.reserve(row) }
        assertTrue(f.store.snapshot().isEmpty())
        f.grant(TREE)
        f.reserve(row)
        assertEquals(listOf(row), f.store.snapshot())
        // No initialize(), account, Provider request or foreground session: load the actual populated table.
        assertEquals(listOf(row.attachmentId to TREE), f.owned { unopened.retainedRoots() }.map { it.reservationId to it.treeUri })
        assertEquals(TREE, f.app.roots.retainedRoots().single().treeUri)
        assertEquals(ManagedLocalPhase.ApprovalPending, f.store.snapshot().single().phase)
        assertThrows(IllegalStateException::class.java) { f.settle(row.attachmentId) }
        assertEquals(row, f.diskRow(row.attachmentId))
    }

    @Test fun exactStoppedJoinedRemovalDeletesOnlyLocalRowAndKeepsPackageGrant() = fixture { f ->
        val first = pending()
        f.grant(TREE)
        f.app.roots.stage(first)
        f.reserve(first)
        val active = approved(first)
        f.store.update(first, active)
        val stopped = active.copy(request = request(active.request.toJson().put("status", "stopped").put("revision", 2)),
            phase = ManagedLocalPhase.Stopping, version = 3)
        f.store.update(active, stopped)
        assertThrows(IllegalStateException::class.java) { f.settle(first.attachmentId) }
        // Represents the runtime's completed worker/local-config closure, not a native stop proof.
        f.app.roots.stageJoinedRemoval(stopped)
        val before = f.grants()
        f.settle(first.attachmentId)
        assertTrue(f.store.snapshot().isEmpty())
        assertEquals(before, f.grants())
        assertEquals(0, f.provider.mutations)
    }

    @Test fun lostRemovalReturnLeavesBackendUncertainEvenWhenSqlRowWasDeleted() = fixture { f ->
        val first = pending()
        f.grant(TREE)
        f.app.roots.stage(first)
        f.reserve(first)
        val active = approved(first)
        f.store.update(first, active)
        val stopped = active.copy(request = request(active.request.toJson().put("status", "stopped").put("revision", 2)),
            phase = ManagedLocalPhase.Stopping, version = 3)
        f.store.update(active, stopped)
        f.app.roots.stageJoinedRemoval(stopped)
        f.store.afterCommitForTest = { f.store.afterCommitForTest = null; error("Synthetic lost removal return") }
        try {
            assertThrows(IllegalStateException::class.java) { f.settle(first.attachmentId) }
            assertNull(f.diskRow(first.attachmentId))
            assertThrows(IllegalStateException::class.java) { f.app.roots.retainedRoots() }
            assertThrows(IllegalStateException::class.java) { f.settle(first.attachmentId) }
            assertEquals(listOf(Triple(TREE, true, true)), f.grants())
        } finally { f.store.afterCommitForTest = null }
    }

    @Test fun lostLocalAcknowledgementReturnPreservesExactDebtAndBlocksAnotherCycle() = fixture { f ->
        val first = pending()
        f.store.reserve(first)
        val active = approved(first)
        f.store.update(first, active)
        val receipt = cycle(active)
        f.store.retainCycle(active, receipt)
        f.store.afterCommitForTest = { f.store.afterCommitForTest = null; error("Synthetic lost acknowledgement return") }
        try {
            assertThrows(IllegalStateException::class.java) { f.store.acknowledgeCycle(receipt) }
            assertNull(f.store.cycle(active.attachmentId))
            assertEquals(receipt, f.store.pendingAcknowledgement(active.attachmentId))
            assertEquals(receipt, f.database { db -> db.rawQuery("SELECT body FROM acknowledgements WHERE attachment_id=?",
                arrayOf(active.attachmentId)).use { cursor ->
                check(cursor.moveToFirst()); ManagedCycleReceipt.fromJson(JSONObject(cursor.getString(0)))
            } })
            assertThrows(IllegalStateException::class.java) {
                f.store.retainCycle(active, receipt.copy(nonce = "e".repeat(32)))
            }
            f.store.clearAcknowledged(receipt)
            assertNull(f.store.pendingAcknowledgement(active.attachmentId))
            f.store.retainCycle(active, receipt.copy(nonce = "e".repeat(32)))
        } finally { f.store.afterCommitForTest = null }
    }

    @Test fun confirmedNeverApprovedTerminalRequestCanRetireWithoutInventingStopped() {
        for (status in listOf(ManagedSyncStatus.Cancelled, ManagedSyncStatus.Declined)) fixture { f ->
            val first = pending()
            f.grant(TREE)
            f.app.roots.stage(first)
            f.reserve(first)
            val terminal = first.copy(request = request(first.request.toJson().put("status", status.wire).put("revision", 1)),
                phase = ManagedLocalPhase.Stopping, version = 2)
            f.store.update(first, terminal)
            f.app.roots.stageJoinedRemoval(terminal)
            f.app.roots.stageJoinedRemoval(terminal) // Exact retained cleanup preparation is idempotent.
            f.settle(first.attachmentId)
            assertTrue(f.store.snapshot().isEmpty())
            assertEquals(status, terminal.request.status)
            assertNull(terminal.request.attachmentId)
            assertEquals(listOf(Triple(TREE, true, true)), f.grants())
        }
    }

    @Test fun ownerMarkerAndLifetimeFileLockAreRealAndCannotBeAdoptedBySecondChannel() = fixture { f ->
        val lock = File(f.app.noBackupFilesDir, "centeral-managed-folders-v1.lock")
        FileOutputStream(lock, true).use { output ->
            try {
                val second = output.channel.tryLock()
                second?.release()
                assertNull(second)
            } catch (_: OverlappingFileLockException) { /* The original in-process owner still holds it. */ }
        }
        assertSame(f.store, ManagedAttachmentStore.open(f.app))
        f.database(SQLiteDatabase.OPEN_READWRITE) { db -> db.execSQL("UPDATE owner SET package_name=?", arrayOf("other.app")) }
        assertThrows(IllegalStateException::class.java) { f.store.snapshot() }
        assertThrows(IllegalStateException::class.java) { f.app.roots.retainedRoots() }
    }

    private class Provider : ContentProvider() {
        var mutations = 0
        override fun onCreate() = true
        override fun getType(uri: Uri) = DocumentsContract.Document.MIME_TYPE_DIR
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            check(uri.authority == AUTHORITY && DocumentsContract.getTreeDocumentId(uri) == DocumentsContract.getDocumentId(uri))
            return MatrixCursor(arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_DISPLAY_NAME)).apply {
                addRow(arrayOf(DocumentsContract.getDocumentId(uri), DocumentsContract.Document.MIME_TYPE_DIR, "Selected folder"))
            }
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? { mutations++; error("No document mutation") }
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int { mutations++; error("No document mutation") }
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int { mutations++; error("No document mutation") }
    }

    private class Fixture : AutoCloseable {
        val app: Host = RuntimeEnvironment.getApplication() as Host
        val provider = Provider()
        val store: ManagedAttachmentStore
        private val workerThread = AtomicReference<Thread?>()
        private val worker = Executors.newSingleThreadExecutor { Thread(it, "ManagedAttachmentStore-test").also(workerThread::set) }
        private val facade: NativeSyncRootReservations
        init {
            app.ownedRoot = File(app.noBackupFilesDir, "fixture-${UUID.randomUUID()}").also { check(it.mkdir()) }
            app.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit()
            app.contentResolver.persistedUriPermissions.clear()
            provider.attachInfo(app, ProviderInfo().apply { authority = AUTHORITY })
            ShadowContentResolver.registerProviderInternal(AUTHORITY, provider)
            app.roots = ManagedRootBackend(app)
            store = ManagedAttachmentStore.open(app)
            app.roots.initialize(store)
            facade = NativeSyncRootReservations(app)
        }
        fun reserve(row: ManagedAttachment) = owned { runBlocking { facade.reserve(row.attachmentId, Uri.parse(row.treeUri)) } }
        fun settle(id: String) = owned { runBlocking { facade.settle(id) } }
        fun <T> owned(action: () -> T): T = try {
            worker.submit(Callable { action() }).get(10, TimeUnit.SECONDS)
        } catch (failure: ExecutionException) { throw failure.cause ?: failure }
        fun grant(uri: Uri) = app.contentResolver.takePersistableUriPermission(uri,
            Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        fun grants() = app.contentResolver.persistedUriPermissions.map { Triple(it.uri, it.isReadPermission, it.isWritePermission) }
        fun <T> database(flags: Int = SQLiteDatabase.OPEN_READONLY, action: (SQLiteDatabase) -> T): T {
            val path = File(app.noBackupFilesDir, "centeral-managed-folders-v1/attachments.sqlite")
            return SQLiteDatabase.openDatabase(path.path, null, flags).use(action)
        }
        fun diskRow(id: String): ManagedAttachment? = database { db ->
            db.rawQuery("SELECT body FROM attachments WHERE attachment_id=?", arrayOf(id)).use { cursor ->
                if (!cursor.moveToFirst()) null else ManagedAttachment.fromJson(JSONObject(cursor.getString(0)))
            }
        }
        override fun close() {
            store.afterCommitForTest = null
            worker.shutdown()
            assertTrue(worker.awaitTermination(10, TimeUnit.SECONDS))
            workerThread.get()?.let { it.join(10_000); assertFalse(it.isAlive) }
            assertEquals(0, provider.mutations)
            app.contentResolver.persistedUriPermissions.clear()
            // Store/database/lock are process-retained by production design; no fake release/reset API.
        }
    }

    private fun fixture(action: (Fixture) -> Unit) { Fixture().use(action) }
    companion object {
        private const val AUTHORITY = "managed.store.fixture"
        private val TREE = tree("selected")
        private fun tree(id: String) = DocumentsContract.buildTreeDocumentUri(AUTHORITY, id)
        private fun request(value: JSONObject) = ManagedSyncRequestRecord.fromJson(value)
        private fun pending(): ManagedAttachment {
            val app = "example.extension"
            val set = "c".repeat(32)
            val bundle = JSONArray()
            listOf("files" to "hyperdrive", "manifest" to "key_value", "entries" to "append_only_log").forEachIndexed { index, (suffix, kind) ->
                bundle.put(JSONObject().put("key", JSONObject().put("app_id", app).put("resource_id", "sync/$set/$suffix"))
                    .put("display_name", suffix).put("kind", kind).put("public_key", (index + 1).toString().repeat(64))
                    .put("metadata", JSONObject().put("centeralsync.set_id", set).put("centeralsync.alpha", "true").put("centeralsync.name", "Extension")))
            }
            val intent = JSONObject().put("expected_account", "a".repeat(64))
                .put("descriptor", JSONObject().put("kind", "centeral_sync_v1").put("descriptor", JSONObject().put("set_id", set).put("name", "Extension")))
                .put("expected_bundle", bundle).put("suggested_name", "Extension data")
            val record = request(JSONObject().put("app_id", app).put("operation_id", JSONObject().put("namespace", "b".repeat(32)).put("sequence", 1))
                .put("intent", intent).put("revision", 0).put("status", "pending").put("attachment_id", JSONObject.NULL).put("selected_mode", JSONObject.NULL))
            return ManagedAttachment("d".repeat(32), record, TREE.toString(), "Local extension data", ManagedSyncMode.SendReceive,
                ManagedLocalPhase.ApprovalPending, 1)
        }
        private fun approved(row: ManagedAttachment) = row.copy(request = request(row.request.toJson().put("revision", 1)
            .put("status", "approved").put("attachment_id", row.attachmentId).put("selected_mode", row.mode.wire)),
            phase = ManagedLocalPhase.Active, version = row.version + 1)
        private fun cycle(row: ManagedAttachment) = ManagedCycleReceipt(row.request.appId, row.request.operationId,
            row.request.intent.expectedAccount, row.request.revision, row.mode, row.attachmentId, "1".repeat(32), "2".repeat(32))
    }
}
