package com.smallthingz.centeralsync

import android.app.Application
import android.content.Context
import android.content.SharedPreferences
import android.net.Uri
import android.provider.DocumentsContract
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = SyncRootReservationsTest.Host::class)
class SyncRootReservationsTest {
    class Host : Application(), SyncFeatureHost {
        lateinit var backend: Backend
        override val syncRootReservations: SyncRootReservationBackend get() = backend
        override val syncProviderTransport = SyncProviderTransport { request, _ ->
            check(JSONObject(request).getString("operation") == "get_identity")
            JSONObject().put("result", "identity").put("data", JSONObject().put("public_key", ACCOUNT)).toString()
        }
    }

    class Backend(private val disk: SharedPreferences) : SyncRootReservationBackend {
        var available = true
        var reserveBarrier: () -> Unit = {}
        var validateRoot: (Uri) -> Unit = {}
        var uncertain = false
        var lastSnapshot: NativeFolderRootSnapshot? = null
        var reserveCalls = 0
        var settleCalls = 0
        private val roots = linkedMapOf<String, Uri>()
        override fun retainedRoots(): List<SyncReservedRoot> {
            check(Thread.holdsLock(folderGrantLock))
            check(available && !uncertain) { "Reservation storage is unavailable" }
            return roots.map { SyncReservedRoot(it.key, it.value) }
        }
        override fun validateNativeRoot(treeUri: Uri, retainedRoots: List<SyncReservedRoot>) {
            check(Thread.holdsLock(folderGrantLock))
            check(retainedRoots.none { reservationTreeIdentity(it.treeUri) == reservationTreeIdentity(treeUri) }) { "Managed overlap" }
            validateRoot(treeUri)
        }
        override fun reserve(reservationId: String, treeUri: Uri, nativeRoots: NativeFolderRootSnapshot) {
            check(Thread.holdsLock(folderGrantLock))
            reserveCalls++
            lastSnapshot = nativeRoots
            reserveBarrier()
            roots[reservationId] = treeUri
            check(disk.edit().putString(reservationId, treeUri.toString()).commit())
        }
        override fun settle(reservationId: String, nativeRoots: NativeFolderRootSnapshot) {
            check(Thread.holdsLock(folderGrantLock))
            settleCalls++
            lastSnapshot = nativeRoots
            check(disk.edit().remove(reservationId).commit())
            roots.remove(reservationId)
        }
    }

    private class Grants : FolderGrantAccess {
        val held = linkedMapOf<Uri, Int>()
        val taken = mutableListOf<Uri>()
        val released = mutableListOf<Uri>()
        override fun persisted() = held.toList()
        override fun take(uri: Uri, modes: Int) {
            check(Thread.holdsLock(folderGrantLock)); taken += uri; held[uri] = modes
        }
        override fun release(uri: Uri, modes: Int) {
            check(Thread.holdsLock(folderGrantLock)); released += uri
            val remaining = (held[uri] ?: 0) and modes.inv()
            if (remaining == 0) held.remove(uri) else held[uri] = remaining
        }
    }

    private lateinit var app: Host
    private lateinit var prefs: SharedPreferences
    private lateinit var grants: Grants
    private lateinit var repository: SyncRepository
    private lateinit var facade: NativeSyncRootReservations
    private val selected = tree("managed")

    @Before fun setup() {
        app = RuntimeEnvironment.getApplication() as Host
        prefs = app.getSharedPreferences("sync", Context.MODE_PRIVATE)
        check(prefs.edit().clear().commit())
        val disk = app.getSharedPreferences("reservation-test", Context.MODE_PRIVATE)
        check(disk.edit().clear().commit())
        app.backend = Backend(disk)
        grants = Grants()
        repository = SyncRepository(app, grants, operationLeases = SyncOperationLeaseFactory {
            object : SyncLeaseSocket { override fun bind() = Unit; override fun close() = Unit }
        })
        facade = NativeSyncRootReservations(app)
    }

    @Test fun reservationReceivesConfigurationPickerReplacementBackupsAndPendingRelease() = runBlocking {
        repository.add(tree("native"), "Native", emptySet(), accountId = ACCOUNT)
        val picker = PendingFolderPicker(prefs)
        picker.begin(PendingFolderOperation("Pending", emptySet(), null, ACCOUNT))
        picker.receiveResult(tree("picker"))
        val backup = JSONObject().put("tree", tree("backup")).put("id", "saved-document")
            .put("name", "retained").put("path", "existing.txt")
        check(prefs.edit().putString("replacement", JSONObject().put("tree", tree("replacement")).toString())
            .putString("retained_backups", JSONArray().put(backup).toString())
            .putString("pending_folder_grant_releases", JSONArray().put(tree("release").toString()).toString()).commit())
        facade.reserve("attachment", selected)
        val snapshot = checkNotNull(app.backend.lastSnapshot)
        assertEquals(setOf(NativeFolderRootSource.Configuration, NativeFolderRootSource.PickerResult,
            NativeFolderRootSource.Replacement, NativeFolderRootSource.LegacyBackup, NativeFolderRootSource.PendingRelease),
            snapshot.roots.map { it.source }.toSet())
        assertEquals(setOf("native", "picker", "backup", "replacement", "release"), snapshot.roots.map {
            reservationTreeIdentity(it.treeUri).second }.toSet())
        assertFalse(snapshot.pickerAwaitingResult)
        assertEquals(selected.toString(), app.getSharedPreferences("reservation-test", Context.MODE_PRIVATE).getString("attachment", null))
    }

    @Test fun sqlBackupRootsAreIncludedWithoutMigratingOrDroppingThem() = runBlocking {
        BackupCatalog.open(app, prefs) { keys ->
            val editor = prefs.edit()
            keys.forEach { editor.remove(it) }
            check(editor.commit())
        }.use { catalog ->
            catalog.retain(JSONObject().put("tree", tree("sql-backup")).put("id", "saved-document")
                .put("name", "retained").put("path", "existing.txt").toString())
        }
        facade.reserve("attachment", selected)
        assertEquals(listOf(tree("sql-backup")), app.backend.lastSnapshot!!.roots
            .filter { it.source == NativeFolderRootSource.SqlBackup }.map { it.treeUri })
        assertEquals(1, BackupCatalog.snapshot(app, prefs)!!.records.size)
    }

    @Test fun pendingPickerWithoutResultIsExplicitAndMalformedRecoveryBlocksBothCallbacks() = runBlocking {
        PendingFolderPicker(prefs).begin(PendingFolderOperation("Pending", emptySet(), null, ACCOUNT))
        facade.reserve("attachment", selected)
        assertTrue(app.backend.lastSnapshot!!.pickerAwaitingResult)
        check(prefs.edit().putString("replacement", JSONObject().put("tree", "file:///not-a-document").toString()).commit())
        assertTrue(runCatching { facade.reserve("second", tree("second")) }.isFailure)
        assertTrue(runCatching { facade.settle("attachment") }.isFailure)
        assertEquals(1, app.backend.reserveCalls)
        assertEquals(0, app.backend.settleCalls)
    }

    @Test fun nativeAddAndPickerAcquisitionRejectReservedRootBeforeTakingAccess() = runBlocking {
        facade.reserve("attachment", selected)
        assertTrue(runCatching { repository.add(selected, "Native", emptySet(), accountId = ACCOUNT) }.isFailure)
        assertTrue(repository.sets().isEmpty())
        assertTrue(grants.taken.isEmpty())
        PendingFolderPicker(prefs).begin(PendingFolderOperation("Pending", emptySet(), null, ACCOUNT))
        app.backend.available = false
        assertTrue(runCatching { repository.recordFolderSelection(selected) }.isFailure)
        app.backend.available = true
        app.backend.uncertain = true
        assertTrue(runCatching { repository.resumePendingFolderSelection() }.isFailure)
        app.backend.uncertain = false
        assertTrue(grants.taken.isEmpty())
        assertTrue(runCatching { repository.recordFolderSelection(selected) }.isFailure)
        assertTrue(grants.taken.isEmpty())
        assertEquals("received", JSONObject(prefs.getString("pending_folder_picker", null)!!)
            .getJSONObject("grant_journal").getString("state"))
    }

    @Test fun repositoryPickerValidatesAcquiredAccessBeforePublishingReadyAndRechecksOnResume() = runBlocking {
        PendingFolderPicker(prefs).begin(PendingFolderOperation("Pending", emptySet(), null, ACCOUNT))
        var validations = 0
        app.backend.validateRoot = { uri ->
            assertEquals(selected, uri)
            assertEquals(3, grants.held[uri])
            if (validations++ == 0) {
                assertEquals("acquiring", JSONObject(prefs.getString("pending_folder_picker", null)!!)
                    .getJSONObject("grant_journal").getString("state"))
            }
        }
        assertTrue(grants.held.isEmpty())
        repository.recordFolderSelection(selected)
        assertEquals(1, validations)
        assertEquals("ready", JSONObject(prefs.getString("pending_folder_picker", null)!!)
            .getJSONObject("grant_journal").getString("state"))
        assertTrue(repository.resumePendingFolderSelection())
        assertEquals(2, validations)
        assertEquals(listOf(selected), grants.taken)
        assertTrue(repository.sets().isEmpty())
        repository.cancelPendingFolderSelection()
        assertEquals(listOf(selected), grants.released)
        assertTrue(grants.held.isEmpty())
        assertFalse(prefs.contains("pending_folder_picker"))
    }

    @Test fun pickerCancellationRetainsAccessNowOwnedByManagedReservation() = runBlocking {
        PendingFolderPicker(prefs).begin(PendingFolderOperation("Pending", emptySet(), null, ACCOUNT))
        repository.recordFolderSelection(selected)
        assertEquals(listOf(selected), grants.taken)
        facade.reserve("attachment", selected)
        repository.cancelPendingFolderSelection()
        assertTrue(grants.released.isEmpty())
        assertEquals(3, grants.held[selected])
        assertFalse(prefs.contains("pending_folder_picker"))
    }

    @Test fun nativeRemovalKeepsManagedGrantAndItsReleaseIntentUntilManagedSettlement() = runBlocking {
        val saved = repository.add(selected, "Native", emptySet(), accountId = ACCOUNT)
        facade.reserve("attachment", selected)
        repository.remove(saved.id)
        assertTrue(repository.sets().isEmpty())
        assertTrue(grants.released.isEmpty())
        assertTrue(prefs.contains("pending_folder_grant_releases"))
        facade.settle("attachment")
        assertEquals(listOf(selected), app.backend.lastSnapshot!!.roots
            .filter { it.source == NativeFolderRootSource.PendingRelease }.map { it.treeUri })
        repository.syncAll()
        assertEquals(listOf(selected), grants.released)
        assertFalse(prefs.contains("pending_folder_grant_releases"))
    }

    @Test fun unavailableOrUncertainBackendCannotAdmitOrReleaseNativeAccess() = runBlocking {
        PendingFolderPicker(prefs).begin(PendingFolderOperation("Pending", emptySet(), null, ACCOUNT))
        repository.recordFolderSelection(selected)
        app.backend.available = false
        assertTrue(runCatching { repository.cancelPendingFolderSelection() }.isFailure)
        assertTrue(grants.released.isEmpty())
        assertTrue(prefs.contains("pending_folder_picker"))
        assertTrue(runCatching { repository.add(tree("new"), "New", emptySet(), accountId = ACCOUNT) }.isFailure)
        assertEquals(listOf(selected), grants.taken)
        app.backend.available = true
        facade.reserve("attachment", selected)
        app.backend.uncertain = true
        assertTrue(runCatching { facade.settle("attachment") }.isFailure)
        assertTrue(runCatching { repository.cancelPendingFolderSelection() }.isFailure)
        assertTrue(grants.released.isEmpty())
    }

    @Test fun durableReservationAndNativeAddUseOneTransactionWithoutCheckCommitGap() {
        val entered = CountDownLatch(1)
        val allowCommit = CountDownLatch(1)
        val contenderStarted = CountDownLatch(1)
        val workers = Executors.newFixedThreadPool(2)
        app.backend.reserveBarrier = {
            entered.countDown()
            check(allowCommit.await(5, TimeUnit.SECONDS))
        }
        try {
            val reservation = workers.submit { runBlocking { facade.reserve("attachment", selected) } }
            assertTrue(entered.await(5, TimeUnit.SECONDS))
            val native = workers.submit<Boolean> {
                contenderStarted.countDown()
                runBlocking { runCatching { repository.add(selected, "Native", emptySet(), accountId = ACCOUNT) }.isFailure }
            }
            assertTrue(contenderStarted.await(5, TimeUnit.SECONDS))
            assertThrows(TimeoutException::class.java) { native.get(100, TimeUnit.MILLISECONDS) }
            assertTrue(grants.taken.isEmpty())
            allowCommit.countDown()
            reservation.get(5, TimeUnit.SECONDS)
            assertTrue(native.get(5, TimeUnit.SECONDS))
            assertTrue(grants.taken.isEmpty())
            assertTrue(repository.sets().isEmpty())
        } finally {
            allowCommit.countDown()
            workers.shutdownNow()
            assertTrue(workers.awaitTermination(5, TimeUnit.SECONDS))
        }
    }

    @Test fun replacementBackendCannotReuseCapturedFacadeOrRepositoryBinding() = runBlocking {
        val previous = app.backend
        app.backend = Backend(app.getSharedPreferences("replacement-backend-test", Context.MODE_PRIVATE))
        assertTrue(runCatching { facade.reserve("attachment", selected) }.isFailure)
        assertTrue(runCatching { repository.add(selected, "Native", emptySet(), accountId = ACCOUNT) }.isFailure)
        assertEquals(0, previous.reserveCalls)
        assertEquals(0, app.backend.reserveCalls)
        assertTrue(grants.taken.isEmpty())
    }

    companion object {
        private const val ACCOUNT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        private fun tree(id: String) = DocumentsContract.buildTreeDocumentUri("test.documents", id)
    }
}
