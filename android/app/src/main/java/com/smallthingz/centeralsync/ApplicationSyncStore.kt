package com.smallthingz.centeralsync

import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import android.database.DatabaseErrorHandler
import android.database.sqlite.SQLiteDatabase
import android.system.Os
import android.system.OsConstants
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.channels.FileLock
import java.nio.channels.OverlappingFileLockException
import java.nio.file.Files

/** Local storage for one real calling package. It contains no account credentials or SAF grants. */
internal class ApplicationSyncStore private constructor(
    private val application: Context,
    val appId: String,
    private val root: File,
    private val preferences: SharedPreferences,
    private val owner: StoreOwner,
) {
    val context: Context = StoreContext()

    /** The facade calls this at operation admission; losing a tag never reinitializes a live store. */
    fun requireCurrentBinding() {
        check(owner.lock.isValid) { "Application sync storage ownership was lost" }
        check(application.packageName == appId) { "The calling application identity changed" }
        plainDirectory(root)
        requireMarker(File(root, MARKER), appId)
        requirePreferenceBinding(preferences, appId)
        for (name in DIRECTORIES) plainDirectory(File(root, name))
    }

    private inner class StoreContext : ContextWrapper(application) {
        // Keep redirection when library code normalizes its Context to applicationContext.
        override fun getApplicationContext(): Context = this
        override fun getPackageName(): String = appId

        override fun getSharedPreferences(name: String, mode: Int): SharedPreferences {
            require(name == "sync" && mode == Context.MODE_PRIVATE) { "Unsupported application sync preference scope" }
            requireCurrentBinding()
            return preferences
        }

        override fun deleteSharedPreferences(name: String): Boolean =
            throw UnsupportedOperationException("Application sync ownership tags cannot be deleted through its context")

        override fun moveSharedPreferencesFrom(sourceContext: Context, name: String): Boolean =
            throw UnsupportedOperationException("Application sync never adopts another preference store")

        override fun moveDatabaseFrom(sourceContext: Context, name: String): Boolean =
            throw UnsupportedOperationException("Application sync never adopts another database")

        override fun getNoBackupFilesDir(): File = checkedDirectory("files")
        override fun getFilesDir(): File = checkedDirectory("files")
        override fun getCacheDir(): File = checkedDirectory("cache")
        override fun getCodeCacheDir(): File = checkedDirectory("cache")

        override fun getDatabasePath(name: String): File {
            requireSimpleName(name)
            requireCurrentBinding()
            return File(root, "databases/$name").also(::plainFileOrAbsent)
        }

        override fun openOrCreateDatabase(name: String, mode: Int, factory: SQLiteDatabase.CursorFactory?): SQLiteDatabase {
            require(mode == Context.MODE_PRIVATE) { "Unsupported application sync database mode" }
            return SQLiteDatabase.openOrCreateDatabase(getDatabasePath(name), factory)
        }

        override fun openOrCreateDatabase(name: String, mode: Int, factory: SQLiteDatabase.CursorFactory?,
            errorHandler: DatabaseErrorHandler?): SQLiteDatabase {
            require(mode == Context.MODE_PRIVATE) { "Unsupported application sync database mode" }
            return SQLiteDatabase.openOrCreateDatabase(getDatabasePath(name).path, factory, errorHandler)
        }

        override fun deleteDatabase(name: String): Boolean = SQLiteDatabase.deleteDatabase(getDatabasePath(name))
        override fun databaseList(): Array<String> {
            requireCurrentBinding()
            return checkNotNull(File(root, "databases").list()) { "Application sync database directory is unreadable" }
        }

        // Repository files use the directories above; never forward file APIs into the host's store.
        override fun getFileStreamPath(name: String): File {
            requireSimpleName(name)
            return File(checkedDirectory("files"), name).also(::plainFileOrAbsent)
        }
        override fun openFileInput(name: String) = getFileStreamPath(name).inputStream()
        override fun openFileOutput(name: String, mode: Int): FileOutputStream {
            require(mode == Context.MODE_PRIVATE || mode == Context.MODE_APPEND) { "Unsupported application sync file mode" }
            return FileOutputStream(getFileStreamPath(name), mode == Context.MODE_APPEND)
        }
        override fun deleteFile(name: String): Boolean = getFileStreamPath(name).delete()
        override fun fileList(): Array<String> = checkNotNull(checkedDirectory("files").list())
        override fun getDir(name: String, mode: Int): File {
            require(mode == Context.MODE_PRIVATE)
            requireSimpleName(name)
            val parent = checkedDirectory("files")
            return File(parent, "dir_$name").also { ensureDirectory(it); syncDirectory(parent) }
        }

        private fun checkedDirectory(name: String): File {
            requireCurrentBinding()
            return File(root, name)
        }
    }

    companion object {
        internal const val DIRECTORY_NAME = "centeral-application-sync-v1"
        internal const val PREFERENCES_NAME = "centeral_application_sync_v1"
        internal const val MARKER = "owner.json"
        internal const val APP_TAG = "application_sync.app_id"
        internal const val SCHEMA_TAG = "application_sync.schema"
        private const val SCHEMA = 1
        private val DIRECTORIES = listOf("files", "cache", "databases")
        private val initializationLock = Any()
        private val owners = mutableMapOf<String, StoreOwner>()
        private val NATIVE_IDS = setOf("com.smallthingz.centeralsync", "com.smallthingz.centeralsync.qa")

        fun open(context: Context): ApplicationSyncStore {
            val application = checkNotNull(context.applicationContext) { "An Android application context is required" }
            val appId = application.packageName
            require(appId.isNotBlank() && appId !in NATIVE_IDS) {
                "Native CenteralSync stores cannot be opened as an application sync store"
            }
            val parent = application.noBackupFilesDir
            plainDirectory(parent)
            val root = File(parent, DIRECTORY_NAME)
            // Own the store for the process lifetime: SharedPreferences cannot be safely shared
            // between live processes. Never load its cache before obtaining exclusive ownership.
            return synchronized(initializationLock) {
                val lockFile = File(parent, "$DIRECTORY_NAME.lock")
                plainFileOrAbsent(lockFile)
                val ownerKey = root.canonicalPath + "|" + appId
                val owner = owners.getOrPut(ownerKey) {
                    val stream = FileOutputStream(lockFile, true)
                    try {
                        val lock = try { stream.channel.tryLock() } catch (_: OverlappingFileLockException) { null }
                        checkNotNull(lock) { "Application sync storage is already owned by another process" }
                        StoreOwner(stream, lock)
                    } catch (failure: Throwable) {
                        try { stream.close() } catch (close: Throwable) { failure.addSuppressed(close) }
                        throw failure
                    }
                }
                // Retain the lock even when validation fails: this process may already cache
                // preferences. A second live process must never become their writer afterward.
                check(owner.lock.isValid) { "Application sync storage ownership was lost" }
                val preferences = application.getSharedPreferences(PREFERENCES_NAME, Context.MODE_PRIVATE)
                initialize(root, parent, preferences, appId)
                ApplicationSyncStore(application, appId, root, preferences, owner).also { it.requireCurrentBinding() }
            }
        }

        private fun initialize(root: File, parent: File, preferences: SharedPreferences, appId: String) {
            val existingPreferences = preferences.all
            if (Files.exists(root.toPath(), java.nio.file.LinkOption.NOFOLLOW_LINKS)) plainDirectory(root)
            val marker = File(root, MARKER)
            if (!root.exists() || !Files.exists(marker.toPath(), java.nio.file.LinkOption.NOFOLLOW_LINKS)) {
                check(existingPreferences.isEmpty()) { "Unmarked application sync preferences were retained without adoption" }
                check(!root.exists() || children(root).isEmpty()) { "Unmarked application sync files were retained without adoption" }
                ensureDirectory(root)
                syncDirectory(parent)
                writeMarker(root, appId)
            } else {
                requireMarker(marker, appId)
            }
            if (existingPreferences.isEmpty()) {
                // Resume only the empty marker-first bootstrap, never an existing store whose config was lost.
                check(children(root).all { it.name == MARKER }) {
                    "Application sync configuration is missing; existing data was retained without adoption"
                }
                check(preferences.edit().putInt(SCHEMA_TAG, SCHEMA).putString(APP_TAG, appId).commit()) {
                    "Cannot bind application sync configuration"
                }
            } else {
                requirePreferenceBinding(preferences, appId)
            }
            for (name in DIRECTORIES) ensureDirectory(File(root, name))
            syncDirectory(root)
        }

        private fun requirePreferenceBinding(preferences: SharedPreferences, appId: String) {
            val values = preferences.all
            check(values[SCHEMA_TAG] is Int && values[SCHEMA_TAG] == SCHEMA && values[APP_TAG] == appId) {
                "Application sync configuration belongs to a different or unmarked application; it was retained"
            }
        }

        private fun requireMarker(marker: File, appId: String) {
            plainFileOrAbsent(marker)
            check(marker.isFile && marker.length() in 1..4096) { "Application sync ownership marker is missing or invalid" }
            val value = JSONObject(marker.readText(Charsets.UTF_8))
            check(value.keys().asSequence().toSet() == setOf("schema", "app_id") &&
                value.get("schema") is Int && value.getInt("schema") == SCHEMA && value.get("app_id") == appId) {
                "Application sync files belong to another application; they were retained"
            }
        }

        private fun writeMarker(root: File, appId: String) {
            val pending = File(root, "owner.pending")
            check(pending.createNewFile()) { "An unfinished application sync marker was retained" }
            FileOutputStream(pending).use { output ->
                output.write(JSONObject().put("schema", SCHEMA).put("app_id", appId).toString().toByteArray(Charsets.UTF_8))
                output.fd.sync()
            }
            Os.rename(pending.path, File(root, MARKER).path)
            syncDirectory(root)
        }

        private fun requireSimpleName(name: String) {
            require(name.isNotEmpty() && name != "." && name != ".." && '/' !in name && '\\' !in name && '\u0000' !in name) {
                "Application sync storage names must be a single path component"
            }
        }

        private fun children(directory: File): List<File> =
            checkNotNull(directory.listFiles()) { "Application sync storage is unreadable" }.toList()

        private fun plainDirectory(directory: File) {
            val metadata = try { Os.lstat(directory.path) } catch (failure: Exception) {
                throw IllegalStateException("Application sync directory is unavailable", failure)
            }
            check(OsConstants.S_ISDIR(metadata.st_mode)) {
                "Application sync directory is missing or not a plain directory"
            }
        }

        private fun plainFileOrAbsent(file: File) {
            check(!Files.isSymbolicLink(file.toPath()) && (!file.exists() || file.isFile)) {
                "Application sync path is not a plain file"
            }
        }

        private fun ensureDirectory(directory: File) {
            check(!Files.isSymbolicLink(directory.toPath())) { "Application sync directory cannot be a symlink" }
            if (!directory.exists() && !directory.mkdir()) throw IOException("Cannot create application sync directory")
            plainDirectory(directory)
        }

        private fun syncDirectory(directory: File) {
            val descriptor = Os.open(directory.path, OsConstants.O_RDONLY, 0)
            try {
                check(OsConstants.S_ISDIR(Os.fstat(descriptor).st_mode)) { "Application sync sync target is not a directory" }
                Os.fsync(descriptor)
            } finally { Os.close(descriptor) }
        }
    }

    // Deliberately retained until process death. Closing requires a future joined owner lifecycle.
    private data class StoreOwner(val stream: FileOutputStream, val lock: FileLock)
}
