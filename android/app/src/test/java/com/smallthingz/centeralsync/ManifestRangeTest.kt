package com.smallthingz.centeralsync

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.content.pm.ProviderInfo
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import kotlinx.coroutines.runBlocking
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class ManifestRangeTest {
    private lateinit var context: Context
    private lateinit var repository: SyncRepository
    private lateinit var provider: RangeProvider

    @Before fun prepareProvider() {
        context = RuntimeEnvironment.getApplication()
        context.getSharedPreferences("sync", Context.MODE_PRIVATE).edit().clear().commit()
        provider = RangeProvider()
        provider.attachInfo(context, ProviderInfo().apply {
            authority = ProviderAccess.AUTHORITY
            exported = true
        })
        ShadowContentResolver.registerProviderInternal(ProviderAccess.AUTHORITY, provider)
        repository = SyncRepository(context)
    }

    @Test fun readsUtf8ManifestAcrossBinderSafeRangeBoundary() {
        val hash = "a".repeat(64)
        val entry = Entry(hash, 0, 1, false, "0123456789abcdef0123456789abcdef", 1, "$hash-$CHUNK_SIZE")
        val entries = mapOf("caf\u00e9.txt" to entry)
        val text = manifestJson(entries).toString()
        // Split the two UTF-8 bytes of e-acute across the first range boundary.
        provider.bytes = (" ".repeat(CHUNK_SIZE - text.indexOf('\u00e9') - 1) + text).toByteArray(Charsets.UTF_8)
        assertEquals(entries, readManifest())
        assertEquals(listOf(0L, CHUNK_SIZE.toLong()), provider.offsets)
        assertTrue(provider.lengths.all { it == CHUNK_SIZE })
        assertEquals(listOf(null, sha256(provider.bytes!!)), provider.expectedHashes)
        assertFalse(context.cacheDir.listFiles()!!.any { it.name.startsWith("sync-manifest-") })
    }

    @Test fun missingManifestAtInitialOffsetIsEmpty() {
        provider.bytes = null
        assertTrue(readManifest().isEmpty())
        assertEquals(listOf(0L), provider.offsets)
    }

    @Test fun disappearingManifestAfterFirstRangeFailsClosed() {
        // Keep valid JSON beyond the first page so disappearance is actually observed.
        provider.bytes = (" ".repeat(CHUNK_SIZE) + "{\"entries\":{}}").toByteArray(Charsets.UTF_8)
        val originalHash = sha256(provider.bytes!!)
        provider.disappearAfterFirst = true
        val failure = assertThrows(IllegalStateException::class.java) {
            readManifest()
        }
        assertEquals("Legacy manifest changed", failure.message)
        assertEquals(listOf(0L, CHUNK_SIZE.toLong()), provider.offsets)
        assertEquals(listOf(null, originalHash), provider.expectedHashes)
        assertFalse(context.cacheDir.listFiles()!!.any { it.name.startsWith("sync-manifest-") })
    }

    @Test fun oversizedRangeIsRejectedBeforeParsing() {
        provider.bytes = ByteArray(CHUNK_SIZE + 1) { 32 }
        provider.oversized = true
        assertThrows(IllegalArgumentException::class.java) { readManifest() }
    }

    @Test fun malformedUtf8DoesNotBecomeAnEmptyOrSubstitutedManifest() {
        provider.bytes = byteArrayOf(0xff.toByte())
        assertThrows(java.nio.charset.MalformedInputException::class.java) { readManifest() }
        assertEquals(listOf(0L), provider.offsets)
    }

    @Test fun changedValueBetweenPagesCannotProduceAMergedManifest() {
        provider.bytes = (" ".repeat(CHUNK_SIZE) + "{\"entries\":{}}").toByteArray()
        val originalHash = sha256(provider.bytes!!)
        provider.changeAfterFirst = true
        assertThrows(IllegalStateException::class.java) { readManifest() }
        assertEquals(listOf(null, originalHash), provider.expectedHashes)
        assertFalse(context.getSharedPreferences("sync", Context.MODE_PRIVATE).contains("manifest.manifest"))
    }

    @Test fun corruptedRangeFailsFullSnapshotHashVerificationBeforeParsing() {
        provider.bytes = "{\"entries\":{}}".toByteArray()
        provider.corruptBytes = true
        val failure = assertThrows(IllegalStateException::class.java) { readManifest() }
        assertEquals("Legacy manifest snapshot verification failed", failure.message)
        assertEquals(listOf(0L), provider.offsets)
    }

    @Test @Config(sdk = [28, 35])
    fun manyEntryLegacySnapshotReadsRealPagesWithoutChangingSavedState() {
        val entries = manyLegacyEntries()
        val bytes = manifestText(entries).toByteArray(Charsets.UTF_8)
        assertTrue("Fixture must contain at least three pages of entries", bytes.size > 2 * CHUNK_SIZE)
        val original = bytes.copyOf()
        provider.bytes = bytes
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().putString("manifest.retained", "retained checkpoint")
            .putString("unrelated", "keep").commit())
        val saved = prefs.all.toMap()
        val snapshots = manifestSnapshots()

        val actual = readManifest()

        assertEquals(entries, actual)
        assertEquals(entries.keys.toList(), actual.keys.toList())
        assertLegacyPages(bytes)
        assertEquals(saved, prefs.all)
        assertSame(bytes, provider.bytes)
        assertArrayEquals(original, provider.bytes)
        assertEquals(snapshots, manifestSnapshots())
    }

    @Test @Config(sdk = [28, 35])
    fun lateLegacyEntryFailureAfterRealPagesPreservesStateAndRemovesSnapshot() {
        val text = manifestText(manyLegacyEntries()).dropLast(2) +
            ",\"late-invalid.bin\":{\"content_hash\":0}}}"
        val expected = assertThrows(IllegalArgumentException::class.java) { parseManifest(text) }
        assertEquals("Invalid manifest string: content_hash", expected.message)
        val bytes = text.toByteArray(Charsets.UTF_8)
        assertTrue("Invalid entry follows multiple real data pages", bytes.size > 2 * CHUNK_SIZE)
        val original = bytes.copyOf()
        provider.bytes = bytes
        val prefs = context.getSharedPreferences("sync", Context.MODE_PRIVATE)
        assertTrue(prefs.edit().putString("manifest.retained", "retained checkpoint")
            .putString("unrelated", "keep").commit())
        val saved = prefs.all.toMap()
        val snapshots = manifestSnapshots()

        val actual = assertThrows(IllegalArgumentException::class.java) { readManifest() }

        assertEquals(expected::class.java, actual::class.java)
        assertEquals(expected.message, actual.message)
        assertLegacyPages(bytes)
        assertEquals(saved, prefs.all)
        assertSame(bytes, provider.bytes)
        assertArrayEquals(original, provider.bytes)
        assertEquals(snapshots, manifestSnapshots())
    }

    private fun manyLegacyEntries(): Map<String, Entry> = linkedMapOf<String, Entry>().apply {
        for (index in 511 downTo 0) {
            val hash = index.toString(16).padStart(64, '0')
            val entry = if (index % 11 == 0) Entry("", 0, Long.MAX_VALUE - index, true, "ab-12", 0)
                else Entry(hash, index.toLong(), Long.MAX_VALUE - index, false, "ab-12", 1, "$hash-$CHUNK_SIZE")
            put("documents/資料/item-${index.toString().padStart(4, '0')}-é-😀.bin", entry)
        }
    }

    private fun assertLegacyPages(bytes: ByteArray) {
        val offsets = (0 until bytes.size step CHUNK_SIZE).map { it.toLong() }
        assertEquals(offsets, provider.offsets)
        assertEquals(List(offsets.size) { CHUNK_SIZE }, provider.lengths)
        val hash = sha256(bytes)
        assertEquals(List(offsets.size) { if (it == 0) null else hash }, provider.expectedHashes)
    }

    private fun manifestSnapshots(): Set<String> = context.cacheDir.listFiles().orEmpty()
        .filter { it.name.startsWith("sync-manifest-") }.map { it.name }.toSet()

    // Isolate range parsing under a genuinely admitted client without changing production ownership.
    private fun readManifest(): Map<String, Entry> {
        val operationClient = SyncRepository::class.java.getDeclaredField("operationClient").apply {
            isAccessible = true
        }
        assertNull(operationClient.get(repository))
        val client = CenteralClient(context.contentResolver).forAccount(TEST_SYNC_ACCOUNT)
        assertEquals(TEST_SYNC_ACCOUNT, client.currentAccount())
        operationClient.set(repository, client)
        return try {
            runBlocking { repository.readLegacyManifest("manifest") }
        } finally {
            operationClient.set(repository, null)
        }
    }

    private class RangeProvider : ContentProvider() {
        var bytes: ByteArray? = null
        var disappearAfterFirst = false
        var oversized = false
        var changeAfterFirst = false
        var corruptBytes = false
        val offsets = mutableListOf<Long>()
        val lengths = mutableListOf<Int>()
        val expectedHashes = mutableListOf<String?>()
        override fun onCreate() = true
        override fun getType(uri: Uri): String? = null
        override fun query(uri: Uri, projection: Array<out String>?, selection: String?,
            selectionArgs: Array<out String>?, sortOrder: String?): Cursor? = null
        override fun insert(uri: Uri, values: ContentValues?): Uri? = null
        override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?) = 0
        override fun call(method: String, arg: String?, extras: Bundle?): Bundle {
            val request = JSONObject(extras!!.getString("request")!!)
            assertEquals(CenteralClient.APP_ID, extras.getString("app_id"))
            assertEquals(TEST_SYNC_ACCOUNT, extras.getString("expected_account"))
            if (method == "request_for_account") {
                assertEquals("get_identity", request.getString("operation"))
                assertNull(extras.getString("expected_provider_generation"))
            } else {
                assertEquals("request_for_owner", method)
                assertEquals(TEST_SYNC_PROVIDER_GENERATION, extras.getString("expected_provider_generation"))
            }
            if (request.getString("operation") == "get_identity") return Bundle().apply {
                putString("response", JSONObject().put("result", "identity")
                    .put("provider_generation", TEST_SYNC_PROVIDER_GENERATION).put("data",
                        JSONObject().put("public_key", TEST_SYNC_ACCOUNT)).toString())
            }
            assertEquals("kv_get_snapshot_range", request.getString("operation"))
            val offset = request.getLong("offset")
            val length = request.getInt("length")
            offsets += offset
            lengths += length
            val expectedHash = request.optString("expected_hash").takeIf { request.has("expected_hash") }
            expectedHashes += expectedHash
            val source = when {
                disappearAfterFirst && offset > 0 -> null
                changeAfterFirst && offset > 0 -> (" ".repeat(CHUNK_SIZE) + "{\"entries\":{},\"changed\":true}").toByteArray()
                else -> bytes
            }
            val actualHash = source?.let { sha256(it) }
            if (expectedHash != null && actualHash != expectedHash) return Bundle().apply {
                putString("response", JSONObject().put("result", "error").put("data",
                    JSONObject().put("code", "snapshot_changed").put("message", "Legacy manifest changed")).toString())
            }
            val result = when {
                source == null -> JSONObject.NULL
                oversized -> source.json()
                else -> source.copyOfRange(offset.toInt(), minOf(source.size, offset.toInt() + length)).also {
                    if (corruptBytes && it.isNotEmpty()) it[0] = (it[0].toInt() xor 1).toByte()
                }.json()
            }
            return Bundle().apply {
                putString("response", JSONObject().put("result", "value_range")
                    .put("provider_generation", TEST_SYNC_PROVIDER_GENERATION).put("data",
                    JSONObject().put("value", result).put("content_hash", actualHash ?: JSONObject.NULL)
                        .put("total_size", source?.size ?: 0)).toString())
            }
        }
    }
}
