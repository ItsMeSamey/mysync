package com.smallthingz.centeralsync

import android.content.Context
import android.content.ContextWrapper
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import java.io.File
import java.io.FileOutputStream
import java.nio.channels.OverlappingFileLockException
import java.nio.file.Files
import java.util.UUID

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], shadows = [SyncDirectoryShadowLinux::class, SyncDirectoryShadowBlockGuardOs::class])
class ApplicationSyncStoreTest {
    private lateinit var fixtureRoot: File
    private val platform get() = RuntimeEnvironment.getApplication() as Context
    private val fixturePrefix = "application-store-${UUID.randomUUID()}-"

    @Before fun prepare() { fixtureRoot = Files.createTempDirectory("application-sync-store-test-").toFile() }
    @After fun cleanup() { fixtureRoot.deleteRecursively() }
    @After fun verifyDirectoryClosure() { assertEquals(0, SyncDirectoryShadowLinux.openChannelCount()) }

    /** Simulates distinct installed application's storage while retaining the platform resolver. */
    private fun application(packageName: String, directory: String = packageName): Context {
        val files = File(fixtureRoot, directory).apply { mkdirs() }
        val noBackup = File(files, "no-backup").apply { mkdir() }
        val nativeFiles = File(files, "files").apply { mkdir() }
        val nativeCache = File(files, "cache").apply { mkdir() }
        val nativeDatabases = File(files, "databases").apply { mkdir() }
        return object : ContextWrapper(platform) {
            override fun getApplicationContext(): Context = this
            override fun getPackageName(): String = packageName
            override fun getNoBackupFilesDir(): File = noBackup
            override fun getFilesDir(): File = nativeFiles
            override fun getCacheDir(): File = nativeCache
            override fun getDatabasePath(name: String): File = File(nativeDatabases, name)
            override fun getSharedPreferences(name: String, mode: Int) =
                platform.getSharedPreferences(fixturePrefix + directory + ":" + name, mode)
        }
    }

    private fun prefs(application: Context) = application.getSharedPreferences(
        ApplicationSyncStore.PREFERENCES_NAME, Context.MODE_PRIVATE)
    private fun root(application: Context) = File(application.noBackupFilesDir, ApplicationSyncStore.DIRECTORY_NAME)

    @Test fun usesActualApplicationIdentityAndPreservesResolverWhileIsolatingRealRetryDatabase() {
        val actual = application("org.example.notes")
        val misleadingActivity = object : ContextWrapper(actual) {
            override fun getApplicationContext(): Context = actual
            override fun getPackageName(): String = "org.example.unrelated"
        }
        val nativePreferences = actual.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(nativePreferences.edit().putString("sets", "native configuration sentinel").commit())
        val nativeDatabase = actual.getDatabasePath(RetryProgressStore.DATABASE_NAME)
        val nativeBytes = "native recovery sentinel".toByteArray()
        nativeDatabase.writeBytes(nativeBytes)
        File(actual.cacheDir, "native-cache").writeText("retained")

        val store = ApplicationSyncStore.open(misleadingActivity)
        assertEquals("org.example.notes", store.appId)
        assertEquals(actual.packageName, store.context.packageName)
        assertSame(actual.contentResolver, store.context.contentResolver)
        assertSame(store.context, store.context.applicationContext)
        val scopedPreferences = store.context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(scopedPreferences.edit().putString("sets", "consumer configuration").commit())
        RetryProgressStore.openBackupCatalog(store.context).use { assertEquals(2, it.version) }
        File(store.context.cacheDir, "snapshot").writeText("consumer snapshot")
        assertTrue(store.context.getDatabasePath(RetryProgressStore.DATABASE_NAME).isFile)
        assertTrue(store.context.getDatabasePath(RetryProgressStore.DATABASE_NAME).canonicalPath.startsWith(root(actual).canonicalPath + File.separator))
        assertArrayEquals(nativeBytes, nativeDatabase.readBytes())
        assertEquals("native configuration sentinel", nativePreferences.getString("sets", null))
        assertEquals(listOf("native-cache"), actual.cacheDir.list()!!.toList())
        val reopened = ApplicationSyncStore.open(actual)
        assertEquals("consumer configuration", reopened.context.getSharedPreferences("sync", 0).getString("sets", null))
        RetryProgressStore.openBackupCatalog(reopened.context).use { assertEquals(2, it.version) }
    }

    @Test fun nativeApplicationIdsAreRejectedBeforeStoreOrPreferenceCreation() {
        for (id in listOf("com.smallthingz.centeralsync", "com.smallthingz.centeralsync.qa")) {
            val actual = application(id)
            assertThrows(IllegalArgumentException::class.java) { ApplicationSyncStore.open(actual) }
            assertTrue(actual.noBackupFilesDir.listFiles()!!.isEmpty())
            assertTrue(prefs(actual).all.isEmpty())
        }
    }

    @Test fun storeRetainsExclusiveFileOwnershipAndReusesItWithinThisProcess() {
        val actual = application("org.example.notes")
        val first = ApplicationSyncStore.open(actual)
        val second = ApplicationSyncStore.open(actual)
        first.requireCurrentBinding()
        second.requireCurrentBinding()
        val lock = File(actual.noBackupFilesDir, ApplicationSyncStore.DIRECTORY_NAME + ".lock")
        FileOutputStream(lock, true).channel.use { other ->
            assertThrows(OverlappingFileLockException::class.java) { other.tryLock() }
        }
        // Validation failure must not release ownership while this process retains a prefs cache.
        assertTrue(prefs(actual).edit().remove(ApplicationSyncStore.APP_TAG).commit())
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(actual) }
        FileOutputStream(lock, true).channel.use { other ->
            assertThrows(OverlappingFileLockException::class.java) { other.tryLock() }
        }
    }

    @Test fun nonemptyUnmarkedFilesAreNotAdoptedOrDeleted() {
        val actual = application("org.example.notes")
        val unmarked = root(actual).apply { mkdir() }
        val retained = File(unmarked, "sync-retry-progress.db").apply { writeText("do not adopt") }
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(actual) }
        assertEquals("do not adopt", retained.readText())
        assertEquals(listOf(retained.name), unmarked.list()!!.toList())
        assertTrue(prefs(actual).all.isEmpty())
    }

    @Test fun nonemptyUnmarkedPreferencesAreNotTaggedAsFresh() {
        val actual = application("org.example.notes")
        assertTrue(prefs(actual).edit().putString("sets", "unmarked configuration").commit())
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(actual) }
        assertEquals(mapOf("sets" to "unmarked configuration"), prefs(actual).all)
        assertFalse(root(actual).exists())
    }

    @Test fun copiedMarkerOrConfigurationCannotRebindToAnotherApplication() {
        val first = application("org.example.notes", "same-private-directory")
        val store = ApplicationSyncStore.open(first)
        assertTrue(store.context.getSharedPreferences("sync", 0).edit().putString("sets", "retained").commit())
        val marker = File(root(first), ApplicationSyncStore.MARKER)
        val markerBytes = marker.readBytes()
        val configuration = prefs(first).all.toMap()
        // Same physical storage, different actual application identity models a copied/misbound store.
        val other = application("org.example.tasks", "same-private-directory")
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(other) }
        assertArrayEquals(markerBytes, marker.readBytes())
        assertEquals(configuration, prefs(first).all)
    }

    @Test fun lostOrChangedPreferenceTagsStopAdmissionAndReopenWithoutRetagging() {
        val actual = application("org.example.notes")
        val store = ApplicationSyncStore.open(actual)
        val scoped = prefs(actual)
        assertTrue(scoped.edit().putString("sets", "retained config").remove(ApplicationSyncStore.APP_TAG).commit())
        val before = scoped.all.toMap()
        assertThrows(IllegalStateException::class.java) { store.requireCurrentBinding() }
        assertThrows(IllegalStateException::class.java) { store.context.getDatabasePath(RetryProgressStore.DATABASE_NAME) }
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(actual) }
        assertEquals(before, scoped.all)
        assertTrue(scoped.edit().clear().commit())
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(actual) }
        assertTrue(scoped.all.isEmpty())
    }

    @Test fun missingMarkerOrMismatchedPrefsNeverUsesNativeFallback() {
        val actual = application("org.example.notes")
        val store = ApplicationSyncStore.open(actual)
        val marker = File(root(actual), ApplicationSyncStore.MARKER)
        val bytes = marker.readBytes()
        assertTrue(marker.delete())
        assertThrows(IllegalStateException::class.java) { store.requireCurrentBinding() }
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(actual) }
        assertFalse(marker.exists())
        marker.writeBytes(bytes)
        assertTrue(prefs(actual).edit().putString(ApplicationSyncStore.APP_TAG, "org.example.other").commit())
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(actual) }
        assertEquals("org.example.other", prefs(actual).getString(ApplicationSyncStore.APP_TAG, null))
    }

    @Test fun onlyEmptyMarkerFirstBootstrapCanResumeAfterInterruption() {
        val actual = application("org.example.notes")
        val directory = root(actual).apply { mkdir() }
        File(directory, ApplicationSyncStore.MARKER).writeText(JSONObject()
            .put("schema", 1).put("app_id", actual.packageName).toString())
        val store = ApplicationSyncStore.open(actual)
        store.requireCurrentBinding()
        assertEquals(actual.packageName, prefs(actual).getString(ApplicationSyncStore.APP_TAG, null))
        assertTrue(store.context.cacheDir.isDirectory)
    }

    @Test fun pathTraversalSymlinksAndStoreMovesCannotReachHostStorage() {
        val actual = application("org.example.notes")
        val store = ApplicationSyncStore.open(actual)
        assertThrows(IllegalArgumentException::class.java) { store.context.getDatabasePath("../host.db") }
        assertThrows(IllegalArgumentException::class.java) { store.context.getFileStreamPath("/host") }
        assertThrows(IllegalArgumentException::class.java) { store.context.getSharedPreferences("credentials", 0) }
        assertThrows(UnsupportedOperationException::class.java) { store.context.moveSharedPreferencesFrom(actual, "sync") }
        assertThrows(UnsupportedOperationException::class.java) { store.context.deleteSharedPreferences("sync") }
        assertThrows(UnsupportedOperationException::class.java) { store.context.moveDatabaseFrom(actual, "host.db") }
        val external = File(fixtureRoot, "outside").apply { mkdir() }
        val retained = File(external, "untouched").apply { writeText("retained") }
        val cache = store.context.cacheDir
        assertTrue(cache.delete())
        Files.createSymbolicLink(cache.toPath(), external.toPath())
        assertThrows(IllegalStateException::class.java) { store.requireCurrentBinding() }
        assertThrows(IllegalStateException::class.java) { ApplicationSyncStore.open(actual) }
        assertEquals("retained", retained.readText())
    }
}
