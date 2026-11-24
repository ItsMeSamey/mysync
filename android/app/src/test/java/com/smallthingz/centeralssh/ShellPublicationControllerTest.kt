package com.smallthingz.centeralssh

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference

class ShellPublicationControllerTest {
    @Test
    fun invalidExposureDraftClearsOnEditAndCancelWithoutLeakingToTheShellList() {
        val controller = ShellPublicationController(
            read = { null }, save = { fail("An invalid draft must not be saved") },
            publish = { _, _ -> fail("An invalid draft must not be published") }, stop = { _, _ -> },
            dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { null },
            validateOwner = {}, retryDelaysMillis = emptyList(),
        )
        val screen = TerminalScreenState(
            open = { error("An exposure draft must not connect") }, release = {}, dispatch = { it() },
            createPane = { _, _ -> error("An exposure draft must not create a terminal") },
        )
        var draft = "x".repeat(257)
        var validation: String? = null
        var dialogOpen = true
        var submissions = 0
        val controls = exposureDialogControls(
            null, { null }, currentName = { draft }, onValidationError = { validation = it },
            onEdit = { draft = it }, onDismiss = { dialogOpen = false },
            onSubmit = { name -> submissions++; screen.clearFeedback(); controller.expose(name) },
        )
        try {
            screen.completeDiscovery(Result.success(emptyList()))
            val initialPublication = controller.snapshot()
            checkNotNull(controls.submit).invoke()
            assertEquals("Use a shell name of at most 256 bytes", validation)
            assertEquals(initialPublication, controller.snapshot())
            assertEquals(0, submissions)
            assertNull(screen.feedbackError)

            checkNotNull(controls.edit).invoke("")
            assertEquals("", draft)
            assertNull(validation)
            assertTrue(dialogOpen)
            checkNotNull(controls.edit).invoke("x".repeat(257))
            checkNotNull(controls.submit).invoke()
            assertNotNull(validation)
            checkNotNull(controls.dismiss).invoke()
            assertFalse(dialogOpen)
            assertNull(validation)
            assertEquals(0, submissions)
            assertEquals(initialPublication, controller.snapshot())
            assertTrue(screen.hosts.value.isEmpty())
            assertFalse(screen.loading.value || controller.snapshot().busy)
            assertNull(screen.feedbackError ?: controller.snapshot().error)
        } finally { screen.close(); controller.close() }
    }

    @Test
    fun invalidExposureDraftPreservesPublicationAndDiscoveryFailures() {
        val store = AtomicReference<SavedShell?>()
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, _ -> error("Existing publication failed") }, stop = { _, _ -> },
            dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { null },
            validateOwner = {}, retryDelaysMillis = emptyList(),
        )
        val screen = TerminalScreenState(
            open = { error("An exposure draft must not connect") }, release = {}, dispatch = { it() },
            createPane = { _, _ -> error("An exposure draft must not create a terminal") },
        )
        var draft = "x".repeat(257)
        var validation: String? = null
        var submissions = 0
        val controls = exposureDialogControls(
            null, { null }, currentName = { draft }, onValidationError = { validation = it },
            onEdit = { draft = it }, onDismiss = {},
            onSubmit = { name -> submissions++; screen.clearFeedback(); controller.expose(name) },
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.expose("Existing shell"))
            val failedPublication = awaitIdle(notices)
            assertTrue(failedPublication.error.orEmpty().contains("Existing publication failed"))
            val saved = store.get()
            screen.completeDiscovery(Result.failure(IllegalStateException("Existing discovery failed")))
            val discoveryFailure = screen.feedbackError
            assertEquals("Existing discovery failed", discoveryFailure)

            checkNotNull(controls.submit).invoke()
            assertNotNull(validation)
            assertEquals(failedPublication, controller.snapshot())
            assertEquals(discoveryFailure, screen.feedbackError)
            checkNotNull(controls.edit).invoke("")
            assertNull(validation)
            checkNotNull(controls.edit).invoke("x".repeat(257))
            checkNotNull(controls.submit).invoke()
            checkNotNull(controls.dismiss).invoke()
            assertNull(validation)
            assertEquals(0, submissions)
            assertEquals(failedPublication, controller.snapshot())
            assertEquals(saved, store.get())
            assertEquals(discoveryFailure, screen.feedbackError)
        } finally { screen.close(); controller.close() }
    }

    @Test
    fun exposureDialogValidatesUtf8BytesAndSubmitsTheCurrentNormalizedName() {
        var draft = "x".repeat(257)
        var validation: String? = null
        val submitted = mutableListOf<String>()
        val controls = exposureDialogControls(
            null, { null }, currentName = { draft }, onValidationError = { validation = it },
            onEdit = { draft = it }, onDismiss = {}, onSubmit = { submitted += it },
        )
        checkNotNull(controls.submit).invoke()
        assertNotNull(validation)
        assertTrue(submitted.isEmpty())
        // The retained submit callback must validate the latest draft, not its original render.
        draft = "  " + "é".repeat(128) + "  "
        checkNotNull(controls.submit).invoke()
        assertNull(validation)
        assertEquals(listOf("é".repeat(128)), submitted)
        draft = "é".repeat(128) + "x"
        checkNotNull(controls.submit).invoke()
        assertNotNull(validation)
        assertEquals(1, submitted.size)
        checkNotNull(controls.edit).invoke("   ")
        checkNotNull(controls.submit).invoke()
        assertNull(validation)
        assertEquals(listOf("é".repeat(128), "Android Shell"), submitted)
        assertNotNull(shellExposureNameError(""))
        assertNotNull(shellExposureNameError(" "))
    }

    @Test
    fun recreatedScreenCannotRepublishWhileAnAcceptedStopContinues() {
        val store = AtomicReference<SavedShell?>(SavedShell("owned", "Shell", owner = ownerA))
        val publishes = AtomicInteger()
        val stopEntered = CountDownLatch(1)
        val stopContinue = CountDownLatch(1)
        val stopped = CountDownLatch(1)
        val notifications = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, _ -> publishes.incrementAndGet() },
            stop = { _, _ -> stopEntered.countDown(); check(stopContinue.await(2, TimeUnit.SECONDS)); stopped.countDown() },
            dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        var oldUnsubscribe: (() -> Unit)? = null
        var newUnsubscribe: (() -> Unit)? = null
        try {
            oldUnsubscribe = controller.observe { notifications.put(it) }
            assertTrue(controller.restore(true))
            awaitIdle(notifications)
            assertEquals(1, publishes.get())
            assertTrue(controller.stopExposing())
            assertTrue(stopEntered.await(2, TimeUnit.SECONDS))
            assertEquals(false, store.get()?.enabled)
            oldUnsubscribe.invoke()
            newUnsubscribe = controller.observe { notifications.put(it) }
            assertFalse(controller.restore(true))
            stopContinue.countDown()
            assertTrue(stopped.await(2, TimeUnit.SECONDS))
            val done = awaitIdle(notifications)
            assertNull(done.service)
            assertNull(store.get())
            assertEquals(1, publishes.get())
        } finally { stopContinue.countDown(); oldUnsubscribe?.invoke(); newUnsubscribe?.invoke(); controller.close() }
    }

    @Test
    fun failedStopPersistsDisabledIntentAndStartupRetriesStopInsteadOfPublication() {
        val store = AtomicReference<SavedShell?>(SavedShell("owned", "Shell", owner = ownerA))
        val notices = LinkedBlockingQueue<PublicationState>()
        val first = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) }, publish = { _, _ ->},
            stop = { _, _ -> throw IllegalStateException("provider unavailable") }, dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            first.observe { notices.put(it) }
            assertTrue(first.stopExposing())
            val failed = awaitIdle(notices)
            assertEquals("provider unavailable", failed.error)
            assertEquals(false, store.get()?.enabled)
        } finally { first.close() }
        val restored = LinkedBlockingQueue<PublicationState>()
        val second = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, _ -> fail("Disabled intent was published") }, stop = { _, _ ->}, dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            second.observe { restored.put(it) }
            assertTrue(second.restore(true))
            assertNull(awaitIdle(restored).service)
            assertNull(store.get())
        } finally { second.close() }
    }

    @Test
    fun detachedObserverDoesNotReceiveQueuedTerminalDelivery() {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        var delivered = 0
        val controller = ShellPublicationController({ null }, {}, { _, _ -> }, { _, _ -> }, { callbacks.put(it) }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList())
        try {
            val unsubscribe = controller.observe { delivered++ }
            unsubscribe()
            (callbacks.poll(2, TimeUnit.SECONDS) ?: error("No initial callback"))()
            assertEquals(0, delivered)
        } finally { controller.close() }
    }

    @Test
    fun publicationFailureRetainsTheIdentityForAReviewedRetry() {
        val store = AtomicReference<SavedShell?>()
        val notices = LinkedBlockingQueue<PublicationState>()
        val attempts = AtomicInteger()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, _ -> if (attempts.incrementAndGet() == 1) throw IllegalStateException("lost response") },
            stop = { _, _ ->}, dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.expose("First"))
            val failed = awaitIdle(notices)
            val id = failed.service?.id ?: error("Pending identity was lost")
            assertTrue(failed.error.orEmpty().startsWith("lost response"))
            assertTrue(controller.expose("Reviewed"))
            val ready = awaitIdle(notices)
            assertEquals(id, ready.service?.id)
            assertEquals("Reviewed", ready.service?.name)
            assertTrue(ready.ready)
            assertFalse(controller.restore(true))
        } finally { controller.close() }
    }

    @Test
    fun deniedStartupDoesNotReadOrConsumeRestoreAndGrantPublishesOnce() {
        val reads = AtomicInteger()
        val publishes = AtomicInteger()
        val notices = LinkedBlockingQueue<PublicationState>()
        val saved = SavedShell("owned", "Shell", owner = ownerA)
        val controller = ShellPublicationController(
            read = { reads.incrementAndGet(); saved },
            save = { fail("Restoring enabled intent must not rewrite preferences") },
            publish = { _, _ -> publishes.incrementAndGet() },
            stop = { _, _ -> fail("Enabled intent must not be stopped") },
            dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            assertFalse(controller.restore(false))
            assertEquals(0, reads.get())
            assertFalse(controller.snapshot().busy)
            assertEquals(0L, controller.snapshot().version)
            assertTrue(controller.restore(true))
            val restored = awaitIdle(notices)
            assertTrue(restored.ready)
            assertEquals(saved, restored.service)
            assertEquals(1, reads.get())
            assertEquals(1, publishes.get())
            assertFalse(controller.restore(false))
            assertFalse(controller.restore(true))
            assertEquals(1, publishes.get())
        } finally { controller.close() }
    }

    @Test
    fun deniedStartupDefersPendingStopWithoutResurrectingPublication() {
        val saved = AtomicReference<SavedShell?>(SavedShell("owned", "Shell", enabled = false, owner = ownerA))
        val reads = AtomicInteger()
        val stops = AtomicInteger()
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { reads.incrementAndGet(); saved.get() },
            save = { saved.set(it) },
            publish = { _, _ -> fail("Disabled intent must never be published") },
            stop = { _, _ -> stops.incrementAndGet() },
            dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            assertFalse(controller.restore(false))
            assertEquals(0, reads.get())
            assertEquals(0, stops.get())
            assertEquals(false, saved.get()?.enabled)
            assertTrue(controller.restore(true))
            assertNull(awaitIdle(notices).service)
            assertEquals(1, stops.get())
            assertNull(saved.get())
        } finally { controller.close() }
    }


    @Test
    fun restoredHostingAcquiresForegroundBeforePublishingTheSameSavedIdentity() {
        val saved = SavedShell("retained-id", "Retained shell", owner = ownerA)
        val acquisitions = AtomicInteger()
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { saved }, save = { fail("Restore must not replace the enabled intent") },
            publish = { service, _ -> assertEquals(saved, service); assertEquals(1, acquisitions.get()) },
            stop = { _, _ -> }, dispatch = { it() },
            acquireHost = { acquisitions.incrementAndGet() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.restore(true, fromHost = true))
            assertTrue(awaitIdle(notices).ready)
            assertFalse(controller.restore(true, fromHost = true))
            assertEquals(1, acquisitions.get())
        } finally { controller.close() }
    }

    @Test
    fun absentIntentDoesNotStartAHostOrPublishOnStickyRestore() {
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { null }, save = { fail("No configuration should be created") },
            publish = { _, _ -> fail("No configured shell") }, stop = { _, _ -> }, dispatch = { it() },
            acquireHost = { fail("No hosting without enabled intent") }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.restore(true, fromHost = true))
            assertNull(awaitIdle(notices).service)
        } finally { controller.close() }
    }

    @Test
    fun listenerDeathInvalidatesReadyAndOldExitCannotStopItsReplacement() {
        val notices = LinkedBlockingQueue<PublicationState>()
        val first = AtomicReference<Long>()
        val second = AtomicReference<Long>()
        val starts = AtomicInteger()
        val stops = AtomicInteger()
        val saved = SavedShell("same-id", "Shell", owner = ownerA)
        val store = AtomicReference<SavedShell?>(saved)
        val retryEntered = CountDownLatch(1)
        val retryContinue = CountDownLatch(1)
        val submitEntered = CountDownLatch(1)
        val submitContinue = CountDownLatch(1)
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, ticket ->
                when (starts.incrementAndGet()) {
                    1 -> first.set(ticket)
                    2 -> {
                        second.set(ticket)
                        retryEntered.countDown()
                        check(retryContinue.await(2, TimeUnit.SECONDS))
                    }
                    3 -> {
                        submitEntered.countDown()
                        check(submitContinue.await(2, TimeUnit.SECONDS))
                    }
                    4 -> Unit
                    else -> error("Unexpected publication")
                }
            },
            stop = { _, _ -> stops.incrementAndGet() }, dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = listOf(0),
        )
        var dialogOpen = true
        var draftName = "Unsubmitted draft"
        var requestedName: String? = null
        fun controls() = exposureDialogControls(
            requestedName, { requestedName },
            currentName = { draftName },
            onValidationError = {},
            onEdit = { draftName = it },
            onDismiss = { requestedName = null; dialogOpen = false },
            onSubmit = { name ->
                val current = controller.snapshot()
                if (!current.busy && !current.needsOwnerConfirmation) {
                    requestedName = if (controller.expose(name)) name else null
                }
            },
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.restore(true))
            assertTrue(awaitIdle(notices).ready)
            val beforeExit = controls()
            controller.listenerExited(first.get())
            assertTrue(retryEntered.await(2, TimeUnit.SECONDS))
            assertTrue(controller.snapshot().busy)
            assertFalse(controller.snapshot().ready)

            // The old render and a recreated dialog both edit/dismiss only local draft state.
            // Cancel and Back consume this same callback in the actual composable.
            for ((index, actions) in listOf(beforeExit, controls()).withIndex()) {
                dialogOpen = true
                assertFalse(actions.publishing)
                checkNotNull(actions.edit)("Draft during retry $index")
                assertEquals("Draft during retry $index", draftName)
                checkNotNull(actions.dismiss).invoke()
                assertFalse(dialogOpen)
                assertNull(requestedName)
                assertTrue(controller.snapshot().busy)
                assertEquals(saved, store.get())
                assertEquals(2, starts.get())
                assertEquals(1, stops.get())
            }

            retryContinue.countDown()
            val recovered = awaitIdle(notices)
            assertTrue(recovered.ready)
            assertEquals(saved, recovered.service)
            assertNotEquals(first.get(), second.get())
            assertEquals(1, stops.get())
            controller.listenerExited(first.get())
            assertTrue(controller.snapshot().ready)
            assertEquals(2, starts.get())
            assertEquals(1, stops.get())

            dialogOpen = true
            draftName = "Accepted rename"
            val beforeSubmit = controls()
            val renderedBeforeSubmit = controller.snapshot()
            assertFalse(renderedBeforeSubmit.busy)
            checkNotNull(beforeSubmit.submit).invoke()
            assertEquals("Accepted rename", requestedName)
            // Invoke queued callbacks before consuming any busy notification or rebuilding UI.
            checkNotNull(beforeSubmit.edit)("Queued edit after admission")
            checkNotNull(beforeSubmit.dismiss).invoke()
            assertTrue(dialogOpen)
            assertEquals("Accepted rename", draftName)
            assertEquals("Accepted rename", requestedName)
            assertFalse(renderedBeforeSubmit.busy)
            assertTrue(submitEntered.await(2, TimeUnit.SECONDS))
            val admitted = controls()
            assertTrue(admitted.publishing)
            assertNull(admitted.edit)
            assertNull(admitted.dismiss)
            assertNull(admitted.submit)
            assertEquals("Accepted rename", store.get()?.name)

            submitContinue.countDown()
            assertTrue(awaitIdle(notices).ready)
            assertEquals(3, starts.get())
            // Ownership remains until the existing completion/failure effect clears the request,
            // even if the controller has settled before the next composition.
            assertFalse(controller.snapshot().busy)
            checkNotNull(beforeSubmit.edit)("Late queued edit")
            checkNotNull(beforeSubmit.dismiss).invoke()
            assertTrue(dialogOpen)
            assertEquals("Accepted rename", draftName)
            assertEquals("Accepted rename", requestedName)
            assertNull(controls().submit)
            val settled = controller.snapshot()
            val published = store.get()
            checkNotNull(beforeSubmit.submit).invoke()
            // Admission updates the controller synchronously, before its worker can publish.
            assertEquals(settled, controller.snapshot())
            assertEquals(published, store.get())
            assertEquals(3, starts.get())

            // Model the unchanged completion effect, then an explicit new Expose draft.
            requestedName = null
            dialogOpen = false
            assertFalse(dialogOpen)
            dialogOpen = true
            assertTrue(dialogOpen)
            draftName = "Deliberate new request"
            val fresh = controls()
            assertFalse(fresh.publishing)
            assertNotNull(fresh.edit)
            assertNotNull(fresh.dismiss)
            checkNotNull(fresh.submit).invoke()
            assertEquals("Deliberate new request", requestedName)
            val republished = awaitIdle(notices)
            assertTrue(republished.ready)
            assertEquals("Deliberate new request", republished.service?.name)
            assertEquals(saved.id, republished.service?.id)
            assertEquals(4, starts.get())
        } finally {
            retryContinue.countDown()
            submitContinue.countDown()
            controller.close()
        }
    }

    @Test
    fun synchronousListenerFailureDuringPublishNeverReportsThatAttemptReady() {
        val owner = AtomicReference<ShellPublicationController>()
        val starts = AtomicInteger()
        val notices = LinkedBlockingQueue<PublicationState>()
        val readyVersions = AtomicInteger()
        val controller = ShellPublicationController(
            read = { SavedShell("same", "Shell", owner = ownerA) }, save = {},
            publish = { _, ticket -> if (starts.incrementAndGet() == 1) owner.get().listenerExited(ticket) },
            stop = { _, _ -> }, dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = listOf(0),
        )
        owner.set(controller)
        try {
            controller.observe { if (it.ready) readyVersions.incrementAndGet(); notices.put(it) }
            controller.restore(true)
            assertTrue(awaitIdle(notices).ready)
            assertEquals(2, starts.get())
            assertEquals(1, readyVersions.get())
        } finally { controller.close() }
    }

    @Test
    fun repeatedStartFailureHasAFiniteRetryBudgetAndRetainsEnabledIdentity() {
        val saved = AtomicReference<SavedShell?>()
        val attempts = AtomicInteger()
        val stops = AtomicInteger()
        val releases = AtomicInteger()
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { saved.get() }, save = { saved.set(it) },
            publish = { _, _ -> attempts.incrementAndGet(); throw IllegalStateException("listener failed") },
            stop = { _, _ -> stops.incrementAndGet() }, dispatch = { it() },
            releaseHost = { releases.incrementAndGet() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = listOf(0, 0),
        )
        try {
            controller.observe { notices.put(it) }
            controller.expose("Shell")
            val failed = awaitIdle(notices)
            assertFalse(failed.ready)
            assertFalse(failed.busy)
            assertEquals(true, saved.get()?.enabled)
            assertEquals(saved.get(), failed.service)
            assertEquals(3, attempts.get())
            assertEquals(3, stops.get())
            assertTrue(failed.error.orEmpty().contains("Retry Expose"))
        } finally { controller.close() }
        assertEquals(1, releases.get())
    }

    @Test
    fun stopCancelsPendingBackoffAndKeepsTheSameIdentityUntilCleanupCompletes() {
        val saved = AtomicReference<SavedShell?>(SavedShell("retained", "Shell", owner = ownerA))
        val attempts = AtomicInteger()
        val retrying = CountDownLatch(1)
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { saved.get() }, save = { saved.set(it) },
            publish = { _, _ -> attempts.incrementAndGet(); throw IllegalStateException("listener failed") },
            stop = { service, generation -> if (generation == null) { assertEquals("retained", service.id); assertEquals(false, saved.get()?.enabled) } },
            dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = listOf(60_000),
        )
        try {
            controller.observe { if (it.error?.contains("Retrying") == true) retrying.countDown(); notices.put(it) }
            controller.restore(true)
            assertTrue(retrying.await(2, TimeUnit.SECONDS))
            assertTrue(controller.stopExposing())
            assertNull(awaitIdle(notices).service)
            assertNull(saved.get())
            assertEquals(1, attempts.get())
        } finally { controller.close() }
    }

    @Test
    fun acceptedStopSupersedesAnInFlightPublishWithoutReportingReady() {
        val saved = AtomicReference<SavedShell?>()
        val entered = CountDownLatch(1)
        val proceed = CountDownLatch(1)
        val notices = LinkedBlockingQueue<PublicationState>()
        val ready = AtomicInteger()
        val controller = ShellPublicationController(
            read = { saved.get() }, save = { saved.set(it) },
            publish = { _, _ -> entered.countDown(); check(proceed.await(2, TimeUnit.SECONDS)) },
            stop = { service, _ -> assertFalse(service.enabled); assertEquals(false, saved.get()?.enabled) },
            dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { if (it.ready) ready.incrementAndGet(); notices.put(it) }
            controller.expose("Shell")
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            assertTrue(controller.stopExposing())
            proceed.countDown()
            assertNull(awaitIdle(notices).service)
            assertNull(saved.get())
            assertEquals(0, ready.get())
        } finally { proceed.countDown(); controller.close() }
    }

    @Test
    fun foregroundStartRejectionNeverStartsTheListenerAndKeepsRetryIdentity() {
        val saved = AtomicReference<SavedShell?>()
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { saved.get() }, save = { saved.set(it) },
            publish = { _, _ -> fail("Listener must not start without a foreground owner") },
            stop = { _, _ -> }, dispatch = { it() },
            acquireHost = { throw IllegalStateException("Android restricted startup") }, captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            controller.expose("Shell")
            val failed = awaitIdle(notices)
            assertFalse(failed.ready)
            assertEquals(true, saved.get()?.enabled)
            assertEquals(saved.get(), failed.service)
        } finally { controller.close() }
    }

    @Test
    fun invalidRenameKeepsTheReadyListenerOwnedAndDoesNotTouchItsHost() {
        val saved = SavedShell("same", "Shell", owner = ownerA)
        val ticket = AtomicReference<Long>()
        val acquired = AtomicInteger()
        val released = AtomicInteger()
        val stopped = AtomicInteger()
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { saved }, save = { fail("Invalid rename must not persist") },
            publish = { _, generation -> ticket.set(generation) },
            stop = { _, _ -> stopped.incrementAndGet() }, dispatch = { it() },
            acquireHost = { acquired.incrementAndGet() }, releaseHost = { released.incrementAndGet() },
            captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            controller.restore(true)
            assertTrue(awaitIdle(notices).ready)
            assertFalse(controller.expose("x".repeat(257)))
            assertTrue(controller.snapshot().ready)
            assertEquals(saved, controller.snapshot().service)
            assertEquals(1, acquired.get())
            assertEquals(0, released.get())
            assertEquals(0, stopped.get())
            controller.listenerExited(ticket.get())
            assertFalse(awaitIdle(notices).ready)
            assertEquals(1, stopped.get())
        } finally { controller.close() }
    }

    @Test
    fun failedRenamePersistenceCleansThePriorListenerBeforeReleasingForeground() {
        val saved = SavedShell("same", "Shell", owner = ownerA)
        val stopped = AtomicInteger()
        val released = AtomicInteger()
        val ticket = AtomicReference<Long>()
        val notices = LinkedBlockingQueue<PublicationState>()
        val controller = ShellPublicationController(
            read = { saved }, save = { throw IllegalStateException("preferences unavailable") },
            publish = { _, generation -> ticket.set(generation) },
            stop = { service, generation -> assertEquals(saved, service); assertEquals(ticket.get(), generation); stopped.incrementAndGet() },
            dispatch = { it() }, releaseHost = { assertEquals(1, stopped.get()); released.incrementAndGet() },
            captureOwner = { ownerA }, resolveLegacyOwner = { error("Known fixture must not migrate") },
            validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            controller.restore(true)
            assertTrue(awaitIdle(notices).ready)
            assertTrue(controller.expose("Renamed"))
            val failed = awaitIdle(notices)
            assertFalse(failed.ready)
            assertEquals(saved, failed.service)
            assertEquals("preferences unavailable", failed.error)
            assertEquals(1, stopped.get())
        } finally { controller.close() }
        assertEquals(1, released.get())
    }


    @Test
    fun legacyExposureNeedsExplicitCapturedOwnerAndRetainsRetryAcrossObservers() {
        val original = SavedShell("legacy-id", "Saved shell")
        val store = AtomicReference<SavedShell?>(original)
        val notices = LinkedBlockingQueue<PublicationState>()
        val current = AtomicReference<ShellOwner?>(ownerA)
        val publications = mutableListOf<SavedShell>()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { service, _ -> publications.add(service) }, stop = { _, _ -> }, dispatch = { it() },
            captureOwner = { checkNotNull(current.get()) { "Provider unavailable" } },
            resolveLegacyOwner = { null },
            validateOwner = { check(current.get() == it) { "Provider account changed or unavailable" } },
            retryDelaysMillis = emptyList(),
        )
        var unsubscribe = controller.observe { notices.put(it) }
        try {
            assertTrue(controller.restore(true))
            val blocked = awaitIdle(notices)
            assertTrue(blocked.needsOwnerConfirmation)
            assertEquals(original, store.get())
            assertTrue(publications.isEmpty())
            assertTrue(controller.requestOwnerConfirmation())
            val confirmation = checkNotNull(awaitIdle(notices).ownerConfirmation)
            assertEquals(ShellOwnershipConfirmation(original, ownerA), confirmation)
            unsubscribe()
            unsubscribe = controller.observe { notices.put(it) }
            assertEquals(confirmation, controller.snapshot().ownerConfirmation)
            current.set(null)
            assertTrue(controller.confirmOwner(confirmation))
            val unavailable = awaitIdle(notices)
            assertEquals(confirmation, unavailable.ownerConfirmation)
            assertEquals(original, store.get())
            assertTrue(publications.isEmpty())
            current.set(ownerA)
            assertTrue(controller.confirmOwner(confirmation))
            val ready = awaitIdle(notices)
            assertTrue(ready.ready)
            assertEquals(original.copy(owner = ownerA), store.get())
            assertEquals(listOf(original.copy(owner = ownerA)), publications)
            assertNull(ready.ownerConfirmation)
            assertFalse(controller.confirmOwner(confirmation))
        } finally { unsubscribe(); controller.close() }
    }

    @Test
    fun exactLegacyProofChangesOnlyOwnerAndDisabledIntentNeverPublishes() {
        for (enabled in listOf(true, false)) {
            val original = SavedShell("retained-id", "User name", enabled)
            val store = AtomicReference<SavedShell?>(original)
            val writes = mutableListOf<SavedShell?>()
            val publications = mutableListOf<SavedShell>()
            val stopped = mutableListOf<SavedShell>()
            val notices = LinkedBlockingQueue<PublicationState>()
            val controller = ShellPublicationController(
                read = { store.get() }, save = { writes.add(it); store.set(it) },
                publish = { service, _ -> publications.add(service) },
                stop = { service, _ -> stopped.add(service) }, dispatch = { it() },
                captureOwner = { fail("Exact proof owns migration"); ownerA },
                resolveLegacyOwner = { assertEquals(original, it); ownerA },
                validateOwner = { assertEquals(ownerA, it) }, retryDelaysMillis = emptyList(),
            )
            try {
                controller.observe { notices.put(it) }
                assertTrue(controller.restore(true))
                val done = awaitIdle(notices)
                val bound = original.copy(owner = ownerA)
                if (enabled) {
                    assertEquals(listOf(bound), writes)
                    assertEquals(listOf(bound), publications)
                    assertEquals(bound, store.get())
                    assertTrue(done.ready)
                } else {
                    assertEquals(listOf(bound, null), writes)
                    assertEquals(listOf(original, bound), stopped)
                    assertTrue(publications.isEmpty())
                    assertNull(store.get())
                    assertNull(done.service)
                }
            } finally { controller.close() }
        }
    }

    @Test
    fun knownOwnerCannotRetargetAndForeignStopStillSettlesLocalRuntime() {
        val original = SavedShell("owned-id", "Saved shell", owner = ownerA)
        val store = AtomicReference<SavedShell?>(original)
        val current = AtomicReference(ownerB)
        val localStops = AtomicInteger()
        val remoteCleanup = mutableListOf<ShellOwner>()
        fun controller(notices: LinkedBlockingQueue<PublicationState>) = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, _ -> fail("Foreign or disabled intent must not publish") },
            stop = { service, _ ->
                localStops.incrementAndGet()
                check(service.owner == current.get()) { "Return to the saved account" }
                remoteCleanup.add(checkNotNull(service.owner))
            }, dispatch = { it() }, captureOwner = { current.get() },
            resolveLegacyOwner = { fail("Known ownership must not migrate"); null },
            validateOwner = { check(it == current.get()) { "Return to the saved account" } },
            retryDelaysMillis = emptyList(),
        ).also { it.observe { value -> notices.put(value) } }
        val notices = LinkedBlockingQueue<PublicationState>()
        val first = controller(notices)
        try {
            assertTrue(first.restore(true))
            val blocked = awaitIdle(notices)
            assertFalse(blocked.ready)
            assertEquals(original, store.get())
            assertFalse(blocked.needsOwnerConfirmation)
            assertTrue(first.stopExposing())
            assertTrue(awaitIdle(notices).error.orEmpty().contains("saved account"))
            assertEquals(original.copy(enabled = false), store.get())
            assertTrue(localStops.get() >= 1)
            assertTrue(remoteCleanup.isEmpty())
        } finally { first.close() }
        current.set(ownerA)
        val resumedNotices = LinkedBlockingQueue<PublicationState>()
        val resumed = controller(resumedNotices)
        try {
            assertTrue(resumed.restore(true))
            assertNull(awaitIdle(resumedNotices).service)
            assertNull(store.get())
            assertEquals(listOf(ownerA), remoteCleanup)
        } finally { resumed.close() }
    }

    @Test
    fun confirmationCannotOverwriteAChangedOrAlreadyOwnedSavedShell() {
        for (replacement in listOf(
            SavedShell("different-id", "Saved shell"),
            SavedShell("legacy-id", "Renamed shell"),
            SavedShell("legacy-id", "Saved shell", owner = ownerB),
        )) {
            val original = SavedShell("legacy-id", "Saved shell")
            val store = AtomicReference<SavedShell?>(original)
            val notices = LinkedBlockingQueue<PublicationState>()
            val validations = AtomicInteger()
            val controller = ShellPublicationController(
                read = { store.get() }, save = { fail("Stale confirmation must not write") },
                publish = { _, _ -> fail("Stale confirmation must not publish") }, stop = { _, _ -> }, dispatch = { it() },
                captureOwner = { ownerA }, resolveLegacyOwner = { null },
                validateOwner = { validations.incrementAndGet() }, retryDelaysMillis = emptyList(),
            )
            try {
                controller.observe { notices.put(it) }
                assertTrue(controller.requestOwnerConfirmation())
                val confirmation = checkNotNull(awaitIdle(notices).ownerConfirmation)
                store.set(replacement)
                assertTrue(controller.confirmOwner(confirmation))
                assertTrue(awaitIdle(notices).error.orEmpty().contains("saved shell changed"))
                assertEquals(replacement, store.get())
                assertEquals(1, validations.get())
            } finally { controller.close() }
        }
    }

    @Test
    fun disabledLegacyConfirmationOnlyRetriesScopedCleanupWithoutStartingAHost() {
        val original = SavedShell("legacy-id", "Saved shell", enabled = false)
        val store = AtomicReference<SavedShell?>(original)
        val notices = LinkedBlockingQueue<PublicationState>()
        val stopped = mutableListOf<SavedShell>()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, _ -> fail("Disabled confirmation must not publish") },
            stop = { service, _ -> stopped.add(service) }, dispatch = { it() },
            captureOwner = { ownerA }, resolveLegacyOwner = { null }, validateOwner = { assertEquals(ownerA, it) },
            acquireHost = { fail("Disabled confirmation must not acquire a host") }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.restore(true))
            assertTrue(awaitIdle(notices).needsOwnerConfirmation)
            assertEquals(original, store.get())
            assertTrue(controller.requestOwnerConfirmation())
            val confirmation = checkNotNull(awaitIdle(notices).ownerConfirmation)
            assertTrue(controller.confirmOwner(confirmation))
            assertNull(awaitIdle(notices).service)
            assertNull(store.get())
            assertEquals(listOf(original, original.copy(owner = ownerA)), stopped)
        } finally { controller.close() }
    }

    @Test
    fun acceptedStopDuringOwnerValidationPreventsLateConfirmationCommit() {
        val original = SavedShell("legacy-id", "Saved shell")
        val store = AtomicReference<SavedShell?>(original)
        val notices = LinkedBlockingQueue<PublicationState>()
        val entered = CountDownLatch(1)
        val proceed = CountDownLatch(1)
        val validations = AtomicInteger()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, _ -> fail("Superseded confirmation must not publish") }, stop = { _, _ -> }, dispatch = { it() },
            captureOwner = { ownerA }, resolveLegacyOwner = { null },
            validateOwner = {
                if (validations.incrementAndGet() == 2) {
                    entered.countDown(); check(proceed.await(2, TimeUnit.SECONDS))
                }
            }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.requestOwnerConfirmation())
            val confirmation = checkNotNull(awaitIdle(notices).ownerConfirmation)
            assertTrue(controller.confirmOwner(confirmation))
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            assertTrue(controller.stopExposing())
            proceed.countDown()
            val done = awaitIdle(notices)
            assertTrue(done.needsOwnerConfirmation)
            assertEquals(original.copy(enabled = false), store.get())
            assertNull(store.get()?.owner)
            assertNull(done.ownerConfirmation)
        } finally { proceed.countDown(); controller.close() }
    }

    @Test
    fun failedStartupAccountValidationRetiresThePriorListenerBeforeForegroundRelease() {
        val original = SavedShell("same-id", "Saved shell", owner = ownerA)
        val store = AtomicReference<SavedShell?>(original)
        val notices = LinkedBlockingQueue<PublicationState>()
        val priorTicket = AtomicReference<Long>()
        val validations = AtomicInteger()
        val stopped = AtomicInteger()
        val released = AtomicInteger()
        val releaseCompleted = CountDownLatch(1)
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, ticket -> assertNull(priorTicket.get()); priorTicket.set(ticket) },
            stop = { service, ticket ->
                assertEquals(original, service)
                assertEquals(priorTicket.get(), ticket)
                stopped.incrementAndGet()
            }, dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { null },
            validateOwner = { if (validations.incrementAndGet() == 3) error("Provider account changed") },
            releaseHost = { assertEquals(1, stopped.get()); released.incrementAndGet(); releaseCompleted.countDown() }, retryDelaysMillis = emptyList(),
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.restore(true))
            assertTrue(awaitIdle(notices).ready)
            assertTrue(controller.expose("Renamed shell"))
            val failed = awaitIdle(notices)
            assertFalse(failed.ready)
            assertTrue(failed.error.orEmpty().startsWith("Provider account changed"))
            assertEquals(original.copy(name = "Renamed shell"), store.get())
            assertEquals(1, stopped.get())
            assertTrue(releaseCompleted.await(2, TimeUnit.SECONDS))
            assertEquals(1, released.get())
        } finally { controller.close() }
    }

    @Test
    fun providerReconciliationFailureAndRecoveryPreserveTheOwnedListener() {
        val saved = SavedShell("owned", "Shell", owner = ownerA)
        val notices = LinkedBlockingQueue<PublicationState>()
        val starts = AtomicInteger()
        val stops = AtomicInteger()
        val releases = AtomicInteger()
        val ticket = AtomicReference<Long>()
        val unavailable = java.util.concurrent.atomic.AtomicBoolean(true)
        val probes = AtomicInteger()
        val controller = ShellPublicationController(
            read = { saved }, save = { fail("Reconciliation must not rewrite saved intent") },
            publish = { _, value -> starts.incrementAndGet(); ticket.set(value) },
            stop = { _, _ -> stops.incrementAndGet() }, dispatch = { it() },
            captureOwner = { ownerA }, resolveLegacyOwner = { null }, validateOwner = {},
            releaseHost = { releases.incrementAndGet() }, retryDelaysMillis = emptyList(),
            reconciliationIntervalMillis = 10,
            reconcile = { service, value, current ->
                assertEquals(saved, service); assertEquals(ticket.get(), value); assertTrue(current())
                probes.incrementAndGet()
                if (unavailable.get()) error("Provider restarting")
            },
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.restore(true))
            assertTrue(awaitIdle(notices).ready)
            val failed = awaitState(notices) { !it.ready && it.error?.contains("Provider restarting") == true }
            assertFalse(failed.busy)
            assertFalse(controller.restore(true, fromHost = true))
            unavailable.set(false)
            assertTrue(awaitState(notices) { it.ready && it.error == null }.ready)
            assertEquals(1, starts.get())
            assertEquals(0, stops.get())
            assertEquals(0, releases.get())
            assertTrue(probes.get() >= 2)
        } finally { controller.close() }
    }

    @Test
    fun acceptedStopCancelsAnInFlightProbeWithoutResurrectingThePublication() {
        val saved = SavedShell("owned", "Shell", owner = ownerA)
        val store = AtomicReference<SavedShell?>(saved)
        val notices = LinkedBlockingQueue<PublicationState>()
        val entered = CountDownLatch(1)
        val continueProbe = CountDownLatch(1)
        val checkedStale = CountDownLatch(1)
        val starts = AtomicInteger()
        val stops = AtomicInteger()
        val controller = ShellPublicationController(
            read = { store.get() }, save = { store.set(it) },
            publish = { _, _ -> starts.incrementAndGet() }, stop = { _, _ -> stops.incrementAndGet() },
            dispatch = { it() }, captureOwner = { ownerA }, resolveLegacyOwner = { null }, validateOwner = {},
            retryDelaysMillis = emptyList(), reconciliationIntervalMillis = 10,
            reconcile = { _, _, current ->
                entered.countDown()
                check(continueProbe.await(2, TimeUnit.SECONDS))
                assertFalse(current())
                checkedStale.countDown()
                check(current()) { "superseded" }
            },
        )
        try {
            controller.observe { notices.put(it) }
            assertTrue(controller.restore(true))
            assertTrue(awaitIdle(notices).ready)
            assertTrue(entered.await(2, TimeUnit.SECONDS))
            assertTrue(controller.stopExposing())
            continueProbe.countDown()
            assertTrue(checkedStale.await(2, TimeUnit.SECONDS))
            val stopped = awaitIdle(notices)
            assertNull(stopped.service)
            assertFalse(stopped.ready)
            assertNull(store.get())
            assertEquals(1, starts.get())
            assertEquals(1, stops.get())
        } finally { continueProbe.countDown(); controller.close() }
    }

    private fun awaitState(notices: LinkedBlockingQueue<PublicationState>,
        predicate: (PublicationState) -> Boolean): PublicationState {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        while (System.nanoTime() < deadline) {
            val state = notices.poll(1, TimeUnit.SECONDS) ?: continue
            if (predicate(state)) return state
        }
        error("Expected publication state was not delivered")
    }

    private val ownerA = ShellOwner("a".repeat(64), "1".repeat(64))
    private val ownerB = ShellOwner("b".repeat(64), "2".repeat(64))

    private fun awaitIdle(notices: LinkedBlockingQueue<PublicationState>): PublicationState {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        var sawBusy = false
        while (System.nanoTime() < deadline) {
            val state = notices.poll(1, TimeUnit.SECONDS) ?: continue
            if (state.busy) sawBusy = true
            else if (sawBusy) return state
        }
        error("Publication did not finish")
    }
}
