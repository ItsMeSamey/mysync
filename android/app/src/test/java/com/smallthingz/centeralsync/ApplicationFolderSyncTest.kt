package com.smallthingz.centeralsync

import android.app.Application
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.Bundle
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import java.io.File
import java.util.UUID
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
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
import org.robolectric.shadows.ShadowContentResolver

/** Public facade + real repository over owned Binder/SAF fixtures, not native Provider/OS proof. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class,
    shadows = [SyncDirectoryShadowLinux::class, SyncDirectoryShadowBlockGuardOs::class])
class ApplicationFolderSyncTest {
    private val host: Application get() = RuntimeEnvironment.getApplication()
    private lateinit var app: Context
    private lateinit var endpoint: Endpoint
    private lateinit var documents: Documents
    private val nativePrefs get() = app.getSharedPreferences("sync", Context.MODE_PRIVATE)
    private val appPrefs get() = app.getSharedPreferences(ApplicationSyncStore.PREFERENCES_NAME, Context.MODE_PRIVATE)
    private var uploadGate: Gate? = null
    private var nativeBefore = emptyMap<String, Any?>()

    @Before fun prepare() {
        // The resource APK keeps the host package in Robolectric. Supply an explicit
        // synthetic calling application, preserving its real resolver/storage/permissions.
        app = object : ContextWrapper(host) {
            override fun getApplicationContext(): Context = this
            override fun getPackageName(): String = CALLER
        }
        assertEquals(CALLER, app.packageName)
        assertFalse(app is SyncFeatureHost)
        ShadowSyncLocalSocket.reset() // Existing test-support socket shadow; no production lease bypass.
        assertTrue(nativePrefs.edit().clear().putString("sets", "[]").putString("native_sentinel", "keep").commit())
        nativeBefore = nativePrefs.all.toMap()
        assertTrue(appPrefs.edit().clear().commit())
        File(app.noBackupFilesDir, ApplicationSyncStore.DIRECTORY_NAME).deleteRecursively()
        shadowOf(app.packageManager).addOrUpdateProvider(ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY; packageName = ProviderAccess.PACKAGE
            name = "ApplicationFolderSyncEndpoint"; exported = true; readPermission = ProviderAccess.PERMISSION
        })
        shadowOf(host).grantPermissions(ProviderAccess.PERMISSION)
        endpoint = Endpoint().also {
            it.attachInfo(app, ProviderInfo().apply { authority = ProviderAccess.AUTHORITY; exported = true })
            ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, it)
        }
        documents = Documents(File(app.cacheDir, "application-sync-documents").apply { mkdirs() }).also {
            it.attachInfo(app, ProviderInfo().apply { authority = DOCS; exported = true; grantUriPermissions = true })
            ShadowContentResolver.registerProviderInternal(DOCS, it)
        }
    }

    @After fun verifyClosure() {
        uploadGate?.release?.countDown()
        assertEquals(0, SyncDirectoryShadowLinux.openChannelCount())
        assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
        val counts = ShadowSyncLocalSocket.counts()
        assertEquals(counts.first, counts.second)
        assertEquals(nativeBefore, nativePrefs.all)
    }

    @Test fun publicFactoryScopesRealUploadsDownloadsAndPersistenceToCallingApplication() = runBlocking {
        val tree = retainTree("first")
        val local = "extension preferences".toByteArray()
        documents.add("settings.json", local, "first")
        val api = ApplicationFolderSync.open(app, "Browser extension settings")
        assertEquals(CALLER, api.appId)
        assertTrue(ApplicationFolderSync.access(app).providerInstalled)
        val created = api.create(ACCOUNT, tree, "Extensions")
        val first = api.sync(created)
        assertEquals(1, first.uploaded)
        assertArrayEquals(local, endpoint.remoteBytes(created.id, "settings.json"))
        assertTrue(endpoint.calls.isNotEmpty())
        assertTrue(endpoint.calls.all { it.appId == CALLER })
        assertTrue(endpoint.calls.filter { it.method == "request_for_owner" }.all { it.owner == OWNER_ONE })
        assertTrue(endpoint.registeredApps.all { it == "Browser extension settings" })

        val remote = "another device's settings".toByteArray()
        endpoint.publish(created.id, "remote.json", remote)
        val latest = api.folders().single()
        val second = api.sync(latest)
        assertEquals(1, second.downloaded)
        assertArrayEquals(remote, documents.bytes("remote.json", "first"))
        assertArrayEquals(local, documents.bytes("settings.json", "first"))
        assertTrue(endpoint.fileReads > 0)
        assertTrue(endpoint.fileWrites > 0)
        assertEquals(nativeBefore, nativePrefs.all)
        assertTrue(appPrefs.getString("sets", "[]")!!.contains(created.id))

        val reopened = ApplicationFolderSync.open(app, "Browser extension settings")
        val saved = reopened.folders().single()
        assertEquals(created.id, saved.id)
        assertEquals(tree, saved.treeUri)
        assertEquals(ACCOUNT, saved.accountId)
        val grants = grants()
        val validRows = checkNotNull(appPrefs.getString("sets", null))
        val row = JSONArray(validRows).getJSONObject(0)
        val duplicateRows = JSONArray().put(JSONObject(row.toString())).put(JSONObject(row.toString())).toString()
        val mutationsBeforeDuplicate = documents.mutations
        val callsBeforeDuplicate = endpoint.calls.size
        assertTrue(appPrefs.edit().putString("sets", duplicateRows).commit())
        try {
            assertTrue("Ambiguous rows must not be treated as an already-removed folder",
                runCatching { reopened.remove(saved) }.isFailure)
            assertEquals(duplicateRows, appPrefs.getString("sets", null))
            assertEquals(grants, grants())
            assertEquals(mutationsBeforeDuplicate, documents.mutations)
            assertEquals(callsBeforeDuplicate, endpoint.calls.size)
            assertArrayEquals(local, documents.bytes("settings.json", "first"))
            assertArrayEquals(remote, documents.bytes("remote.json", "first"))
        } finally {
            assertTrue(appPrefs.edit().putString("sets", validRows).commit())
        }
        reopened.remove(saved)
        assertTrue(reopened.folders().isEmpty())
        assertEquals(grants, grants())
        assertArrayEquals(local, documents.bytes("settings.json", "first"))
        assertArrayEquals(remote, documents.bytes("remote.json", "first"))
        assertEquals(3, endpoint.resourcesFor(CALLER, created.id).size) // Remove is local configuration only.
        val documentMutations = documents.mutations
        val providerCalls = endpoint.calls.size
        reopened.remove(saved) // Retry also works after the configuration row was already committed away.
        assertTrue(reopened.folders().isEmpty())
        assertEquals(grants, grants())
        assertEquals(documentMutations, documents.mutations)
        assertEquals(providerCalls, endpoint.calls.size)
        assertArrayEquals(local, documents.bytes("settings.json", "first"))
        assertArrayEquals(remote, documents.bytes("remote.json", "first"))
        assertEquals(3, endpoint.resourcesFor(CALLER, created.id).size)
    }

    @Test fun staleExactBundleFailsBeforeAttachOrReuseAndDoesNotAcquireAnyGrant() = runBlocking {
        endpoint.provision(CALLER, SPACE, "Remote extensions")
        val api = ApplicationFolderSync.open(app, "Browser")
        val selection = api.discover().available.single()
        val oldKey = endpoint.resources.getValue("$CALLER:sync/$SPACE/files").getString("public_key")
        endpoint.replaceKey(SPACE)
        val beforeGrants = grants()
        val beforeMutations = documents.mutations
        val notGranted = DocumentsContract.buildTreeDocumentUri(DOCS, "ungranted")
        val first = runCatching { api.attach(selection, notGranted) }.exceptionOrNull()
        assertNotNull(first)
        assertTrue(first!!.message.orEmpty().contains("resources changed"))
        assertTrue(api.folders().isEmpty())
        assertEquals(beforeGrants, grants())
        assertEquals(beforeMutations, documents.mutations)

        endpoint.resources.getValue("$CALLER:sync/$SPACE/files").put("public_key", oldKey)
        val tree = retainTree("attached")
        val attached = api.attach(selection, tree)
        val savedRows = appPrefs.getString("sets", "[]")
        val granted = grants()
        endpoint.replaceKey(SPACE)
        val second = runCatching { api.attach(selection, tree, mode = SyncMode.SendOnly) }.exceptionOrNull()
        assertNotNull(second)
        assertTrue(second!!.message.orEmpty().contains("resources changed"))
        assertEquals(savedRows, appPrefs.getString("sets", "[]"))
        assertEquals(attached.mode, api.folders().single().mode)
        assertEquals(granted, grants())
        assertEquals(0, endpoint.fileWrites)
        assertTrue(endpoint.sharingCalls.isEmpty())
    }

    @Test fun availableReadOnlyBundleUsesReceiveOnlyAndKeepsLocalEdits() = runBlocking {
        endpoint.provision(CALLER, SPACE, "Read-only extensions")
        endpoint.canWrite = false
        val remote = "shared extension defaults".toByteArray()
        endpoint.publish(SPACE, "defaults.json", remote)
        val api = ApplicationFolderSync.open(app, "Browser")
        val selection = api.discover().available.single()
        assertFalse(selection.canWrite)
        val tree = retainTree("readonly")
        assertTrue(runCatching { api.attach(selection, tree) }.isFailure)
        assertTrue(api.folders().isEmpty())
        val folder = api.attach(selection, tree, mode = SyncMode.ReceiveOnly)
        assertEquals(1, api.sync(folder).downloaded)
        assertArrayEquals(remote, documents.bytes("defaults.json", "readonly"))
        documents.replace("defaults.json", "local extension override".toByteArray(), "readonly")
        val current = api.folders().single()
        assertTrue(runCatching { api.sync(current) }.isFailure)
        assertArrayEquals("local extension override".toByteArray(), documents.bytes("defaults.json", "readonly"))
        assertArrayEquals(remote, endpoint.remoteBytes(SPACE, "defaults.json"))
        assertEquals(0, endpoint.fileWrites)
        assertEquals(0, endpoint.appendedRecords)
    }

    @Test fun explicitSharingUsesCallingAppAndPreservesExistingForeignScope() = runBlocking {
        endpoint.group = group()
        val api = ApplicationFolderSync.open(app, "Browser")
        val folder = api.create(ACCOUNT, retainTree("sharing"), "Extensions", setOf(GROUP))
        // Provisioning is remote fixture state; the public review still verifies its entire live bundle.
        endpoint.provision(CALLER, folder.id, folder.name)
        val review = api.reviewSharing(folder, GROUP)
        assertEquals(listOf("com.example.other" to "existing"), review.existingResources)
        assertEquals(syncResourceKinds(folder.id).keys, review.addedResourceIds.toSet())
        api.confirmSharing(review)
        val request = endpoint.sharingCalls.single()
        assertEquals(CALLER, request.appId)
        assertEquals("revision-1", request.operation.getString("expected_group_revision"))
        val rows = endpoint.group!!.getJSONArray("resources").objects()
        assertTrue(rows.any { it.getString("app_id") == "com.example.other" && it.getString("resource_id") == "existing" })
        assertEquals(syncResourceKinds(folder.id).keys,
            rows.filter { it.getString("app_id") == CALLER }.map { it.getString("resource_id") }.toSet())
        assertTrue(rows.none { it.getString("app_id") == CenteralClient.APP_ID })
        assertTrue(runCatching { api.confirmSharing(review) }.isFailure)
        assertEquals(1, endpoint.sharingCalls.size)
    }

    @Test fun queuedPublicDiscoveryCannotAdoptReplacementProvider() = runBlocking {
        val api = ApplicationFolderSync.open(app, "Browser")
        val tree = retainTree("queued")
        documents.add("settings.json", "outgoing".toByteArray(), "queued")
        val folder = api.create(ACCOUNT, tree, "Extensions")
        val gate = Gate().also { uploadGate = it; endpoint.blockUpload = it }
        val first = async(Dispatchers.IO) { runCatching { api.sync(folder) } }
        assertTrue("Upload must hold the real repository operation", gate.entered.await(5, TimeUnit.SECONDS))
        val captured = CountDownLatch(1)
        endpoint.ownerCaptured = { captured.countDown() }
        val queued = async(Dispatchers.IO) { runCatching { api.discover() } }
        try {
            assertTrue("Queued operation must pin the old Provider before waiting", captured.await(5, TimeUnit.SECONDS))
            endpoint.generation = OWNER_TWO
            endpoint.ownerCaptured = null
        } finally { gate.release.countDown() }
        first.await() // Old in-flight work may fail at its next guarded operation; it is still joined.
        assertTrue(queued.await().isFailure)
        assertTrue(endpoint.rejectedOwners.contains(OWNER_ONE))
        assertTrue(endpoint.successfulOwnerCalls.none { it.owner == OWNER_TWO })
        assertEquals(nativeBefore, nativePrefs.all)
    }

    @Test fun localFolderActivityClearsWhenSyncSetupThrows() = runBlocking {
        val tree = retainTree("local-activity-setup")
        val row = JSONObject().put("id", SPACE).put("name", "Local activity")
            .put("tree_uri", tree.toString()).put("account_id", ACCOUNT)
            .put("mode", "send_receive").put("enabled", true)
        nativePrefs.edit().putString("sets", JSONArray().put(row).toString()).commit()
        val resources = syncFixtureResources(app)
        // Fixed in-process responses for an empty folder's warm-up sync.
        val transport = object : SyncProviderTransport {
            override val providerGeneration = OWNER_ONE
            override fun request(requestJson: String, expectedAccount: String?): String {
                val request = JSONObject(requestJson)
                val operation = request.getString("operation")
                val data: Any = when (operation) {
                    "get_identity" -> JSONObject().put("public_key", ACCOUNT)
                    "register_app" -> JSONObject.NULL
                    "list_resources" -> resources
                    "get_resource_access" -> {
                        val resource = resources.objects().single {
                            it.getJSONObject("key").getString("resource_id") == request.getString("resource_id")
                        }
                        JSONObject().put("key", resource.getJSONObject("key"))
                            .put("public_key", resource.getString("public_key"))
                            .put("can_read", true).put("can_write", true).put("grants", JSONArray())
                    }
                    "kv_get_snapshot_range" -> JSONObject().put("value", JSONObject.NULL)
                        .put("content_hash", JSONObject.NULL).put("total_size", 0)
                    "log_read" -> JSONArray()
                    else -> error("Unexpected empty-folder fixture operation $operation")
                }
                return JSONObject().put("result", syncFixtureResult(operation)).put("data", data).toString()
            }
        }
        var beforeBegin: () -> Unit = {}
        val localContext = object : ContextWrapper(app), SyncFeatureHost {
            override fun getApplicationContext(): Context = this
            override val syncProviderTransport = transport
            override val nativeFolderExecutions = object : NativeFolderExecutionFactory {
                override fun open(binding: NativeFolderExecutionBinding) = object : NativeFolderExecution {
                    override fun begin(): NativeFolderRun {
                        beforeBegin()
                        return object : NativeFolderRun {
                            override fun request(requestJson: String) = transport.request(requestJson, ACCOUNT)
                            override fun finish(completed: ManagedFolderRunCompletion?) = true
                            override fun cancel() {}
                        }
                    }
                    override fun close() {}
                }
            }
        }
        val repository = SyncRepository(localContext, nativeCompletedOwner = true)
        try {
            // Retain a backend through the normal entry point so the next begin is in setup.
            repository.sync(repository.sets().single())
            val selected = repository.sets().single()
            assertNull(repository.folderActivity(listOf(selected), ACCOUNT, OWNER_ONE))
            val setupFailure = IllegalStateException("Injected local setup failure")
            var activityDuringSetup: SyncFolderActivity? = null
            beforeBegin = {
                activityDuringSetup = repository.folderActivity(listOf(selected), ACCOUNT, OWNER_ONE)
                throw setupFailure
            }

            val failure = runCatching { repository.sync(selected) }.exceptionOrNull()

            assertEquals(setupFailure.javaClass, failure?.javaClass)
            assertEquals(setupFailure.message, failure?.message)
            assertEquals(selected, activityDuringSetup?.set)
            assertNull("Local running activity must clear after setup fails",
                repository.folderActivity(listOf(selected), ACCOUNT, OWNER_ONE))
        } finally {
            repository.retireNativeCompletedViews(close = true)
            nativePrefs.edit().clear().putString("sets", "[]").putString("native_sentinel", "keep").commit()
        }
    }

    @Test fun ordinaryNativeRunPublishesOnlyAfterOwnedCloseAndRetiresOnReplacementOrBackgroundWork() = runBlocking {
        endpoint.expectedAppId = CenteralClient.APP_ID
        val tree = retainTree("native-completed")
        val bytes = "ordinary native folder bytes".toByteArray()
        documents.add("native.txt", bytes, "native-completed")
        endpoint.provision(CenteralClient.APP_ID, SPACE, "Native folder")
        val events = mutableListOf<String>()
        val peer = NativeFolderPeerTarget(ACCOUNT, "d".repeat(64), 1)
        var failBegin = false
        var targetsGate: Gate? = null
        var checkGate: Gate? = null
        var checkedSample: NativeCompletedDetails? = null
        fun waitForRelease(gate: Gate?) {
            if (gate == null) return
            gate.entered.countDown()
            assertTrue("Fixture must release the entered device query", gate.release.await(5, TimeUnit.SECONDS))
        }
        val nativeContext = object : ContextWrapper(app), SyncFeatureHost {
            override fun getApplicationContext(): Context = this
            override val syncProviderTransport = managedTransport(CenteralClient.APP_ID)
            override val nativeFolderExecutions = object : NativeFolderExecutionFactory {
                override fun open(binding: NativeFolderExecutionBinding): NativeFolderExecution {
                    events += "open"
                    return object : NativeFolderExecution {
                        override fun close() { events += "retire" }
                        override fun targets(): List<NativeFolderPeerTarget> {
                            events += "targets"
                            waitForRelease(targetsGate)
                            return listOf(peer)
                        }
                        override fun check(target: NativeFolderPeerTarget): NativeCompletedDetails {
                            assertEquals(peer, target)
                            events += "check"
                            waitForRelease(checkGate)
                            return checkNotNull(checkedSample)
                        }
                        override fun begin(): NativeFolderRun {
                            events += "begin"
                            check(!failBegin) { "Injected begin failure" }
                            assertFalse(ShadowSyncLocalSocket.boundNames().isEmpty())
                            return object : NativeFolderRun {
                                override fun request(requestJson: String): String = checkNotNull(syncProviderTransport.request(requestJson, ACCOUNT))
                                override fun finish(completed: ManagedFolderRunCompletion?): Boolean {
                                    assertTrue(ShadowSyncLocalSocket.boundNames().isEmpty())
                                    assertEquals(0, SyncDirectoryShadowLinux.openChannelCount())
                                    events += if (completed == null) "failed" else "completed"
                                    return completed != null
                                }
                                override fun cancel() { events += "cancelled" }
                            }
                        }
                    }
                }
            }
        }
        val row = JSONObject().put("id", SPACE).put("name", "Native folder").put("tree_uri", tree.toString())
            .put("account_id", ACCOUNT).put("mode", "send_receive").put("enabled", true)
        nativePrefs.edit().putString("sets", JSONArray().put(row).toString()).commit()
        val repository = SyncRepository(nativeContext, nativeCompletedOwner = true)
        suspend fun assertMissingReportingSession(
            expectedMessage: String = "Use Sync now for this folder, then refresh devices.",
        ) {
            val eventsBefore = events.toList()
            val setsBefore = repository.sets()
            val preferencesBefore = nativePrefs.all.toMap()
            val writesBefore = endpoint.fileWrites
            val recordsBefore = endpoint.appendedRecords
            val mutationsBefore = documents.mutations
            val failure = runCatching { repository.refreshCompletedPeers(setsBefore.single()) }.exceptionOrNull()
            assertTrue(failure is IllegalStateException)
            assertEquals(expectedMessage, failure?.message)
            assertEquals(eventsBefore, events) // No session open/begin or automatic sync.
            assertEquals(setsBefore, repository.sets())
            assertEquals(preferencesBefore + ("last_error" to expectedMessage), nativePrefs.all)
            assertEquals(writesBefore, endpoint.fileWrites)
            assertEquals(recordsBefore, endpoint.appendedRecords)
            assertEquals(mutationsBefore, documents.mutations)
        }
        try {
            row.put("enabled", false)
            nativePrefs.edit().putString("sets", JSONArray().put(row).toString()).commit()
            assertMissingReportingSession("Use Resume, then Sync now, then Refresh devices for this folder.")
            row.put("enabled", true)
            nativePrefs.edit().putString("sets", JSONArray().put(row).toString()).commit()
            assertMissingReportingSession() // A cold foreground has no reporting owner.
            repository.sync(repository.sets().single())
            val first = repository.nativeCompletedViews(repository.sets(), ACCOUNT, OWNER_ONE).getValue(SPACE)
            assertEquals(1L, checkNotNull(first.local).logicalEntries)
            assertEquals(listOf("open", "begin", "completed"), events)
            assertTrue(endpoint.fileWrites > 0)
            val writesBeforeRefresh = endpoint.fileWrites
            val recordsBeforeRefresh = endpoint.appendedRecords
            repository.refreshCompletedPeers(repository.sets().single())
            assertEquals(listOf("open", "begin", "completed", "targets"), events)
            assertEquals(writesBeforeRefresh, endpoint.fileWrites)
            assertEquals(recordsBeforeRefresh, endpoint.appendedRecords)
            assertEquals(first.local,
                repository.nativeCompletedViews(repository.sets(), ACCOUNT, OWNER_ONE).getValue(SPACE).local)
            repository.sync(repository.sets().single())
            assertEquals(listOf("open", "begin", "completed", "targets", "begin", "completed"), events)

            val exactSet = repository.sets().single()
            fun displayed() = repository.nativeCompletedViews(repository.sets(), ACCOUNT, OWNER_ONE).getValue(SPACE)
            val localOnly = displayed()
            assertNotNull(localOnly.local)
            val sample = NativePeerCompletedView(peer.accountPublicKey, peer.deviceId, "Owned peer", null,
                1_000, 20, android.os.SystemClock.elapsedRealtime(), runningWhenChecked = true)
            checkedSample = localOnly.copy(peers = listOf(sample))
            val writesBeforeQueries = endpoint.fileWrites
            val recordsBeforeQueries = endpoint.appendedRecords
            val mutationsBeforeQueries = documents.mutations
            val superseded = "Device connections changed. Refresh devices and choose again."

            val enteredRefresh = Gate().also { targetsGate = it }
            val refresh = async(Dispatchers.IO) { runCatching { repository.refreshCompletedPeers(exactSet) } }
            try {
                assertTrue(enteredRefresh.entered.await(5, TimeUnit.SECONDS))
                SyncRepository.invalidateNativePeerComparisons(ACCOUNT)
            } finally { enteredRefresh.release.countDown() }
            assertEquals(superseded, refresh.await().exceptionOrNull()?.message)
            targetsGate = null
            assertEquals(localOnly, displayed())
            assertEquals("targets", events.last())

            repository.refreshCompletedPeers(exactSet)
            assertEquals(listOf(peer), displayed().targets)
            val enteredCheck = Gate().also { checkGate = it }
            val check = async(Dispatchers.IO) { runCatching { repository.checkCompletedPeer(exactSet, peer) } }
            try {
                assertTrue(enteredCheck.entered.await(5, TimeUnit.SECONDS))
                SyncRepository.invalidateNativePeerComparisons(ACCOUNT)
            } finally { enteredCheck.release.countDown() }
            assertEquals(superseded, check.await().exceptionOrNull()?.message)
            checkGate = null
            assertEquals(localOnly, displayed())
            assertEquals(1, events.count { it == "check" })
            assertEquals(1, events.count { it == "open" })

            repository.refreshCompletedPeers(exactSet)
            repository.checkCompletedPeer(exactSet, peer)
            assertEquals(localOnly.copy(peers = listOf(sample), targets = listOf(peer)), displayed())
            assertEquals(writesBeforeQueries, endpoint.fileWrites)
            assertEquals(recordsBeforeQueries, endpoint.appendedRecords)
            assertEquals(mutationsBeforeQueries, documents.mutations)
            // A real background repository executes without borrowing the UI controller.
            SyncRepository(nativeContext).sync(repository.sets().single())
            assertTrue(repository.nativeCompletedViews(repository.sets(), ACCOUNT, OWNER_ONE).isEmpty())
            assertEquals("retire", events.last())
            assertMissingReportingSession() // A background completion does not create a foreground owner.
            repository.sync(repository.sets().single())
            assertFalse(repository.nativeCompletedViews(repository.sets(), ACCOUNT, OWNER_ONE).isEmpty())
            val beforeFailure = events.size
            failBegin = true
            val failure = runCatching { repository.sync(repository.sets().single()) }.exceptionOrNull()
            assertTrue(failure is IllegalStateException && failure.message == "Injected begin failure")
            assertEquals(listOf("begin", "retire"), events.drop(beforeFailure))
            assertNull(repository.folderActivity(repository.sets(), ACCOUNT, OWNER_ONE))
            assertTrue(repository.nativeCompletedViews(repository.sets(), ACCOUNT, OWNER_ONE).isEmpty())
            failBegin = false
            val beforeRetry = events.size
            repository.sync(repository.sets().single())
            assertEquals(listOf("open", "begin", "completed"), events.drop(beforeRetry))
            assertNotNull(repository.nativeCompletedViews(repository.sets(), ACCOUNT, OWNER_ONE).getValue(SPACE).local)
            assertTrue(repository.nativeCompletedViews(repository.sets(), ACCOUNT, "f".repeat(64)).isEmpty())
            assertMissingReportingSession() // Retired Provider-bound ownership is not silently restored.
        } finally {
            repository.retireNativeCompletedViews(close = true)
            nativePrefs.edit().clear().putString("sets", "[]").putString("native_sentinel", "keep").commit()
        }
    }

    @Test fun retainedNativeSessionRoutesActualDataAndKeepsIdleCompletionUntilExplicitRetirement() {
        val binding = NativeFolderExecutionBinding(ACCOUNT, null, OWNER_ONE, "7".repeat(32),
            ManagedFolderRunBundle(CenteralClient.APP_ID, SPACE, "a".repeat(64), "b".repeat(64), "c".repeat(64)),
            "content://owned/tree/folder", SyncMode.SendReceive)
        val nonce = "8".repeat(32)
        val calls = mutableListOf<String>()
        var retired = 0
        val factory = NativeFolderSessionFactory({ _, _, request ->
            val action = request.getString("action")
            calls += action
            when (action) {
                "reserve" -> JSONObject().put("reserved", true).put("reservation", nonce).toString()
                "open" -> {
                    assertEquals(nonce, request.getString("reservation"))
                    JSONObject().put("account", ACCOUNT).put("provider_instance", "provider-instance").toString()
                }
                "command" -> {
                    assertEquals(nonce, request.getString("reservation"))
                    val command = request.getJSONObject("command")
                    val operation = command.getString("operation")
                    calls += operation
                    val result = if (operation == "request") {
                        assertEquals("file_get_range", command.getJSONObject("request").getString("operation"))
                        JSONObject().put("result", "error").put("data", JSONObject().put("code", "not_found").put("message", "absent"))
                    } else JSONObject().put("result", "applied")
                    JSONObject().put("retired", false).put("response", result).toString()
                }
                else -> error("Unexpected call")
            }
        }, { _, actual -> assertEquals(nonce, actual); retired++ })
        val execution = checkNotNull(factory.open(binding))
        val run = execution.begin()
        // A normal missing-file response is preserved for the existing engine's retry policy.
        assertEquals("not_found", JSONObject(run.request(JSONObject().put("operation", "file_get_range")
            .put("resource_id", "sync/$SPACE/files").toString())).getJSONObject("data").getString("code"))
        val completed = ManagedFolderRunCompletion(binding.bundle, binding.mode, "f".repeat(64), 1, 1, 0, 0, 0, 0, 0)
        assertTrue(run.finish(completed))
        assertEquals(0, retired)
        assertEquals(1, calls.count { it == "open" })
        assertTrue(execution.begin().finish(completed))
        assertEquals(1, calls.count { it == "open" })
        execution.close()
        assertEquals(1, retired)
        assertThrows(IllegalStateException::class.java) { execution.begin() }
    }

    @Test fun peerActionCheckUsesOnlyTheNegotiatedCurrentTargetAndRejectsInvalidReports() {
        val binding = NativeFolderExecutionBinding(ACCOUNT, null, OWNER_ONE, "7".repeat(32),
            ManagedFolderRunBundle(CenteralClient.APP_ID, SPACE, "a".repeat(64), "b".repeat(64), "c".repeat(64)),
            "content://owned/tree/folder", SyncMode.ReceiveOnly)
        val target = NativeFolderPeerTarget(ACCOUNT, "d".repeat(64), 1)
        val targetRow = JSONObject().put("account_public_key", target.accountPublicKey)
            .put("device_id", target.deviceId).put("generation", target.generation)
        val requests = mutableListOf<String>()
        var actionCapability: Any? = null
        var counts: Any = JSONObject.NULL
        var peer = JSONObject().put("status", "running").put("peer_age_ms", 42000L)
        var attachment = binding.attachmentIncarnation
        var reportingTarget = targetRow
        lateinit var bundle: JSONObject
        val factory = NativeFolderSessionFactory({ _, _, request ->
            when (request.getString("action")) {
                "reserve" -> JSONObject().put("reserved", true).put("reservation", "8".repeat(32))
                "open" -> JSONObject().put("account", ACCOUNT).put("provider_instance", "provider-instance")
                "command" -> {
                    val command = request.getJSONObject("command")
                    val operation = command.getString("operation")
                    requests += operation
                    val response = when (operation) {
                        "attach" -> {
                            bundle = command.getJSONObject("binding").getJSONObject("bundle")
                            JSONObject().put("result", "applied")
                        }
                        "targets" -> JSONObject().put("result", "native_folder_targets").put("data", JSONArray(listOf(targetRow)))
                            .put("optional_metadata", JSONObject().put("revision", 1)).also { reply ->
                                actionCapability?.let { reply.put("native_folder_action_checks_v1", it) }
                            }
                        "check", "check_with_actions" -> {
                            val report = JSONObject().put("attachment_incarnation", attachment).put("bundle", bundle)
                                .put("target", reportingTarget).put("local", JSONObject.NULL).put("local_age_ms", JSONObject.NULL)
                                .put("peer", peer).put("query_elapsed_ms", 17L)
                            if (operation == "check") JSONObject().put("result", "native_folder_check").put("data", report)
                            else JSONObject().put("result", "native_folder_action_check").put("data", JSONObject()
                                .put("report", report).put("action_counts", counts))
                        }
                        else -> error("Unexpected command")
                    }
                    JSONObject().put("retired", false).put("response", response)
                }
                else -> error("Unexpected action")
            }.toString()
        }, { _, _ -> })
        checkNotNull(factory.open(binding)).use { session ->
            fun sample() = session.check(target).peers.single()
            fun invalid() {
                val before = requests.size
                assertTrue(runCatching { sample() }.isFailure)
                assertEquals(listOf("check_with_actions"), requests.drop(before))
            }
            fun actions(handled: Any, planned: Any) = JSONObject().put("handled", handled).put("planned", planned)
            assertEquals(listOf(target), session.targets())
            assertNull(sample().runningActionSampleLabel)
            assertEquals("check", requests.last()) // Optional metadata without a capability stays compatible.
            actionCapability = false
            assertEquals(listOf(target), session.targets())
            assertNull(sample().actionCounts)
            assertEquals("check", requests.last())
            actionCapability = "true"
            val beforeInvalidTargets = requests.size
            assertTrue(runCatching { session.targets() }.isFailure)
            assertEquals(listOf("targets"), requests.drop(beforeInvalidTargets))
            actionCapability = true
            assertEquals(listOf(target), session.targets())
            assertNull(sample().actionCounts) // Upgraded bridge, legacy peer.
            assertEquals("check_with_actions", requests.last())
            counts = actions(1, 2)
            assertEquals("1 of 2 file transfers and local deletions completed when reported.", sample().runningActionSampleLabel)
            assertEquals("Running status recorded 42s before the report.", sample().runningSampleLabel)
            counts = actions(2, 2)
            assertTrue(sample().runningWhenChecked)
            assertEquals("2 of 2 file transfers and local deletions completed when reported.", sample().runningActionSampleLabel)
            counts = actions(0, 0)
            assertEquals("The other device planned no file transfers or local deletions.", sample().runningActionSampleLabel)
            for (badCounts in listOf(actions(3, 2), actions(-1, 2), actions(1, 0x1_0000_0000L), actions(1.25, 2), actions("1", 2))) {
                counts = badCounts
                invalid()
            }
            counts = actions(1, 2)
            reportingTarget = JSONObject(targetRow.toString()).put("generation", 2L)
            invalid()
            reportingTarget = targetRow
            attachment = "f".repeat(32)
            invalid()
            attachment = binding.attachmentIncarnation
            peer = JSONObject().put("status", "unavailable").put("reason", "unavailable")
            invalid()
            counts = JSONObject.NULL
            assertFalse(sample().runningWhenChecked)
            assertNull(sample().runningActionSampleLabel)
        }
    }

    @Test fun peerCheckRetainsRunningSampleWithoutImplyingCompletionOrCurrentActivity() {
        val binding = NativeFolderExecutionBinding(ACCOUNT, null, OWNER_ONE, "7".repeat(32),
            ManagedFolderRunBundle(CenteralClient.APP_ID, SPACE, "a".repeat(64), "b".repeat(64), "c".repeat(64)),
            "content://owned/tree/folder", SyncMode.ReceiveOnly)
        val target = NativeFolderPeerTarget(ACCOUNT, "d".repeat(64), 1)
        val peer = JSONObject().put("status", "running").put("peer_age_ms", 42000L)
        lateinit var bundle: JSONObject
        val factory = NativeFolderSessionFactory({ _, _, request ->
            when (request.getString("action")) {
                "reserve" -> JSONObject().put("reserved", true).put("reservation", "8".repeat(32))
                "open" -> JSONObject().put("account", ACCOUNT).put("provider_instance", "provider-instance")
                "command" -> {
                    val command = request.getJSONObject("command")
                    val response = when (command.getString("operation")) {
                        "attach" -> {
                            bundle = command.getJSONObject("binding").getJSONObject("bundle")
                            JSONObject().put("result", "applied")
                        }
                        "check" -> JSONObject().put("result", "native_folder_check").put("data", JSONObject()
                            .put("attachment_incarnation", binding.attachmentIncarnation).put("bundle", bundle)
                            .put("target", command.getJSONObject("target")).put("local", JSONObject.NULL)
                            .put("local_age_ms", JSONObject.NULL).put("peer", peer).put("query_elapsed_ms", 17L))
                        else -> error("Unexpected command")
                    }
                    JSONObject().put("retired", false).put("response", response)
                }
                else -> error("Unexpected action")
            }.toString()
        }, { _, _ -> })
        checkNotNull(factory.open(binding)).use { session ->
            val details = session.check(target)
            val running = details.peers.single()
            assertTrue(running.runningWhenChecked)
            assertEquals("Running status recorded 42s before the report.", running.runningSampleLabel)
            assertEquals(17L, running.queryElapsedMs)
            assertNull(running.view)
            assertEquals(NativeCompletedComparison.Unavailable,
                nativeCompletedComparisonAt(details, running, running.receivedAtElapsedMs))

            peer.put("status", "unavailable").put("reason", "unsupported").remove("peer_age_ms")
            val unavailable = session.check(target).peers.single()
            assertFalse(unavailable.runningWhenChecked)
            assertNull(unavailable.runningSampleLabel)
            assertNull(unavailable.view)

            peer.remove("reason")
            peer.put("status", "completed").put("peer_age_ms", 7000L).put("view", JSONObject()
                .put("bundle", bundle).put("schema", 1).put("mode", SyncMode.ReceiveOnly.wireName)
                .put("checkpoint", JSONArray(List(32) { 1 })).put("logical_entries", 2L))
            val completed = session.check(target).peers.single()
            assertFalse(completed.runningWhenChecked)
            assertNull(completed.runningSampleLabel)
            assertEquals(7000L, completed.ageAtPeerSnapshotMs)
            assertEquals(2L, checkNotNull(completed.view).logicalEntries)
        }
    }

    @Test fun unknownReservationFailurePreservesOriginalCauseAndDoesNotOpenOrBegin() {
        val binding = NativeFolderExecutionBinding(ACCOUNT, null, OWNER_ONE, "7".repeat(32),
            ManagedFolderRunBundle(CenteralClient.APP_ID, SPACE, "a".repeat(64), "b".repeat(64), "c".repeat(64)),
            "content://owned/tree/folder", SyncMode.SendReceive)
        val failure = IllegalStateException("reservation receipt unavailable")
        val retirement = IllegalStateException("reservation handle unavailable")
        val actions = mutableListOf<String>()
        val factory = NativeFolderSessionFactory({ _, _, request -> actions += request.getString("action"); throw failure },
            { _, nonce -> assertNull(nonce); throw retirement })
        val actual = assertThrows(IllegalStateException::class.java) { factory.open(binding) }
        assertSame(failure, actual)
        assertTrue(actual.suppressed.contains(retirement))
        assertEquals(listOf("reserve"), actions)
    }

    @Test fun onlyExplicitPreBeginCapacityFallsBackAndUncertainDataNeverReplays() {
        val binding = NativeFolderExecutionBinding(ACCOUNT, null, OWNER_ONE, "7".repeat(32),
            ManagedFolderRunBundle(CenteralClient.APP_ID, SPACE, "a".repeat(64), "b".repeat(64), "c".repeat(64)),
            "content://owned/tree/folder", SyncMode.SendReceive)
        for (code in listOf("native_folder_capacity", "permission_denied")) {
            val operations = mutableListOf<String>()
            var retired = 0
            val factory = NativeFolderSessionFactory({ _, _, request ->
                when (request.getString("action")) {
                    "reserve" -> "{\"reserved\":true,\"reservation\":\"${"8".repeat(32)}\"}"
                    "open" -> "{\"account\":\"$ACCOUNT\",\"provider_instance\":\"provider\"}"
                    else -> {
                        operations += request.getJSONObject("command").getString("operation")
                        JSONObject().put("retired", false).put("response", JSONObject().put("result", "error")
                            .put("data", JSONObject().put("code", code).put("message", "rejected"))).toString()
                    }
                }
            }, { _, _ -> retired++ })
            if (code == "native_folder_capacity") assertNull(factory.open(binding))
            else assertThrows(IllegalStateException::class.java) { factory.open(binding) }
            assertEquals(listOf("attach"), operations)
            assertTrue(retired >= 1)
        }
        var dataCalls = 0
        val factory = NativeFolderSessionFactory({ _, _, request ->
            when (request.getString("action")) {
                "reserve" -> "{\"reserved\":true,\"reservation\":\"${"8".repeat(32)}\"}"
                "open" -> "{\"account\":\"$ACCOUNT\",\"provider_instance\":\"provider\"}"
                else -> {
                    if (request.getJSONObject("command").getString("operation") == "request") {
                        dataCalls++; throw IllegalStateException("original reply lost")
                    }
                    "{\"retired\":false,\"response\":{\"result\":\"applied\"}}"
                }
            }
        }, { _, _ -> })
        val execution = checkNotNull(factory.open(binding)); val run = execution.begin()
        repeat(2) { assertThrows(IllegalStateException::class.java) { run.request("{\"operation\":\"file_put\"}") } }
        assertEquals(1, dataCalls)
        assertThrows(IllegalStateException::class.java) { execution.begin() }
    }

    @Test fun managedEngineReportsCompletedLocalWorkWithSeparateDeletionsAndPreservedCopies() = runBlocking {
        val callerBefore = appPrefs.all.toMap()
        endpoint.provision(CALLER, SPACE, "Managed extension settings")
        val tree = retainTree("managed-completed")
        val local = "local extension settings".toByteArray()
        val remote = "shared extension settings".toByteArray()
        documents.add("local.txt", local, "managed-completed")
        endpoint.publish(SPACE, "remote.txt", remote)
        val main = managedHost()
        val binding = managedBinding(tree)
        val closed = CopyOnWriteArrayList<ManagedFolderEngineOutcome>()
        val progress = CopyOnWriteArrayList<ManagedFolderRunProgress?>()
        val first = ManagedFolderEngine.run(main, binding, managedTransport(), { progress += it }) { closed += it }
        assertEquals(listOf(first), closed.toList())
        assertEquals(listOf(ManagedFolderRunProgress(0, 2), ManagedFolderRunProgress(1, 2),
            ManagedFolderRunProgress(2, 2), null), progress.toList())
        assertNull(first.syncError)
        assertNull(first.cleanupError)
        val initial = checkNotNull(first.completed)
        assertEquals(ManagedFolderRunBundle(CALLER, SPACE,
            endpoint.resources.getValue("$CALLER:sync/$SPACE/files").getString("public_key"),
            endpoint.resources.getValue("$CALLER:sync/$SPACE/manifest").getString("public_key"),
            endpoint.resources.getValue("$CALLER:sync/$SPACE/entries").getString("public_key")), initial.bundle)
        assertEquals(SyncMode.SendReceive, initial.mode)
        assertTrue(Regex("[0-9a-f]{64}").matches(initial.checkpointHex))
        assertEquals(2L, initial.logicalEntries)
        assertEquals(1L, initial.uploaded)
        assertEquals(1L, initial.downloaded)
        assertEquals(0L, initial.deletedLocal)
        assertEquals(0L, initial.deletedRemote)
        assertEquals(0L, initial.conflicts)
        assertEquals(0L, initial.preservedLocal)
        assertArrayEquals(local, endpoint.remoteBytes(SPACE, "local.txt"))
        assertArrayEquals(remote, documents.bytes("remote.txt", "managed-completed"))

        // Model ordinary edits outside this run: remove one local file and receive
        // a remote tombstone. These are not successful file uploads/downloads.
        documents.remove("local.txt", "managed-completed")
        endpoint.publishDeleted(SPACE, "remote.txt")
        closed.clear()
        progress.clear()
        val second = ManagedFolderEngine.run(main, binding, managedTransport(), { progress += it }) { closed += it }
        assertEquals(listOf(second), closed.toList())
        assertEquals(listOf(ManagedFolderRunProgress(0, 1), ManagedFolderRunProgress(1, 1), null), progress.toList())
        assertNull(second.syncError)
        assertNull(second.cleanupError)
        val deleted = checkNotNull(second.completed)
        assertEquals(initial.bundle, deleted.bundle)
        assertEquals(initial.mode, deleted.mode)
        assertNotEquals(initial.checkpointHex, deleted.checkpointHex)
        assertEquals(2L, deleted.logicalEntries) // Tombstones remain in the logical view.
        assertEquals(0L, deleted.uploaded)
        assertEquals(0L, deleted.downloaded)
        assertEquals(1L, deleted.deletedLocal)
        assertEquals(1L, deleted.deletedRemote)
        assertEquals(0L, deleted.conflicts)
        assertEquals(1L, deleted.preservedLocal)
        assertFalse(documents.has("remote.txt", "managed-completed"))
        val preserved = documents.namedBytes("managed-completed").filterKeys { it.startsWith(".centeralsync-backup-") }
        assertEquals(1, preserved.size)
        assertArrayEquals(remote, preserved.values.single())
        val recovery = ManagedFolderEngine.recoverLocal(main, binding, {}) {}
        assertNull(recovery.syncError)
        assertNull(recovery.cleanupError)
        assertNull("Recovery is not a data run", recovery.completed)
        assertEquals(nativeBefore, nativePrefs.all)
        assertEquals(callerBefore, appPrefs.all)
        assertTrue(endpoint.registeredApps.isEmpty())
        assertTrue(endpoint.sharingCalls.isEmpty())
    }

    @Test fun managedEngineWithholdsCompletionAfterOwnerChangeAndJoinedCancellation() = runBlocking {
        endpoint.provision(CALLER, SPACE, "Managed extension settings")
        val main = managedHost()
        val tree = retainTree("managed-failed")
        documents.add("profile.json", "first outgoing file".toByteArray(), "managed-failed")
        // The first chunk of the second file enters under OWNER_ONE. Its next
        // chunk must fail after the owner changes, before counting a second file action.
        documents.add("settings.json", ByteArray(CHUNK_SIZE + 1) { 7 }, "managed-failed")
        val binding = managedBinding(tree)
        val failedClosed = CopyOnWriteArrayList<ManagedFolderEngineOutcome>()
        val failedGate = Gate(uploadsBeforeBlock = 1).also { uploadGate = it; endpoint.blockUpload = it }
        val progress = CopyOnWriteArrayList<ManagedFolderRunProgress?>()
        val changed = async(Dispatchers.IO) {
            ManagedFolderEngine.run(main, binding, managedTransport(), { progress += it }) { failedClosed += it }
        }
        val expected = listOf(ManagedFolderRunProgress(0, 2), ManagedFolderRunProgress(1, 2))
        try {
            assertTrue(failedGate.entered.await(5, TimeUnit.SECONDS))
            assertEquals(expected, progress.toList())
            assertTrue(failedClosed.isEmpty())
            endpoint.generation = OWNER_TWO
        } finally {
            failedGate.release.countDown()
            changed.join()
        }
        val failed = changed.await()
        assertEquals(listOf(failed), failedClosed.toList())
        assertNotNull(failed.syncError)
        assertNull(failed.completed)
        assertEquals(expected + listOf(null), progress.toList())
        assertTrue(endpoint.rejectedOwners.contains(OWNER_ONE))

        endpoint.generation = OWNER_ONE
        val cancelledTree = retainTree("managed-cancelled")
        documents.add("cancelled.json", "cancelled outgoing settings".toByteArray(), "managed-cancelled")
        val cancelledBinding = managedBinding(cancelledTree)
        val cancelledClosed = CopyOnWriteArrayList<ManagedFolderEngineOutcome>()
        val cancelGate = Gate().also { uploadGate = it; endpoint.blockUpload = it }
        val cancelled = async(Dispatchers.IO) {
            ManagedFolderEngine.run(main, cancelledBinding, managedTransport()) { cancelledClosed += it }
        }
        try {
            assertTrue(cancelGate.entered.await(5, TimeUnit.SECONDS))
            cancelled.cancel()
        } finally {
            cancelGate.release.countDown()
            cancelled.join()
        }
        assertTrue(cancelled.isCancelled)
        assertEquals(1, cancelledClosed.size)
        assertNull(cancelledClosed.single().completed)
        assertTrue(cancelledClosed.single().syncError is kotlinx.coroutines.CancellationException)
        assertEquals(nativeBefore, nativePrefs.all)
        assertTrue(endpoint.registeredApps.isEmpty())
        assertTrue(endpoint.sharingCalls.isEmpty())
    }

    private fun managedHost(): Context = object : ContextWrapper(host) {
        override fun getApplicationContext(): Context = this
        override fun getPackageName() = "com.smallthingz.centeral.qa"
    }

    private fun managedBinding(tree: Uri) = ManagedFolderEngineBinding(
        UUID.randomUUID().toString().replace("-", ""), CALLER, ACCOUNT, "d".repeat(32), 1,
        SPACE, tree.toString(), "Managed extension settings", SyncMode.SendReceive)

    /** Existing owned Binder fixture; no JNI, network or remote-application acceptance. */
    private fun managedTransport(appId: String = CALLER): SyncProviderTransport = object : SyncProviderTransport {
        override val providerGeneration = OWNER_ONE
        override fun forAccount(accountId: String, expectedHostGeneration: Long?,
            expectedProviderGeneration: String?): SyncProviderTransport {
            check(accountId == ACCOUNT && expectedHostGeneration == null &&
                (expectedProviderGeneration == null || expectedProviderGeneration == providerGeneration))
            return this
        }
        override fun request(requestJson: String, expectedAccount: String?): String? {
            check(expectedAccount == null || expectedAccount == ACCOUNT)
            val extras = Bundle().apply {
                putString("app_id", appId)
                putString("request", requestJson)
                if (expectedAccount != null) {
                    putString("expected_account", expectedAccount)
                    putString("expected_provider_generation", providerGeneration)
                }
            }
            return app.contentResolver.call(Uri.parse("content://${ProviderAccess.AUTHORITY}"),
                if (expectedAccount == null) "request" else "request_for_owner", null, extras)?.getString("response")
        }
    }

    private fun retainTree(id: String): Uri {
        val uri = DocumentsContract.buildTreeDocumentUri(DOCS, id)
        app.grantUriPermission(CALLER, uri, FLAGS or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
        app.contentResolver.takePersistableUriPermission(uri, FLAGS)
        assertTrue(app.contentResolver.persistedUriPermissions.any { it.uri == uri && it.isReadPermission && it.isWritePermission })
        return uri
    }
    private fun grants() = app.contentResolver.persistedUriPermissions.map { Triple(it.uri, it.isReadPermission, it.isWritePermission) }.toSet()
    private fun group() = JSONObject().put("id", GROUP).put("name", "Extension team")
        .put("members", JSONArray().put(JSONObject().put("public_key", ACCOUNT).put("role", "admin")))
        .put("resources", JSONArray().put(JSONObject().put("app_id", "com.example.other").put("resource_id", "existing")))
    private data class Call(val appId: String, val method: String, val owner: String?, val operation: JSONObject)
    private class Gate(var uploadsBeforeBlock: Int = 0) { val entered = CountDownLatch(1); val release = CountDownLatch(1) }

    private class Endpoint : ContentProvider() {
        val calls = CopyOnWriteArrayList<Call>()
        val successfulOwnerCalls = CopyOnWriteArrayList<Call>()
        val rejectedOwners = CopyOnWriteArrayList<String>()
        val registeredApps = mutableListOf<String>()
        var expectedAppId: String = CALLER
        val resources = linkedMapOf<String, JSONObject>()
        private val logs = mutableMapOf<String, MutableList<ByteArray>>()
        private val objects = mutableMapOf<String, ByteArray>()
        var fileReads = 0
        var fileWrites = 0
        var appendedRecords = 0
        var canWrite = true
        var group: JSONObject? = null
        val sharingCalls = mutableListOf<Call>()
        @Volatile var generation = OWNER_ONE
        @Volatile var blockUpload: Gate? = null
        @Volatile var ownerCaptured: (() -> Unit)? = null

        fun provision(appId: String, space: String, name: String) {
            for ((id, kind) in syncResourceKinds(space)) resources["$appId:$id"] =
                JSONObject().put("key", JSONObject().put("app_id", appId).put("resource_id", id))
                    .put("kind", kind).put("public_key", sha256("$appId:$id".toByteArray()))
                    .put("metadata", JSONObject().put("centeralsync.set_id", space).put("centeralsync.name", name))
        }
        fun resourcesFor(appId: String, space: String) = resources.values.filter {
            it.getJSONObject("key").getString("app_id") == appId && it.getJSONObject("metadata").getString("centeralsync.set_id") == space
        }
        fun replaceKey(space: String) { resources.getValue("$CALLER:sync/$space/files").put("public_key", "f".repeat(64)) }
        fun publish(space: String, path: String, bytes: ByteArray) {
            val hash = sha256(bytes)
            val entry = Entry(hash, bytes.size.toLong(), 123456L, false, "b".repeat(64), chunkCount(bytes.size.toLong(), CHUNK_SIZE), "$hash-$CHUNK_SIZE")
            logs.getOrPut("$CALLER:sync/$space/entries") { mutableListOf() }.add(logRecord(path, entry))
            for (index in 0 until entry.chunks) objects["$CALLER:sync/$space/files:${chunkPath(path, entry, index)}"] =
                bytes.copyOfRange(index * CHUNK_SIZE, minOf(bytes.size, (index + 1) * CHUNK_SIZE))
        }
        fun publishDeleted(space: String, path: String) {
            val entry = Entry("", 0, System.currentTimeMillis(), true, "b".repeat(64), 0)
            logs.getOrPut("$CALLER:sync/$space/entries") { mutableListOf() }.add(logRecord(path, entry))
        }
        fun remoteBytes(space: String, path: String): ByteArray {
            val entry = logs.getValue("$CALLER:sync/$space/entries").map(::parseLogRecord).last { it.first == path }.second
            return java.io.ByteArrayOutputStream().apply {
                for (index in 0 until entry.chunks) write(objects.getValue("$CALLER:sync/$space/files:${chunkPath(path, entry, index)}"))
            }.toByteArray()
        }
        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = null
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val request = checkNotNull(extras)
            val appId = checkNotNull(request.getString("app_id"))
            assertEquals(expectedAppId, appId)
            val op = JSONObject(checkNotNull(request.getString("request")))
            val owner = request.getString("expected_provider_generation")
            val call = Call(appId, method, owner, JSONObject(op.toString()))
            calls += call
            val admittedGeneration = generation
            if (method != "request") assertEquals(ACCOUNT, request.getString("expected_account"))
            if (method == "request_for_owner") {
                if (owner != admittedGeneration) {
                    rejectedOwners += owner ?: "missing"
                    return response("error", JSONObject().put("code", "provider_changed").put("message", "Provider changed"), admittedGeneration)
                }
                successfulOwnerCalls += call
            } else {
                assertTrue(method in setOf("request", "request_for_account"))
                assertEquals("get_identity", op.getString("operation"))
            }
            val resource = op.optString("resource_id")
            val data: Any = when (op.getString("operation")) {
                "get_identity" -> JSONObject().put("public_key", ACCOUNT)
                "register_app" -> { registeredApps += op.getString("display_name"); JSONObject.NULL }
                "register_resource" -> {
                    val id = op.getString("id")
                    resources["$appId:$id"] = JSONObject().put("key", JSONObject().put("app_id", appId).put("resource_id", id))
                        .put("kind", op.getString("kind")).put("public_key", sha256("$appId:$id".toByteArray()))
                        .put("metadata", JSONObject(op.getJSONObject("metadata").toString()))
                    JSONObject.NULL
                }
                "list_resources" -> JSONArray().apply { resources.values.forEach { put(JSONObject(it.toString())) } }
                "get_resource_access" -> {
                    val row = resources.getValue("$appId:$resource")
                    check(row.getString("public_key") == op.getString("expected_public_key"))
                    JSONObject().put("key", row.getJSONObject("key")).put("public_key", row.getString("public_key"))
                        .put("can_read", true).put("can_write", canWrite).put("grants", JSONArray())
                }
                "list_groups" -> JSONArray().apply { group?.let(::put) }
                "get_group_access_snapshot" -> JSONObject().put("group", JSONObject(checkNotNull(group).toString())).put("revision", "revision-1")
                "share_resources_if_current" -> {
                    check(op.getString("expected_group_revision") == "revision-1")
                    check(op.getString("group_id") == GROUP)
                    val additions = op.getJSONArray("resources").objects()
                    additions.forEach { row ->
                        check(resources.getValue("$appId:${row.getString("resource_id")}").getString("public_key") == row.getString("expected_public_key"))
                    }
                    sharingCalls += call
                    additions.forEach { row -> checkNotNull(group).getJSONArray("resources").put(JSONObject().put("app_id", appId).put("resource_id", row.getString("resource_id"))) }
                    JSONObject.NULL
                }
                "kv_get_snapshot_range" -> JSONObject().put("value", JSONObject.NULL).put("content_hash", JSONObject.NULL).put("total_size", 0)
                "log_read" -> JSONArray().apply { logs["$appId:$resource"]?.getOrNull(op.getLong("start").toInt())?.let { put(it.json()) } }
                "log_append" -> { check(canWrite); logs.getOrPut("$appId:$resource") { mutableListOf() }.add(op.getJSONArray("block").bytes()); appendedRecords++; JSONObject.NULL }
                "file_put" -> {
                    check(canWrite)
                    blockUpload?.let { gate ->
                        if (gate.uploadsBeforeBlock == 0) {
                            gate.entered.countDown()
                            check(gate.release.await(5, TimeUnit.SECONDS))
                            blockUpload = null
                        } else gate.uploadsBeforeBlock--
                    }
                    fileWrites++; objects["$appId:$resource:${op.getString("path")}"] = op.getJSONArray("bytes").bytes(); JSONObject.NULL
                }
                "file_get_range" -> {
                    fileReads++
                    objects["$appId:$resource:${op.getString("path")}"]?.let { bytes ->
                        val offset = op.getInt("offset"); bytes.copyOfRange(offset, minOf(bytes.size, offset + op.getInt("length"))).json()
                    } ?: JSONObject.NULL
                }
                else -> error("Unexpected operation ${op.getString("operation")}")
            }
            val result = response(syncFixtureResult(op.getString("operation")), data, admittedGeneration)
            if (method == "request_for_account") ownerCaptured?.invoke()
            return result
        }
        private fun response(result: String, data: Any, generation: String) = Bundle().apply {
            putString("response", JSONObject().put("result", result).put("data", data).put("provider_generation", generation).toString())
        }
    }

    /** Minimal ordinary tree provider, adapted from DocumentSafetyTest without failure-bypass hooks. */
    private class Documents(private val storage: File) : ContentProvider() {
        private data class Node(val id: String, var name: String, val parent: String, val file: File, val directory: Boolean)
        private val nodes = linkedMapOf<String, Node>()
        private var serial = 0
        var mutations = 0
        fun add(name: String, bytes: ByteArray, parent: String, directory: Boolean = false): String {
            val id = "node-${++serial}"
            nodes[id] = Node(id, name, parent, File.createTempFile("document-", ".bin", storage).apply { writeBytes(bytes) }, directory)
            return id
        }
        fun bytes(name: String, parent: String) = nodes.values.single { it.name == name && it.parent == parent }.file.readBytes()
        fun replace(name: String, bytes: ByteArray, parent: String) { nodes.values.single { it.name == name && it.parent == parent }.file.writeBytes(bytes) }
        fun has(name: String, parent: String) = nodes.values.any { it.name == name && it.parent == parent }
        fun namedBytes(parent: String) = nodes.values.filter { it.parent == parent }.associate { it.name to it.file.readBytes() }
        fun remove(name: String, parent: String) {
            val original = nodes.values.single { it.name == name && it.parent == parent }
            check(original.file.delete())
            check(nodes.remove(original.id) === original)
        }
        override fun onCreate() = true
        override fun getType(uri: Uri) = "application/octet-stream"
        override fun insert(uri: Uri, values: ContentValues?): Uri? = error("Use DocumentsContract")
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?, selectionArgs: Array<out String>?, sortOrder: String?): Cursor {
            val columns = projection ?: arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                DocumentsContract.Document.COLUMN_DISPLAY_NAME, DocumentsContract.Document.COLUMN_MIME_TYPE)
            val id = DocumentsContract.getDocumentId(uri)
            val visible = if (uri.lastPathSegment == "children") nodes.values.filter { it.parent == id } else listOfNotNull(nodes[id])
            return MatrixCursor(columns).apply { visible.forEach { node ->
                addRow(columns.map { column -> when (column) {
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID -> node.id
                    DocumentsContract.Document.COLUMN_DISPLAY_NAME -> node.name
                    DocumentsContract.Document.COLUMN_MIME_TYPE -> if (node.directory) DocumentsContract.Document.MIME_TYPE_DIR else "application/octet-stream"
                    DocumentsContract.Document.COLUMN_LAST_MODIFIED -> 123L
                    DocumentsContract.Document.COLUMN_SIZE -> node.file.length()
                    else -> null
                } })
            } }
        }
        override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
            if ('w' in mode) mutations++
            return ParcelFileDescriptor.open(nodes.getValue(DocumentsContract.getDocumentId(uri)).file, ParcelFileDescriptor.parseMode(mode))
        }
        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val request = checkNotNull(extras)
            val uri = checkNotNull(request.getParcelable<Uri>("uri"))
            val id = DocumentsContract.getDocumentId(uri)
            mutations++
            return when (method) {
                "android:createDocument" -> {
                    val created = add(checkNotNull(request.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME)), ByteArray(0), id,
                        request.getString(DocumentsContract.Document.COLUMN_MIME_TYPE) == DocumentsContract.Document.MIME_TYPE_DIR)
                    Bundle().apply { putParcelable("uri", DocumentsContract.buildDocumentUriUsingTree(uri, created)) }
                }
                "android:renameDocument" -> {
                    nodes.getValue(id).name = checkNotNull(request.getString(DocumentsContract.Document.COLUMN_DISPLAY_NAME))
                    Bundle().apply { putParcelable("uri", DocumentsContract.buildDocumentUriUsingTree(uri, id)) }
                }
                "android:deleteDocument" -> { nodes.remove(id)?.file?.delete(); Bundle() }
                else -> error("Unexpected document method $method")
            }
        }
    }

    companion object {
        private const val CALLER = "com.example.browser"
        private const val DOCS = "application.sync.documents"
        private const val ACCOUNT = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        private const val SPACE = "11111111111111111111111111111111"
        private const val GROUP = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
        private const val OWNER_ONE = "provider-fixture-one"
        private const val OWNER_TWO = "provider-fixture-two"
        private const val FLAGS = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
    }
}

private fun JSONArray.objects(): List<JSONObject> = (0 until length()).map(::getJSONObject)
