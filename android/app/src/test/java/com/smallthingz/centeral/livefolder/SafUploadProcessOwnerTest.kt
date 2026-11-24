package com.smallthingz.centeral.livefolder

import android.app.Activity
import android.app.Application
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.net.Uri
import android.os.CancellationSignal
import android.os.Looper
import com.smallthingz.centeral.transfer.DirectoryChannelShadowBlockGuardOs
import com.smallthingz.centeral.transfer.DirectoryChannelShadowLinux
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.io.ByteArrayOutputStream
import java.io.File
import java.nio.file.Files
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.Callable
import java.util.concurrent.Executors
import java.util.concurrent.CompletableFuture
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

/** Actual process Jobs, private durable journals, source threads and foreground callbacks.
 * The native port and source stream are owned fixtures, not JNI or SAF permission qualification. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE,
    shadows = [DirectoryChannelShadowLinux::class, DirectoryChannelShadowBlockGuardOs::class])
@LooperMode(LooperMode.Mode.PAUSED)
class SafUploadProcessOwnerTest {
    @Test fun retirementAtFirstPublicationJoinsInitialJobAndSettlesBeforeAnyNativeOrSourceAdmission() = fixture { f ->
        assertThrows(IllegalArgumentException::class.java) { f.process.openOriginal(f.identity(), f.target, { true }, 0) }
        assertTrue(f.process.snapshot().operations.isEmpty())
        val once = java.util.concurrent.atomic.AtomicBoolean(false)
        val retirement = java.util.concurrent.atomic.AtomicReference<CompletableFuture<SafUploadProcessClosure>?>()
        val subscription = f.process.subscribe { snapshot ->
            if (snapshot.operations.isNotEmpty() && once.compareAndSet(false, true)) {
                f.process.closeAdmission()
                retirement.set(f.process.settleAll(5_000))
            }
        }
        try {
            val original = f.identity()
            val opening = f.process.openOriginal(original, f.target, { true }, 5_000)
            assertTrue(once.get())
            f.wait(opening)
            val closed = f.wait(requireNotNull(retirement.get()))
            assertTrue(closed.settled)
            val ended = closed.snapshot.operations.single()
            assertTrue(ended.canDismiss && ended.controllerTasksCompleted && ended.sourceAbsent)
            assertTrue(requireNotNull(ended.requesterClosure).nativeOwnerAbsent)
            assertTrue(f.ports.isEmpty())
            assertEquals(0, f.sourceOpens.get())
            val durable = JSONObject(f.processRecord(original).readText())
            assertEquals("settled", durable.getString("phase"))
            assertFalse(durable.getBoolean("native_retained"))
        } finally { subscription.close() }
    }

    @Test fun sourceCaptureNeedsExplicitConfirmationAndAddedNeedsForgottenReceiptAndActualClosure() {
        fixture { f ->
            val captured = f.capture()
            val port = f.port(captured)
            assertEquals(listOf("capabilities", "list"), port.kinds())
            assertTrue(captured.sourceJoined && captured.canConfirm)
            assertFalse(captured.localSourceRetired)
            assertEquals(f.bytes.size.toLong(), captured.capturedSize)
            assertEquals(hash(f.bytes), captured.capturedSha256)
            assertEquals(1, f.sourceCloses.get())
            val hold = CountDownLatch(1); port.holdClose = hold
            val original = requireNotNull(captured.pickerRequest)
            val future = f.process.confirmUpload(captured.operationId, original, captured.revision, 5_000)
            try {
                f.until { port.closeEntered.count == 0L }
                val pending = f.process.snapshot().operations.single()
                assertEquals(SafUploadRemotePhase.Committed, pending.receipt?.phase)
                assertTrue(pending.receiptForgotten)
                assertFalse(pending.canDismiss)
                assertNotEquals(SafUploadProcessPhase.Added, pending.phase)
                assertFalse(pending.foregroundReleased)
                assertFalse(pending.localSourceRetired)
            } finally { hold.countDown() }
            val added = f.wait(future)
            assertEquals(SafUploadProcessPhase.Added, added.phase)
            assertTrue(added.canDismiss && added.sourceJoined && added.foregroundReleased && added.processJournalSettled && added.localSourceRetired)
            assertArrayEquals(f.bytes, port.received.toByteArray())
            assertEquals(listOf("capabilities", "list", "begin", "chunk", "chunk", "commit", "forget"), port.kinds())
            assertFalse(requireNotNull(added.requesterClosure).remoteWorkersJoined)
            assertTrue(f.process.dismiss(added.operationId, added.owner, added.revision))
        }
        negotiatedStreamChunksUseBinaryPortAndRetireTheOriginalStageAfterSenderCompletion()
        committedAtDeadlineKeepsExplicitCleanupDebtUntilOriginalReconciliation()
    }

    private fun negotiatedStreamChunksUseBinaryPortAndRetireTheOriginalStageAfterSenderCompletion() = fixture { f ->
        f.profile = SafUploadProfile("stream_v2", 64L * 1024 * 1024, 65503)
        f.bytes = ByteArray(140_000) { (it % 251).toByte() }
        val captured = f.capture()
        assertEquals(f.profile, captured.context?.profile)
        assertFalse(captured.localSourceRetired)
        val done = f.wait(f.process.confirmUpload(captured.operationId, requireNotNull(captured.pickerRequest), captured.revision, 5_000))
        assertEquals(SafUploadProcessPhase.Added, done.phase)
        assertTrue(done.localSourceRetired && done.controllerTasksCompleted && done.canDismiss)
        assertEquals(listOf(65503, 65503, 8994), f.port(done).chunks)
        assertArrayEquals(f.bytes, f.port(done).received.toByteArray())
        val record = JSONObject(f.processRecord(done.owner).readText())
        assertTrue(record.getBoolean("local_source_retired"))
        assertTrue(record.getJSONObject("source_stage").getBoolean("disposed"))
        assertTrue(record.getJSONObject("source_stage").getBoolean("detached"))
    }

    private fun committedAtDeadlineKeepsExplicitCleanupDebtUntilOriginalReconciliation() = fixture { f ->
        val captured=f.capture();val port=f.port(captured);port.expireAfterCommit=true
        val held=f.wait(f.process.confirmUpload(captured.operationId,requireNotNull(captured.pickerRequest),captured.revision,1_000))
        assertEquals(SafUploadRemotePhase.Committed,held.receipt?.phase)
        assertEquals(SafUploadProcessPhase.CleanupRequired,held.phase)
        assertTrue(held.controllerTasksCompleted && held.canReconcile)
        assertFalse(held.localSourceRetired || held.canDismiss || held.foregroundReleased)
        assertEquals(0,port.closes.get())
        val done=f.wait(f.process.reconcile(held.operationId,held.owner,5_000))
        assertEquals(SafUploadProcessPhase.Added,done.phase)
        assertTrue(done.localSourceRetired && done.canDismiss)
        assertEquals(1,port.kinds().count { it=="commit" })
    }

    @Test fun lostCommitReplyReconcilesOriginalReceiptWithoutRepeatingBeginChunkOrCommit() = fixture { f ->
        val captured = f.capture(); val port = f.port(captured); port.loseCommit = true
        val failed = f.wait(f.process.confirmUpload(captured.operationId, requireNotNull(captured.pickerRequest), captured.revision, 5_000))
        assertEquals(SafUploadProcessPhase.CleanupRequired, failed.phase)
        assertFalse(failed.canDismiss)
        val settled = f.wait(f.process.reconcile(failed.operationId, failed.owner, 5_000))
        assertEquals(SafUploadProcessPhase.Added, settled.phase)
        assertEquals(1, port.kinds().count { it == "begin" })
        assertEquals(1, port.kinds().count { it == "commit" })
        assertEquals(0, port.kinds().count { it == "cancel" })
        assertEquals(1, port.kinds().count { it == "forget" })
        assertTrue(settled.canDismiss)
    }

    @Test fun locallyRefusedPendingBeginHasNoRemoteReceiptAndClosesWithoutGetOrReplay() = fixture { f ->
        val captured = f.capture(); val port = f.port(captured); port.rejectBeginBeforeSdk = true
        val failed = f.wait(f.process.confirmUpload(captured.operationId, requireNotNull(captured.pickerRequest), captured.revision, 5_000))
        assertTrue(failed.localBeginNotEntered)
        assertFalse(failed.remoteNotAdmitted || failed.receiptForgotten)
        assertNull(failed.receipt)
        val settled = f.wait(f.process.reconcile(failed.operationId, failed.owner, 5_000))
        assertEquals(SafUploadProcessPhase.Ended, settled.phase)
        assertTrue(settled.canDismiss && settled.localBeginNotEntered)
        assertEquals(listOf("capabilities", "list", "begin"), port.kinds())
        val journal = JSONObject(f.processRecord(settled.owner).readText())
        val proof = journal.getJSONObject("local_begin_not_entered")
        assertEquals(settled.remoteOperation, proof.getLong("request_id"))
        assertFalse(journal.getBoolean("remote_not_admitted"))
        assertTrue(journal.isNull("receipt"))
    }

    @Test fun originalPickerCancellationAndChangedRequestCannotOpenSourceOrAdmitAnotherCapture() = fixture { f ->
        val prepared = f.prepare(); val request = requireNotNull(prepared.pickerRequest)
        assertThrows(IllegalStateException::class.java) {
            f.process.openOriginal(f.identity(), f.target, { true }, 5_000)
        }
        assertThrows(IllegalStateException::class.java) { f.process.claimPicker(prepared.operationId, request.copy(), 5_000) }
        f.wait(f.process.claimPicker(prepared.operationId, request, 5_000))
        val ended = f.wait(f.process.submitSource(prepared.operationId, request, Activity.RESULT_CANCELED, null, 5_000))
        assertTrue(ended.canDismiss && ended.sourceAbsent)
        assertEquals(0, f.sourceOpens.get())
        assertEquals(listOf("capabilities", "list"), f.port(ended).kinds())
        assertThrows(IllegalStateException::class.java) {
            f.process.submitSource(ended.operationId, request, Activity.RESULT_OK, f.result(), 5_000)
        }
    }

    @Test fun retainedFacadeRefusedBeforeJournalUsesExplicitAbsenceInsteadOfInventingNativeRecord() = fixture { f ->
        f.failBeforeNativeJournal = true
        val failed = f.wait(f.process.openOriginal(f.identity(), f.target, { true }, 5_000))
        assertEquals(SafUploadProcessPhase.CleanupRequired, failed.phase)
        assertFalse(failed.canDismiss)
        val ended = f.wait(f.process.reconcile(failed.operationId, failed.owner, 5_000))
        assertTrue(ended.canDismiss && requireNotNull(ended.requesterClosure).nativeOwnerAbsent)
        assertTrue(f.port(ended).kinds().isEmpty())
        val recorded = JSONObject(f.processRecord(ended.owner).readText())
        assertFalse(recorded.getBoolean("native_retained"))
        assertTrue(SafUploadProcessJournal.nativeMatches(recorded, null))
    }

    @Test fun accountBarrierAdoptsServiceCleanupAndDoesNotReopenOnReplacementForeground() = fixture { f ->
        val prepared = f.prepare(); val port = f.port(prepared)
        val hold = CountDownLatch(1); port.holdClose = hold
        f.endForeground()
        f.until { port.closeEntered.count == 0L }
        val barrier = f.process.settleAll(5_000)
        try {
            f.startForeground()
            assertFalse(f.process.snapshot().admissionReady)
            assertFalse(barrier.isDone)
        } finally { hold.countDown() }
        val closed = f.wait(barrier)
        assertTrue(closed.settled)
        assertEquals(1, port.closes.get())
        assertFalse(f.process.snapshot().admissionReady)
        f.process.transitionCompleted(closed)
        assertTrue(f.process.snapshot().admissionReady)
    }

    @Test fun coldUnfinishedAndOrphanNativeJournalsBlockWithoutOpeningAnything() {
        for (native in listOf(false, true)) fixture(expectColdDebt = true, prepare = { context ->
            val root = if (native) "shared-folders-upload-native-v1" else "shared-folders-upload-process-v1"
            val directory = File(context.noBackupFilesDir, "$root/${"d".repeat(32)}").also { check(it.mkdirs()) }
            File(directory, "receipt.json").writeText(JSONObject().put("version", 1).put("phase", "command_pending").toString())
        }) { f ->
            assertTrue(f.process.snapshot().coldInventory.admissionBlocked)
            assertFalse(f.process.snapshot().admissionReady)
            assertThrows(IllegalStateException::class.java) { f.process.openOriginal(f.identity(), f.target, { true }, 5_000) }
            assertTrue(f.ports.isEmpty())
        }
    }

    @Test fun historicalCompletionRequiresExactNativeBindingAndTerminalForgottenReceipt() = fixture { f ->
        val captured = f.capture()
        val added = f.wait(f.process.confirmUpload(captured.operationId, requireNotNull(captured.pickerRequest), captured.revision, 5_000))
        val process = JSONObject(f.processRecord(added.owner).readText())
        assertTrue(SafUploadProcessJournal.historicallySettled(added.owner.nonce, process))
        assertFalse(SafUploadProcessJournal.nativeMatches(process, null))
        val native = JSONObject().put("version", 1).put("phase", "settled").put("pending", JSONObject.NULL)
            .put("local_session_closed", true).put("operation_retired", true).put("native_release_recorded", true)
            .put("upload_profile", requireNotNull(added.context).profile.json()).put("upload_limits", requireNotNull(added.context).profile.limits())
            .put("binding", JSONObject().put("capture_serial", 7).put("owner", added.owner.json()).put("target", added.target.json())
                .put("operation", JSONObject().put("namespace", "9".repeat(32)).put("sequence", 65)))
        assertTrue(SafUploadProcessJournal.nativeMatches(process, native))
        val legacyProcess=JSONObject(process.toString()).also { it.remove("upload_profile");it.remove("upload_limits") }
        val legacyNative=JSONObject(native.toString()).also { it.remove("upload_profile");it.remove("upload_limits") }
        assertTrue(SafUploadProcessJournal.nativeMatches(legacyProcess,legacyNative))
        assertTrue(SafUploadProcessJournal.historicallySettled(added.owner.nonce,legacyProcess))
        assertFalse(SafUploadProcessJournal.nativeMatches(legacyProcess,JSONObject(native.toString())
            .put("upload_profile",SafUploadProfile("stream_v2",64L*1024*1024,65503).json())))
        val oversizedLegacy=JSONObject(legacyProcess.toString())
        oversizedLegacy.getJSONObject("intent").put("size",16L*1024*1024+1)
        assertThrows(IllegalStateException::class.java) { SafUploadProcessJournal.historicallySettled(added.owner.nonce,oversizedLegacy) }
        assertFalse(SafUploadProcessJournal.nativeMatches(process, JSONObject(native.toString()).put("upload_profile", SafUploadProfile("stream_v2",64L*1024*1024,65503).json())))
        assertFalse(SafUploadProcessJournal.historicallySettled(added.owner.nonce, JSONObject(process.toString()).put("local_source_retired", false)))
        val heldStage=JSONObject(process.toString())
        heldStage.getJSONObject("source_stage").put("disposed", false)
        assertThrows(IllegalStateException::class.java) { SafUploadProcessJournal.historicallySettled(added.owner.nonce,heldStage) }
        val nativeDirectory=File(f.context.noBackupFilesDir,"shared-folders-upload-native-v1/${added.owner.nonce}")
        assertTrue(nativeDirectory.mkdirs())
        File(nativeDirectory,"receipt.json").writeText(native.toString())
        assertFalse(f.io { SafUploadProcessJournal.inventory(f.context) }.admissionBlocked)
        val orphan=File(f.processRecord(added.owner).parentFile,"source-stage-unproven.tmp")
        orphan.writeBytes(byteArrayOf())
        assertTrue(f.io { SafUploadProcessJournal.inventory(f.context) }.admissionBlocked)
        assertTrue(orphan.exists())
        assertTrue(orphan.delete())
        assertFalse(f.io { SafUploadProcessJournal.inventory(f.context) }.admissionBlocked)
        val changed = JSONObject(native.toString())
        changed.getJSONObject("binding").getJSONObject("owner").put("nonce", "8".repeat(32))
        assertFalse(SafUploadProcessJournal.nativeMatches(process, changed))
        assertFalse(SafUploadProcessJournal.nativeMatches(process, JSONObject(native.toString()).put("pending", JSONObject().put("command", "close"))))
        assertFalse(SafUploadProcessJournal.nativeMatches(process, JSONObject(native.toString()).put("native_release_recorded", false)))
        assertFalse(SafUploadProcessJournal.historicallySettled(added.owner.nonce, JSONObject(process.toString()).put("receipt_forgotten", false)))
        assertFalse(SafUploadProcessJournal.historicallySettled(added.owner.nonce, JSONObject(process.toString()).put("source_joined", false)))
    }

    private fun fixture(expectColdDebt: Boolean = false, prepare: (Context) -> Unit = {}, body: (Fixture) -> Unit) {
        val f = Fixture(prepare)
        var primary: Throwable? = null
        try { f.until { f.process.snapshot().coldInventory.status != SafUploadInventoryStatus.Pending }; body(f) }
        catch (failure: Throwable) { primary = failure; throw failure }
        finally {
            try {
                try {
                    f.ports.values.forEach { it.holdClose?.countDown() }
                    val closure = f.wait(f.process.settleAll(5_000))
                    assertEquals(!expectColdDebt, closure.settled)
                    assertTrue(closure.snapshot.operations.all { it.controllerTasksCompleted && it.canDismiss })
                } finally {
                    f.executor.shutdown()
                    check(f.executor.awaitTermination(10, TimeUnit.SECONDS)) { "Owned inventory worker remains live" }
                }
                Files.walk(f.owned.toPath()).use { paths ->
                    paths.sorted(java.util.Comparator.reverseOrder()).forEach { Files.deleteIfExists(it) }
                }
            } catch (cleanup: Throwable) { if (primary != null) primary.addSuppressed(cleanup) else throw cleanup }
        }
    }
    private class Fixture(prepare: (Context) -> Unit) : SafUploadProcessEnvironment {
        private val app: Application = RuntimeEnvironment.getApplication()
        val owned = File(app.cacheDir, "upload-process-${UUID.randomUUID()}").also { check(it.mkdir()) }
        val executor = Executors.newSingleThreadExecutor()
        private val physical = File(owned, "physical").also { check(it.mkdir()) }
        private val alias = File(owned, "platform-alias").also { Files.createSymbolicLink(it.toPath(), physical.toPath()) }
        override val context: Context = object : ContextWrapper(app) {
            override fun getApplicationContext(): Context = this
            override fun getNoBackupFilesDir() = File(alias, "private").also { it.mkdirs() }
        }
        init { prepare(context) }
        var profile = SafUploadProfile.Legacy
        var bytes = ByteArray(9000) { (it % 251).toByte() }
        val sourceOpens = AtomicInteger(); val sourceCloses = AtomicInteger()
        var failBeforeNativeJournal = false
        val ports = java.util.concurrent.ConcurrentHashMap<String, Port>()
        val target = FolderRequesterTarget("e".repeat(64), "f".repeat(64), SafExportResource(SHARED_FOLDERS_APP, "resource", "1".repeat(64)), "export", 1)
        val process = SafUploadProcessOwner(this)
        private var foreground = newForeground()
        private fun newForeground() = TransferForegroundSession({ Unit }, { Unit }) { session, _ -> process.foregroundLost(session) }
        init { process.foregroundStarted(foreground) }
        fun startForeground() { foreground = newForeground(); process.foregroundStarted(foreground) }
        fun endForeground() = foreground.end("Owned fixture service ended")
        fun identity() = SafExportOwner("a".repeat(64), 7, "b".repeat(64), SHARED_FOLDERS_APP, "c".repeat(64), UUID.randomUUID().toString().replace("-", ""))
        override fun accountCurrent(owner: SafExportOwner) = true
        override fun open(owner: SafExportOwner, target: FolderRequesterTarget, deadlineNanos: Long, retain: (SafUploadOriginalRequester) -> Unit): SafUploadOriginalRequester {
            val original = Port(owner, target, profile).also { ports[owner.nonce] = it; retain(it) }
            if (failBeforeNativeJournal) { original.enteredJournal = false; error("Owned allocation refused before native journal") }
            return original
        }
        override fun stage(journal: SafUploadStageJournal, limit: Long) = SafUploadSourceStage(journal, limit, OwnedSafUploadStageIo())
        override fun capture(uri: Uri, request: SafUploadPickerRequest, stage: SafUploadSourceStage, limit: Long, deadlineNanos: Long,
            current: () -> Boolean, retain: (SafUploadSourceCapture) -> Unit): SafUploadSourceCapture {
            check(uri == Uri.parse("content://owned.fixture/original"))
            return SafUploadSourceCapture.startOwned(request.claim, SafUploadInputOpener {
                sourceOpens.incrementAndGet()
                object : SafUploadInput {
                    var offset = 0
                    override fun read(target: ByteArray): Int {
                        if (offset == bytes.size) return -1
                        val count = minOf(target.size, bytes.size - offset)
                        bytes.copyInto(target, 0, offset, offset + count); offset += count; return count
                    }
                    override fun checkError() = Unit
                    override fun close() { sourceCloses.incrementAndGet() }
                }
            }, stage, limit, deadlineNanos, current, retain)
        }
        fun port(view: SafUploadProcessView) = ports.getValue(view.owner.nonce)
        fun prepare(): SafUploadProcessView {
            val opened = wait(process.openOriginal(identity(), target, { true }, 5_000))
            val context = requireNotNull(opened.context)
            val listed = wait(process.list(opened.operationId, context, "root", null, opened.revision, 5_000))
            return wait(process.prepareSource(opened.operationId, context, "root", "new-file.bin", listed.revision, 5_000))
        }
        fun result() = Intent().setData(Uri.parse("content://owned.fixture/original")).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        fun capture(): SafUploadProcessView {
            val prepared = prepare(); val request = requireNotNull(prepared.pickerRequest)
            wait(process.claimPicker(prepared.operationId, request, 5_000))
            return wait(process.submitSource(prepared.operationId, request, Activity.RESULT_OK, result(), 5_000))
        }
        fun processRecord(owner: SafExportOwner) = File(context.noBackupFilesDir, "shared-folders-upload-process-v1/${owner.nonce}/receipt.json")
        fun until(condition: () -> Boolean) {
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            while (!condition() && System.nanoTime() < deadline) { shadowOf(Looper.getMainLooper()).idle(); Thread.sleep(1) }
            assertTrue("Owned upload condition did not settle", condition())
        }
        fun <T> io(action: () -> T): T = executor.submit(Callable { action() }).get(10, TimeUnit.SECONDS)
        fun <T> wait(future: CompletableFuture<T>): T { until { future.isDone }; return future.get(1, TimeUnit.SECONDS) }
    }
    private class Port(override val owner: SafExportOwner, override val target: FolderRequesterTarget, private val profile: SafUploadProfile) : SafUploadOriginalRequester {
        private val commands = java.util.concurrent.CopyOnWriteArrayList<String>()
        val received = ByteArrayOutputStream()
        val chunks = mutableListOf<Int>()
        val closes = AtomicInteger(); val stops = AtomicInteger()
        val closeEntered = CountDownLatch(1)
        @Volatile var holdClose: CountDownLatch? = null
        @Volatile var loseCommit = false
        @Volatile var expireAfterCommit = false
        @Volatile var rejectBeginBeforeSdk = false
        @Volatile var enteredJournal = true
        private var next = 1L
        private var receipt: SafUploadReceipt? = null
        private var recovered: FolderUploadReply? = null
        override fun context() = FolderUploadContext(owner, target, "original-upload-session", profile)
        override fun inspect(deadlineNanos: Long) = FolderUploadCursor(next, null)
        override fun originalAdmissionOpen() = stops.get() == 0
        override fun stopAdmission() { stops.incrementAndGet() }
        override fun independentClose() = Unit
        override fun snapshot() = JSONObject()
        override fun journalEntered() = enteredJournal
        fun kinds() = commands.toList()
        override fun request(command: JSONObject, signal: CancellationSignal?, deadlineNanos: Long, cleanup: Boolean): FolderUploadReply {
            val kind = command.getString("kind"); commands += kind
            val id = next
            if (kind == "begin" && rejectBeginBeforeSdk) return FolderUploadReply(id, null, "Original local admission stopped", FolderUploadCursor(id, null), sdkEntered = false)
            next++
            val result = when (kind) {
                "capabilities" -> JSONObject().put("kind", kind).put("max_file_bytes", profile.maxFileBytes).put("max_chunk_bytes", profile.maxChunkBytes).put("new_file_only", true)
                "list" -> JSONObject().put("kind", "directory").put("page", JSONObject().put("kind", "entries").put("entries", JSONArray()).put("next_cursor", JSONObject.NULL))
                "begin" -> { receipt = SafUploadReceipt(id, SafUploadIntent.parse(command.getJSONObject("intent")), 0, hash(byteArrayOf()), SafUploadRemotePhase.Receiving); state() }
                "chunk" -> error("Payload must use the bounded binary port")
                "commit" -> {
                    receipt = requireNotNull(receipt).copy(phase = SafUploadRemotePhase.Committed)
                    if(expireAfterCommit) { expireAfterCommit=false;while(System.nanoTime()<=deadlineNanos)Thread.sleep(1) }
                    state()
                }
                "get" -> state()
                "cancel" -> { receipt = requireNotNull(receipt).copy(phase = SafUploadRemotePhase.Cancelled); state() }
                "forget" -> { check(SafUploadReceipt.parse(command.getJSONObject("receipt")) == receipt); JSONObject().put("kind", "forgotten").put("operation", requireNotNull(receipt).operation) }
                else -> error("Unexpected fixture command")
            }
            val reply = FolderUploadReply(id, result, null, FolderUploadCursor(next, null))
            if (kind == "commit" && loseCommit) { loseCommit = false; recovered = reply; error("Owned lost return after committed native result") }
            return reply
        }
        override fun chunk(operation: Long, offset: Long, bytes: ByteArray, deadlineNanos: Long): FolderUploadReply {
            check(bytes.isNotEmpty() && bytes.size <= profile.maxChunkBytes && System.nanoTime() < deadlineNanos)
            val prior = requireNotNull(receipt)
            check(operation == prior.operation && offset == received.size().toLong())
            commands += "chunk"; chunks += bytes.size
            received.write(bytes)
            receipt = prior.copy(bytes = received.size().toLong(), sha256 = hash(received.toByteArray()))
            val id = next++
            return FolderUploadReply(id, state(), null, FolderUploadCursor(next, null))
        }
        private fun state() = JSONObject().put("kind", "state").put("receipt", requireNotNull(receipt).json())
        override fun reconcile(deadlineNanos: Long): FolderUploadReply? = recovered.also { recovered = null }
        override fun closeAndSettle(deadlineNanos: Long): FolderRequesterClosure {
            closes.incrementAndGet(); closeEntered.countDown()
            check(holdClose?.await(5, TimeUnit.SECONDS) != false) { "Owned close gate was not released" }
            return if (enteredJournal) FolderRequesterClosure(true, true, true, false, true)
                else FolderRequesterClosure(true, false, false, false, true, true)
        }
    }
    companion object { private fun hash(bytes: ByteArray) = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it.toInt() and 255) } }
}
