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
import androidx.work.ListenableWorker.Result
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import kotlinx.coroutines.withTimeoutOrNull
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

/** Models host admission; JNI generation admission and physical sockets need their own tests. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = EmbeddedSyncGenerationTest.HostApplication::class)
@LooperMode(LooperMode.Mode.PAUSED)
class EmbeddedSyncGenerationTest {
    class HostApplication : Application(), SyncFeatureHost {
        internal val transport = GenerationTransport()
        override val syncProviderTransport: SyncProviderTransport = transport
    }

    internal data class Generations(val account: Long, val provider: Long)
    internal data class Invocation(
        val operation: String,
        val resourceId: String?,
        val expectedAccount: String?,
        val bound: Generations?,
        val accepted: Boolean,
    )

    internal class GenerationTransport : SyncProviderTransport {
        @Volatile var accountGeneration = 1L
        @Volatile var providerEpoch = 10L
        // Callbacks can run on IO. Traversal happens only after the relevant
        // worker joins or while it is held behind the explicit test gate.
        val bindings = Collections.synchronizedList(mutableListOf<Generations>())
        val bindingAdmissions = Collections.synchronizedList(mutableListOf<Long?>())
        val attempts = Collections.synchronizedList(mutableListOf<Invocation>())
        val accepted = Collections.synchronizedList(mutableListOf<Invocation>())
        @Volatile var afterAccepted: ((Invocation) -> Unit)? = null
        private fun generations() = Generations(accountGeneration, providerEpoch)

        override fun forAccount(accountId: String, expectedHostGeneration: Long?, expectedProviderGeneration: String?): SyncProviderTransport {
            check(accountId == ACCOUNT)
            bindingAdmissions += expectedHostGeneration
            if (expectedHostGeneration != null && expectedHostGeneration != accountGeneration) {
                throw CenteralRequestRejected("account_changed",
                    "The Provider session changed; retry this sync operation.", "bind_account", null)
            }
            if (expectedProviderGeneration != null && expectedProviderGeneration != providerEpoch.toString()) {
                throw CenteralRequestRejected("provider_changed",
                    "The Provider session changed; retry this sync operation.", "bind_account", null)
            }
            val captured = generations()
            bindings += captured
            return object : SyncProviderTransport {
                override val providerGeneration: String = captured.provider.toString()
                override fun request(request: String, expectedAccount: String?): String {
                    check(expectedAccount == accountId)
                    return dispatch(request, expectedAccount, captured)
                }
            }
        }

        // Deliberately mirrors the original host: account-only calls permit a
        // replacement generation of the same account. The binding must prevent it.
        override fun request(requestJson: String, expectedAccount: String?): String =
            dispatch(requestJson, expectedAccount, null)

        private fun dispatch(requestJson: String, expectedAccount: String?, bound: Generations?): String {
            val request = JSONObject(requestJson)
            val admitted = (expectedAccount == null || expectedAccount == ACCOUNT) &&
                (bound == null || bound == generations())
            val invocation = Invocation(
                request.getString("operation"),
                request.optString(if (request.getString("operation") == "register_resource") "id" else "resource_id")
                    .takeIf { it.isNotEmpty() },
                expectedAccount, bound, admitted,
            )
            attempts += invocation
            if (!admitted) {
                return JSONObject().put("result", "error").put("data", JSONObject()
                    .put("code", "account_changed")
                    .put("message", "The Provider session changed; retry this sync operation.")).toString()
            }
            // Effects are recorded only after checking both immutable generations.
            accepted += invocation
            val data: Any = when (invocation.operation) {
                "get_identity" -> JSONObject().put("public_key", ACCOUNT)
                "register_app", "register_resource" -> JSONObject.NULL
                "list_groups", "log_read" -> JSONArray()
                "list_resources" -> syncFixtureResources(RuntimeEnvironment.getApplication())
                "get_resource_access" -> syncFixtureAccess(request, syncFixtureResources(RuntimeEnvironment.getApplication()))
                "kv_get_snapshot_range" -> JSONObject().put("value", JSONObject.NULL)
                    .put("content_hash", JSONObject.NULL).put("total_size", 0)
                else -> error("Unexpected generation fixture operation: ${invocation.operation}")
            }
            afterAccepted?.invoke(invocation)
            return JSONObject().put("result", syncFixtureResult(invocation.operation, "applied")).put("data", data).toString()
        }
    }

    private val application: HostApplication get() = RuntimeEnvironment.getApplication() as HostApplication
    private val transport get() = application.transport
    private lateinit var documents: EmptyDocuments
    private val preferences get() = application.getSharedPreferences("sync", Context.MODE_PRIVATE)

    @Before fun prepare() {
        assertTrue(preferences.edit().clear().commit())
        transport.bindings.clear()
        transport.bindingAdmissions.clear()
        transport.attempts.clear()
        transport.accepted.clear()
        transport.accountGeneration = 1L
        transport.providerEpoch = 10L
        transport.afterAccepted = null
        documents = EmptyDocuments().also {
            it.attachInfo(application, ProviderInfo().apply {
                authority = DOCUMENT_AUTHORITY; exported = true; grantUriPermissions = true
            })
            ShadowContentResolver.registerProviderInternal(DOCUMENT_AUTHORITY, it)
        }
    }

    @After fun closedOwners() {
        assertFalse(SyncRepository(application).busy.value)
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
        assertEquals(ShadowSyncLocalSocket.counts().first, ShadowSyncLocalSocket.counts().second)
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
    }

    @Test fun oneScopedClientKeepsOneBindingAcrossMultipleRequests() {
        val scoped = CenteralClient(application).forAccount(ACCOUNT)

        assertEquals(ACCOUNT, scoped.currentAccount())
        scoped.registerApp()
        scoped.registerApp()

        assertEquals(listOf(Generations(1, 10)), transport.bindings)
        assertEquals(listOf("get_identity", "register_app", "register_app"),
            transport.accepted.map { it.operation })
        assertTrue(transport.accepted.all { it.expectedAccount == ACCOUNT && it.bound == Generations(1, 10) })
    }

    @Test fun sameAccountReentryRejectsOldBindingBeforeEffectAndNewBindingSucceeds() {
        val scoped = CenteralClient(application).forAccount(ACCOUNT)
        scoped.registerApp()
        transport.accountGeneration++
        val acceptedBefore = transport.accepted.size

        val failure = assertThrows(CenteralRequestRejected::class.java) { scoped.registerApp() }

        assertEquals("account_changed", failure.code)
        assertEquals(acceptedBefore, transport.accepted.size)
        assertEquals(Generations(1, 10), transport.attempts.last().bound)
        assertFalse(transport.attempts.last().accepted)
        CenteralClient(application).forAccount(ACCOUNT).registerApp()
        assertEquals(listOf(Generations(1, 10), Generations(2, 10)), transport.bindings)
        assertEquals(Generations(2, 10), transport.accepted.last().bound)
    }

    @Test fun providerRestartRejectsOldBindingEvenWithoutAccountGenerationChange() {
        val scoped = CenteralClient(application).forAccount(ACCOUNT)
        scoped.registerApp()
        transport.providerEpoch++
        val acceptedBefore = transport.accepted.size

        val failure = assertThrows(CenteralRequestRejected::class.java) { scoped.registerApp() }

        assertEquals("account_changed", failure.code)
        assertEquals(acceptedBefore, transport.accepted.size)
        assertEquals(Generations(1, 10), transport.attempts.last().bound)
        assertFalse(transport.attempts.last().accepted)
        CenteralClient(application).forAccount(ACCOUNT).registerApp()
        assertEquals(listOf(Generations(1, 10), Generations(1, 11)), transport.bindings)
        assertEquals(Generations(1, 11), transport.accepted.last().bound)
    }

    @Test fun workerScanCannotContinueInReplacementSessionAndFreshWorkerCanRetry() {
        val saved = saveFolders(FIRST_SET)
        var acceptedBeforeReplacement = -1
        val observer = SyncRepository(application)
        var firstActivity: SyncFolderActivity? = null
        documents.onNextQuery = {
            firstActivity = observer.folderActivity(observer.sets(), ACCOUNT, "10")
            assertNotNull("Only the actual admitted scan publishes folder activity", firstActivity)
            assertEquals(SyncLocalPhase.Scanning, firstActivity!!.progress.phase)
            assertNull("Scan totals are not known yet", firstActivity!!.progress.plannedChanges)
            acceptedBeforeReplacement = transport.accepted.size
            transport.accountGeneration++
        }

        assertEquals(Result.retry(), runBlocking { runSyncWork(application) })

        assertTrue("The actual SAF scan must reach the generation-change boundary", documents.queries > 0)
        assertTrue(acceptedBeforeReplacement > 0)
        assertEquals(acceptedBeforeReplacement, transport.accepted.size)
        assertEquals("get_identity", transport.attempts.last().operation)
        assertFalse(transport.attempts.last().accepted)
        assertEquals(listOf(Generations(1, 10)), transport.bindings)
        assertEquals(saved, preferences.getString("sets", null))
        assertFalse(preferences.contains("manifest.$FIRST_SET"))
        assertEquals(0L, SyncRepository(application).sets().single().lastSyncMs)
        assertEquals(SyncLocalResultView.NotRecorded, SyncRepository(application).localResults().getValue(FIRST_SET))
        assertTrue(SyncRepository(application).lastError().orEmpty().contains("Provider session changed"))
        assertNull(observer.folderActivity(observer.sets(), ACCOUNT, "10"))
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
        documents.onNextQuery = {
            val next = checkNotNull(observer.folderActivity(observer.sets(), ACCOUNT, "10"))
            assertNotEquals(firstActivity!!.token, next.token)
            assertEquals(SyncLocalPhase.Scanning, next.progress.phase)
            assertNull(next.progress.plannedChanges)
        }
        var finalizingObserved = false
        transport.afterAccepted = { invocation ->
            val current = observer.folderActivity(observer.sets(), ACCOUNT, "10")
            if (invocation.operation == "get_identity" && current?.progress?.phase == SyncLocalPhase.Finalizing) {
                finalizingObserved = true
                assertEquals(0, current.progress.completedChanges)
                assertEquals(0, current.progress.plannedChanges)
                assertEquals(0L, observer.sets().single().lastSyncMs)
                assertEquals(SyncLocalResultView.NotRecorded, observer.localResults().getValue(FIRST_SET))
            }
        }

        assertEquals(Result.success(), runBlocking { runSyncWork(application) })
        transport.afterAccepted = null
        assertTrue("Even an empty plan remains finalizing before the durable result", finalizingObserved)
        assertNull(observer.folderActivity(observer.sets(), ACCOUNT, "10"))

        assertEquals(listOf(Generations(1, 10), Generations(2, 10)), transport.bindings)
        assertTrue(SyncRepository(application).sets().single().lastSyncMs > 0)
        assertNotNull(preferences.getString("manifest.$FIRST_SET", null))
        assertNull(SyncRepository(application).lastError())
        val result = SyncRepository(application).localResults().getValue(FIRST_SET) as SyncLocalResultView.Recorded
        assertEquals(0, result.result.outgoingChanges)
        assertEquals(0, result.result.incomingChanges)
        assertEquals(SyncRepository(application).sets().single().lastSyncMs, result.result.completedAtMs)
        assertTrue(transport.accepted.drop(acceptedBeforeReplacement)
            .filter { it.expectedAccount != null }.all { it.bound == Generations(2, 10) })
    }

    @Test fun folderBatchCannotRebindAndSameRepositoryReleasesBindingAfterFailure() {
        saveFolders(FIRST_SET, SECOND_SET)
        val repository = SyncRepository(application)
        var acceptedBeforeReplacement = -1
        transport.afterAccepted = { invocation ->
            // The first folder has committed before the second folder's bound
            // identity check. Replace that owner before its next request.
            if (invocation.operation == "get_identity" &&
                preferences.contains("manifest.$FIRST_SET") &&
                !preferences.contains("manifest.$SECOND_SET")) {
                transport.afterAccepted = null
                acceptedBeforeReplacement = transport.accepted.size
                transport.providerEpoch++
            }
        }

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            runBlocking { repository.syncAll() }
        }

        assertEquals("account_changed", failure.code)
        assertTrue(acceptedBeforeReplacement > 0)
        assertEquals(acceptedBeforeReplacement, transport.accepted.size)
        assertEquals(listOf(Generations(1, 10)), transport.bindings)
        assertTrue(repository.sets().single { it.id == FIRST_SET }.lastSyncMs > 0)
        assertEquals(0L, repository.sets().single { it.id == SECOND_SET }.lastSyncMs)
        assertNotNull(preferences.getString("manifest.$FIRST_SET", null))
        assertFalse(preferences.contains("manifest.$SECOND_SET"))
        assertFalse(transport.accepted.any { it.resourceId?.startsWith("sync/$SECOND_SET/") == true })
        assertFalse(repository.busy.value)
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())

        // Reusing the instance also detects an owned-operation cache left behind
        // on failure; a fresh Worker alone would not expose that lifecycle defect.
        assertEquals(SyncReport(), runBlocking { repository.syncAll() })

        assertEquals(listOf(Generations(1, 10), Generations(1, 11)), transport.bindings)
        assertTrue(repository.sets().all { it.lastSyncMs > 0 })
        assertNotNull(preferences.getString("manifest.$SECOND_SET", null))
        assertNull(repository.lastError())
        assertTrue(transport.accepted.drop(acceptedBeforeReplacement)
            .filter { it.expectedAccount != null }.all { it.bound == Generations(1, 11) })
    }

    @Test fun foregroundRefreshCannotSwitchSessionBetweenDiscoveryAndSync() {
        val saved = saveFolders(FIRST_SET)
        val backend = RepositorySyncForegroundBackend(application)
        var acceptedBeforeReplacement = -1
        transport.afterAccepted = { invocation ->
            if (invocation.operation == "list_resources") {
                transport.afterAccepted = null
                acceptedBeforeReplacement = transport.accepted.size
                transport.accountGeneration++
            }
        }

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }
        }

        assertEquals("account_changed", failure.code)
        assertTrue(acceptedBeforeReplacement > 0)
        assertEquals(listOf(Generations(1, 10)), transport.bindings)
        assertTrue(transport.accepted.drop(acceptedBeforeReplacement)
            .all { it.operation == "get_identity" && it.expectedAccount == null })
        assertFalse(transport.accepted.any { it.operation == "register_resource" })
        assertEquals(0, documents.queries)
        assertEquals(saved, preferences.getString("sets", null))
        assertFalse(preferences.contains("manifest.$FIRST_SET"))
        assertFalse(SyncRepository(application).busy.value)
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())

        runBlocking { backend.execute(SyncForegroundAction.RefreshAndSync) }

        assertEquals(listOf(Generations(1, 10), Generations(2, 10)), transport.bindings)
        assertTrue(backend.snapshot().sets.single().lastSyncMs > 0)
        assertNotNull(preferences.getString("manifest.$FIRST_SET", null))
        assertTrue(transport.accepted.drop(acceptedBeforeReplacement)
            .filter { it.expectedAccount != null }.all { it.bound == Generations(2, 10) })
        assertTrue(backend.snapshot().errors.isEmpty())
    }

    @Test fun overlappingIndependentScopesOnSameRepositoryKeepDifferentBindings() = runBlocking {
        withTimeout(5_000) {
            val repository = SyncRepository(application)
            val firstReady = CompletableDeferred<Unit>()
            val releaseFirst = CompletableDeferred<Unit>()
            val first = async {
                repository.withAccountOperation {
                    repository.discover()
                    firstReady.complete(Unit)
                    releaseFirst.await()
                    runCatching { repository.discover() }.exceptionOrNull()
                }
            }
            try {
                firstReady.await()
                transport.accountGeneration++
                val second = async {
                    repository.withAccountOperation {
                        repository.discover()
                        repository.discover()
                    }
                }
                second.await()
                assertEquals(listOf(Generations(1, 10), Generations(2, 10)), transport.bindings)
                val acceptedBeforeOldScope = transport.accepted.size
                releaseFirst.complete(Unit)
                val failure = first.await()
                assertTrue(failure is CenteralRequestRejected)
                assertEquals("account_changed", (failure as CenteralRequestRejected).code)
                assertEquals(acceptedBeforeOldScope, transport.accepted.size)
                assertEquals(2, transport.bindings.size)
                repository.discover()
                assertEquals(listOf(Generations(1, 10), Generations(2, 10), Generations(2, 10)), transport.bindings)
            } finally {
                releaseFirst.complete(Unit)
                withContext(NonCancellable) { first.cancelAndJoin() }
            }
        }
    }

    @Test fun queuedPickerCancellationSettlesAfterOwnerClosesWithoutBindingReplacement() = runBlocking {
        withTimeout(5_000) {
            saveFolders(FIRST_SET)
            val repository = SyncRepository(application)
            val preparation = "generation-cleanup"
            val picker = PendingFolderPicker(preferences)
            picker.begin(PendingFolderOperation("Retained draft", emptySet(), null, ACCOUNT), preparation)
            val savedJournal = preferences.getString("pending_folder_picker", null)
            val enteredScan = CountDownLatch(1)
            val releaseScan = CountDownLatch(1)
            documents.onNextQuery = {
                enteredScan.countDown()
                check(releaseScan.await(5, TimeUnit.SECONDS)) { "Owned scan was not released" }
            }
            val active = async(Dispatchers.Default) {
                runCatching { repository.syncAll() }.exceptionOrNull()
            }
            var cleanup: kotlinx.coroutines.Deferred<Unit>? = null
            try {
                assertTrue(withContext(Dispatchers.IO) { enteredScan.await(3, TimeUnit.SECONDS) })
                transport.accountGeneration++
                val queued = async(Dispatchers.IO, start = CoroutineStart.UNDISPATCHED) {
                    repository.cancelPreparedFolderSelection(preparation)
                }
                cleanup = queued
                assertNull(withTimeoutOrNull(100) { queued.await(); true })
                assertEquals(savedJournal, preferences.getString("pending_folder_picker", null))
                assertEquals(listOf(Generations(1, 10)), transport.bindings)
                releaseScan.countDown()
                assertTrue(active.await() is CenteralRequestRejected)
                queued.await()
                assertFalse(picker.hasPending())
                assertFalse(preferences.contains("pending_folder_picker"))
                assertEquals(listOf(Generations(1, 10)), transport.bindings)
                assertFalse(preferences.contains("manifest.$FIRST_SET"))
            } finally {
                releaseScan.countDown()
                withContext(NonCancellable) {
                    active.cancelAndJoin()
                    cleanup?.cancelAndJoin()
                }
            }
        }
    }

    @Test @Config(sdk = [28, 35]) fun staleRemoveAdmissionStillSettlesLocalConfigurationBeforeRejectingRemoteDiscovery() {
        saveFolders(FIRST_SET)
        val backend = RepositorySyncForegroundBackend(application)
        val reviewed = backend.snapshot().sets.single()
        transport.accountGeneration++

        val failure = assertThrows(CenteralRequestRejected::class.java) {
            runBlocking {
                backend.execute(SyncForegroundAction.Remove(reviewed), SyncAccountAdmission(ACCOUNT, 1L))
            }
        }

        assertEquals("account_changed", failure.code)
        assertTrue(backend.snapshot().sets.isEmpty())
        assertTrue(transport.attempts.isEmpty())
        assertTrue(transport.bindings.isEmpty())
        assertEquals(listOf(1L), transport.bindingAdmissions)
        assertEquals(0, documents.queries)
        assertTrue(backend.snapshot().errors.any { it.contains("Provider session changed") })
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())

        runBlocking {
            backend.execute(SyncForegroundAction.RefreshAndSync, SyncAccountAdmission(ACCOUNT, 2L))
        }

        assertEquals(listOf(1L, 2L), transport.bindingAdmissions)
        assertEquals(listOf(Generations(2, 10)), transport.bindings)
        assertTrue(backend.snapshot().sets.isEmpty())
        assertTrue(backend.snapshot().errors.isEmpty())
        assertFalse(preferences.contains("origin"))
    }

    @Test fun queuedForegroundNativeBindingCannotSwitchWhileAnotherScanOwnsRepositoryMutex() = runBlocking {
        withTimeout(5_000) {
            val saved = saveFolders(FIRST_SET)
            val activeRepository = SyncRepository(application)
            val backend = RepositorySyncForegroundBackend(application)
            val enteredScan = CountDownLatch(1)
            val releaseScan = CountDownLatch(1)
            val capturedBeforeQueue = CompletableDeferred<Unit>()
            documents.onNextQuery = {
                enteredScan.countDown()
                check(releaseScan.await(5, TimeUnit.SECONDS)) { "Owned scan was not released" }
            }
            val active = async(Dispatchers.Default) {
                runCatching { activeRepository.syncAll() }.exceptionOrNull()
            }
            var waiting: kotlinx.coroutines.Deferred<Throwable?>? = null
            try {
                assertTrue(withContext(Dispatchers.IO) { enteredScan.await(3, TimeUnit.SECONDS) })
                transport.afterAccepted = { invocation ->
                    if (transport.bindings.size == 2 && invocation.operation == "get_identity") {
                        transport.afterAccepted = null
                        capturedBeforeQueue.complete(Unit)
                    }
                }
                val queued = async {
                    runCatching {
                        backend.execute(SyncForegroundAction.RefreshAndSync, SyncAccountAdmission(ACCOUNT, 1L))
                    }.exceptionOrNull()
                }
                waiting = queued
                capturedBeforeQueue.await()
                assertEquals(listOf(Generations(1, 10), Generations(1, 10)), transport.bindings)
                assertFalse(queued.isCompleted)
                val acceptedBeforeReplacement = transport.accepted.size
                transport.providerEpoch++
                releaseScan.countDown()

                assertTrue(active.await() is CenteralRequestRejected)
                assertTrue(queued.await() is CenteralRequestRejected)
                assertEquals(acceptedBeforeReplacement, transport.accepted.size)
                assertEquals(1, documents.queries)
                assertEquals(saved, preferences.getString("sets", null))
                assertFalse(preferences.contains("manifest.$FIRST_SET"))
                assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())

                backend.execute(SyncForegroundAction.RefreshAndSync, SyncAccountAdmission(ACCOUNT, 1L))
                assertEquals(listOf(Generations(1, 10), Generations(1, 10), Generations(1, 11)), transport.bindings)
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

    @Test fun queuedForegroundAdmissionCannotBindSameAccountReplacementBeforeFirstRequest() {
        val saved = saveFolders(FIRST_SET)
        val real = RepositorySyncForegroundBackend(application)
        val entered = CompletableDeferred<SyncAccountAdmission?>()
        val release = CompletableDeferred<Unit>()
        val gated = object : SyncForegroundBackend by real {
            override suspend fun execute(action: SyncForegroundAction, admission: SyncAccountAdmission?) {
                entered.complete(admission)
                release.await()
                real.execute(action, admission)
            }
        }
        val owner = SyncForegroundOwner(gated)
        val store = ViewModelStore().apply { put("generation-test", owner) }
        try {
            owner.embeddedContextChanged(ACCOUNT, 1L, visible = true)
            shadowOf(Looper.getMainLooper()).idle()
            assertTrue(entered.isCompleted)
            assertTrue(owner.state.value.busy)
            assertEquals(SyncAccountAdmission(ACCOUNT, 1L), runBlocking { entered.await() })
            assertTrue(transport.attempts.isEmpty())
            transport.accountGeneration++
            release.complete(Unit)
            awaitOwnerIdle(owner)

            assertTrue(owner.state.value.snapshot.errors.any { it.contains("Provider session changed") })
            assertEquals(listOf(1L), transport.bindingAdmissions)
            assertTrue(transport.bindings.isEmpty())
            assertTrue(transport.accepted.all { it.operation == "get_identity" && it.expectedAccount == null })
            assertEquals(0, documents.queries)
            assertEquals(saved, preferences.getString("sets", null))
            assertFalse(preferences.contains("manifest.$FIRST_SET"))

            owner.embeddedContextChanged(ACCOUNT, 2L, visible = true)
            awaitOwnerIdle(owner)
            assertEquals(listOf(1L, 2L), transport.bindingAdmissions)
            assertEquals(listOf(Generations(2, 10)), transport.bindings)
            assertTrue(owner.state.value.snapshot.sets.single().lastSyncMs > 0)
            assertTrue(owner.state.value.snapshot.errors.isEmpty())
        } finally {
            release.complete(Unit)
            store.clear()
            awaitOwnerIdle(owner)
        }
    }

    private fun awaitOwnerIdle(owner: SyncForegroundOwner) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
        do {
            shadowOf(Looper.getMainLooper()).idle()
            if (!owner.state.value.busy) return
            Thread.sleep(5)
        } while (System.nanoTime() < deadline)
        fail("Owned foreground action did not settle before its bounded deadline")
    }

    @Test fun resolverTransportCapturesAccountThenUsesOwnerBoundBinderContract() {
        val endpoint = RecordingEndpoint().also {
            it.attachInfo(application, ProviderInfo().apply { authority = ProviderAccess.AUTHORITY; exported = true })
            ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, it)
        }
        // Force the standalone resolver path even though this test Application
        // exposes an embedded transport.
        val scoped = CenteralClient(application.contentResolver).forAccount(ACCOUNT)

        scoped.registerApp()
        scoped.registerApp()

        assertEquals(3, endpoint.calls.size)
        val (captureMethod, captureExtras) = endpoint.calls.first()
        assertEquals("request_for_account", captureMethod)
        assertEquals(setOf("app_id", "request", "expected_account"), captureExtras.keySet())
        assertEquals(CenteralClient.APP_ID, captureExtras.getString("app_id"))
        assertEquals(ACCOUNT, captureExtras.getString("expected_account"))
        assertEquals("get_identity", JSONObject(captureExtras.getString("request")!!).getString("operation"))
        endpoint.calls.drop(1).forEach { (method, extras) ->
            assertEquals("request_for_owner", method)
            assertEquals(setOf("app_id", "request", "expected_account", "expected_provider_generation"), extras.keySet())
            assertEquals(CenteralClient.APP_ID, extras.getString("app_id"))
            assertEquals(ACCOUNT, extras.getString("expected_account"))
            assertEquals("recording-owner", extras.getString("expected_provider_generation"))
            assertEquals("register_app", JSONObject(extras.getString("request")!!).getString("operation"))
        }
        assertEquals("recording-owner", scoped.providerGeneration)
        assertTrue(transport.bindings.isEmpty())
        assertTrue(transport.attempts.isEmpty())
    }


    @Test fun automaticSyncPreferenceIsLegacyCompatibleStrictAndPersistent() {
        val raw = saveFolders(FIRST_SET)
        val repository = SyncRepository(application)
        var original = repository.sets().single()
        assertTrue(original.enabled)
        val resultKey = LOCAL_RESULT_PREFIX + original.id
        assertEquals(SyncLocalResultView.NotRecorded, repository.localResults().getValue(original.id))
        val known = SyncLocalResultCodec.encode(original, SyncReport(2, 1, 3), 123L, "historical-owner")
        val parsed = SyncLocalResultCodec.decode(known, original) as SyncLocalResultView.Recorded
        assertEquals(SyncLocalResult(123L, 2, 1, 3, original.mode, "historical-owner"), parsed.result)
        assertTrue(preferences.edit().putString(resultKey, known).commit())
        val displayed = original.copy(lastSyncMs = 123L)
        assertEquals(parsed, repository.localResults(listOf(displayed)).getValue(original.id))
        assertEquals("The snapshot's exact displayed row is used, not a second sets() read",
            SyncLocalResultView.Unavailable, repository.localResults().getValue(original.id))
        for (replacement in listOf(displayed.copy(accountId = "f".repeat(64)),
            displayed.copy(treeUri = "content://test.documents/tree/other-root"), displayed.copy(lastSyncMs = 124L))) {
            assertEquals(SyncLocalResultView.Unavailable, repository.localResults(listOf(replacement)).getValue(original.id))
        }
        for (malformed in listOf("not-json", JSONObject(known).put("version", 2).toString(),
            JSONObject(known).put("outgoing_changes", -1).toString(),
            JSONObject(known).put("incoming_changes", "1").toString(),
            JSONObject(known).put("provider_generation", 42L).toString(),
            JSONObject(known).put("tree_document_id", "another-root").toString(),
            JSONObject(known).put("account_id", "f".repeat(64)).toString(),
            JSONObject(known).put("set_id", "e".repeat(32)).toString())) {
            assertTrue(preferences.edit().putString(resultKey, malformed).commit())
            assertEquals(SyncLocalResultView.Unavailable, repository.localResults().getValue(original.id))
            assertEquals(original, repository.sets().single())
            assertEquals(malformed, preferences.getString(resultKey, null))
        }
        val unknown = JSONObject(known).put("version", 9).toString()
        assertTrue(preferences.edit().putString(resultKey, unknown).commit())
        runBlocking { repository.sync(original) }
        assertEquals(unknown, preferences.getString(resultKey, null))
        assertTrue(repository.sets().single().lastSyncMs > 0)
        assertEquals(SyncLocalResultView.Unavailable, repository.localResults().getValue(original.id))
        original = repository.sets().single()
        val queriesBeforePause = documents.queries
        val beforeCalls = transport.accepted.size
        val paused = runBlocking { repository.setEnabled(original, false) }
        assertEquals(original.copy(enabled = false), paused)
        assertEquals(paused, SyncRepository(application).sets().single())
        assertTrue(transport.accepted.drop(beforeCalls).all { it.operation == "get_identity" })
        assertEquals(queriesBeforePause, documents.queries)
        assertEquals(unknown, preferences.getString(resultKey, null))
        assertTrue(application.contentResolver.persistedUriPermissions.isEmpty())
        for (value in listOf("false", 0, JSONObject.NULL)) {
            val malformed = JSONArray(raw).apply { getJSONObject(0).put("enabled", value) }.toString()
            assertTrue(preferences.edit().putString("sets", malformed).commit())
            assertThrows(IllegalArgumentException::class.java) { SyncRepository(application).sets() }
            assertEquals(malformed, preferences.getString("sets", null))
        }
    }

    @Test fun pausedFoldersAreSkippedByFreshWorkerAndRejectedByStaleManualSync() {
        saveFolders(FIRST_SET, SECOND_SET)
        val repository = SyncRepository(application)
        val first = repository.sets().first()
        val paused = runBlocking { repository.setEnabled(first, false) }
        val recreated = SyncRepository(application)
        runBlocking { recreated.syncAll() }
        assertEquals(paused, recreated.sets().first())
        assertTrue(recreated.sets().last().lastSyncMs > 0)
        assertFalse(preferences.contains("manifest.$FIRST_SET"))
        assertTrue(preferences.contains("manifest.$SECOND_SET"))
        assertFalse(transport.accepted.any { it.resourceId?.startsWith("sync/$FIRST_SET/") == true })
        val queries = documents.queries
        assertThrows(IllegalStateException::class.java) { runBlocking { recreated.sync(first) } }
        assertEquals(queries, documents.queries)
        val resumed = runBlocking { recreated.setEnabled(paused, true) }
        assertEquals(first, resumed)
        runBlocking { recreated.sync(resumed) }
        assertTrue(recreated.sets().first().lastSyncMs > 0)
        assertTrue(preferences.contains("manifest.$FIRST_SET"))
    }

    @Test fun pauseRejectsChangedConfigurationDuplicateIdentityAndRetiredProvider() {
        val raw = saveFolders(FIRST_SET)
        val repository = SyncRepository(application)
        val original = repository.sets().single()
        for (replacement in listOf(
            JSONArray(raw).apply { getJSONObject(0).put("name", "Changed folder") }.toString(),
            JSONArray(raw).apply { put(JSONObject(getJSONObject(0).toString())) }.toString(),
        )) {
            assertTrue(preferences.edit().putString("sets", replacement).commit())
            assertThrows(IllegalStateException::class.java) { runBlocking { repository.setEnabled(original, false) } }
            assertEquals(replacement, preferences.getString("sets", null))
        }
        assertTrue(preferences.edit().putString("sets", raw).commit())
        for (replaceAccount in listOf(false, true)) {
            val admission = SyncAccountAdmission(ACCOUNT, transport.accountGeneration, transport.providerEpoch.toString())
            assertThrows(CenteralRequestRejected::class.java) {
                runBlocking {
                    repository.withAccountOperation(admission, captureBeforeQueue = true) {
                        if (replaceAccount) transport.accountGeneration++ else transport.providerEpoch++
                        repository.setEnabled(original, false)
                    }
                }
            }
            assertEquals(raw, preferences.getString("sets", null))
        }
        assertEquals(0, documents.queries)
    }

    @Test fun pauseWaitsForActiveSyncCleanupAndDoesNotOverwriteItsCompletedSnapshot() = runBlocking {
        withTimeout(10_000) {
            saveFolders(FIRST_SET)
            val repository = SyncRepository(application)
            val original = repository.sets().single()
            val backend = RepositorySyncForegroundBackend(application)
            backend.execute(SyncForegroundAction.RefreshSharing, SyncAccountAdmission(ACCOUNT, 1L, "10"))
            val observed = mutableListOf<SyncFolderActivity?>()
            var observer: AutoCloseable? = null
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            documents.onNextQuery = {
                entered.countDown()
                check(release.await(5, TimeUnit.SECONDS)) { "Owned scan was not released" }
            }
            val startedAt = System.nanoTime()
            val activeOutcome = java.util.concurrent.atomic.AtomicReference<String?>(null)
            val active = async(Dispatchers.Default) { repository.sync(original) }
            active.invokeOnCompletion { cause -> activeOutcome.set(cause?.javaClass?.name ?: "completed") }
            var waiting: kotlinx.coroutines.Deferred<Throwable?>? = null
            var scanEntryFailure: AssertionError? = null
            fun scanEntryDiagnostics(): String {
                val operations = synchronized(transport.attempts) {
                    transport.attempts.takeLast(16).map { "${it.operation}:${it.accepted}" }
                }
                return "elapsedMs=${TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startedAt)}, " +
                    "activeCompleted=${active.isCompleted}, activeCancelled=${active.isCancelled}, " +
                    "activeOutcome=${activeOutcome.get()}, busy=${repository.busy.value}, " +
                    "queries=${documents.queries}, operations=$operations"
            }
            fun reportScanEntryFailure(primary: Throwable, phase: String) {
                try { println("Owned scan entry $phase: ${scanEntryDiagnostics()}") }
                catch (evidenceFailure: Throwable) { primary.addSuppressed(evidenceFailure) }
            }
            try {
                observer = backend.observe { observed += backend.snapshot().folderActivity }
                shadowOf(android.os.Looper.getMainLooper()).idle()
                val enteredScan = withContext(Dispatchers.IO) { entered.await(3, TimeUnit.SECONDS) }
                try { assertTrue(enteredScan) } catch (failure: AssertionError) {
                    scanEntryFailure = failure
                    reportScanEntryFailure(failure, "failure")
                    throw failure
                }
                val activity = checkNotNull(repository.folderActivity(listOf(original), ACCOUNT, "10"))
                assertEquals(original, activity.set)
                assertNull("Unadmitted worker host generation stays unknown", activity.accountGeneration)
                assertEquals(activity, SyncRepository(application).folderActivity(listOf(original), ACCOUNT, "10"))
                shadowOf(android.os.Looper.getMainLooper()).idle()
                assertEquals("The actual backend collector delivers the admitted scan", activity, observed.last())
                val completedObserver = observer
                observer = null
                completedObserver!!.close()
                val deliveriesAfterClose = observed.size
                assertNull(repository.folderActivity(listOf(original.copy(treeUri = original.treeUri + "-other")), ACCOUNT, "10"))
                assertNull(repository.folderActivity(listOf(original, original), ACCOUNT, "10"))
                assertNull(repository.folderActivity(listOf(original), "other-account", "10"))
                assertNull(repository.folderActivity(listOf(original), ACCOUNT, "11"))
                assertNull(repository.folderActivity(listOf(original), ACCOUNT, null))
                val otherStore = object : android.content.ContextWrapper(application) {
                    override fun getSharedPreferences(name: String, mode: Int): android.content.SharedPreferences =
                        application.getSharedPreferences("activity-other-store", mode)
                }
                assertNull(SyncRepository(otherStore).folderActivity(listOf(original), ACCOUNT, "10"))
                val submitted = CompletableDeferred<Unit>()
                val queued = async(Dispatchers.IO) {
                    repository.withAccountOperation(SyncAccountAdmission(ACCOUNT, 1L, "10"), captureBeforeQueue = true) {
                        submitted.complete(Unit)
                        runCatching { repository.setEnabled(original, false) }.exceptionOrNull()
                    }
                }
                waiting = queued
                submitted.await()
                assertNull(withTimeoutOrNull(100) { queued.await(); true })
                assertTrue(repository.sets().single().enabled)
                assertEquals(0L, repository.sets().single().lastSyncMs)
                release.countDown()
                active.await()
                assertNull(repository.folderActivity(listOf(original), ACCOUNT, "10"))
                shadowOf(android.os.Looper.getMainLooper()).idle()
                assertEquals("Closed backend observer receives no completion event", deliveriesAfterClose, observed.size)
                assertTrue(queued.await() is IllegalStateException)
                val completed = repository.sets().single()
                assertTrue(completed.enabled && completed.lastSyncMs > 0)
                val paused = repository.setEnabled(completed, false)
                assertEquals(completed.copy(enabled = false), paused)
                assertFalse(repository.busy.value)
            } finally {
                val remainingObserver = observer
                observer = null
                try {
                    remainingObserver?.close()
                } finally {
                    release.countDown()
                    withContext(NonCancellable) { active.cancelAndJoin(); waiting?.cancelAndJoin() }
                    scanEntryFailure?.let { reportScanEntryFailure(it, "cleanup") }
                }
            }
        }
    }

    @Test fun heldForegroundSyncRestoresSameActivityOnVisibleReturnWithoutAnotherOperation() = runBlocking {
        withTimeout(10_000) {
            saveFolders(FIRST_SET)
            val repository = SyncRepository(application)
            val original = repository.sets().single()
            val real = RepositorySyncForegroundBackend(application)
            real.execute(SyncForegroundAction.RefreshSharing, SyncAccountAdmission(ACCOUNT, 1L, "10"))
            val executions = mutableListOf<SyncForegroundAction>()
            val backend = object : SyncForegroundBackend by real {
                override suspend fun execute(action: SyncForegroundAction, admission: SyncAccountAdmission?) {
                    executions += action
                    real.execute(action, admission)
                }
            }
            val owner = SyncForegroundOwner(backend)
            val store = ViewModelStore().apply { put("held-visible-sync", owner) }
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            documents.onNextQuery = {
                entered.countDown()
                check(release.await(5, TimeUnit.SECONDS)) { "Owned scan was not released" }
            }
            try {
                owner.embeddedContextChanged(ACCOUNT, 1L, visible = true)
                // The real backend resumes on paused Main after its initial IO
                // admission. Advance that ordinary continuation within the same bound.
                val entryDeadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
                while (entered.count != 0L && System.nanoTime() < entryDeadline) {
                    shadowOf(Looper.getMainLooper()).idle()
                    if (entered.count != 0L) Thread.sleep(2)
                }
                val operations = synchronized(transport.attempts) {
                    transport.attempts.takeLast(16).map { "${it.operation}:${it.accepted}" }
                }
                assertTrue("Held scan entry: busy=${owner.state.value.busy}, " +
                    "repositoryBusy=${repository.busy.value}, executions=$executions, " +
                    "queries=${documents.queries}, operations=$operations, " +
                    "errors=${owner.state.value.snapshot.errors}", entered.count == 0L)
                shadowOf(Looper.getMainLooper()).idle()
                val activity = checkNotNull(owner.state.value.snapshot.folderActivity)
                assertEquals(original, activity.set)
                assertNull("A held scan has no invented current-file payload", activity.progress.currentFile)
                assertEquals(1L, activity.accountGeneration)
                assertEquals(activity, repository.folderActivity(listOf(original), ACCOUNT, "10"))
                assertTrue(owner.state.value.busy)
                assertEquals(listOf(SyncForegroundAction.RefreshAndSync), executions)
                val requests = transport.attempts.size
                val queries = documents.queries
                val completion = owner.state.value.completionRevision

                owner.embeddedContextChanged(ACCOUNT, 1L, visible = false)
                assertNull(owner.state.value.snapshot.folderActivity)
                owner.embeddedContextChanged(ACCOUNT, 1L, visible = true)
                assertEquals("No new flow emission is needed on return", activity,
                    owner.state.value.snapshot.folderActivity)
                owner.accessChanged(false)
                assertNull(owner.state.value.snapshot.folderActivity)
                owner.accessChanged(true)
                assertEquals(activity, owner.state.value.snapshot.folderActivity)
                shadowOf(Looper.getMainLooper()).idle()
                assertTrue(owner.state.value.busy)
                assertEquals(completion, owner.state.value.completionRevision)
                assertEquals(listOf(SyncForegroundAction.RefreshAndSync), executions)
                assertEquals(requests, transport.attempts.size)
                assertEquals(queries, documents.queries)
                assertEquals(activity, repository.folderActivity(listOf(original), ACCOUNT, "10"))

                // End visibility through the normal path before releasing the
                // original scan; its existing deferred refresh is no longer due.
                owner.embeddedContextChanged(ACCOUNT, 1L, visible = false)
                release.countDown()
                awaitOwnerIdle(owner)
                assertNull(owner.state.value.snapshot.folderActivity)
                assertNull(repository.folderActivity(repository.sets(), ACCOUNT, "10"))
                assertEquals(listOf(SyncForegroundAction.RefreshAndSync), executions)
                assertTrue(repository.sets().single().lastSyncMs > 0)
            } finally {
                release.countDown()
                try { store.clear() } finally { awaitOwnerIdle(owner) }
            }
        }
    }

    @Test fun alreadyQueuedManualSyncRechecksTheCompletedPauseInsideWriterOwnership() = runBlocking {
        withTimeout(10_000) {
            saveFolders(FIRST_SET)
            val repository = SyncRepository(application)
            val original = repository.sets().single()
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            transport.afterAccepted = { invocation ->
                if (invocation.operation == "get_identity") {
                    transport.afterAccepted = null
                    entered.countDown()
                    check(release.await(5, TimeUnit.SECONDS)) { "Preference owner was not released" }
                }
            }
            val pause = async(Dispatchers.Default) { repository.setEnabled(original, false) }
            var waiting: kotlinx.coroutines.Deferred<Throwable?>? = null
            try {
                assertTrue(withContext(Dispatchers.IO) { entered.await(3, TimeUnit.SECONDS) })
                val queued = async(Dispatchers.IO, start = CoroutineStart.UNDISPATCHED) {
                    runCatching { repository.sync(original) }.exceptionOrNull()
                }
                waiting = queued
                assertNull(withTimeoutOrNull(100) { queued.await(); true })
                release.countDown()
                pause.await()
                assertTrue(queued.await() is IllegalStateException)
                assertFalse(repository.sets().single().enabled)
                assertEquals(0, documents.queries)
                assertFalse(preferences.contains("manifest.$FIRST_SET"))
            } finally {
                release.countDown()
                withContext(NonCancellable) { pause.cancelAndJoin(); waiting?.cancelAndJoin() }
            }
        }
    }

    private fun saveFolders(vararg ids: String): String {
        val saved = JSONArray().also { folders ->
            ids.forEach { id ->
                folders.put(JSONObject().put("id", id).put("name", "Owned empty folder $id")
                    .put("tree_uri", DocumentsContract.buildTreeDocumentUri(DOCUMENT_AUTHORITY, id).toString())
                    .put("group_ids", JSONArray()).put("last_sync_ms", 0).put("account_id", ACCOUNT))
            }
        }.toString()
        assertTrue(preferences.edit().putString("sets", saved).commit())
        return saved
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

    private class RecordingEndpoint : ContentProvider() {
        val calls = mutableListOf<Pair<String, Bundle>>()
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
            val request = checkNotNull(extras)
            calls += method to Bundle(request)
            assertEquals(CenteralClient.APP_ID, request.getString("app_id"))
            assertEquals(ACCOUNT, request.getString("expected_account"))
            val operation = JSONObject(request.getString("request")!!).getString("operation")
            val response = if (operation == "get_identity") {
                assertEquals("request_for_account", method)
                assertFalse(request.containsKey("expected_provider_generation"))
                JSONObject().put("result", "identity").put("provider_generation", "recording-owner")
                    .put("data", JSONObject().put("public_key", ACCOUNT))
            } else {
                assertEquals("register_app", operation)
                assertEquals("request_for_owner", method)
                assertEquals("recording-owner", request.getString("expected_provider_generation"))
                JSONObject().put("result", "applied").put("data", JSONObject.NULL)
            }
            return Bundle().apply { putString("response", response.toString()) }
        }
    }

    private companion object {
        const val ACCOUNT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        const val FIRST_SET = "1234567890abcdef1234567890abcdef"
        const val SECOND_SET = "abcdef1234567890abcdef1234567890"
        const val DOCUMENT_AUTHORITY = "generation.documents"
    }
}
