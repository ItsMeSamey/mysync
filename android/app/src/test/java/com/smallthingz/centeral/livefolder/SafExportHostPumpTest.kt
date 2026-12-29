package com.smallthingz.centeral.livefolder

import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/** Fake ports check pump ordering and actual Thread retention only. They do not qualify
 * native SessionRecord authorization, CLQ1/JNI, SAF I/O, or remote output delivery. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SafExportHostPumpTest {
    private class FakePort : SafExportHostPump.Port {
        val batches = LinkedBlockingQueue<FolderHostBatch>()
        val expectedOperations=mutableListOf<SafLiveFolderOperation>()
        val trace = Collections.synchronizedList(mutableListOf<String>())
        val started = CountDownLatch(1)
        val closed = CountDownLatch(1)
        val finishEntered = CountDownLatch(1)
        val finishRelease = CountDownLatch(1)
        val waitEntered = CountDownLatch(1)
        val waitRelease = CountDownLatch(1)
        val admissionStops = AtomicInteger()
        val nativeStops = AtomicInteger()
        @Volatile var blockFinish = false
        @Volatile var current = true
        @Volatile var waitProblemAfterStop: Throwable? = null
        @Volatile var blockWait = false
        var forwardAdmissionStop: (() -> Unit)? = null
        override fun requireCurrent() { check(current) }
        override fun waitEvents(afterSequence: Long, limit: Int, timeoutMillis: Long): FolderHostBatch {
            check(limit == 32 && timeoutMillis == 250L)
            waitEntered.countDown()
            if (blockWait) check(waitRelease.await(5, TimeUnit.SECONDS))
            val batch = batches.poll(timeoutMillis, TimeUnit.MILLISECONDS) ?: FolderHostBatch(afterSequence, emptyList())
            if (nativeStops.get() > 0) waitProblemAfterStop?.let { throw it }
            return batch
        }
        override fun accept(session: FolderHostSession) { trace += "accept:${session.id}" }
        override fun reject(session: FolderHostSession) { trace += "reject:${session.id}" }
        override suspend fun close(session: String) { trace += "close:$session";closed.countDown() }
        override suspend fun start(session: String, requestId: Long, operation: SafLiveFolderOperation): String {
            check(operation == if(expectedOperations.isEmpty()) SafLiveFolderOperation.ListDirectory("root") else expectedOperations.removeAt(0))
            trace += "start:$session:$requestId";started.countDown();return "ticket"
        }
        override suspend fun finish(ticket: String, timeoutMillis: Long): Boolean {
            check(ticket == "ticket" && timeoutMillis == 250L)
            finishEntered.countDown()
            if (blockFinish) check(finishRelease.await(5, TimeUnit.SECONDS))
            trace += "finish";return true
        }
        override suspend fun retire(session: String, through: Long) { trace += "retire:$session:$through" }
        override fun closeAdmission() { admissionStops.incrementAndGet();forwardAdmissionStop?.invoke() }
        override fun requestHostStop() {
            nativeStops.incrementAndGet()
            batches.offer(FolderHostBatch(0, emptyList()))
            waitRelease.countDown()
        }
        fun release() { finishRelease.countDown();waitRelease.countDown() }
    }
    private fun session(): FolderHostSession {
        val binding = SafExportOwner("a".repeat(64), 1, "b".repeat(64), "test.livefolder",
            "c".repeat(64), "d".repeat(32))
        val native = NativeLiveFolder.open(binding, object : LiveFolderNativeCalls {
            override fun open(binding: String) = JSONObject().put("binding", JSONObject(binding))
                .put("provider_instance", "pump-fixture").put("closed", false).toString()
            override fun invoke(invocation: String): String = error("No real native operation in a pump fixture")
        }, retain = {})
        return FolderHostSession.fromNative(native, JSONObject().put("id", "session"))
    }
    private fun request() = FolderHostEvent.Request("session", 1,
        JSONObject().put("kind", "list").put("directory", "root").put("cursor", JSONObject.NULL))
    private fun batch(vararg events: FolderHostEvent) = FolderHostBatch(1, events.toList())
    private fun withPump(port: FakePort, body: (SafExportHostPump) -> Unit) {
        var retained: SafExportHostPump? = null
        var failure: Throwable? = null
        try {
            val pump = SafExportHostPump.launch(port, 0) {
                assertEquals(0, port.trace.size)
                retained = it
                port.forwardAdmissionStop = it::requestStop
            }
            assertSame(retained, pump)
            body(pump)
        } catch (problem: Throwable) { failure = problem;throw problem }
        finally {
            try {
                port.release()
                retained?.let { it.requestStop();assertTrue("Actual pump Thread must join", it.awaitJoined(5_000)) }
            } catch (cleanup: Throwable) { failure?.addSuppressed(cleanup) ?: throw cleanup }
        }
    }

    @Test fun acceptedRequestFinishesBeforeExplicitAcknowledgementRetiresIt() {
        val port = FakePort()
        port.batches.add(batch(FolderHostEvent.Requested(session()), request(),
            FolderHostEvent.Acknowledged("session", 1), FolderHostEvent.Closed("session")))
        withPump(port) { pump ->
            assertTrue(port.closed.await(5, TimeUnit.SECONDS))
            assertEquals(listOf("accept:session", "start:session:1", "finish", "retire:session:1", "close:session"), port.trace.toList())
            assertNull(pump.failure())
        }
    }
    @Test fun continuationCursorReachesOriginalHostOperationWithoutClosingSession() {
        val port = FakePort()
        val operation = SafLiveFolderOperation.ListDirectory("root", cursor = "owned-page")
        port.expectedOperations += operation
        val request = FolderHostEvent.Request("session", 1, JSONObject().put("kind", "list")
            .put("directory", "root").put("cursor", "owned-page"))
        port.batches.add(batch(FolderHostEvent.Requested(session()), request,
            FolderHostEvent.Acknowledged("session", 1), FolderHostEvent.Closed("session")))
        withPump(port) { pump ->
            assertTrue(port.closed.await(5, TimeUnit.SECONDS))
            assertTrue(port.expectedOperations.isEmpty())
            assertEquals(listOf("accept:session", "start:session:1", "finish", "retire:session:1", "close:session"), port.trace.toList())
            assertNull(pump.failure())
        }
    }

    @Test fun eventWithoutAcceptedOriginalSessionCannotBeginIo() {
        val port = FakePort();port.batches.add(batch(request()))
        withPump(port) { pump ->
            assertTrue(pump.awaitJoined(5_000));assertNotNull(pump.failure())
            assertEquals(1L, port.started.count);assertTrue(port.trace.isEmpty())
        }
    }
    @Test fun unsupportedEventClosesWithoutFabricatingBrowseOrOutput() {
        val port = FakePort()
        port.batches.add(batch(FolderHostEvent.Requested(session()), FolderHostEvent.Unsupported("session")))
        withPump(port) { pump ->
            assertTrue(port.closed.await(5, TimeUnit.SECONDS))
            assertEquals(listOf("accept:session", "close:session"), port.trace.toList())
            assertEquals(1L, port.started.count);assertNull(pump.failure())
        }
    }
    @Test fun copyOperationsStaySequentialAndRetireOnlyTheirExplicitAcknowledgements() {
        val port=FakePort()
        port.expectedOperations.addAll(listOf(SafLiveFolderOperation.OpenCopy("item"),
            SafLiveFolderOperation.ReadCopy("token",0,99),SafLiveFolderOperation.FinishCopy("token"),SafLiveFolderOperation.CloseCopy("token")))
        val requests=listOf(
            JSONObject().put("kind","open_copy").put("item","item"),
            JSONObject().put("kind","read_copy").put("token","token").put("offset",0).put("length",99),
            JSONObject().put("kind","finish_copy").put("token","token"),
            JSONObject().put("kind","close_copy").put("token","token"))
        val events=mutableListOf<FolderHostEvent>(FolderHostEvent.Requested(session()))
        requests.forEachIndexed {index,operation->events+=FolderHostEvent.Request("session",index+1L,operation);events+=FolderHostEvent.Acknowledged("session",index+1L)}
        events+=FolderHostEvent.Closed("session");port.batches.add(FolderHostBatch(1,events))
        withPump(port) {pump->
            assertTrue(port.closed.await(5,TimeUnit.SECONDS));assertNull(pump.failure());assertTrue(port.expectedOperations.isEmpty())
            assertEquals(listOf("accept:session")+(1..4).flatMap {listOf("start:session:$it","finish","retire:session:$it")}+listOf("close:session"),port.trace.toList())
        }
    }
    @Test fun stopRetainsBlockedWorkerAndSignalsEachOwnerOnce() {
        val port = FakePort();port.blockFinish = true
        port.batches.add(batch(FolderHostEvent.Requested(session()), request()))
        withPump(port) { pump ->
            assertTrue(port.finishEntered.await(5, TimeUnit.SECONDS))
            pump.requestStop();pump.requestStop()
            assertFalse(pump.awaitJoined(1))
            assertEquals(1, port.admissionStops.get());assertEquals(1, port.nativeStops.get())
            port.release();assertTrue(pump.awaitJoined(5_000))
        }
    }
    @Test fun transportCloseCannotInventPeerAcknowledgement() {
        val port = FakePort()
        port.batches.add(batch(FolderHostEvent.Requested(session()), request(), FolderHostEvent.Closed("session")))
        withPump(port) {
            assertTrue(port.closed.await(5, TimeUnit.SECONDS))
            assertEquals(listOf("accept:session", "start:session:1", "finish", "close:session"), port.trace.toList())
        }
    }
    @Test fun futureAcknowledgementFailsWithoutStartingIo() {
        val port = FakePort()
        port.batches.add(batch(FolderHostEvent.Requested(session()), FolderHostEvent.Acknowledged("session", 1), request()))
        withPump(port) { pump ->
            assertTrue(pump.awaitJoined(5_000));assertNotNull(pump.failure())
            assertEquals(listOf("accept:session"), port.trace.toList())
        }
    }
    @Test fun retiredOriginalContextStopsBeforeAcceptOrIo() {
        val port = FakePort();port.current = false
        port.batches.add(batch(FolderHostEvent.Requested(session()), request()))
        withPump(port) { pump ->
            assertTrue(pump.awaitJoined(5_000));assertNotNull(pump.failure());assertTrue(port.trace.isEmpty())
        }
    }
    @Test fun exactHostStopIsNormalOnlyAfterLocalStopRequest() {
        val port = FakePort();port.blockWait = true;port.waitProblemAfterStop = FolderHostStopped()
        withPump(port) { pump ->
            assertTrue(port.waitEntered.await(5, TimeUnit.SECONDS))
            pump.requestStop();assertTrue(pump.awaitJoined(5_000));assertNull(pump.failure())
        }
    }
    @Test fun unknownWaitFailureIsRetainedEvenDuringLocalStop() {
        val port = FakePort();port.blockWait = true;val unknown = IllegalStateException("Original invocation unresolved")
        port.waitProblemAfterStop = unknown
        withPump(port) { pump ->
            assertTrue(port.waitEntered.await(5, TimeUnit.SECONDS))
            pump.requestStop();assertTrue(pump.awaitJoined(5_000));assertSame(unknown, pump.failure())
        }
    }
}
