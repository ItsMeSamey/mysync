package com.smallthingz.centeralsync

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.os.Looper
import android.provider.DocumentsContract
import androidx.lifecycle.ViewModelStore
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.shadows.ShadowContentResolver

/** Real repository/owner over a modeled Binder endpoint, not native Provider admission proof. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
@LooperMode(LooperMode.Mode.PAUSED)
class StandaloneSyncGenerationTest {
    private val application: Application get() = RuntimeEnvironment.getApplication()
    private val preferences get() = application.getSharedPreferences("sync", Context.MODE_PRIVATE)
    private lateinit var endpoint: OwnerEndpoint
    private lateinit var documents: EmptyDocuments
    private val owners = mutableListOf<Pair<SyncForegroundOwner, ViewModelStore>>()
    private val gates = mutableListOf<ActionGate>()

    @Before fun prepare() {
        assertFalse(application is SyncFeatureHost)
        assertTrue(preferences.edit().clear().commit())
        shadowOf(application.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            packageName = ProviderAccess.PACKAGE
            name = "StandaloneGenerationTestProvider"
            exported = true
            readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(application).grantPermissions(ProviderAccess.PERMISSION)
        endpoint = OwnerEndpoint().also {
            it.attachInfo(application, ProviderInfo().apply { authority = ProviderAccess.AUTHORITY; exported = true })
            ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, it)
        }
        documents = EmptyDocuments().also {
            it.attachInfo(application, ProviderInfo().apply {
                authority = DOCUMENT_AUTHORITY; exported = true; grantUriPermissions = true
            })
            ShadowContentResolver.registerProviderInternal(DOCUMENT_AUTHORITY, it)
        }
    }

    @After fun closeOwners() {
        gates.forEach { it.release.complete(Unit) }
        owners.forEach { (_, store) -> store.clear() }
        owners.forEach { (owner, _) -> awaitOwnerIdle(owner) }
        assertFalse(SyncRepository(application).busy.value)
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
        assertEquals(ShadowSyncLocalSocket.counts().first, ShadowSyncLocalSocket.counts().second)
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
    }

    @Test fun savedNewFolderShowsTheDeniedSetupStepAndRetriesAfterReview() {
        saveFolder(creationPending = true)
        val resources = JSONArray()
        endpoint.newFolderResources = resources
        fun refresh() = runBlocking {
            RepositorySyncForegroundBackend(application).execute(SyncForegroundAction.RefreshAndSync)
        }
        fun expectReview(operation: String, guidance: String) {
            endpoint.deniedOperation = operation
            val failure = assertThrows(SecurityException::class.java) { refresh() }
            val message = failure.message.orEmpty()
            assertTrue(message, message.contains("Review permissions for ${BuildConfig.APP_DISPLAY_NAME}"))
            assertTrue(message, message.contains(guidance))
            assertEquals(operation, endpoint.requests.last().operation)
            val reopened = SyncRepository(application)
            assertEquals(message, reopened.lastError())
            val saved = reopened.sets().single()
            assertEquals(SET_ID, saved.id)
            assertEquals(0L, saved.lastSyncMs)
            assertTrue(saved.resourceCreationPending)
            assertEquals(0, documents.queries)
        }

        expectReview("register_resource", "create this app's resources")
        assertEquals(0, resources.length())
        expectReview("get_resource_access", "Read contents for this sync folder")
        assertEquals(3, resources.length())
        val beforeRetry = endpoint.requests.size
        endpoint.deniedOperation = null
        refresh()

        val reopened = SyncRepository(application)
        assertTrue(reopened.sets().single().lastSyncMs > 0)
        assertNull(reopened.lastError())
        assertFalse(endpoint.requests.drop(beforeRetry).any { it.operation == "register_resource" })
    }

    @Test fun discoveredOpaqueOwnerTravelsThroughSnapshotAndSubmitWithoutRecapture() {
        saveFolder()
        val backend = RecordingBackend(RepositorySyncForegroundBackend(application))
        val owner = makeOwner(backend)
        owner.accessChanged(true)
        awaitOwnerIdle(owner)

        assertEquals(ACCOUNT, owner.state.value.snapshot.accountId)
        assertEquals(OWNER_ONE, owner.state.value.snapshot.providerGeneration)
        assertEquals(1, endpoint.captures.get())
        assertFalse(owner.state.value.snapshot.groups.isEmpty())
        assertFalse(owner.state.value.snapshot.available.isEmpty())
        val before = endpoint.requests.size

        assertTrue(owner.submit(SyncForegroundAction.SyncOne(SET_ID)))
        awaitOwnerIdle(owner)

        assertEquals(SyncAccountAdmission(ACCOUNT, null, OWNER_ONE), backend.admissions.last().second)
        assertEquals(1, endpoint.captures.get())
        assertTrue(endpoint.requests.drop(before).isNotEmpty())
        assertTrue(endpoint.requests.drop(before).all {
            it.method == "request_for_owner" && it.token == OWNER_ONE && it.accepted
        })
        assertTrue(owner.state.value.snapshot.errors.isEmpty())
        assertFalse(preferences.all.keys.any { it.contains("generation", ignoreCase = true) })
    }

    @Test fun queuedStaleUiOwnerRejectsBeforeCaptureThenDistinctRefreshCapturesCurrentOwner() {
        saveFolder()
        val backend = RecordingBackend(RepositorySyncForegroundBackend(application))
        val owner = makeOwner(backend)
        owner.accessChanged(true)
        awaitOwnerIdle(owner)
        val previousSets = preferences.getString("sets", null)
        val previousManifest = preferences.getString("manifest.$SET_ID", null)
        val previousQueries = documents.queries
        val acceptedBefore = endpoint.accepted.size
        val requestStart = endpoint.requests.size
        val gate = ActionGate().also { gates += it; backend.nextGate = it }

        assertTrue(owner.submit(SyncForegroundAction.SyncOne(SET_ID)))
        shadowOf(Looper.getMainLooper()).idle()
        assertTrue(gate.entered.isCompleted)
        assertEquals(SyncAccountAdmission(ACCOUNT, null, OWNER_ONE), backend.admissions.last().second)
        assertEquals(requestStart, endpoint.requests.size)
        endpoint.generation = OWNER_TWO
        gate.release.complete(Unit)
        awaitOwnerIdle(owner)

        assertEquals(1, endpoint.captures.get())
        assertEquals(acceptedBefore, endpoint.accepted.size)
        assertTrue(endpoint.requests.drop(requestStart).all {
            it.method == "request_for_owner" && it.token == OWNER_ONE && !it.accepted
        })
        assertEquals(previousQueries, documents.queries)
        assertEquals(previousSets, preferences.getString("sets", null))
        assertEquals(previousManifest, preferences.getString("manifest.$SET_ID", null))
        assertNull(owner.state.value.snapshot.providerGeneration)
        assertNull(owner.state.value.snapshot.accountId)
        assertTrue(owner.state.value.snapshot.groups.isEmpty())
        assertTrue(owner.state.value.snapshot.available.isEmpty())
        assertTrue(owner.state.value.snapshot.errors.any { it.contains("Provider session changed") })
        val rejectedCount = endpoint.requests.size
        shadowOf(Looper.getMainLooper()).idle()
        assertEquals("A stale action must not schedule a replacement capture", rejectedCount, endpoint.requests.size)

        assertTrue(owner.submit(SyncForegroundAction.RefreshAndSync))
        awaitOwnerIdle(owner)

        assertEquals(2, endpoint.captures.get())
        assertEquals(OWNER_TWO, owner.state.value.snapshot.providerGeneration)
        assertEquals(ACCOUNT, owner.state.value.snapshot.accountId)
        assertTrue(owner.state.value.snapshot.errors.isEmpty())
        assertTrue(endpoint.accepted.drop(acceptedBefore)
            .filter { it.method == "request_for_owner" }.all { it.token == OWNER_TWO })
    }

    @Test fun firstRefreshCapturesOwnerBeforeWaitingForAnotherRepositoryTransaction() = runBlocking {
        withTimeout(5_000) {
            val saved = saveFolder()
            val activeRepository = SyncRepository(application)
            val backend = RepositorySyncForegroundBackend(application)
            val enteredScan = CountDownLatch(1)
            val releaseScan = CountDownLatch(1)
            val capturedBeforeQueue = CompletableDeferred<Unit>()
            documents.onNextQuery = {
                enteredScan.countDown()
                check(releaseScan.await(5, TimeUnit.SECONDS)) { "Owned fixture scan was not released" }
            }
            val active = async(Dispatchers.Default) {
                runCatching { activeRepository.syncAll() }.exceptionOrNull()
            }
            var waiting: kotlinx.coroutines.Deferred<Throwable?>? = null
            try {
                assertTrue(withContext(Dispatchers.IO) { enteredScan.await(3, TimeUnit.SECONDS) })
                assertEquals(1, endpoint.captures.get())
                endpoint.afterAccepted = { request ->
                    if (endpoint.captures.get() == 2 && request.method == "request_for_owner" &&
                        request.operation == "get_identity") {
                        endpoint.afterAccepted = null
                        capturedBeforeQueue.complete(Unit)
                    }
                }
                val queued = async {
                    runCatching { backend.execute(SyncForegroundAction.RefreshAndSync) }.exceptionOrNull()
                }
                waiting = queued
                capturedBeforeQueue.await()
                assertFalse(queued.isCompleted)
                assertEquals(2, endpoint.captures.get())
                val acceptedBeforeReplacement = endpoint.accepted.size
                endpoint.generation = OWNER_TWO
                releaseScan.countDown()

                assertTrue(active.await() is CenteralRequestRejected)
                assertTrue(queued.await() is CenteralRequestRejected)
                assertEquals(acceptedBeforeReplacement, endpoint.accepted.size)
                assertEquals(2, endpoint.captures.get())
                assertEquals(1, documents.queries)
                assertEquals(saved, preferences.getString("sets", null))
                assertFalse(preferences.contains("manifest.$SET_ID"))
                assertNull(backend.snapshot().providerGeneration)
                assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())

                backend.execute(SyncForegroundAction.RefreshAndSync)

                assertEquals(3, endpoint.captures.get())
                assertEquals(OWNER_TWO, backend.snapshot().providerGeneration)
                assertTrue(backend.snapshot().sets.single().lastSyncMs > 0)
                assertTrue(backend.snapshot().errors.isEmpty())
            } finally {
                releaseScan.countDown()
                withContext(NonCancellable) {
                    active.cancelAndJoin()
                    waiting?.cancelAndJoin()
                }
            }
        }
    }

    @Test fun actionWithoutDiscoveredOwnerRequiresRefreshBeforeAnyProviderOrFolderWork() {
        val saved = saveFolder()
        val backend = RepositorySyncForegroundBackend(application)

        val failure = assertThrows(IllegalStateException::class.java) {
            runBlocking { backend.execute(SyncForegroundAction.SyncOne(SET_ID)) }
        }

        assertTrue(failure.message.orEmpty().contains("Refresh", ignoreCase = true))
        assertTrue(endpoint.requests.isEmpty())
        assertEquals(0, documents.queries)
        assertEquals(saved, preferences.getString("sets", null))
        assertFalse(preferences.contains("manifest.$SET_ID"))

        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
        val capturesAfterRefresh = endpoint.captures.get()
        val discovered = backend.snapshot()
        runBlocking {
            backend.execute(SyncForegroundAction.SyncOne(SET_ID),
                SyncAccountAdmission(discovered.accountId, null, discovered.providerGeneration))
        }

        assertEquals(1, capturesAfterRefresh)
        assertEquals(capturesAfterRefresh, endpoint.captures.get())
        assertEquals(OWNER_ONE, backend.snapshot().providerGeneration)
        assertTrue(backend.snapshot().errors.isEmpty())
    }

    @Test fun generationChangeAfterDiscoveryCannotRebindRemainderOfSameRefresh() {
        val saved = saveFolder()
        val backend = RepositorySyncForegroundBackend(application)
        var acceptedBeforeReplacement = -1
        endpoint.afterAccepted = { request ->
            if (request.operation == "list_resources") {
                endpoint.afterAccepted = null
                acceptedBeforeReplacement = endpoint.accepted.size
                endpoint.generation = OWNER_TWO
            }
        }

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
        }

        assertEquals("provider_changed", failure.code)
        assertTrue(acceptedBeforeReplacement > 0)
        assertEquals(acceptedBeforeReplacement, endpoint.accepted.size)
        assertEquals(1, endpoint.captures.get())
        assertEquals(0, documents.queries)
        assertEquals(saved, preferences.getString("sets", null))
        assertFalse(preferences.contains("manifest.$SET_ID"))
        assertNull(backend.snapshot().providerGeneration)
        assertNull(backend.snapshot().accountId)
        assertTrue(backend.snapshot().groups.isEmpty())
        assertTrue(backend.snapshot().available.isEmpty())

        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }

        assertEquals(2, endpoint.captures.get())
        assertEquals(OWNER_TWO, backend.snapshot().providerGeneration)
        assertTrue(backend.snapshot().sets.single().lastSyncMs > 0)
    }

    @Test @Config(sdk = [28, 35]) fun staleRemovalSettlesLocalSetBeforeRejectingDiscoveryAndClearingOldChoices() {
        saveFolder()
        val backend = RepositorySyncForegroundBackend(application)
        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
        val origin = preferences.getString("origin", null)
        assertFalse(backend.snapshot().groups.isEmpty())
        assertFalse(backend.snapshot().available.isEmpty())
        assertTrue(backend.snapshot().availableAccessCurrent)
        val reviewed = backend.snapshot().sets.single()
        val acceptedBefore = endpoint.accepted.size
        val previousQueries = documents.queries
        endpoint.generation = OWNER_TWO

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            runBlocking {
                backend.execute(SyncForegroundAction.Remove(reviewed), SyncAccountAdmission(ACCOUNT, null, OWNER_ONE))
            }
        }

        assertEquals("provider_changed", failure.code)
        assertTrue(backend.snapshot().sets.isEmpty())
        assertEquals(acceptedBefore, endpoint.accepted.size)
        assertEquals(1, endpoint.captures.get())
        assertEquals(previousQueries, documents.queries)
        assertEquals(origin, preferences.getString("origin", null))
        assertNull(backend.snapshot().providerGeneration)
        assertNull(backend.snapshot().accountId)
        assertTrue(backend.snapshot().groups.isEmpty())
        assertTrue(backend.snapshot().available.isEmpty())
        assertFalse(backend.snapshot().availableAccessCurrent)
        assertTrue(backend.snapshot().errors.any { it.contains("Provider session changed") })

        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }

        assertEquals(2, endpoint.captures.get())
        assertEquals(OWNER_TWO, backend.snapshot().providerGeneration)
        assertTrue(backend.snapshot().sets.isEmpty())
        assertTrue(backend.snapshot().errors.isEmpty())
        assertTrue(backend.snapshot().availableAccessCurrent)
    }

    @Test fun localPickerCancellationDoesNotRequireOrCaptureCurrentProviderOwner() {
        val saved = saveFolder()
        val picker = PendingFolderPicker(preferences)
        picker.begin(PendingFolderOperation("Owned unlaunched draft", emptySet(), null, ACCOUNT), "cancel-owner")
        endpoint.generation = OWNER_TWO
        val backend = RepositorySyncForegroundBackend(application)

        runBlocking {
            backend.execute(SyncForegroundAction.CancelPreparedFolderSelection("cancel-owner"),
                SyncAccountAdmission(ACCOUNT, null, OWNER_ONE))
        }

        assertFalse(picker.hasPending())
        assertFalse(preferences.contains("pending_folder_picker"))
        assertEquals(saved, preferences.getString("sets", null))
        assertTrue(endpoint.requests.isEmpty())
        assertEquals(0, endpoint.captures.get())
        assertEquals(0, documents.queries)
        assertNull(backend.snapshot().providerGeneration)
        assertTrue(backend.snapshot().errors.isEmpty())
    }

    @Test fun staleOlderUiAdmissionDoesNotClearNewerDiscoveredOwnerOrChoices() {
        saveFolder()
        endpoint.generation = OWNER_TWO
        val backend = RepositorySyncForegroundBackend(application)
        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
        val newer = backend.snapshot()
        val saved = preferences.getString("sets", null)
        val acceptedBefore = endpoint.accepted.size
        val previousQueries = documents.queries
        assertEquals(OWNER_TWO, newer.providerGeneration)
        assertFalse(newer.groups.isEmpty())
        assertFalse(newer.available.isEmpty())

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            runBlocking {
                backend.execute(SyncForegroundAction.SyncOne(SET_ID), SyncAccountAdmission(ACCOUNT, null, OWNER_ONE))
            }
        }

        assertEquals("provider_changed", failure.code)
        assertEquals(1, endpoint.captures.get())
        assertEquals(acceptedBefore, endpoint.accepted.size)
        assertEquals(previousQueries, documents.queries)
        assertEquals(saved, preferences.getString("sets", null))
        assertEquals(OWNER_TWO, backend.snapshot().providerGeneration)
        assertEquals(newer.accountId, backend.snapshot().accountId)
        assertEquals(newer.groups, backend.snapshot().groups)
        assertEquals(newer.available, backend.snapshot().available)

        runBlocking {
            backend.execute(SyncForegroundAction.SyncOne(SET_ID), SyncAccountAdmission(ACCOUNT, null, OWNER_TWO))
        }

        assertEquals(1, endpoint.captures.get())
        assertEquals(OWNER_TWO, backend.snapshot().providerGeneration)
        assertTrue(backend.snapshot().errors.isEmpty())
    }

    @Test @Config(sdk = [28, 35]) fun staleDeferredRemovalKeepsNewerDiscoveryWhileSettlingOnlyLocalSet() {
        saveFolder()
        endpoint.generation = OWNER_TWO
        val backend = RepositorySyncForegroundBackend(application)
        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
        val newer = backend.snapshot()
        val reviewed = backend.snapshot().sets.single()
        val acceptedBefore = endpoint.accepted.size
        val previousQueries = documents.queries
        val origin = preferences.getString("origin", null)
        assertEquals(OWNER_TWO, newer.providerGeneration)
        assertFalse(newer.groups.isEmpty())
        assertFalse(newer.available.isEmpty())
        assertTrue(newer.availableAccessCurrent)

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            runBlocking {
                backend.execute(SyncForegroundAction.Remove(reviewed), SyncAccountAdmission(ACCOUNT, null, OWNER_ONE))
            }
        }

        assertEquals("provider_changed", failure.code)
        assertTrue(backend.snapshot().sets.isEmpty())
        assertEquals(1, endpoint.captures.get())
        assertEquals(acceptedBefore, endpoint.accepted.size)
        assertEquals(previousQueries, documents.queries)
        assertEquals(origin, preferences.getString("origin", null))
        assertEquals(OWNER_TWO, backend.snapshot().providerGeneration)
        assertEquals(newer.accountId, backend.snapshot().accountId)
        assertEquals(newer.groups, backend.snapshot().groups)
        assertEquals(newer.available, backend.snapshot().available)
        assertTrue(backend.snapshot().availableAccessCurrent)

        runBlocking {
            backend.execute(SyncForegroundAction.RefreshAndSync, SyncAccountAdmission(ACCOUNT, null, OWNER_TWO))
        }

        assertEquals(1, endpoint.captures.get())
        assertTrue(backend.snapshot().sets.isEmpty())
        assertEquals(OWNER_TWO, backend.snapshot().providerGeneration)
        assertTrue(backend.snapshot().errors.isEmpty())
        assertTrue(backend.snapshot().availableAccessCurrent)
    }


    @Test @Config(sdk = [28, 35])
    fun unboundRefreshAndRemovalInvalidateFailedDiscoveryAndReconfirmOnSuccess() {
        saveFolder()
        val backend = RepositorySyncForegroundBackend(application)
        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
        for (removing in listOf(false, true)) {
            val before = backend.snapshot()
            val reviewed = before.sets.single()
            val saved = preferences.getString("sets", null)
            val previousQueries = documents.queries
            assertTrue(before.availableAccessCurrent)
            assertFalse(before.groups.isEmpty())
            assertFalse(before.available.isEmpty())
            val discoveryFailure = IllegalStateException("owned full discovery failure")
            endpoint.afterAccepted = { request ->
                if (request.operation == "list_resources") throw discoveryFailure
            }
            val action = if (removing) SyncForegroundAction.Remove(reviewed)
                else SyncForegroundAction.RefreshAndSync
            val failure = assertThrows(IllegalStateException::class.java) {
                runBlocking { backend.execute(action) }
            }
            // Coroutine stack recovery may copy the exception across the IO boundary.
            assertEquals(discoveryFailure.javaClass, failure.javaClass)
            assertEquals(discoveryFailure.message, failure.message)
            val failed = backend.snapshot()
            assertNull(failed.accountId)
            assertNull(failed.providerGeneration)
            assertTrue(failed.groups.isEmpty())
            assertTrue(failed.available.isEmpty())
            assertFalse(failed.availableAccessCurrent)
            assertEquals(previousQueries, documents.queries)
            if (removing) {
                assertTrue(SyncRepository(application).sets().isEmpty())
                assertEquals(reviewed, failed.detachedFolder)
            } else {
                assertEquals(saved, preferences.getString("sets", null))
                assertEquals(before.sets, failed.sets)
                assertNull(failed.detachedFolder)
            }

            endpoint.afterAccepted = null
            runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
            val confirmed = backend.snapshot()
            assertEquals(OWNER_ONE, confirmed.providerGeneration)
            assertTrue(confirmed.availableAccessCurrent)
            assertFalse(confirmed.groups.isEmpty())
            assertFalse(confirmed.available.isEmpty())
            assertTrue(confirmed.errors.isEmpty())
        }
    }

    @Test fun pauseResumeUsesStandaloneOwnerAdmissionAndDoesNotRebindAStaleProvider() {
        saveFolder()
        val backend = RecordingBackend(RepositorySyncForegroundBackend(application))
        val owner = makeOwner(backend)
        owner.accessChanged(true)
        awaitOwnerIdle(owner)
        val original = owner.state.value.snapshot.sets.single()
        val action = SyncForegroundAction.SetEnabled(original, false)
        assertTrue(owner.submit(action))
        awaitOwnerIdle(owner)
        assertEquals(SyncAccountAdmission(ACCOUNT, null, OWNER_ONE), backend.admissions.last().second)
        val paused = SyncRepository(application).sets().single()
        assertEquals(original.copy(enabled = false), paused)
        endpoint.generation = OWNER_TWO
        val saved = preferences.getString("sets", null)
        assertTrue(owner.submit(SyncForegroundAction.SetEnabled(paused, true)))
        awaitOwnerIdle(owner)
        assertEquals(saved, preferences.getString("sets", null))
        assertTrue(owner.state.value.snapshot.errors.isNotEmpty())
        assertNull(owner.state.value.snapshot.providerGeneration)
        assertTrue(owner.submit(SyncForegroundAction.RefreshAndSync))
        awaitOwnerIdle(owner)
        assertEquals(OWNER_TWO, owner.state.value.snapshot.providerGeneration)
        assertTrue(owner.submit(SyncForegroundAction.SetEnabled(paused, true)))
        awaitOwnerIdle(owner)
        assertEquals(SyncAccountAdmission(ACCOUNT, null, OWNER_TWO), backend.admissions.last().second)
        assertEquals(original, SyncRepository(application).sets().single())
        assertFalse(application is SyncFeatureHost)
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
    }

    private fun makeOwner(backend: SyncForegroundBackend): SyncForegroundOwner {
        val owner = SyncForegroundOwner(backend)
        val store = ViewModelStore().apply { put("standalone-generation", owner) }
        owners += owner to store
        return owner
    }

    private fun awaitOwnerIdle(owner: SyncForegroundOwner) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        do {
            shadowOf(Looper.getMainLooper()).idle()
            if (!owner.state.value.busy) return
            Thread.sleep(5)
        } while (System.nanoTime() < deadline)
        fail("Owned standalone foreground action did not settle before its deadline")
    }

    private fun saveFolder(creationPending: Boolean = false): String {
        val raw = JSONArray().put(JSONObject()
            .put("id", SET_ID).put("name", "Owned empty folder")
            .apply { if (creationPending) put("resource_creation_pending", true) }
            .put("tree_uri", DocumentsContract.buildTreeDocumentUri(DOCUMENT_AUTHORITY, "root").toString())
            .put("group_ids", JSONArray()).put("last_sync_ms", 0).put("account_id", ACCOUNT)).toString()
        assertTrue(preferences.edit().putString("sets", raw).commit())
        return raw
    }

    private class ActionGate {
        val entered = CompletableDeferred<Unit>()
        val release = CompletableDeferred<Unit>()
    }

    private class RecordingBackend(private val delegate: SyncForegroundBackend) : SyncForegroundBackend by delegate {
        val admissions = Collections.synchronizedList(mutableListOf<Pair<SyncForegroundAction, SyncAccountAdmission?>>())
        @Volatile var nextGate: ActionGate? = null
        override suspend fun execute(action: SyncForegroundAction) = execute(action, null)
        override suspend fun execute(action: SyncForegroundAction, admission: SyncAccountAdmission?) {
            admissions += action to admission
            val gate = nextGate
            nextGate = null
            gate?.entered?.complete(Unit)
            gate?.release?.await()
            delegate.execute(action, admission)
        }
    }

    private data class Request(
        val method: String,
        val operation: String,
        val token: String?,
        val accepted: Boolean,
    )

    private class OwnerEndpoint : ContentProvider() {
        @Volatile var generation = OWNER_ONE
        @Volatile var afterAccepted: ((Request) -> Unit)? = null
        var newFolderResources: JSONArray? = null
        var deniedOperation: String? = null
        val captures = AtomicInteger()
        // Traversal is after joins or while the active writer is held by a test gate.
        val requests = Collections.synchronizedList(mutableListOf<Request>())
        val accepted = Collections.synchronizedList(mutableListOf<Request>())
        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("Unexpected Provider insert")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) =
            error("Unexpected Provider update")
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) =
            error("Unexpected Provider delete")

        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val bundle = checkNotNull(extras)
            check(bundle.getString("app_id") == CenteralClient.APP_ID)
            val request = JSONObject(checkNotNull(bundle.getString("request")))
            val operation = request.getString("operation")
            val token = bundle.getString("expected_provider_generation")
            val current = generation
            when (method) {
                "request" -> check(operation == "get_identity" && !bundle.containsKey("expected_account") && token == null)
                "request_for_account" -> check(operation == "get_identity" && bundle.getString("expected_account") == ACCOUNT && token == null)
                "request_for_owner" -> check(bundle.getString("expected_account") == ACCOUNT && token != null)
                else -> error("Unexpected Provider method: $method")
            }
            val admitted = method != "request_for_owner" || token == current
            val observed = Request(method, operation, token, admitted && operation != deniedOperation)
            requests += observed
            if (!admitted) {
                return response(JSONObject().put("result", "error").put("data", JSONObject()
                    .put("code", "provider_changed")
                    .put("message", "The Provider session changed; refresh Files and retry.")))
            }
            if (operation == deniedOperation) throw SecurityException("This operation is outside the app's approved permissions.")
            accepted += observed
            if (method == "request_for_account") captures.incrementAndGet()
            val data: Any = when (operation) {
                "get_identity" -> JSONObject().put("public_key", ACCOUNT)
                "register_app" -> JSONObject.NULL
                "register_resource" -> {
                    val id = request.getString("id")
                    newFolderResources?.put(JSONObject()
                        .put("key", JSONObject().put("app_id", CenteralClient.APP_ID).put("resource_id", id))
                        .put("kind", request.getString("kind")).put("metadata", request.getJSONObject("metadata"))
                        .put("public_key", sha256(id.toByteArray())))
                    JSONObject.NULL
                }
                "list_groups" -> JSONArray().put(JSONObject().put("id", "owned-group").put("name", "Owned group")
                    .put("members", JSONArray()).put("resources", JSONArray()))
                "list_resources" -> newFolderResources ?: syncFixtureResources(context!!, mapOf(AVAILABLE_ID to "Available owned space"))
                "get_resource_access" -> syncFixtureAccess(request,
                    newFolderResources ?: syncFixtureResources(context!!, mapOf(AVAILABLE_ID to "Available owned space")))
                "log_read" -> JSONArray()
                "kv_get_snapshot_range" -> JSONObject().put("value", JSONObject.NULL)
                    .put("content_hash", JSONObject.NULL).put("total_size", 0)
                else -> error("Unexpected Provider operation: $operation")
            }
            val result = JSONObject().put("result", syncFixtureResult(operation, "applied"))
                .put("data", data)
            if (operation == "get_identity") result.put("provider_generation", current)
            afterAccepted?.invoke(observed)
            return response(result)
        }

        private fun response(result: JSONObject) = Bundle().apply { putString("response", result.toString()) }
    }

    private class EmptyDocuments : ContentProvider() {
        @Volatile var queries = 0
        @Volatile var onNextQuery: (() -> Unit)? = null
        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            queries++
            val callback = onNextQuery
            onNextQuery = null
            callback?.invoke()
            return MatrixCursor(projection ?: emptyArray())
        }
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("Unexpected document insert")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) =
            error("Unexpected document update")
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) =
            error("Unexpected document delete")
    }

    private companion object {
        const val ACCOUNT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        const val SET_ID = "1234567890abcdef1234567890abcdef"
        const val AVAILABLE_ID = "abcdef1234567890abcdef1234567890"
        const val DOCUMENT_AUTHORITY = "standalone.generation.documents"
        const val OWNER_ONE = "opaque native owner / one"
        const val OWNER_TWO = "opaque native owner / two"
    }
}
