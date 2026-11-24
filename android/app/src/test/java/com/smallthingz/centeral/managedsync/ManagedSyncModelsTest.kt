package com.smallthingz.centeral.managedsync

import java.math.BigInteger
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Codec tests only: no Provider, approval, folder attachment or background job. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = android.app.Application::class)
class ManagedSyncModelsTest {
    private val app = "browser.example"
    private val set = "a".repeat(32)
    private val account = "b".repeat(64)

    private fun operation() = JSONObject().put("namespace", "1".repeat(32)).put("sequence", 1L)
    private fun intent(): JSONObject {
        val bundle = JSONArray()
        listOf("files" to "hyperdrive", "manifest" to "key_value", "entries" to "append_only_log")
            .forEachIndexed { index, (suffix, kind) ->
                bundle.put(JSONObject().put("key", JSONObject().put("app_id", app).put("resource_id", "sync/$set/$suffix"))
                    .put("display_name", "Existing $suffix").put("kind", kind)
                    .put("public_key", index.toString(16).padStart(64, '0'))
                    .put("metadata", JSONObject().put("centeralsync.set_id", set)
                        .put("centeralsync.alpha", "true").put("application.extra", "preserved verbatim")))
            }
        return JSONObject().put("expected_account", account)
            .put("descriptor", JSONObject().put("kind", "centeral_sync_v1")
                .put("descriptor", JSONObject().put("set_id", set).put("name", "Extension files")))
            .put("expected_bundle", bundle).put("suggested_name", "Browser extensions")
    }
    private fun record() = JSONObject().put("app_id", app).put("operation_id", operation())
        .put("intent", intent()).put("revision", 0L).put("status", "pending")
    private fun typedIntent(): JSONObject {
        val value = intent()
        val resources = JSONArray()
        val bundle = value.getJSONArray("expected_bundle")
        for (index in 0 until bundle.length()) resources.put(bundle.getJSONObject(index).getJSONObject("key"))
        val descriptor = JSONObject().put("id", set).put("display_name", "Extension files")
            .put("kind", "folder").put("schema_version", 1).put("resources", resources)
        value.put("descriptor", JSONObject().put("kind", "sync_point_v1").put("descriptor", descriptor))
        for (index in 0 until bundle.length()) bundle.getJSONObject(index).getJSONObject("metadata")
            .put(ManagedSyncIntent.SYNC_POINT_METADATA, descriptor.toString())
        return value
    }
    private fun reject(action: () -> Unit) {
        try { action() } catch (_: IllegalArgumentException) { return }
        catch (_: IllegalStateException) { return }
        catch (_: org.json.JSONException) { return }
        fail("Expected malformed managed sync value to be rejected")
    }

    @Test fun integerFieldsRejectCoercionOverflowAndNegativeValues() {
        assertEquals(Long.MAX_VALUE, ManagedSyncOperationId.fromJson(operation().put("sequence", Long.MAX_VALUE)).sequence)
        for (bad in listOf<Any>(0, -1L, "1", 1.0, true, JSONObject.NULL, BigInteger("9223372036854775808"))) {
            reject { ManagedSyncOperationId.fromJson(operation().put("sequence", bad)) }
        }
        reject { ManagedSyncOperationId.fromJson(JSONObject("{\"namespace\":\"${"1".repeat(32)}\",\"sequence\":18446744073709551615}")) }
        reject { ManagedSyncOperationId.fromJson(operation().put("namespace", "A".repeat(32))) }
        assertEquals(0L, ManagedSyncRequestRecord.fromJson(record()).revision)
        assertEquals(Long.MAX_VALUE, ManagedSyncRequestRecord.fromJson(record().put("revision", Long.MAX_VALUE)).revision)
        for (bad in listOf<Any>(-1L, "0", 0.0, true, BigInteger("18446744073709551615"))) {
            reject { ManagedSyncRequestRecord.fromJson(record().put("revision", bad)) }
        }
    }

    @Test fun legacyRoundTripPreservesFullRecordsAndAbsentOptionalMetadata() {
        val original = ManagedSyncIntent.fromJson(app, intent())
        val reopened = ManagedSyncIntent.fromJson(app, JSONObject(original.toJson().toString()))
        assertEquals(original, reopened)
        assertEquals("Existing files", reopened.expectedBundle[0].displayName)
        assertEquals("preserved verbatim", reopened.expectedBundle[0].metadata["application.extra"])
        assertFalse(reopened.expectedBundle[0].metadata.containsKey("centeralsync.name"))
        val named = intent()
        named.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata")
            .put("centeralsync.name", "Extension files")
        assertEquals("Extension files", ManagedSyncIntent.fromJson(app, named).expectedBundle[0].metadata["centeralsync.name"])
        named.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata").put("centeralsync.name", "Changed")
        reject { ManagedSyncIntent.fromJson(app, named) }
    }

    @Test fun exactBundleRejectsMissingDuplicateReboundAndUnsupportedRecords() {
        val mutations: List<(JSONObject) -> Unit> = listOf(
            { it.put("expected_account", "B".repeat(64)) },
            { it.getJSONArray("expected_bundle").remove(2) },
            { it.getJSONArray("expected_bundle").put(1, it.getJSONArray("expected_bundle").getJSONObject(0)) },
            { it.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("key").put("app_id", "other.app") },
            { it.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("key").put("resource_id", "sync/$set/other") },
            { it.getJSONArray("expected_bundle").getJSONObject(0).put("kind", "blob_store") },
            { it.getJSONArray("expected_bundle").getJSONObject(0).put("public_key", "bad") },
            { it.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata").remove("centeralsync.alpha") },
            { it.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata").put("centeralsync.set_id", "c".repeat(32)) },
            { it.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata").put("application.extra", true) },
        )
        mutations.forEach { change -> reject { ManagedSyncIntent.fromJson(app, intent().also(change)) } }
        reject { ManagedSyncIntent.fromJson("other.app", intent()) }
    }

    @Test fun typedDescriptorRequiresExactAdvertisementAndOrderedDescriptorResources() {
        val valid = typedIntent()
        val parsed = ManagedSyncIntent.fromJson(app, valid)
        assertEquals(parsed, ManagedSyncIntent.fromJson(app, JSONObject(parsed.toJson().toString())))
        // Bundle order has no authority: membership is exact even when presentation order changes.
        val reordered = typedIntent()
        val rows = reordered.getJSONArray("expected_bundle")
        reordered.put("expected_bundle", JSONArray().put(rows.getJSONObject(2)).put(rows.getJSONObject(0)).put(rows.getJSONObject(1)))
        ManagedSyncIntent.fromJson(app, reordered)
        val missing = typedIntent()
        missing.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata").remove(ManagedSyncIntent.SYNC_POINT_METADATA)
        reject { ManagedSyncIntent.fromJson(app, missing) }
        for ((key, value) in listOf("kind" to "configuration", "schema_version" to 2)) {
            val changed = typedIntent()
            changed.getJSONObject("descriptor").getJSONObject("descriptor").put(key, value)
            reject { ManagedSyncIntent.fromJson(app, changed) }
        }
        val advertisedOrder = typedIntent()
        val metadata = advertisedOrder.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata")
        val ad = JSONObject(metadata.getString(ManagedSyncIntent.SYNC_POINT_METADATA))
        val keys = ad.getJSONArray("resources")
        ad.put("resources", JSONArray().put(keys.getJSONObject(1)).put(keys.getJSONObject(0)).put(keys.getJSONObject(2)))
        metadata.put(ManagedSyncIntent.SYNC_POINT_METADATA, ad.toString())
        reject { ManagedSyncIntent.fromJson(app, advertisedOrder) }
    }

    @Test fun decodedModelsDoNotRetainMutableJsonOrExposeMutableCollections() {
        val wire = typedIntent()
        val model = ManagedSyncIntent.fromJson(app, wire)
        val before = model.toJson().toString()
        wire.getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata").put("application.extra", "mutated input")
        wire.getJSONObject("descriptor").getJSONObject("descriptor").getJSONArray("resources").getJSONObject(0).put("app_id", "other")
        model.toJson().getJSONArray("expected_bundle").getJSONObject(0).getJSONObject("metadata").put("application.extra", "mutated output")
        assertEquals(before, model.toJson().toString())
        assertThrows(UnsupportedOperationException::class.java) { (model.expectedBundle as MutableList<ManagedResourceRecord>).clear() }
        assertThrows(UnsupportedOperationException::class.java) { (model.expectedBundle[0].metadata as MutableMap<String, String>)["application.extra"] = "changed" }
        val point = (model.descriptor as ManagedFolderDescriptor.SyncPointV1).point
        assertThrows(UnsupportedOperationException::class.java) { (point.resources as MutableList<ManagedResourceKey>).clear() }
        assertEquals(before, model.toJson().toString())
    }

    @Test fun statusCodecPreservesNonAuthorityStatesAndRejectsUnexpectedFields() {
        for (status in ManagedSyncStatus.entries) {
            val wire = record().put("status", status.wire).put("attachment_id", "opaque-attachment").put("selected_mode", "receive_only")
            val parsed = ManagedSyncRequestRecord.fromJson(wire)
            assertEquals(status, parsed.status)
            assertEquals(ManagedSyncMode.ReceiveOnly, parsed.selectedMode)
            assertEquals(parsed, ManagedSyncRequestRecord.fromJson(parsed.toJson()))
        }
        val absent = ManagedSyncRequestRecord.fromJson(record())
        val explicitNull = ManagedSyncRequestRecord.fromJson(record().put("attachment_id", JSONObject.NULL).put("selected_mode", JSONObject.NULL))
        assertEquals(absent, explicitNull)
        reject { ManagedSyncRequestRecord.fromJson(record().put("status", "active")) }
        reject { ManagedSyncRequestRecord.fromJson(record().put("selected_mode", "invalid")) }
        reject { ManagedSyncRequestRecord.fromJson(record().put("local_path", "/not-a-public-field")) }
        reject { ManagedSyncOperationId.fromJson(operation().put("approval", true)) }
        for (badName in listOf(" ", "a\u0085b", "é".repeat(129))) {
            reject { ManagedSyncIntent.fromJson(app, intent().put("suggested_name", badName)) }
        }
        ManagedSyncIntent.fromJson(app, intent().put("suggested_name", "é".repeat(128)))
    }
}
