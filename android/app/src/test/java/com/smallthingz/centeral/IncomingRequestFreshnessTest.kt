package com.smallthingz.centeral

import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.*
import org.junit.Test

class IncomingRequestFreshnessTest {
    private val identity = "account"
    private val rows = IncomingRequestRows(setOf("connection"), setOf("device"))
    private fun id(kind: IncomingRequestKind) = if (kind == IncomingRequestKind.Connection) "connection" else "device"

    private fun awaitState(owner: AccountOperationOwner<String>, predicate: (AccountOperationState<String>) -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        while (!predicate(owner.snapshot()) && System.nanoTime() < deadline) Thread.sleep(1)
        assertTrue("Account state did not settle", predicate(owner.snapshot()))
    }

    private fun readyOwner(): AccountOperationOwner<String> =
        AccountOperationOwner(bootstrap = { identity }, signedOut = "", dispatch = { it() }).also { owner ->
            owner.subscribe {}
            awaitState(owner) { it.identity == identity && it.operation == null }
        }

    private fun attach(owner: AccountOperationOwner<String>): Any = Any().also {
        owner.attachDashboardUi(it, identity, owner.snapshot().accountGeneration)
    }

    private suspend fun read(
        owner: AccountOperationOwner<String>,
        ui: Any,
        currentRows: IncomingRequestRows = rows,
    ): DashboardSnapshot<IncomingRequestRows> =
        owner.readDashboardSnapshot(identity, ui, { it }) { currentRows }!!.getOrThrow()

    private fun responseMustWaitForReconciliation(fails: Boolean) = runBlocking {
        for (kind in IncomingRequestKind.entries) for (remains in listOf(false, true)) {
            val owner = readyOwner()
            val ui = attach(owner)
            val calls = AtomicInteger()
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            try {
                val rendered = read(owner, ui)
                assertTrue(owner.requestResponsesReady(identity, ui, rendered))
                assertTrue(owner.submitRequestResponse(identity, ui, rendered, kind, id(kind)) {
                    calls.incrementAndGet()
                    entered.countDown()
                    check(release.await(3, TimeUnit.SECONDS))
                    if (fails) error("Response outcome unavailable")
                    null
                })
                assertTrue(entered.await(3, TimeUnit.SECONDS))
                assertFalse(owner.requestResponsesReady(identity, ui, rendered))
                assertFalse(owner.submitRequestResponse(identity, ui, rendered, kind, id(kind)) {
                    error("In-flight duplicate must not run")
                })
                assertNull(owner.readDashboardSnapshot(identity, ui, { it: IncomingRequestRows -> it }) {
                    error("A snapshot must wait for the response")
                })
                release.countDown()
                awaitState(owner) { it.dashboard.operation == null }
                assertEquals(1, calls.get())
                assertFalse(
                    "A completed response must not admit another response from retained rows before a fresh snapshot",
                    owner.submitRequestResponse(identity, ui, rendered, kind, id(kind)) { calls.incrementAndGet(); null },
                )
                assertEquals(1, calls.get())
                val outcome = owner.snapshot().dashboard
                val failedRead = owner.readDashboardSnapshot(identity, ui, { it: IncomingRequestRows -> it }) {
                    error("Refresh unavailable")
                }
                assertTrue(failedRead!!.isFailure)
                assertFalse(owner.requestResponsesReady(identity, ui, rendered))
                assertFalse(owner.submitRequestResponse(identity, ui, rendered, kind, id(kind)) {
                    error("A failed refresh must not reenable a response")
                })
                assertEquals(outcome, owner.snapshot().dashboard)

                val currentRows = if (remains) rows else when (kind) {
                    IncomingRequestKind.Connection -> rows.copy(connections = emptySet())
                    IncomingRequestKind.DevicePairing -> rows.copy(devices = emptySet())
                }
                val fresh = read(owner, ui, currentRows)
                assertTrue(owner.requestResponsesReady(identity, ui, fresh))
                assertEquals(outcome, owner.snapshot().dashboard)
                assertFalse(owner.submitRequestResponse(identity, ui, rendered, kind, id(kind)) {
                    error("A callback from older rendered rows must stay retired")
                })
                val admitted = owner.submitRequestResponse(identity, ui, fresh, kind, id(kind)) {
                    calls.incrementAndGet()
                    null
                }
                assertEquals("Only an authoritatively remaining request can retry", remains, admitted)
                if (remains) awaitState(owner) { it.dashboard.operation == null }
                assertEquals(if (remains) 2 else 1, calls.get())
            } finally {
                release.countDown()
                owner.close()
            }
        }
    }

    @Test fun successfulResponseWaitsForReconciliation() = responseMustWaitForReconciliation(false)
    @Test fun failedResponseWaitsForReconciliation() = responseMustWaitForReconciliation(true)

    @Test fun aReadStartedBeforeTheResponseCannotRestoreRetiredRows() = runBlocking {
        val owner = readyOwner()
        val ui = attach(owner)
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        try {
            val rendered = read(owner, ui)
            val oldRead = async(start = CoroutineStart.UNDISPATCHED) {
                owner.readDashboardSnapshot(identity, ui, { it: IncomingRequestRows -> it }) {
                    entered.countDown()
                    check(release.await(3, TimeUnit.SECONDS))
                    rows
                }
            }
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            assertTrue(owner.submitRequestResponse(identity, ui, rendered, IncomingRequestKind.Connection, "connection") { null })
            awaitState(owner) { it.dashboard.operation == null }
            release.countDown()
            assertNull(withTimeout(3_000) { oldRead.await() })
            assertFalse(owner.requestResponsesReady(identity, ui, rendered))
            assertFalse(owner.submitRequestResponse(identity, ui, rendered, IncomingRequestKind.Connection, "connection") {
                error("The pre-response read must not restore the retired ticket")
            })
            assertTrue(owner.requestResponsesReady(identity, ui, read(owner, ui)))
        } finally {
            release.countDown()
            owner.close()
        }
    }

    @Test fun recreatedUiMustReadAgainAfterItsPendingResponseCompletes() = runBlocking {
        val owner = readyOwner()
        val oldUi = attach(owner)
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        try {
            val rendered = read(owner, oldUi)
            assertTrue(owner.submitRequestResponse(identity, oldUi, rendered, IncomingRequestKind.DevicePairing, "device") {
                entered.countDown()
                check(release.await(3, TimeUnit.SECONDS))
                error("Response outcome unavailable")
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            owner.detachDashboardUi(oldUi)
            val newUi = attach(owner)
            val replacement = owner.subscribe {}
            assertFalse(owner.requestResponsesReady(identity, newUi, rendered))
            assertNull(owner.readDashboardSnapshot(identity, newUi, { it: IncomingRequestRows -> it }) {
                error("Recreation must not overlap the pending response")
            })
            release.countDown()
            awaitState(owner) { it.dashboard.operation == null }
            assertEquals("Response outcome unavailable", owner.snapshot().dashboard.error)
            assertFalse(owner.submitRequestResponse(identity, newUi, rendered, IncomingRequestKind.DevicePairing, "device") {
                error("The replacement UI must not adopt old rendered data")
            })
            assertNull(owner.readDashboardSnapshot(identity, oldUi, { it: IncomingRequestRows -> it }) {
                error("A detached UI cannot issue a new ticket")
            })
            val fresh = read(owner, newUi)
            assertTrue(owner.submitRequestResponse(identity, newUi, fresh, IncomingRequestKind.DevicePairing, "device") { null })
            awaitState(owner) { it.dashboard.operation == null }
            replacement.close()
        } finally {
            release.countDown()
            owner.close()
        }
    }

    @Test fun failedLogoutRequiresTheReplacementUiTokenEvenWithTheSameIdentity() = runBlocking {
        val owner = readyOwner()
        val oldUi = attach(owner)
        try {
            val rendered = read(owner, oldUi)
            val originalGeneration = owner.snapshot().accountGeneration
            assertTrue(owner.submit(AccountOperation.Logout) { error("Logout failed") })
            awaitState(owner) { it.operation == null }
            assertEquals(identity, owner.snapshot().identity)
            assertTrue(owner.snapshot().accountGeneration > originalGeneration)
            val newUi = attach(owner)
            assertFalse(owner.requestResponsesReady(identity, oldUi, rendered))
            assertFalse(owner.requestResponsesReady(identity, newUi, rendered))
            assertNull(owner.readDashboardSnapshot(identity, oldUi, { it: IncomingRequestRows -> it }) {
                error("The retired refresh closure cannot keep reading")
            })
            val fresh = read(owner, newUi)
            assertTrue(owner.requestResponsesReady(identity, newUi, fresh))
            assertEquals("Logout failed", owner.snapshot().error)
            assertTrue(owner.submitRequestResponse(identity, newUi, fresh, IncomingRequestKind.Connection, "connection") { null })
            awaitState(owner) { it.dashboard.operation == null }
        } finally {
            owner.close()
        }
    }

    @Test fun accountTurnoverRejectsQueuedOldSnapshotCompletions() = runBlocking {
        val owner = readyOwner()
        val oldUi = attach(owner)
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        try {
            val rendered = read(owner, oldUi)
            val oldRead = async(start = CoroutineStart.UNDISPATCHED) {
                owner.readDashboardSnapshot(identity, oldUi, { it: IncomingRequestRows -> it }) {
                    entered.countDown()
                    check(release.await(3, TimeUnit.SECONDS))
                    rows
                }
            }
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            assertTrue(owner.submit(AccountOperation.Logout) { "" })
            awaitState(owner) { it.operation == null && it.identity == "" }
            assertTrue(owner.submit(AccountOperation.Restore) { identity })
            awaitState(owner) { it.operation == null && it.identity == identity }
            val newUi = attach(owner)
            release.countDown()
            assertNull(withTimeout(3_000) { oldRead.await() })
            assertFalse(owner.submitRequestResponse(identity, newUi, rendered, IncomingRequestKind.Connection, "connection") {
                error("Returning to the same identity must not revive old callbacks")
            })
            assertTrue(owner.requestResponsesReady(identity, newUi, read(owner, newUi)))
        } finally {
            release.countDown()
            owner.close()
        }
    }

    @Test fun failedRefreshKeepsRowsButOnlyBlocksResponses() = runBlocking {
        val owner = readyOwner()
        val ui = attach(owner)
        val ordinaryMutation = AtomicBoolean(false)
        try {
            val rendered = read(owner, ui)
            val failure = owner.readDashboardSnapshot(identity, ui, { it: IncomingRequestRows -> it }) {
                error("Refresh unavailable")
            }
            assertTrue(failure!!.isFailure)
            assertEquals(rows, rendered.value)
            assertFalse(owner.requestResponsesReady(identity, ui, rendered))
            assertTrue(owner.submitDashboard(identity, ui, DashboardRequest.Mutation) {
                ordinaryMutation.set(true)
                null
            })
            awaitState(owner) { it.dashboard.operation == null }
            assertTrue(ordinaryMutation.get())
            assertFalse(owner.requestResponsesReady(identity, ui, rendered))
            assertTrue(owner.requestResponsesReady(identity, ui, read(owner, ui)))
        } finally {
            owner.close()
        }
    }

    @Test fun independentUiSnapshotsAndTypedRowsKeepTheirOwnAdmission() = runBlocking {
        val owner = readyOwner()
        val firstUi = attach(owner)
        val secondUi = attach(owner)
        try {
            val first = read(owner, firstUi)
            val second = read(owner, secondUi)
            assertTrue(owner.requestResponsesReady(identity, firstUi, first))
            assertTrue(owner.requestResponsesReady(identity, secondUi, second))
            assertFalse(owner.requestResponsesReady(identity, firstUi, second))
            for ((kind, requestId) in listOf(
                IncomingRequestKind.Connection to "device",
                IncomingRequestKind.DevicePairing to "connection",
                IncomingRequestKind.Connection to "missing",
                IncomingRequestKind.Connection to "",
            )) {
                assertFalse(owner.submitRequestResponse(identity, firstUi, first, kind, requestId) {
                    error("An absent or wrong-kind row must not dispatch")
                })
            }
            assertTrue(owner.submitRequestResponse(identity, secondUi, second, IncomingRequestKind.Connection, "connection") { null })
            awaitState(owner) { it.dashboard.operation == null }
            assertFalse(owner.requestResponsesReady(identity, firstUi, first))
            assertFalse(owner.requestResponsesReady(identity, secondUi, second))
        } finally {
            owner.close()
        }
    }
}
