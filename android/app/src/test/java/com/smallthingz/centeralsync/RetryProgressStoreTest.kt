package com.smallthingz.centeralsync

import android.content.ContentValues
import android.content.Context
import android.content.ContextWrapper
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteDatabaseCorruptException
import android.database.sqlite.SQLiteException
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.json.JSONObject
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.annotation.SQLiteMode
import java.io.File
import java.io.RandomAccessFile
import java.nio.file.Files

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class RetryProgressStoreTest {
    private lateinit var directory: File
    private lateinit var context: Context
    private val identity = RetryProgressIdentity("a".repeat(32), "test.documents", "root")
    private val originalRaw = manifestJson(emptyMap()).toString()

    @Before fun prepare() {
        directory = Files.createTempDirectory("centeralsync-retry-sqlite-").toFile()
        context = object : ContextWrapper(RuntimeEnvironment.getApplication()) {
            override fun getDatabasePath(name: String): File {
                check(name == RetryProgressStore.DATABASE_NAME)
                return File(directory, name)
            }
        }
    }

    @After fun cleanup() {
        if (::directory.isInitialized) assertTrue(directory.deleteRecursively())
    }

    private fun entry(version: Long): Entry {
        val bytes = "content-$version".toByteArray()
        val hash = sha256(bytes)
        return Entry(hash, bytes.size.toLong(), version, false, "b".repeat(32),
            chunkCount(bytes.size.toLong(), CHUNK_SIZE), "$hash-$CHUNK_SIZE")
    }

    private fun receipt(index: Int, path: String, before: Entry?, applied: Entry) = RetryAppliedReceipt(
        ".centeralsync-stage-00000000-0000-0000-0000-${index.toString().padStart(12, '0')}", path, before, applied)

    private fun store(raw: String? = originalRaw, selected: RetryProgressIdentity = identity) =
        RetryProgressStore.open(context, selected, raw)

    private fun <T> inspect(action: (SQLiteDatabase) -> T): T = SQLiteDatabase.openDatabase(
        context.getDatabasePath(RetryProgressStore.DATABASE_NAME).absolutePath,
        null, SQLiteDatabase.OPEN_READWRITE or SQLiteDatabase.NO_LOCALIZED_COLLATORS,
    ).use(action)

    private fun scalar(sql: String): Long = inspect { db -> db.rawQuery(sql, null).use {
        assertTrue(it.moveToFirst()); it.getLong(0)
    } }

    // Frozen pre-optimization decoder, including validation before the exact-key check.
    private fun legacySnapshot(path: String, raw: String?): Entry? = raw?.let {
        val entries = parseManifest(it)
        check(entries.keys == setOf(path)) { "Invalid sync retry entry path" }
        entries.getValue(path)
    }

    private fun snapshotCorpus(path: String): List<Pair<String, String>> {
        val hash = "a".repeat(64)
        fun fields(contentHash: String = JSONObject.quote(hash), size: String = "0",
            modified: String = "1", deleted: String = "false", origin: String = "\"ab-12\"",
            chunks: String? = "1", objectKey: String? = null): String {
            val values = mutableListOf("\"content_hash\":$contentHash", "\"size\":$size",
                "\"modified_ms\":$modified", "\"deleted\":$deleted", "\"origin\":$origin")
            chunks?.let { values += "\"chunks\":$it" }
            objectKey?.let { values += "\"object_key\":$it" }
            return values.joinToString(",", "{", "}")
        }
        fun text(row: String = fields(), key: String = path) =
            "{\"entries\":{${JSONObject.quote(key)}:$row}}"
        val row = fields()
        val good = text(row)
        val escaped = JSONObject.quote(path).replace("資料", "\\u8cc7\\u6599")
            .replace("é", "\\u00e9").replace("😀", "\\uD83D\\uDE00")
        assertNotEquals("Escaped fixture must differ from literal Unicode", JSONObject.quote(path), escaped)
        return listOf(
            "writer-keyed" to manifestText(mapOf(path to entry(20))),
            "legacy-layout" to good,
            "missing-chunks-default" to text(fields(chunks = null)),
            "explicit-null-key" to text(fields(objectKey = "null")),
            "keyed-two-chunks" to text(fields(size = "32769", chunks = "2",
                objectKey = JSONObject.quote("$hash-$CHUNK_SIZE"))),
            "deleted" to text(fields(contentHash = "\"\"", deleted = "true", chunks = "0")),
            "zero-modified" to text(fields(modified = "0")),
            "long-max" to text(fields(modified = Long.MAX_VALUE.toString())),
            "escaped-path" to "{\"entries\":{$escaped:$row}}",
            "reordered-fields" to text("{\"origin\":\"ab-12\",\"deleted\":false,\"modified_ms\":1," +
                "\"size\":0,\"content_hash\":${JSONObject.quote(hash)},\"chunks\":1}"),
            "plain-whitespace" to " \n$good\t\r\n",
            "comment-prefix" to "/* owned snapshot */$good",
            "single-quoted-name" to good.replace("\"entries\"", "'entries'"),
            "semicolon" to good.replace(",\"size\"", ";\"size\""),
            "trailing-value" to "$good false",
            "trailing-nul" to "$good\u0000false",
            "unknown-root" to ("{\"extension\":true," + good.drop(1)),
            "unknown-row-scalar" to text(row.dropLast(1) + ",\"extension\":7}"),
            "unknown-row-container" to text(row.dropLast(1) + ",\"extension\":{\"items\":[1.0,null]}}"),
            "unknown-nonfinite" to text(row.dropLast(1) + ",\"extension\":1e309}"),
            "duplicate-size-overwritten-invalid" to text("{\"size\":\"bad\"," + row.drop(1)),
            "duplicate-size-invalid-last" to text(row.dropLast(1) + ",\"size\":\"bad\"}"),
            "duplicate-null-key" to text(fields(objectKey = "null").dropLast(1) +
                ",\"object_key\":${JSONObject.quote("$hash-$CHUNK_SIZE")}}"),
            "duplicate-path-last-wins" to ("{\"entries\":{${JSONObject.quote(path)}:" +
                fields(contentHash = "0") + ",${JSONObject.quote(path)}:$row}}"),
            "duplicate-root-last-wins" to "{\"entries\":null,\"entries\":{${JSONObject.quote(path)}:$row}}",
            "wrong-path" to text(row, "other.bin"),
            "wrong-path-invalid-entry" to text(fields(contentHash = "0"), "other.bin"),
            "unsafe-decoded-path" to text(row, "../unsafe.bin"),
            "additional-entry" to (good.dropLast(2) + ",\"other.bin\":$row}}"),
            "additional-invalid-entry" to (good.dropLast(2) + ",\"other.bin\":" + fields(contentHash = "0") + "}}"),
            "aliased-extra-entry" to (good.dropLast(2) + ",${JSONObject.quote(path.uppercase(java.util.Locale.ROOT))}:$row}}"),
            "late-syntax" to good.dropLast(1),
            "invalid-entry-late-syntax" to text(fields(size = "\"bad\"")).dropLast(1),
            "null-required-string" to text(fields(contentHash = "null")),
            "structured-required-string" to text(fields(origin = "[]")),
            "missing-required-string" to text(row.replace(",\"origin\":\"ab-12\"", "")),
            "decimal-size" to text(fields(size = "0.0")),
            "string-chunks" to text(fields(chunks = "\"1\"")),
            "negative-zero" to text(fields(size = "-0")),
            "hex-integer" to text(fields(modified = "0x10")),
            "exponent-integer" to text(fields(modified = "1e0")),
            "long-overflow" to text(fields(modified = "9223372036854775808")),
            "chunks-overflow" to text(fields(chunks = "2147483648")),
            "chunks-would-narrow-to-one" to text(fields(chunks = "4294967297")),
            "negative-size" to text(fields(size = "-1")),
            "quoted-deleted" to text(fields(deleted = "\"false\"")),
            "empty-root" to "{}",
            "null-entries" to "{\"entries\":null}",
            "null-root" to "null",
            "scalar-root" to "\"raw\"",
            "array-root" to "[]",
        )
    }

    @Test @Config(sdk = [28, 35]) @SQLiteMode(SQLiteMode.Mode.NATIVE)
    fun retrySnapshotColumnsKeepLegacyValuesAndExactFailures() {
        val path = "資料/café-😀.bin"
        val before = entry(10)
        val after = entry(20)
        val applied = receipt(1, path, before, after)
        val common = setOf("writer-keyed", "missing-chunks-default", "explicit-null-key", "deleted",
            "escaped-path", "long-max", "wrong-path-invalid-entry", "invalid-entry-late-syntax",
            "additional-entry", "duplicate-root-last-wins", "chunks-would-narrow-to-one")
        for ((index, cell) in listOf("revision-before", "revision-entry", "receipt-before", "receipt-applied").withIndex()) {
            val selected = identity.copy(setId = (index + 1).toString(16).padStart(32, '0'))
            val revision = cell.startsWith("revision")
            val nullable = cell.endsWith("before")
            val table = if (revision) RetryProgressStore.REVISIONS_TABLE else RetryProgressStore.RECEIPTS_TABLE
            val column = when (cell) {
                "revision-before", "receipt-before" -> "before_json"
                "revision-entry" -> "entry_json"
                else -> "applied_json"
            }
            val where = "set_id=? AND path=?" + if (revision) " AND kind='observed'" else ""
            val arguments = arrayOf(selected.setId, path)
            store(selected = selected).use {
                if (revision) it.saveObserved(mapOf(path to RetryRevision(before, after)))
                else it.recordApplied(applied, before)
            }
            val original = inspect { db -> db.rawQuery("SELECT $column FROM $table WHERE $where", arguments).use {
                assertTrue(it.moveToFirst()); it.getString(0)
            } }
            fun replace(raw: String?) = inspect { db ->
                val value = ContentValues().apply { if (raw == null) putNull(column) else put(column, raw) }
                assertEquals(1, db.update(table, value, where, arguments))
            }
            val corpus: List<Pair<String, String?>> = snapshotCorpus(path).filter {
                cell == "revision-entry" || it.first in common
            } + if (nullable) listOf("SQL-null-before" to null) else emptyList()
            for ((name, raw) in corpus) {
                val label = "$cell/$name; raw=${raw?.let(JSONObject::quote) ?: "SQL NULL"}"
                replace(raw)
                val retained = finishingRecoveryRows()
                val expected = runCatching { legacySnapshot(path, raw) }
                try {
                    val actual = runCatching {
                        store(selected = selected).use { reopened ->
                            if (expected.isSuccess) {
                                val value = expected.getOrThrow()
                                when (cell) {
                                    "revision-before" -> assertEquals(label,
                                        mapOf(path to RetryRevision(value, after)), reopened.observed)
                                    "revision-entry" -> assertEquals(label,
                                        mapOf(path to RetryRevision(before, checkNotNull(value))), reopened.observed)
                                    "receipt-before" -> assertTrue(label, reopened.hasReceipt(applied.copy(before = value)))
                                    else -> assertTrue(label, reopened.hasReceipt(applied.copy(applied = checkNotNull(value))))
                                }
                                if (!revision) assertEquals(label,
                                    mapOf(path to RetryRevision(before, after)), reopened.applied)
                            }
                        }
                    }
                    assertEquals("$label; expected=${expected.exceptionOrNull()}; actual=${actual.exceptionOrNull()}",
                        expected.isSuccess, actual.isSuccess)
                    if (expected.isFailure) {
                        assertEquals("$label; failure class", expected.exceptionOrNull()!!::class.java,
                            actual.exceptionOrNull()!!::class.java)
                        assertEquals("$label; failure message", expected.exceptionOrNull()!!.message,
                            actual.exceptionOrNull()!!.message)
                    } else actual.getOrThrow()
                    assertEquals("$label; opening must retain exact SQL text", retained, finishingRecoveryRows())
                } finally { replace(original) }
                store(selected = selected).use { reopened ->
                    if (revision) assertEquals("$label; restored reopen",
                        mapOf(path to RetryRevision(before, after)), reopened.observed)
                    else {
                        assertTrue("$label; restored receipt", reopened.hasReceipt(applied))
                        assertEquals(mapOf(path to RetryRevision(before, after)), reopened.applied)
                    }
                }
            }
        }
    }

    @Test @Config(sdk = [28, 35]) @SQLiteMode(SQLiteMode.Mode.NATIVE)
    fun retrySnapshotLoadingKeepsPathAndBeforeEntryFailureOrder() {
        val first = "a-first.txt"
        val later = "z-later.txt"
        val before = entry(10)
        val after = entry(20)
        val applied = receipt(1, "receipt.txt", before, after)
        val revision = RetryRevision(before, after)
        store().use {
            it.recordApplied(applied, before)
            // Insert in reverse path order: load must retain its existing SQL order.
            it.saveObserved(linkedMapOf(later to revision, first to revision))
        }
        val original = finishingRecoveryRows()
        val wrongPath = manifestText(mapOf("other.txt" to after))
        val malformed = "{"
        val invalidReceipt = JSONObject(manifestText(mapOf(applied.path to after))).apply {
            getJSONObject("entries").getJSONObject(applied.path).put("size", "bad")
        }.toString()
        fun updateRevision(path: String, beforeRaw: String?, entryRaw: String, newPath: String = path) = inspect { db ->
            val values = ContentValues().apply {
                put("path", newPath)
                if (beforeRaw == null) putNull("before_json") else put("before_json", beforeRaw)
                put("entry_json", entryRaw)
            }
            assertEquals(1, db.update(RetryProgressStore.REVISIONS_TABLE, values,
                "set_id=? AND kind='observed' AND path=?", arrayOf(identity.setId, path)))
        }
        fun updateReceipt(beforeRaw: String?, appliedRaw: String) = inspect { db ->
            val values = ContentValues().apply {
                if (beforeRaw == null) putNull("before_json") else put("before_json", beforeRaw)
                put("applied_json", appliedRaw)
            }
            assertEquals(1, db.update(RetryProgressStore.RECEIPTS_TABLE, values,
                "set_id=?", arrayOf(identity.setId)))
        }
        fun assertFailure(label: String, reference: () -> Any?) {
            val expected = runCatching(reference).exceptionOrNull()
            assertNotNull("$label; reference must fail", expected)
            val retained = finishingRecoveryRows()
            val actual = runCatching { store().use { } }.exceptionOrNull()
            assertNotNull("$label; opening must fail", actual)
            assertEquals("$label; failure class", expected!!::class.java, actual!!::class.java)
            assertEquals("$label; failure message", expected.message, actual.message)
            assertEquals("$label; exact rows retained", retained, finishingRecoveryRows())
        }
        updateRevision(first, wrongPath, malformed)
        assertFailure("revision before precedes entry") { legacySnapshot(first, wrongPath) }
        updateRevision(first, null, malformed)
        assertFailure("SQL-null before leaves entry failure") { legacySnapshot(first, malformed) }
        val unsafe = "../unsafe.txt"
        updateRevision(first, malformed, malformed, unsafe)
        assertFailure("SQL path validation precedes either JSON column") { validatePath(unsafe) }
        updateRevision(unsafe, manifestText(mapOf(first to before)), wrongPath, first)
        updateRevision(later, malformed, malformed)
        updateReceipt(invalidReceipt, malformed)
        assertFailure("first SQL revision precedes later row and receipt") { legacySnapshot(first, wrongPath) }
        updateRevision(first, manifestText(mapOf(first to before)), manifestText(mapOf(first to after)))
        assertFailure("later revision still precedes receipt") { legacySnapshot(later, malformed) }
        updateRevision(later, manifestText(mapOf(later to before)), manifestText(mapOf(later to after)))
        updateReceipt(wrongPath, malformed)
        assertFailure("receipt before precedes applied") { legacySnapshot(applied.path, wrongPath) }
        updateReceipt(null, malformed)
        assertFailure("SQL-null receipt before leaves applied failure") { legacySnapshot(applied.path, malformed) }
        updateReceipt(manifestText(mapOf(applied.path to before)), manifestText(mapOf(applied.path to after)))
        assertEquals(original, finishingRecoveryRows())
        store().use {
            assertEquals(listOf(first, later), it.observed.keys.toList())
            assertEquals(mapOf(first to revision, later to revision), it.observed)
            assertEquals(mapOf(applied.path to revision), it.applied)
            assertTrue(it.hasReceipt(applied))
        }
    }

    @Test fun cleanIdleDoesNotCreateOrMutateRetryState() {
        store().use {
            assertFalse(it.hasState)
            it.saveObserved(emptyMap())
            it.beginFinish(originalRaw)
            it.retireAfterManifestCommit(originalRaw)
        }
        assertFalse(context.getDatabasePath(RetryProgressStore.DATABASE_NAME).exists())
        store().use {
            it.saveObserved(mapOf("a.txt" to RetryRevision(null, entry(20))))
            it.saveObserved(emptyMap())
            assertFalse(it.hasState)
        }
        inspect { it.execSQL("CREATE TRIGGER reject_idle_insert BEFORE INSERT ON retry_sets BEGIN SELECT RAISE(ABORT, 'unexpected idle write'); END") }
        store().use {
            assertFalse(it.hasState)
            it.saveObserved(emptyMap())
            it.beginFinish(originalRaw)
            it.retireAfterManifestCommit(originalRaw)
        }
        assertEquals(0, scalar("SELECT count(*) FROM retry_sets"))
    }

    @Test fun corruptedRetryDatabaseIsRetainedWithoutAutomaticReset() {
        val applied = receipt(1, "a.txt", null, entry(20))
        store().use { it.recordApplied(applied, null) }
        val file = context.getDatabasePath(RetryProgressStore.DATABASE_NAME)
        val original = file.readBytes()
        assertTrue(original.size > 16)
        RandomAccessFile(file, "rw").use {
            it.seek(0)
            it.write(ByteArray(16) { 0x58.toByte() })
            it.fd.sync()
        }
        val corrupted = file.readBytes()
        assertFalse(original.contentEquals(corrupted))
        fun assertRetained() {
            assertTrue(file.isFile)
            assertArrayEquals(corrupted, file.readBytes())
        }
        repeat(2) {
            val failure = assertThrows(SQLiteDatabaseCorruptException::class.java) { store().close() }
            assertEquals("Sync recovery data is damaged. It has been kept, and sync has stopped to protect your files.", failure.message)
            assertRetained()
        }
        val failure = assertThrows(SQLiteDatabaseCorruptException::class.java) {
            RetryProgressStore.clearRemoved(context, identity.setId, emptySet())
        }
        assertEquals("Sync recovery data is damaged. It has been kept, and sync has stopped to protect your files.", failure.message)
        assertRetained()
    }

    @Test fun observationUpdatesTouchOnlyChangedRowsAndKeepFirstRevision() {
        val first = RetryRevision(entry(10), Entry("", 0, 20, true, "b".repeat(32), 0))
        val other = RetryRevision(null, entry(30))
        store().use { session ->
            session.saveObserved(mapOf("a.txt" to first))
            inspect {
                it.execSQL("CREATE TABLE observation_audit (writes INTEGER NOT NULL)")
                it.execSQL("CREATE TRIGGER observed_insert AFTER INSERT ON retry_revisions WHEN NEW.kind='observed' BEGIN INSERT INTO observation_audit VALUES(1); END")
                it.execSQL("CREATE TRIGGER preserve_first BEFORE INSERT ON retry_revisions WHEN NEW.path='a.txt' BEGIN SELECT RAISE(ABORT, 'rewrote unchanged revision'); END")
            }
            session.saveObserved(mapOf("a.txt" to first))
            session.saveObserved(mapOf("a.txt" to first, "b.txt" to other))
            assertEquals(first, session.observed["a.txt"])
            assertEquals(1, scalar("SELECT count(*) FROM observation_audit"))
        }
        store().use { assertEquals(mapOf("a.txt" to first, "b.txt" to other), it.observed) }
    }

    @Test fun appliedReceiptAndRevisionRollbackTogetherOnSqlFailure() {
        val observed = RetryRevision(entry(10), Entry("", 0, 20, true, "b".repeat(32), 0))
        val applied = receipt(1, "a.txt", entry(10), entry(30))
        store().use { session ->
            session.saveObserved(mapOf("a.txt" to observed))
            inspect { it.execSQL("CREATE TRIGGER reject_receipt BEFORE INSERT ON retry_receipts BEGIN SELECT RAISE(ABORT, 'injected receipt failure'); END") }
            assertThrows(SQLiteException::class.java) { session.recordApplied(applied, entry(10)) }
            assertTrue(session.applied.isEmpty())
            assertEquals(observed, session.observed["a.txt"])
            assertThrows(IllegalStateException::class.java) { session.saveObserved(emptyMap()) }
        }
        assertEquals(0, scalar("SELECT count(*) FROM retry_receipts"))
        assertEquals(0, scalar("SELECT count(*) FROM retry_revisions WHERE kind='applied'"))
        inspect { it.execSQL("DROP TRIGGER reject_receipt") }
        store().use {
            assertEquals(observed, it.observed["a.txt"])
            it.recordApplied(applied, entry(10))
            assertTrue(it.hasReceipt(applied))
            assertFalse(it.observed.containsKey("a.txt"))
        }
        store().use { assertTrue(it.hasReceipt(applied)); assertEquals(applied.applied, it.applied["a.txt"]?.entry) }
    }

    @Test fun reopenedReceiptPreservesAbsentAnchorThroughChainedApplications() {
        val first = receipt(1, "a.txt", null, entry(20))
        val second = receipt(2, "a.txt", first.applied, entry(30))
        store(null).use {
            it.recordApplied(first, null)
            it.recordApplied(second, null)
            assertNull(it.applied.getValue("a.txt").before)
        }
        store(null).use {
            assertTrue(it.hasReceipt(second))
            assertFalse(it.hasReceipt(first))
            assertNull(it.applied.getValue("a.txt").before)
            assertThrows(IllegalStateException::class.java) { it.hasReceipt(second.copy(applied = entry(40))) }
            it.recordApplied(second, null)
        }
        assertEquals(1, scalar("SELECT count(*) FROM retry_receipts"))
        assertEquals(1, scalar("SELECT count(*) FROM retry_revisions WHERE kind='applied'"))
    }

    @Test fun finishingResumeUsesExactRawManifestAndCancelsTheOldPhase() {
        val previousRaw = " $originalRaw\n"
        val first = receipt(1, "a.txt", null, entry(20))
        val second = receipt(2, "a.txt", first.applied, entry(30))
        val target = manifestJson(mapOf("a.txt" to first.applied)).toString()
        store(previousRaw).use { it.recordApplied(first, null); it.beginFinish(target) }
        // Semantically equal JSON is not proof that either recorded write reached this store.
        assertThrows(IllegalStateException::class.java) { store(originalRaw).close() }
        assertEquals(1, scalar("SELECT count(*) FROM retry_sets WHERE finishing_target IS NOT NULL"))
        store(previousRaw).use {
            assertTrue(it.hasReceipt(first))
            it.recordApplied(second, null)
            assertEquals(second.applied, it.applied.getValue("a.txt").entry)
        }
        assertEquals(0, scalar("SELECT count(*) FROM retry_sets WHERE finishing_target IS NOT NULL"))
        store(previousRaw).use { assertTrue(it.hasReceipt(second)) }
    }

    @Test
    @Config(sdk = [28, 35])
    @SQLiteMode(SQLiteMode.Mode.NATIVE)
    fun largeFinishingRowResumesBeforeCommitAndRetiresAfterCommit() {
        val before = entry(10)
        val after = entry(20)
        val path = "café.txt"
        val entries = (0 until 8192).associateTo(linkedMapOf()) { "file-$it" to before }
        entries[path] = before
        val previous = manifestText(entries)
        entries[path] = after
        val target = manifestText(entries)
        val applied = receipt(1, path, before, after)

        store(previous).use { it.recordApplied(applied, before); it.beginFinish(target) }
        // Measure the actual stored row without transferring the two strings to a cursor.
        assertTrue(scalar("SELECT length(CAST(finishing_before AS BLOB)) + " +
            "length(CAST(finishing_target AS BLOB)) FROM retry_sets") > 2L * 1024 * 1024)
        // The first reopen uses the exact predecessor. Let any platform cursor failure
        // escape directly so the baseline XML records its class, message and stack.
        store(previous).use {
            assertTrue(it.hasReceipt(applied))
            assertEquals(after, it.applied.getValue(path).entry)
            assertEquals(0, scalar("SELECT count(*) FROM retry_sets WHERE finishing_target IS NOT NULL"))
            it.beginFinish(target)
        }
        val mismatch = assertThrows(IllegalStateException::class.java) { store(previous + "\n").close() }
        assertEquals("Sync manifest changed during retry checkpoint recovery", mismatch.message)
        assertEquals(1, scalar("SELECT count(*) FROM retry_sets WHERE finishing_target IS NOT NULL"))
        store(target).use { assertFalse(it.hasState); assertFalse(it.hasReceipt(applied)) }
        assertEquals(0, scalar("SELECT count(*) FROM retry_sets"))
        assertEquals(0, scalar("SELECT count(*) FROM retry_receipts"))
        assertEquals(0, scalar("SELECT count(*) FROM retry_revisions"))
    }

    @Test
    @Config(sdk = [28, 35])
    @SQLiteMode(SQLiteMode.Mode.NATIVE)
    fun finishingDistinguishesAbsentBaselineAndPrefersAnIdenticalTarget() {
        val applied = receipt(1, "café.txt", null, entry(20))
        val target = manifestText(mapOf(applied.path to applied.applied))
        store(null).use { it.recordApplied(applied, null); it.beginFinish(target) }
        assertThrows(IllegalStateException::class.java) { store("").close() }
        val emptyObject = assertThrows(IllegalStateException::class.java) { store("{}").close() }
        assertEquals("Sync manifest changed during retry checkpoint recovery", emptyObject.message)
        for (alias in listOf("CAFÉ.txt", "cafe\u0301.txt")) {
            val spelling = manifestText(mapOf(alias to applied.applied))
            val mismatch = assertThrows(IllegalStateException::class.java) { store(spelling).close() }
            assertEquals("Sync manifest changed during retry checkpoint recovery", mismatch.message)
        }
        store(null).use { assertTrue(it.hasReceipt(applied)); it.beginFinish(target) }
        store(target).use { assertFalse(it.hasState) }

        store(target).use {
            it.saveObserved(mapOf(applied.path to RetryRevision(null, applied.applied)))
            it.beginFinish(target)
        }
        store(target).use { assertFalse(it.hasState); assertTrue(it.observed.isEmpty()) }
    }

    @Test fun retirementFailureRetainsFinishingUntilSuccessfulTargetReopen() {
        val applied = receipt(1, "a.txt", null, entry(20))
        val target = manifestJson(mapOf("a.txt" to applied.applied)).toString()
        store(null).use {
            it.recordApplied(applied, null)
            it.beginFinish(target)
            inspect { db -> db.execSQL("CREATE TRIGGER reject_retirement BEFORE DELETE ON retry_sets BEGIN SELECT RAISE(ABORT, 'injected retirement failure'); END") }
            assertThrows(SQLiteException::class.java) { it.retireAfterManifestCommit(target) }
        }
        assertEquals(1, scalar("SELECT count(*) FROM retry_sets WHERE finishing_target IS NOT NULL"))
        assertEquals(1, scalar("SELECT count(*) FROM retry_receipts"))
        inspect { it.execSQL("DROP TRIGGER reject_retirement") }
        store(target).use { assertFalse(it.hasState); assertTrue(it.applied.isEmpty()); assertFalse(it.hasReceipt(applied)) }
        assertEquals(0, scalar("SELECT count(*) FROM retry_sets"))
        assertEquals(0, scalar("SELECT count(*) FROM retry_receipts"))
        assertEquals(0, scalar("SELECT count(*) FROM retry_revisions"))
    }

    @Test fun removedFolderCleanupRejectsConfiguredAndFailedOrphans() {
        val applied = receipt(1, "a.txt", null, entry(20))
        store().use { it.recordApplied(applied, null) }
        assertThrows(IllegalStateException::class.java) { store(selected = identity.copy(treeId = "other")).close() }
        assertThrows(IllegalArgumentException::class.java) {
            RetryProgressStore.clearRemoved(context, identity.setId, setOf(identity.setId))
        }
        inspect { it.execSQL("CREATE TRIGGER reject_orphan_cleanup BEFORE DELETE ON retry_sets BEGIN SELECT RAISE(ABORT, 'injected orphan cleanup failure'); END") }
        assertThrows(SQLiteException::class.java) { RetryProgressStore.clearRemoved(context, identity.setId, emptySet()) }
        assertEquals(1, scalar("SELECT count(*) FROM retry_receipts"))
        inspect { it.execSQL("DROP TRIGGER reject_orphan_cleanup") }
        RetryProgressStore.clearRemoved(context, identity.setId, emptySet())
        store(selected = identity.copy(treeId = "other")).use { assertFalse(it.hasState) }
        assertEquals(0, scalar("SELECT count(*) FROM retry_sets"))
    }

    @Test @Config(sdk = [28, 35]) @SQLiteMode(SQLiteMode.Mode.NATIVE)
    fun initialProgressSerializesOnePathAndReceiptPerNewFile() {
        val applied = entry(20)
        store().use { session ->
            // Create the schema using a real observation, then remove all state before counting.
            session.saveObserved(mapOf("seed.txt" to RetryRevision(null, applied)))
            session.saveObserved(emptyMap())
            inspect {
                it.execSQL("CREATE TABLE payload_audit (units INTEGER NOT NULL)")
                it.execSQL("CREATE TRIGGER revision_payload AFTER INSERT ON retry_revisions BEGIN INSERT INTO payload_audit VALUES(length(COALESCE(NEW.before_json,''))+length(NEW.entry_json)); END")
                it.execSQL("CREATE TRIGGER receipt_payload AFTER INSERT ON retry_receipts BEGIN INSERT INTO payload_audit VALUES(length(COALESCE(NEW.before_json,''))+length(NEW.applied_json)); END")
            }
            var first32 = 0L
            for (index in 0 until 128) {
                val path = "file-${index.toString().padStart(4, '0')}.bin"
                session.recordApplied(receipt(index + 1, path, null, applied), null)
                if (index == 31) {
                    first32 = scalar("SELECT sum(units) FROM payload_audit")
                    assertEquals(64, scalar("SELECT count(*) FROM payload_audit"))
                }
            }
            assertEquals(256, scalar("SELECT count(*) FROM payload_audit"))
            assertEquals(4 * first32, scalar("SELECT sum(units) FROM payload_audit"))
            assertEquals(128, session.applied.size)
            assertEquals(128, scalar("SELECT count(*) FROM retry_revisions WHERE kind='applied'"))
            assertEquals(1, scalar("SELECT count(*) FROM retry_receipts"))
            // Counts describe application-submitted row text, not SQLite page or physical writes.
        }
        val retained = finishingRecoveryRows()
        store().use { reopened ->
            val paths = (0 until 128).map { "file-${it.toString().padStart(4, '0')}.bin" }
            assertEquals(paths, reopened.applied.keys.toList())
            assertEquals(paths.associateWith { RetryRevision(null, applied) }, reopened.applied)
            assertTrue(reopened.observed.isEmpty())
            assertTrue(reopened.hasReceipt(receipt(128, paths.last(), null, applied)))
        }
        assertEquals(retained, finishingRecoveryRows())
    }

    // Small rows deliberately isolate rollback from the large CursorWindow regression.
    private fun finishingRecoveryRows(): List<List<String?>> = inspect { db ->
        db.rawQuery(
            """
            SELECT 'set',set_id,authority,tree_id,finishing_before,finishing_target FROM retry_sets
            UNION ALL
            SELECT kind,set_id,path,before_json,entry_json,NULL FROM retry_revisions
            UNION ALL
            SELECT 'receipt',set_id,transaction_id,path,before_json,applied_json FROM retry_receipts
            ORDER BY 1,2,3
            """.trimIndent(),
            null,
        ).use { cursor ->
            buildList {
                while (cursor.moveToNext()) {
                    add((0 until cursor.columnCount).map { column ->
                        if (cursor.isNull(column)) null else cursor.getString(column)
                    })
                }
            }
        }
    }

    @Test
    @Config(sdk = [28, 35])
    @SQLiteMode(SQLiteMode.Mode.NATIVE)
    fun loadPredecessorUpdateAbortPreservesCheckpointAndAllowsReopen() {
        val path = "café.txt"
        val before = entry(10)
        val after = entry(20)
        val previous = " ${manifestText(mapOf(path to before))}\n"
        val target = manifestText(mapOf(path to after))
        val applied = receipt(1, path, before, after)
        val observed = mapOf("later.txt" to RetryRevision(null, entry(30)))
        store(previous).use {
            it.recordApplied(applied, before)
            it.saveObserved(observed)
            it.beginFinish(target)
        }
        val saved = finishingRecoveryRows()
        assertEquals(4, saved.size)
        inspect { db ->
            db.execSQL("""
                CREATE TRIGGER reject_load_resume
                AFTER UPDATE OF finishing_before,finishing_target ON retry_sets
                WHEN OLD.finishing_target IS NOT NULL AND NEW.finishing_target IS NULL
                BEGIN SELECT RAISE(ABORT, 'injected load resume failure'); END
            """.trimIndent())
        }
        val failure = assertThrows(SQLiteException::class.java) { store(previous).close() }
        assertTrue(failure.message.orEmpty().contains("injected load resume failure"))
        // Compare exact text and NULLs in the set, both revisions, and the receipt.
        assertEquals(saved, finishingRecoveryRows())
        assertEquals(1, scalar("SELECT count(*) FROM retry_sets WHERE finishing_target IS NOT NULL"))

        inspect { it.execSQL("DROP TRIGGER reject_load_resume") }
        store(previous).use {
            assertTrue(it.hasState)
            assertTrue(it.hasReceipt(applied))
            assertEquals(mapOf(path to RetryRevision(before, after)), it.applied)
            assertEquals(observed, it.observed)
            assertEquals(1, scalar("SELECT count(*) FROM retry_sets " +
                "WHERE finishing_before IS NULL AND finishing_target IS NULL"))
            // Recovery must clear the operation-local finishing guard as well.
            it.saveObserved(observed)
        }
        assertEquals(saved.filter { it[0] != "set" }, finishingRecoveryRows().filter { it[0] != "set" })
    }

    @Test
    @Config(sdk = [28, 35])
    @SQLiteMode(SQLiteMode.Mode.NATIVE)
    fun loadTargetDeleteAbortPreservesCheckpointAndAllowsReopen() {
        val path = "café.txt"
        val before = entry(10)
        val after = entry(20)
        val previous = manifestText(mapOf(path to before))
        val target = manifestText(mapOf(path to after))
        val applied = receipt(1, path, before, after)
        val observed = mapOf("later.txt" to RetryRevision(null, entry(30)))
        store(previous).use {
            it.recordApplied(applied, before)
            it.saveObserved(observed)
            it.beginFinish(target)
        }
        val saved = finishingRecoveryRows()
        assertEquals(4, saved.size)
        inspect { db ->
            // Abort after deletion so the parent row and cascaded children must roll back.
            db.execSQL("""
                CREATE TRIGGER reject_load_retirement AFTER DELETE ON retry_sets
                BEGIN SELECT RAISE(ABORT, 'injected load retirement failure'); END
            """.trimIndent())
        }
        val failure = assertThrows(SQLiteException::class.java) { store(target).close() }
        assertTrue(failure.message.orEmpty().contains("injected load retirement failure"))
        assertEquals(saved, finishingRecoveryRows())
        assertEquals(1, scalar("SELECT count(*) FROM retry_sets WHERE finishing_target IS NOT NULL"))

        inspect { it.execSQL("DROP TRIGGER reject_load_retirement") }
        store(target).use {
            assertFalse(it.hasState)
            assertTrue(it.applied.isEmpty())
            assertTrue(it.observed.isEmpty())
            assertFalse(it.hasReceipt(applied))
        }
        assertTrue(finishingRecoveryRows().isEmpty())
        assertEquals(0, scalar("SELECT count(*) FROM retry_sets"))
        assertEquals(0, scalar("SELECT count(*) FROM retry_receipts"))
        assertEquals(0, scalar("SELECT count(*) FROM retry_revisions"))
    }
}
