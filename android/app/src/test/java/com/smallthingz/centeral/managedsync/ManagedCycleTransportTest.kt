package com.smallthingz.centeral.managedsync

import java.io.IOException
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Real facade/transport translation with fake typed JNI replies; no native authority claim. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = android.app.Application::class)
class ManagedCycleTransportTest {
    private val app = "browser.example"
    private val set = "a".repeat(32)
    private val account = "b".repeat(64)
    private val provider = "c".repeat(64)
    private val instance = "d".repeat(32)
    private val attachment = "e".repeat(32)
    private val cycleNonce = "f".repeat(32)
    private val ownerBinding = ManagedNativeBinding(account, 7, provider, "1".repeat(32))

    private fun record(): ManagedSyncRequestRecord {
        val rows = JSONArray()
        listOf("files" to "hyperdrive", "manifest" to "key_value", "entries" to "append_only_log").forEachIndexed { index, (suffix, kind) ->
            rows.put(JSONObject().put("key", JSONObject().put("app_id", app).put("resource_id", "sync/$set/$suffix"))
                .put("display_name", suffix).put("kind", kind).put("public_key", index.toString(16).padStart(64, '0'))
                .put("metadata", JSONObject().put("centeralsync.set_id", set).put("centeralsync.alpha", "true")))
        }
        val intent = JSONObject().put("expected_account", account).put("expected_bundle", rows).put("suggested_name", "Owned folder")
            .put("descriptor", JSONObject().put("kind", "centeral_sync_v1")
                .put("descriptor", JSONObject().put("set_id", set).put("name", "Owned folder")))
        return ManagedSyncRequestRecord.fromJson(JSONObject().put("app_id", app)
            .put("operation_id", JSONObject().put("namespace", "2".repeat(32)).put("sequence", 1L))
            .put("intent", intent).put("revision", 4L).put("status", "approved")
            .put("attachment_id", attachment).put("selected_mode", "send_receive"))
    }
    private inner class Native(val record: ManagedSyncRequestRecord) : ManagedNativeCalls {
        val operations = mutableListOf<JSONObject>()
        private val receipts = mutableMapOf<Long, Pair<String, String>>()
        val cycle = ManagedCycleReceipt(app, record.operationId, account, record.revision,
            ManagedSyncMode.SendReceive, attachment, instance, cycleNonce)
        var changedBundle = false
        var loseWriteReply = false
        var writes = 0
        override fun open(binding: String) = JSONObject().put("binding", JSONObject(binding))
            .put("provider_instance", instance).put("closed", false).toString()
        override fun invoke(invocation: String): String {
            val request = JSONObject(invocation)
            val sequence = request.getLong("sequence")
            receipts[sequence]?.let { (original, receipt) -> assertEquals(original, invocation); return receipt }
            val action = request.getJSONObject("action")
            val command = action.getString("command")
            val data = when (command) {
                "begin" -> JSONObject().put("receipt", cycle.toJson()).put("record", record.toJson())
                "execute" -> {
                    assertEquals(cycleNonce, action.getString("cycle_nonce"))
                    val operation = action.getJSONObject("operation")
                    operations += JSONObject(operation.toString())
                    when (operation.getString("kind")) {
                        "bundle" -> {
                            val resources = record.intent.toJson().getJSONArray("expected_bundle")
                            if (changedBundle) resources.getJSONObject(0).put("public_key", "9".repeat(64))
                            val access = JSONArray()
                            for (index in 0 until resources.length()) {
                                val row = resources.getJSONObject(index)
                                access.put(JSONObject().put("key", row.getJSONObject("key")).put("public_key", row.getString("public_key"))
                                    .put("can_read", true).put("can_write", true))
                            }
                            JSONObject().put("kind", "bundle").put("approval", record.toJson())
                                .put("provider_instance", instance).put("resources", resources).put("access", access)
                        }
                        "file_get_range" -> JSONObject().put("kind", "value").put("value", JSONArray().put(0).put(255).put(128))
                        "manifest_get_range" -> JSONObject().put("kind", "value_range").put("value", JSONObject.NULL)
                            .put("content_hash", JSONObject.NULL).put("total_size", 0)
                        "entries_read" -> JSONObject().put("kind", "blocks").put("blocks", JSONArray())
                        "file_put", "entries_append" -> { writes++; JSONObject().put("kind", "applied") }
                        else -> error("Unexpected typed operation")
                    }
                }
                "finish" -> JSONObject().put("finished", true)
                "release" -> JSONObject().put("released", true)
                else -> error("Unexpected command: $command")
            }
            val result = JSONObject().put("binding", request.getJSONObject("binding")).put("sequence", sequence)
                .put("provider_instance", instance).put("ok", true).put("data", data).toString()
            receipts[sequence] = invocation to result
            if (loseWriteReply && command == "execute" && action.getJSONObject("operation").getString("kind") == "file_put") {
                loseWriteReply = false
                throw IOException("Reply lost after owned write completed")
            }
            return result
        }
    }
    private fun <T> worker(block: () -> T): T {
        val executor = Executors.newSingleThreadExecutor()
        try { return executor.submit<T> { block() }.get(10, TimeUnit.SECONDS) }
        catch (failure: ExecutionException) { throw checkNotNull(failure.cause) }
        finally { executor.shutdown(); assertTrue("Owned test worker did not close", executor.awaitTermination(10, TimeUnit.SECONDS)) }
    }
    private fun <T> usingOwner(block: (NativeManagedSync, Native, ManagedCycleTransport) -> T): T = worker {
        val record = record()
        val calls = Native(record)
        val owner = NativeManagedSync.open(ownerBinding, calls)
        val receipt = owner.begin(record)
        try { block(owner, calls, ManagedCycleTransport(owner, record, receipt)) }
        finally {
            if (owner.hasUncertainCommand()) owner.reconcile()
            owner.finish(receipt)
            owner.release()
        }
    }

    @Test fun identityAndAccessReadFreshTypedBundleAndRejectChangedResources() = usingOwner { _, calls, transport ->
        val identity = JSONObject(transport.request(JSONObject().put("operation", "get_identity").toString(), null))
        assertEquals(account, identity.getJSONObject("data").getString("public_key"))
        val record = calls.record.intent.expectedBundle.first()
        val request = JSONObject().put("operation", "get_resource_access").put("resource_id", record.key.resourceId)
            .put("expected_public_key", record.publicKey)
        val access = JSONObject(transport.request(request.toString(), account)).getJSONObject("data")
        assertTrue(access.getBoolean("can_read"))
        assertEquals(2, calls.operations.count { it.getString("kind") == "bundle" })
        calls.changedBundle = true
        assertThrows(IllegalStateException::class.java) { transport.request(JSONObject().put("operation", "get_identity").toString(), null) }
        assertEquals(3, calls.operations.count { it.getString("kind") == "bundle" })
    }

    @Test fun forbiddenCommandsWrongResourcesAndWrongOwnerNeverReachTypedNativeCycle() = usingOwner { _, calls, transport ->
        val before = calls.operations.size
        for (operation in listOf("register_app", "register_resource", "share_resource", "list_groups", "open_session")) {
            assertThrows(IllegalStateException::class.java) { transport.request(JSONObject().put("operation", operation).toString(), account) }
        }
        val wrong = JSONObject().put("operation", "file_put").put("resource_id", "sync/other/files")
            .put("path", "object/0").put("bytes", JSONArray().put(1))
        assertThrows(IllegalStateException::class.java) { transport.request(wrong.toString(), account) }
        assertThrows(IllegalStateException::class.java) { transport.forAccount("0".repeat(64), 7, provider) }
        assertThrows(IllegalStateException::class.java) { transport.forAccount(account, 8, provider) }
        assertThrows(IllegalStateException::class.java) { transport.forAccount(account, 7, "0".repeat(64)) }
        assertEquals(before, calls.operations.size)
        assertSame(transport, transport.forAccount(account, 7, provider))
    }

    @Test fun typedRangesPreserveBinaryBytesAndRejectCoercionBeforeDispatch() = usingOwner { _, calls, transport ->
        val request = JSONObject().put("operation", "file_get_range").put("resource_id", "sync/$set/files")
            .put("path", "object/0").put("offset", 3L).put("length", 3)
        val bytes = JSONObject(transport.request(request.toString(), account)).getJSONArray("data")
        assertEquals(listOf(0, 255, 128), (0 until bytes.length()).map(bytes::getInt))
        assertEquals(3L, calls.operations.last().getLong("offset"))
        assertEquals(3, calls.operations.last().getInt("length"))
        assertEquals("object/0", calls.operations.last().getString("path"))
        val before = calls.operations.size
        for (bad in listOf<Any>(-1, "3", 3.5)) {
            assertThrows(IllegalArgumentException::class.java) { transport.request(JSONObject(request.toString()).put("offset", bad).toString(), account) }
        }
        assertEquals(before, calls.operations.size)
        val manifest = JSONObject().put("operation", "kv_get_snapshot_range").put("resource_id", "sync/$set/manifest")
            .put("key", "manifest").put("offset", 0L).put("length", 1024)
        val result = JSONObject(transport.request(manifest.toString(), account)).getJSONObject("data")
        assertTrue(result.isNull("value")); assertEquals(0L, result.getLong("total_size"))
        assertEquals(1024, calls.operations.last().getInt("length"))
        val beforeInvalidLengths = calls.operations.size
        for (rangeRequest in listOf(request, manifest)) {
            for (bad in listOf<Any>(-1, 0, 32769, Long.MAX_VALUE, "3", 3.5, JSONObject.NULL)) {
                assertThrows(IllegalArgumentException::class.java) {
                    transport.request(JSONObject(rangeRequest.toString()).put("length", bad).toString(), account)
                }
                assertEquals(beforeInvalidLengths, calls.operations.size)
            }
        }
    }

    @Test fun lostWriteReplyKeepsExactPendingInvocationAndExplicitReconcileDoesNotWriteAgain() = usingOwner { owner, calls, transport ->
        calls.loseWriteReply = true
        val write = JSONObject().put("operation", "file_put").put("resource_id", "sync/$set/files")
            .put("path", "object/0").put("bytes", JSONArray().put(0).put(255).put(128))
        assertThrows(ManagedCommandUncertain::class.java) { transport.request(write.toString(), account) }
        assertEquals(1, calls.writes)
        assertTrue(owner.hasUncertainCommand())
        assertThrows(IllegalStateException::class.java) { transport.request(write.toString(), account) }
        assertEquals(1, calls.writes)
        val resolved = owner.reconcile()
        assertTrue(resolved.successful)
        assertEquals("execute", resolved.command)
        assertEquals("applied", resolved.data().getString("kind"))
        assertFalse(owner.hasUncertainCommand())
        assertEquals(1, calls.writes)
        assertEquals(listOf(0, 255, 128), calls.operations.single { it.getString("kind") == "file_put" }
            .getJSONArray("bytes").let { rows -> (0 until rows.length()).map(rows::getInt) })
    }
    private fun peerReply(request: String, status: String): String {
        val reply = JSONObject().put("query", JSONObject(request).getJSONObject("query"))
            .put("status", status).put("receipt_age_ms", 17L)
        if (status == "reported_completed") reply.put("age_at_peer_snapshot_ms", 9000L)
            .put("query_elapsed_ms", 42L).put("counts", JSONObject().put("uploaded", 1L).put("downloaded", 2L)
                .put("deleted_local", 3L).put("deleted_remote", 4L).put("conflicts", 5L).put("preserved_local", 6L))
        return reply.toString()
    }
    @Test fun negotiatedViewsJoinExactBundleAndKeepV1CountsWithoutInventedComparison() = worker {
        val row = record()
        fun view() = JSONObject().put("schema", 1).put("app_id", app).put("set_id", set)
            .put("public_keys", JSONArray(row.intent.expectedBundle.map { it.publicKey }))
            .put("mode", "send_receive").put("checkpoint", "8".repeat(64)).put("logical_entries", 2L)
        fun observe(modify: (JSONObject) -> Unit): ManagedPeerReceipt {
            val calls = object : ManagedNativeCalls by Native(row) {
                override fun peer(invocation: String) = JSONObject(peerReply(invocation, "reported_completed")).apply(modify).toString()
            }
            val reports = NativeManagedPeerReports(ownerBinding, instance, calls)
            return reports.observe(reports.reserve(row, ManagedPeerTarget(account, "3".repeat(64), 4)))
        }
        val old = observe { }
        assertNotNull(old.counts)
        assertEquals("Comparison unavailable", managedCompletedComparison(old))
        val matched = observe { it.put("completed_view", view().put("mode", "receive_only"))
            .put("local_completed_view", view()).put("local_age_ms", 321L) }
        assertEquals("Last completed syncs match", managedCompletedComparison(matched))
        assertEquals(ManagedSyncMode.ReceiveOnly, matched.completedView?.mode)
        assertEquals(321L, matched.localAgeMs)
        val different = observe { it.put("completed_view", view().put("checkpoint", "9".repeat(64)))
            .put("local_completed_view", view()).put("local_age_ms", 400L) }
        assertEquals("Last completed syncs differ", managedCompletedComparison(different))
        for (bad in listOf(view().put("schema", 2), view().put("set_id", "4".repeat(32)),
            view().put("public_keys", JSONArray(listOf("f".repeat(64), "f".repeat(64), "f".repeat(64)))),
            view().put("logical_entries", -1))) {
            assertThrows(ManagedPeerUncertain::class.java) { observe { it.put("completed_view", bad) } }
        }
    }

    @Test fun deviceReportCancellationAndAdmissionDoNotWaitForDataCommandMonitor() {
        val dataEntered = java.util.concurrent.CountDownLatch(1)
        val dataRelease = java.util.concurrent.CountDownLatch(1)
        val peerEntered = java.util.concurrent.CountDownLatch(1)
        val peerCancel = java.util.concurrent.CountDownLatch(1)
        val row = record()
        val base = Native(row)
        val calls = object : ManagedNativeCalls by base {
            override fun invoke(invocation: String): String {
                if (JSONObject(invocation).getJSONObject("action").getString("command") == "begin") {
                    dataEntered.countDown()
                    check(dataRelease.await(10, TimeUnit.SECONDS))
                }
                return base.invoke(invocation)
            }
            override fun peer(invocation: String): String = when (JSONObject(invocation).getString("operation")) {
                "observe" -> {
                    peerEntered.countDown(); check(peerCancel.await(10, TimeUnit.SECONDS))
                    peerReply(invocation, "cancelled")
                }
                "cancel" -> { peerCancel.countDown(); peerReply(invocation, "pending") }
                else -> error("No replay or reconciliation expected")
            }
        }
        val native = worker { NativeManagedSync.open(ownerBinding, calls) }
        val pool = Executors.newFixedThreadPool(3)
        try {
            val data = pool.submit<ManagedCycleReceipt> { native.begin(row) }
            assertTrue(dataEntered.await(10, TimeUnit.SECONDS))
            // Both operations remain available while the data facade owns its monitor.
            val reports = native.peerReports()
            val query = reports.reserve(row, ManagedPeerTarget("3".repeat(64), "4".repeat(64), 5))
            val observed = pool.submit<ManagedPeerReceipt> { reports.observe(query) }
            assertTrue(peerEntered.await(10, TimeUnit.SECONDS))
            worker { assertThrows(IllegalStateException::class.java) { reports.reconcile(query) } }
            pool.submit { reports.cancel(query) }.get(10, TimeUnit.SECONDS)
            assertEquals(ManagedPeerStatus.Cancelled, observed.get(10, TimeUnit.SECONDS).status)
            assertFalse(data.isDone)
            dataRelease.countDown()
            val cycle = data.get(10, TimeUnit.SECONDS)
            worker { native.finish(cycle); native.release() }
            assertNull(reports.pendingQuery())
        } finally {
            peerCancel.countDown(); dataRelease.countDown(); pool.shutdown()
            assertTrue(pool.awaitTermination(10, TimeUnit.SECONDS))
        }
    }
    @Test fun uncertainDeviceReportUsesOnlyExactCachedReceiptAndRejectsReplacement() {
        val row = record()
        val base = Native(row)
        var observations = 0
        var terminal: String? = null
        var wrongGeneration = true
        val calls = object : ManagedNativeCalls by base {
            override fun peer(invocation: String): String = when (JSONObject(invocation).getString("operation")) {
                "observe" -> {
                    observations++
                    terminal = peerReply(invocation, "reported_completed")
                    throw IOException("Owned fixture loses terminal reply")
                }
                "reconcile" -> JSONObject(checkNotNull(terminal)).also {
                    if (wrongGeneration) it.getJSONObject("query").getJSONObject("target").put("generation", 99L)
                }.toString()
                else -> error("Unexpected fixture action")
            }
        }
        val native = worker { NativeManagedSync.open(ownerBinding, calls) }
        val reports = native.peerReports()
        val query = reports.reserve(row, ManagedPeerTarget("3".repeat(64), "4".repeat(64), 5))
        worker { assertThrows(ManagedPeerUncertain::class.java) { reports.observe(query) } }
        assertSame(query, reports.pendingQuery())
        worker { assertThrows(IllegalStateException::class.java) { reports.observe(query) } }
        worker { assertThrows(ManagedPeerUncertain::class.java) { reports.reconcile(query) } }
        assertSame(query, reports.pendingQuery())
        wrongGeneration = false
        val result = worker { reports.reconcile(query) }
        assertEquals(1, observations)
        assertEquals(ManagedPeerStatus.ReportedCompleted, result.status)
        assertEquals(9000L, result.ageAtPeerSnapshotMs)
        assertEquals(42L, result.queryElapsedMs)
        assertEquals(17L, result.receiptAgeMs)
        assertEquals(6L, result.counts?.preservedLocal)
        assertNull(reports.pendingQuery())
        assertSame(result, worker { reports.reconcile(query) }) // exact terminal adoption is idempotent
        assertEquals(1, observations)
        worker { native.release() }
    }
    @Test fun optionalRunObservationPreservesCleanupOnlyCallShape() {
        val row = record()
        val base = Native(row)
        val finishes = mutableListOf<JSONObject>()
        val calls = object : ManagedNativeCalls by base {
            override fun invoke(invocation: String): String {
                val action = JSONObject(invocation).getJSONObject("action")
                if (action.getString("command") == "finish") finishes += action
                return base.invoke(invocation)
            }
        }
        val native = worker { NativeManagedSync.open(ownerBinding, calls) }
        val valid = ManagedRunCompletion("4".repeat(64), 2, 1, 2, 3, 4, 5, 6)
        worker {
            val cycle = native.begin(row)
            native.finish(cycle, completion = valid.copy(uploaded = -1))
            native.finish(native.begin(row), cleanupError = "Owned cleanup failure", completion = valid)
            native.finish(native.begin(row)) // existing recovery/cleanup-only call shape remains observation-free
            native.finish(native.begin(row), completion = valid)
            native.release()
        }
        assertTrue(finishes[0].isNull("completion"))
        assertTrue(finishes[1].isNull("completion"))
        assertEquals("Owned cleanup failure", finishes[1].getString("cleanup_error"))
        assertTrue(finishes[2].isNull("completion"))
        assertEquals("4".repeat(64), finishes[3].getJSONObject("completion").getString("checkpoint"))
        assertEquals(6L, finishes[3].getJSONObject("completion").getLong("preserved_local"))
    }

}
