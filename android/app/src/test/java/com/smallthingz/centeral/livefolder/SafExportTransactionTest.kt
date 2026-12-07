package com.smallthingz.centeral.livefolder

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
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.managedsync.ManagedAttachmentStore
import com.smallthingz.centeral.managedsync.ManagedRootBackend
import com.smallthingz.centeral.managedsync.ManagedSafRoots
import com.smallthingz.centeral.managedsync.ManagedStoreDirectoryShadowLinux
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.TransferForegroundSession
import com.smallthingz.centeralsync.SyncRootReservationBackend
import java.io.File
import java.util.UUID
import java.util.concurrent.Callable
import java.util.concurrent.CancellationException
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.runBlocking
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = SafExportTransactionTest.Host::class, manifest = Config.NONE,
    packageName = "com.smallthingz.centeral.qa",
    shadows = [ManagedStoreDirectoryShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
class SafExportTransactionTest {
    class Host : CenteralApplication() {
        var ownedDirectory: File? = null
        internal var selectedRoots: ManagedRootBackend? = null
        override fun getNoBackupFilesDir() = ownedDirectory ?: super.getNoBackupFilesDir()
        override val syncRootReservations: SyncRootReservationBackend get() = selectedRoots ?: super.syncRootReservations
    }
    private class Provider : ContentProvider() {
        var writes = 0
        var returnedDocumentId: String? = null
        override fun onCreate() = true
        override fun getType(uri: Uri) = DocumentsContract.Document.MIME_TYPE_DIR
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor =
            MatrixCursor(arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_DISPLAY_NAME)).apply {
                addRow(arrayOf(returnedDocumentId ?: DocumentsContract.getDocumentId(uri), DocumentsContract.Document.MIME_TYPE_DIR, "Selected export"))
            }
        override fun insert(uri: Uri, values: ContentValues?): Uri? { writes++;error("Read-only fixture") }
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int { writes++;error("Read-only fixture") }
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int { writes++;error("Read-only fixture") }
    }
    private class Fixture : AutoCloseable {
        val app = RuntimeEnvironment.getApplication() as Host
        private val previousDirectory = app.ownedDirectory
        private val previousRoots = app.selectedRoots
        private val executor = Executors.newSingleThreadExecutor()
        val provider = Provider()
        lateinit var roots: ManagedRootBackend
        lateinit var store: SafExportStore
        lateinit var row: SafExportRecord
        init {
            try {
                app.ownedDirectory = File(app.noBackupFilesDir, "export-${UUID.randomUUID()}").also { check(it.mkdir()) }
                provider.attachInfo(app, ProviderInfo().apply { authority = AUTHORITY })
                ShadowContentResolver.registerProviderInternal(AUTHORITY, provider)
                row = record(DocumentsContract.buildTreeDocumentUri(AUTHORITY, UUID.randomUUID().toString()).toString())
                app.contentResolver.takePersistableUriPermission(Uri.parse(row.tree), Intent.FLAG_GRANT_READ_URI_PERMISSION)
                roots = ManagedRootBackend(app);app.selectedRoots = roots
                run { roots.initialize(ManagedAttachmentStore.open(app));store = SafExportStore.open(app) }
            } catch (failure: Throwable) {
                try { close() } catch (cleanup: Throwable) { failure.addSuppressed(cleanup) }
                throw failure
            }
        }
        fun <T> run(action: () -> T): T = try { executor.submit(Callable(action)).get(15, TimeUnit.SECONDS) }
            catch (failure: ExecutionException) { throw failure.cause ?: failure }
        fun diskRows(): List<SafExportRecord> = SQLiteDatabase.openDatabase(
            File(app.noBackupFilesDir, "centeral-live-folder-exports-v1/exports.sqlite").path, null,
            SQLiteDatabase.OPEN_READONLY).use { db -> db.rawQuery("SELECT body FROM exports", null).use { cursor ->
                buildList { while (cursor.moveToNext()) add(SafExportRecord.parse(JSONObject(cursor.getString(0)))) }
            } }
        override fun close() {
            if (::store.isInitialized) store.afterCommitForTest = null
            executor.shutdown()
            check(executor.awaitTermination(15, TimeUnit.SECONDS)) { "Real fixture executor still owns work" }
            // No fake store/database/process-lock release. Only this fixture's grant is removed.
            try {
                if (::row.isInitialized) app.contentResolver.releasePersistableUriPermission(Uri.parse(row.tree), Intent.FLAG_GRANT_READ_URI_PERMISSION)
            } finally {
                app.ownedDirectory = previousDirectory;app.selectedRoots = previousRoots
            }
            check(provider.writes == 0)
        }
    }
    @Test fun readOnlyReservationProtectsNativeRootAndDoesNotChangeManagedWriteDefault() = Fixture().use { f -> f.run {
        val transaction = SafExportRootTransaction(f.app, f.roots)
        runBlocking { transaction.reserve(f.row) }
        transaction.acknowledge(checkNotNull(transaction.pending))
        assertEquals(listOf(f.row), f.store.snapshot())
        assertEquals(f.row.reservationId, f.roots.retainedRoots().single().reservationId)
        assertThrows(RuntimeException::class.java) { ManagedSafRoots(f.app).validate(Uri.parse(f.row.tree), emptyList()) }
        assertThrows(RuntimeException::class.java) { f.roots.validateNativeRoot(Uri.parse(f.row.tree), f.roots.retainedRoots()) }
        assertTrue(f.app.contentResolver.persistedUriPermissions.single { it.uri.toString() == f.row.tree }.isReadPermission)
        assertFalse(f.app.contentResolver.persistedUriPermissions.single { it.uri.toString() == f.row.tree }.isWritePermission)
        assertTrue(ManagedAttachmentStore.open(f.app).snapshot().isEmpty())
        val observed = f.roots.exportObservation(f.row)
        assertEquals(observed.identity, f.roots.revalidateExportObservation(f.row).identity)
        f.provider.returnedDocumentId = "different-document"
        assertThrows(RuntimeException::class.java) { f.roots.revalidateExportObservation(f.row) }
        f.provider.returnedDocumentId = null
        f.app.contentResolver.releasePersistableUriPermission(Uri.parse(f.row.tree), Intent.FLAG_GRANT_READ_URI_PERMISSION)
        assertThrows(RuntimeException::class.java) { f.roots.revalidateExportObservation(f.row) }
        f.app.contentResolver.takePersistableUriPermission(Uri.parse(f.row.tree), Intent.FLAG_GRANT_READ_URI_PERMISSION)
        assertSame(observed, f.roots.exportObservation(f.row)) // A failed recheck never issues a replacement approval.
        val calls = NativeFixture(f.row)
        val native = NativeLiveFolder.open(f.row.owner, calls) { }
        native.prepare(f.row, observed)
        val proof = JSONObject(checkNotNull(calls.lastInvocation)).getJSONObject("action").getJSONObject("policy_root")
        assertEquals(AUTHORITY, proof.getString("authority"))
        assertEquals(observed.identity.documentId, proof.getString("tree_document_id"))
        assertEquals(observed.identity.documentId, proof.getString("root_document_id"))
        native.stopUnapproved(f.row);native.release()
    } }
    @Test fun cancelledReserveReturnReconcilesActualCommittedRowWithoutRepeatingReservation() = Fixture().use { f -> f.run {
        val transaction = SafExportRootTransaction(f.app, f.roots)
        transaction.afterDispatchForTest = { throw CancellationException("Caller lost the committed return") }
        assertThrows(CancellationException::class.java) { runBlocking { transaction.reserve(f.row) } }
        val observed = checkNotNull(transaction.reconciliation())
        assertEquals(f.row, observed.actual);assertEquals(listOf(f.row), f.diskRows())
        transaction.acknowledge(observed.command)
        assertNull(transaction.pending)
    } }
    @Test fun stagedActiveUpdateCancellationCanOnlyBeSupersededByExactStoppingRow() = Fixture().use { f -> f.run {
        val transaction = SafExportRootTransaction(f.app, f.roots)
        runBlocking { transaction.reserve(f.row) };transaction.acknowledge(checkNotNull(transaction.pending))
        val active = f.row.copy(revision = 2, phase = SafExportPhase.Active, providerInstance = "provider-original")
        transaction.beforeDispatchForTest = { throw CancellationException("Before actual root dispatch") }
        assertThrows(CancellationException::class.java) { runBlocking { transaction.update(f.row, active) } }
        val observed = checkNotNull(transaction.reconciliation());assertEquals(f.row, observed.actual)
        transaction.acknowledge(observed.command);transaction.beforeDispatchForTest = null
        val stopping = active.copy(phase = SafExportPhase.Stopping)
        runBlocking { transaction.update(f.row, stopping) };transaction.acknowledge(checkNotNull(transaction.pending))
        assertEquals(stopping, f.store.snapshot().single())
    } }
    @Test fun cancelledCommittedActiveReturnPreservesExactRevisionForStopping() = Fixture().use { f -> f.run {
        val transaction = SafExportRootTransaction(f.app, f.roots)
        runBlocking { transaction.reserve(f.row) };transaction.acknowledge(checkNotNull(transaction.pending))
        val active = f.row.copy(revision = 2, phase = SafExportPhase.Active, providerInstance = "provider-original")
        transaction.afterDispatchForTest = { throw CancellationException("After actual root dispatch") }
        assertThrows(CancellationException::class.java) { runBlocking { transaction.update(f.row, active) } }
        val observed = checkNotNull(transaction.reconciliation());assertEquals(active, observed.actual)
        transaction.acknowledge(observed.command);transaction.afterDispatchForTest = null
        val stopping = active.copy(revision = 3, phase = SafExportPhase.Stopping)
        runBlocking { transaction.update(active, stopping) };transaction.acknowledge(checkNotNull(transaction.pending))
        assertEquals(stopping, f.store.snapshot().single())
    } }
    @Test fun uncertainDatabaseCommitNeverBecomesHealthyCancelledReturn() = Fixture().use { f -> f.run {
        val transaction = SafExportRootTransaction(f.app, f.roots)
        f.store.afterCommitForTest = { error("Actual SQLite commit returned uncertain") }
        assertThrows(IllegalStateException::class.java) { runBlocking { transaction.reserve(f.row) } }
        assertEquals(listOf(f.row), f.diskRows())
        assertThrows(IllegalStateException::class.java) { transaction.reconciliation() }
        assertThrows(IllegalStateException::class.java) { f.roots.retainedRoots() }
        assertNotNull(transaction.pending)
    } }
    @Test fun foregroundLossBeforeNativeOpenHasExplicitNoEffectClosure() = Fixture().use { f ->
        val foreground = TransferForegroundSession({ error("No promotion expected") }, {}, { _, _ -> })
        foreground.end("Test Service ended before effect")
        var retained: SafExportRuntime? = null
        f.run {
            assertThrows(IllegalStateException::class.java) { runBlocking {
                SafExportRuntime.reserve(f.app, f.roots, foreground, f.row) { retained = it }
            } }
            val actual = runBlocking { checkNotNull(retained).stopAndSettle(1_000) }
            assertEquals(SafExportStatus.Settled, actual.status)
            assertEquals(SafProviderClosureKind.NoNativeOwner, actual.providerClosureKind)
            assertFalse(actual.providerJoined);assertTrue(actual.localIoJoined && actual.reservationSettled && actual.foregroundReleased)
            assertTrue(f.store.snapshot().isEmpty())
        }
    }
    @Test fun malformedCommittedReleaseKeepsExactInvocationUntilPayloadValidated() {
        val row = record("content://export.fixture/tree/root")
        val calls = NativeFixture(row)
        var retained: NativeLiveFolder? = null
        val owner = NativeLiveFolder.open(row.owner, calls) { retained = it }
        assertSame(owner, retained);owner.prepare(row)
        val closure = owner.stopUnapproved(row)
        val stopped = row.copy(revision = 2, phase = SafExportPhase.Stopping, providerInstance = "original-provider")
        closure.requireOriginal(owner, stopped)
        calls.malformedRelease = true
        assertThrows(FolderNativeUncertain::class.java) { owner.release() }
        val pending = checkNotNull(owner.pendingInvocation());assertEquals(1, calls.releaseEffects)
        assertThrows(IllegalStateException::class.java) { owner.stop() }
        owner.reconcileRelease();assertNull(owner.pendingInvocation())
        assertEquals(pending, calls.lastInvocation);assertEquals(1, calls.releaseEffects)
        val forged = FolderNativeClosure.joined(owner, stopped, JSONObject().put("provider_instance", "original-provider")
            .put("provider_outputs_sessions_joined", true).toString())
        assertThrows(IllegalStateException::class.java) { forged.requireOriginal(owner, stopped) }
    }
    @Test fun policyPreviewUsesOriginalScopeAndApplyConsumesOnlyItsExactCheckedUpdate() {
        val row = record("content://export.fixture/tree/root")
        val calls = NativeFixture(row)
        val owner = NativeLiveFolder.open(row.owner, calls) { }
        owner.prepare(row)
        val policy = FolderPolicy(FolderPolicyRights(true, false), listOf(FolderPolicyGrant(FolderPolicyPrincipal.Account(row.owner.account), FolderPolicyRights(true, false))))
        val current = owner.getPolicy(row)
        assertEquals("sdk-registration", current.scope.serviceInstance)
        assertNotEquals(owner.providerInstance, current.scope.serviceInstance)
        calls.changedRoot = true
        val changedRoot = owner.getPolicy(row)
        assertEquals(FolderPolicyMode.LifecycleChanged, changedRoot.mode)
        assertNull(changedRoot.policy)
        assertTrue(changedRoot.audience.all { it.sources.isEmpty() && !it.requested.read && !it.effective.read })
        calls.changedRoot = false
        val preview = owner.previewPolicy(row, policy)
        assertEquals(row.owner.account, preview.accounts.single().account)
        assertEquals("Original account", preview.accounts.single().displayName)
        val applied = owner.applyPolicy(row, preview)
        assertEquals(2L, applied.revision)
        assertEquals(1, calls.policyEffects)
        assertThrows(IllegalStateException::class.java) { owner.applyPolicy(row, preview) }
        val changed = NativeLiveFolder.open(row.owner, NativeFixture(row)) { }
        changed.prepare(row)
        assertThrows(IllegalStateException::class.java) { changed.applyPolicy(row, preview) }
        calls.malformedPolicy = true
        assertThrows(FolderNativeUncertain::class.java) { owner.previewPolicy(row, policy) }
        val pending = checkNotNull(owner.pendingInvocation())
        assertEquals("preview_policy", JSONObject(pending).getJSONObject("action").getString("command"))
        owner.reconcile();assertNull(owner.pendingInvocation())
        assertEquals(pending, calls.lastInvocation)
        assertThrows(IllegalStateException::class.java) { owner.applyPolicy(row, preview) }
        assertEquals(1, calls.policyEffects)
        owner.stopUnapproved(row);owner.release();changed.stopUnapproved(row);changed.release()
    }
    private class NativeFixture(private val row: SafExportRecord) : LiveFolderNativeCalls {
        var malformedRelease = false
        var malformedPolicy = false
        var changedRoot = false
        var releaseEffects = 0
        var policyEffects = 0
        var lastInvocation: String? = null
        private val replies = mutableMapOf<Long, String>()
        override fun open(binding: String) = JSONObject().put("binding", JSONObject(binding))
            .put("provider_instance", "original-provider").put("closed", false).toString()
        override fun invoke(invocation: String): String {
            lastInvocation = invocation
            val request = JSONObject(invocation);val sequence = request.getLong("sequence")
            replies[sequence]?.let { return it }
            val action = request.getJSONObject("action").getString("command")
            val data = when (action) {
                "prepare" -> JSONObject().put("identity", row.identityJson()).put("reviewed", true)
                    .put("audience",JSONObject().put("account",row.owner.account).put("resource",row.identityJson().getJSONObject("resource"))
                        .put("public_key",row.resource.publicKey).put("linked_devices",org.json.JSONArray()).put("groups",org.json.JSONArray())
                        .put("connected_accounts",org.json.JSONArray()).put("accounts", accounts())
                        .put("policy", JSONObject.NULL).put("policy_current", false).put("policy_prospective", false))
                "get_policy" -> JSONObject().put("identity", row.identityJson()).put("policy", policyState(1).also { state ->
                    if (changedRoot) state.put("mode", "lifecycle_changed").put("policy", JSONObject.NULL)
                        .put("audience", effective().also { rows -> rows.getJSONObject(0)
                            .put("sources", org.json.JSONArray()).put("requested", FolderPolicyRights(false, false).json())
                            .put("effective", FolderPolicyRights(false, false).json()) })
                })
                "preview_policy" -> JSONObject().put("identity", row.identityJson()).put("preview", JSONObject()
                    .put("update", JSONObject().put("scope", policyScope()).put("expected_revision", 1)
                        .put("audience_fingerprint", "f".repeat(64)).put("policy", request.getJSONObject("action").getJSONObject("policy")))
                    .put("audience", effective()).put("accounts", accounts()).put("groups", org.json.JSONArray()).put("write_supported", false))
                "apply_policy" -> { policyEffects++;JSONObject().put("identity", row.identityJson()).put("policy", policyState(2)) }
                "stop_unapproved" -> JSONObject().put("identity", row.identityJson()).put("provider_instance", "original-provider")
                    .put("provider_outputs_sessions_joined", true).put("kotlin_io_acknowledged", true).put("approval_entered", false)
                "release" -> { releaseEffects++;JSONObject().put("released", true).put("provider_outputs_sessions_joined", true) }
                else -> error("No alternate native operation expected: $action")
            }
            val envelope = JSONObject().put("ok", true).put("data", data).put("binding", row.owner.json())
                .put("sequence", sequence).put("provider_instance", "original-provider")
            replies[sequence] = envelope.toString()
            if (action == "release" && malformedRelease) {
                malformedRelease = false;data.remove("released");return envelope.put("data", data).toString()
            }
            if (action == "preview_policy" && malformedPolicy) {
                malformedPolicy = false
                data.getJSONObject("preview").getJSONObject("update").getJSONObject("scope").getJSONObject("target").put("export_id", "replacement")
                return envelope.put("data", data).toString()
            }
            return envelope.toString()
        }
        private fun accounts() = org.json.JSONArray().put(JSONObject().put("account", row.owner.account)
            .put("display_name", "Original account").put("status", JSONObject.NULL).put("is_local", true))
        private fun policyScope() = JSONObject().put("target", JSONObject().put("provider_instance", "sdk-registration")
            .put("export_id", row.id).put("export_revision", row.exportRevision)).put("account", row.owner.account)
            .put("device", row.owner.device).put("resource", row.identityJson().getJSONObject("resource"))
            .put("public_key", row.resource.publicKey).put("root_binding", "e".repeat(64))
        private fun policy() = FolderPolicy(FolderPolicyRights(true, false), listOf(FolderPolicyGrant(
            FolderPolicyPrincipal.Account(row.owner.account), FolderPolicyRights(true, false)))).json()
        private fun effective() = org.json.JSONArray().put(JSONObject().put("account", row.owner.account)
            .put("resource_rights", FolderPolicyRights(true, true).json()).put("sources", policy().getJSONArray("grants"))
            .put("requested", FolderPolicyRights(true, false).json()).put("effective", FolderPolicyRights(true, false).json()))
        private fun policyState(revision: Long) = JSONObject().put("scope", policyScope()).put("revision", revision)
            .put("mode", "explicit").put("policy", policy()).put("write_supported", false).put("audience", effective())
            .put("accounts", accounts()).put("groups", org.json.JSONArray())
    }
    companion object {
        private const val AUTHORITY = "export.transaction.fixture"
        private fun record(tree: String) = SafExportRecord("1".repeat(32), 1,
            SafExportOwner("a".repeat(64), 4, "b".repeat(64), "centeral", "c".repeat(64), "2".repeat(32)),
            SafExportResource("centeral", "folder-test", "d".repeat(64)), tree, "Selected export", "3".repeat(32),
            1, SafExportPhase.Reserved, null)
    }
}
