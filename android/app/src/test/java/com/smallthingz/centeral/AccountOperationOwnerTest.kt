package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger

class AccountOperationOwnerTest {
    private fun awaitState(owner: AccountOperationOwner<String>, predicate: (AccountOperationState<String>) -> Boolean) {
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(3)
        while (!predicate(owner.snapshot()) && System.nanoTime() < deadline) Thread.sleep(1)
        assertTrue("Account state did not settle: ${owner.snapshot()}", predicate(owner.snapshot()))
    }

    @Test
    fun onboardingCallbacksProtectAcceptedDraftsAcrossQueuedDeliveryAndDisposal() {
        for (operation in listOf(AccountOperation.Restore, AccountOperation.Join)) {
            val deliveries = LinkedBlockingQueue<() -> Unit>()
            val store = androidx.lifecycle.ViewModelStore()
            val drafts = onboardingDrafts(object : androidx.lifecycle.ViewModelStoreOwner {
                override val viewModelStore = store
            })
            val owner = AccountOperationOwner(
                bootstrap = { "" },
                signedOut = "",
                dispatch = { deliveries.put(it) },
            )
            val seen = CopyOnWriteArrayList<AccountOperationState<String>>()
            val entered = CountDownLatch(1)
            val release = CountDownLatch(1)
            val bootstrapEntered = CountDownLatch(1)
            val bootstrapRelease = CountDownLatch(1)
            val inputs = CopyOnWriteArrayList<String>()
            val subscription = owner.subscribe {
                drafts.observeAccount(it.identity?.isNotEmpty(), it.identity)
                seen.add(it)
            }
            fun deliver() {
                while (true) (deliveries.poll() ?: break).invoke()
            }
            fun openDraft() {
                if (operation == AccountOperation.Restore) drafts.openRestore() else drafts.openJoin()
            }
            fun edit(value: String) {
                if (operation == AccountOperation.Restore) drafts.editRecoveryKey(value)
                else drafts.editInvite(value, fromScanner = true)
            }
            fun value() = if (operation == AccountOperation.Restore) drafts.recoveryKey else drafts.invite
            fun dismiss() {
                if (operation == AccountOperation.Restore) drafts.closeRestore() else drafts.closeJoin()
            }
            try {
                awaitState(owner) { it.identity == "" && it.operation == null }
                deliver()
                openDraft()
                val original = if (operation == AccountOperation.Restore) "1".repeat(64) else "fixture original invite"
                edit(original)
                val launchGeneration = seen.last().accountGeneration
                val old = OnboardingCallbacks(owner, "", launchGeneration)
                assertTrue(old.acceptsResult(launchGeneration))
                assertFalse(old.acceptsResult(null))
                assertTrue(old.controls().draftEnabled)
                assertTrue(old.controls().submitEnabled)
                var scannerLaunches = 0
                var manualRequests = 0
                val queuedEdit = { if (old.controls().draftEnabled) edit("queued replacement") }
                val queuedDismiss = { if (old.controls().draftEnabled) dismiss() }
                val queuedScan = { if (old.controls().draftEnabled) scannerLaunches++ }
                val queuedScannerResult = { if (old.controls().draftEnabled) edit("queued scanner result") }
                val queuedManual = {
                    if (old.controls().draftEnabled) {
                        manualRequests++
                        edit("")
                    }
                }
                val queuedSubmit = {
                    if (old.controls().submitEnabled) owner.submit(operation) {
                        error("A stale callback must not submit another account operation")
                    } else false
                }
                fun runOldCallbacks() {
                    queuedEdit()
                    queuedDismiss()
                    queuedScan()
                    queuedScannerResult()
                    queuedManual()
                    assertFalse(queuedSubmit())
                }

                val accepted = value()
                assertTrue(if (old.controls().submitEnabled) owner.submit(operation) {
                    inputs.add(accepted)
                    entered.countDown()
                    check(release.await(5, TimeUnit.SECONDS))
                    throw IllegalStateException("fixture account failure")
                } else false)
                assertTrue(entered.await(5, TimeUnit.SECONDS))
                // Admission is synchronous; the rendered observer still says idle.
                assertNull(seen.last().operation)
                assertEquals(operation, owner.snapshot().operation)
                runOldCallbacks()
                assertEquals(original, value())
                assertEquals(0, scannerLaunches)
                assertEquals(0, manualRequests)
                if (operation == AccountOperation.Restore) assertTrue(drafts.restoreOpen)
                assertEquals(listOf(original), inputs.toList())

                release.countDown()
                awaitState(owner) { it.operation == null && it.error == "fixture account failure" }
                // Failed completion must not reactivate a callback from before admission.
                runOldCallbacks()
                assertEquals(original, value())
                deliver()
                val retry = OnboardingCallbacks(owner, "", seen.last().accountGeneration)
                assertTrue(retry.controls().draftEnabled)
                assertTrue(retry.controls().submitEnabled)
                // ActivityResult uses the latest callback after rebinding. Its
                // pre-Join/Restore launch ticket must still reject this late result.
                assertFalse(retry.acceptsResult(launchGeneration))
                if (retry.acceptsResult(launchGeneration)) edit("late scanner result")
                assertEquals(original, value())
                val disposed = OnboardingCallbacks(owner, "", seen.last().accountGeneration)
                disposed.close()
                val disposedEdit = { if (disposed.controls().draftEnabled) edit("disposed replacement") }
                val disposedDismiss = { if (disposed.controls().draftEnabled) dismiss() }
                disposedEdit()
                disposedDismiss()
                assertFalse(disposed.controls().submitEnabled)
                assertFalse(disposed.acceptsResult(seen.last().accountGeneration))
                assertEquals(original, value())

                // A recreated live scope keeps the draft, including a scanner result
                // delivered during the same account's lifecycle Bootstrap.
                assertTrue(owner.submit(AccountOperation.Bootstrap) {
                    bootstrapEntered.countDown()
                    check(bootstrapRelease.await(5, TimeUnit.SECONDS))
                    ""
                })
                assertTrue(bootstrapEntered.await(5, TimeUnit.SECONDS))
                assertTrue(retry.controls().draftEnabled)
                assertFalse(retry.controls().submitEnabled)
                val replacement = if (operation == AccountOperation.Restore) "2".repeat(64) else "fixture retry invite"
                val currentLaunchGeneration = owner.snapshot().accountGeneration
                val recreated = OnboardingCallbacks(owner, "", currentLaunchGeneration)
                assertTrue(recreated.acceptsResult(currentLaunchGeneration))
                assertFalse(recreated.acceptsResult(null))
                if (recreated.acceptsResult(currentLaunchGeneration)) edit(replacement)
                recreated.close()
                assertFalse(recreated.acceptsResult(currentLaunchGeneration))
                disposedEdit()
                disposedDismiss()
                assertEquals(replacement, value())
                bootstrapRelease.countDown()
                awaitState(owner) { it.operation == null }
                deliver()
                assertTrue(retry.controls().submitEnabled)

                val retried = value()
                assertTrue(if (retry.controls().submitEnabled) owner.submit(operation) {
                    inputs.add(retried)
                    "account"
                } else false)
                awaitState(owner) { it.operation == null && it.identity == "account" }
                runOldCallbacks()
                assertFalse(retry.controls().draftEnabled)
                assertFalse(retry.controls().submitEnabled)
                assertEquals(replacement, value())
                deliver()
                assertFalse(drafts.restoreOpen)
                assertEquals("", drafts.recoveryKey)
                assertEquals("", drafts.invite)
                assertFalse(drafts.scanned)
                assertEquals(listOf(original, replacement), inputs.toList())

                // Returning to the same signed-out identity is still a newer generation.
                assertTrue(owner.submit(AccountOperation.Logout) { "" })
                awaitState(owner) { it.operation == null && it.identity == "" }
                deliver()
                openDraft()
                edit(original)
                runOldCallbacks()
                disposedEdit()
                disposedDismiss()
                assertEquals(original, value())
                assertFalse(retry.controls().draftEnabled)
                val latest = OnboardingCallbacks(owner, "", seen.last().accountGeneration)
                assertTrue(latest.controls().draftEnabled)
                assertFalse(latest.acceptsResult(launchGeneration))
                if (latest.controls().draftEnabled) dismiss()
                assertEquals("", value())
                latest.close()
                assertFalse(latest.controls().draftEnabled)
                old.close()
                retry.close()
            } finally {
                release.countDown()
                bootstrapRelease.countDown()
                subscription.close()
                owner.close()
                store.clear()
            }
        }
    }

    @Test
    fun onboardingDraftsSurviveRecreationWithoutRepeatingAnAcceptedRestore() {
        val store = androidx.lifecycle.ViewModelStore()
        fun activityOwner() = object : androidx.lifecycle.ViewModelStoreOwner {
            override val viewModelStore = store
        }
        val drafts = onboardingDrafts(activityOwner())
        val entered = CountDownLatch(1)
        val release = CountDownLatch(1)
        val attempts = AtomicInteger()
        val account = AccountOperationOwner(
            bootstrap = { "" },
            signedOut = "",
            dispatch = { it() },
        )
        val subscription = account.subscribe { state ->
            drafts.observeAccount(state.identity?.isNotEmpty(), state.identity)
        }
        try {
            awaitState(account) { it.identity == "" && it.operation == null }
            drafts.openRestore()
            drafts.editRecoveryKey("1".repeat(64))
            assertTrue(account.submit(AccountOperation.Restore) {
                attempts.incrementAndGet()
                entered.countDown()
                check(release.await(3, TimeUnit.SECONDS))
                throw IllegalStateException("fixture restore failure")
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            val recreated = onboardingDrafts(activityOwner())
            assertSame(drafts, recreated)
            recreated.observeAccount(null, null)
            recreated.observeAccount(false, "")
            assertTrue(recreated.restoreOpen)
            assertEquals("1".repeat(64), recreated.recoveryKey)
            assertEquals(1, attempts.get())
            release.countDown()
            awaitState(account) { it.operation == null && it.error == "fixture restore failure" }
            assertTrue(recreated.restoreOpen)
            assertEquals("1".repeat(64), recreated.recoveryKey)
            assertEquals(1, attempts.get())

            recreated.openJoin()
            recreated.editInvite("fixture pairing payload", fromScanner = true)
            val anotherActivity = onboardingDrafts(activityOwner())
            assertSame(recreated, anotherActivity)
            assertEquals("fixture pairing payload", anotherActivity.invite)
            assertTrue(anotherActivity.scanned)
            assertFalse(anotherActivity.restoreOpen)
            assertEquals("", anotherActivity.recoveryKey)

            val freshStore = androidx.lifecycle.ViewModelStore()
            try {
                val fresh = onboardingDrafts(object : androidx.lifecycle.ViewModelStoreOwner {
                    override val viewModelStore = freshStore
                })
                assertNotSame(drafts, fresh)
                assertFalse(fresh.restoreOpen)
                assertEquals("", fresh.recoveryKey)
                assertEquals("", fresh.invite)
                assertFalse(fresh.scanned)
            } finally { freshStore.clear() }
        } finally {
            release.countDown()
            subscription.close()
            account.close()
            store.clear()
        }
    }

    @Test
    fun onboardingDraftsClearOnlyAtCloseAccountTransitionOrFinalDisposal() {
        val store = androidx.lifecycle.ViewModelStore()
        val drafts = onboardingDrafts(object : androidx.lifecycle.ViewModelStoreOwner {
            override val viewModelStore = store
        })
        try {
            drafts.observeAccount(false, "")
            drafts.openRestore()
            drafts.editRecoveryKey("2".repeat(64))
            drafts.observeAccount(null, null)
            drafts.observeAccount(false, "")
            assertEquals("2".repeat(64), drafts.recoveryKey)
            drafts.closeRestore()
            assertFalse(drafts.restoreOpen)
            assertEquals("", drafts.recoveryKey)
            drafts.openJoin()
            drafts.editInvite("fixture manual code")
            drafts.closeJoin()
            assertEquals("", drafts.invite)
            assertFalse(drafts.scanned)

            drafts.openRestore()
            drafts.editRecoveryKey("3".repeat(64))
            drafts.observeAccount(true, "account-a")
            assertFalse(drafts.restoreOpen)
            assertEquals("", drafts.recoveryKey)
            drafts.observeAccount(false, "")
            drafts.openJoin()
            drafts.editInvite("fixture scanned payload", fromScanner = true)
            drafts.observeAccount(false, "")
            assertEquals("fixture scanned payload", drafts.invite)
            drafts.observeAccount(true, "account-b")
            assertEquals("", drafts.invite)
            assertFalse(drafts.scanned)

            drafts.observeAccount(false, "")
            drafts.openRestore()
            drafts.editRecoveryKey("4".repeat(64))
            store.clear()
            assertFalse(drafts.restoreOpen)
            assertEquals("", drafts.recoveryKey)
            assertEquals("", drafts.invite)
            // A callback holding the disposed owner cannot repopulate secrets.
            drafts.openRestore()
            drafts.editRecoveryKey("5".repeat(64))
            drafts.editInvite("late fixture result", fromScanner = true)
            assertFalse(drafts.restoreOpen)
            assertEquals("", drafts.recoveryKey)
            assertEquals("", drafts.invite)
            assertFalse(drafts.scanned)
        } finally { store.clear() }
    }

    @Test
    fun scannedInviteCanSwitchToManualAndSubmitOnlyItsReplacementAfterRecreation() {
        val store = androidx.lifecycle.ViewModelStore()
        fun activityOwner() = object : androidx.lifecycle.ViewModelStoreOwner {
            override val viewModelStore = store
        }
        val drafts = onboardingDrafts(activityOwner())
        val submitted = LinkedBlockingQueue<String>()
        val account = AccountOperationOwner(
            bootstrap = { "" },
            signedOut = "",
            dispatch = { it() },
        )
        val subscription = account.subscribe { state ->
            drafts.observeAccount(state.identity?.isNotEmpty(), state.identity)
        }
        try {
            awaitState(account) { it.identity == "" && it.operation == null }
            drafts.openJoin()
            drafts.editInvite("fixture scanned payload", fromScanner = true)
            val recreated = onboardingDrafts(activityOwner())
            assertSame(drafts, recreated)
            assertTrue(recreated.scanned)

            // The explicit manual-entry action clears the scanned payload before editing.
            recreated.editInvite("")
            assertFalse(recreated.scanned)
            assertEquals("", recreated.invite)
            val manualCode = "CNT-1111-2222-3333-4444-5555"
            recreated.editInvite(manualCode)
            val afterAnotherRecreation = onboardingDrafts(activityOwner())
            val replacement = afterAnotherRecreation.invite
            assertTrue(account.submit(AccountOperation.Join) {
                submitted.add(replacement)
                throw IllegalStateException("fixture join failure")
            })
            awaitState(account) { it.operation == null && it.error == "fixture join failure" }
            assertEquals(manualCode, submitted.poll())
            assertNull(submitted.poll())
            assertEquals(manualCode, afterAnotherRecreation.invite)
            assertFalse(afterAnotherRecreation.scanned)

            // A failed attempt preserves only the replacement; Cancel discards it.
            afterAnotherRecreation.closeJoin()
            assertEquals("", afterAnotherRecreation.invite)
            assertFalse(afterAnotherRecreation.scanned)
        } finally {
            subscription.close()
            account.close()
            store.clear()
        }
    }

    @Test
    fun cameraRecoveryUsesSettingsOnlyWhenNeededAndReportsNavigationFailure() {
        var granted = false
        var scans = 0
        var settings = 0
        var failSettings = false
        var failScanner = false
        fun open(required: Boolean): String? = launchCameraRecovery(
            settingsRequired = required,
            hasPermission = { granted },
            launchScanner = {
                if (failScanner) throw IllegalStateException("scanner unavailable")
                scans++
            },
            launchSettings = {
                if (failSettings) throw IllegalStateException("settings unavailable")
                settings++
            },
        )
        // An ordinary first request still goes through the scanner's permission contract.
        assertNull(open(false))
        assertEquals(1, scans)
        assertEquals(0, settings)
        // A denied request with no rationale takes the explicit settings route, without a scan.
        assertNull(open(true))
        assertEquals(1, scans)
        assertEquals(1, settings)
        failSettings = true
        assertEquals(
            "Camera settings could not be opened. Enter the pairing code or try again.",
            open(true),
        )
        assertEquals(1, scans)
        assertEquals(1, settings)
        // Permission may change while Settings is open; a fresh check makes Scan usable.
        granted = true
        assertNull(open(true))
        assertEquals(2, scans)
        assertEquals(1, settings)
        failScanner = true
        assertEquals(
            "The QR scanner could not be opened. Enter the pairing code or try again.",
            open(true),
        )
        assertEquals(2, scans)
    }

    @Test
    fun appearanceChoiceLoadsThroughAFreshPreferenceOwner() {
        var stored: String? = null
        fun fresh() = ThemePreference(read = { stored }, write = { stored = it })
        assertEquals(ThemeMode.System, fresh().load())
        fresh().save(ThemeMode.Dark)
        assertEquals("Dark", stored)
        assertEquals(ThemeMode.Dark, fresh().load())
        fresh().save(ThemeMode.Light)
        assertEquals(ThemeMode.Light, fresh().load())
        stored = "unknown-future-mode"
        assertEquals(ThemeMode.System, fresh().load())
    }

    @Test
    fun recoveryClipboardExpiryKeepsOwnershipAndRetriesWhenReadable() {
        class Fixture {
            var time = 0L
            var tokenSequence = 0
            var clipboardToken: String? = null
            var clipboardDigest: ByteArray? = null
            var unavailable = false
            var failRead = false
            var failClear = false
            var reads = 0
            var clears = 0
            var afterRead: (() -> Unit)? = null
            val callbacks = mutableListOf<() -> Unit>()
            val activity = Any()
            val owner = RecoveryClipboardExpiry(
                now = { time },
                newToken = { "copy-" + ++tokenSequence },
                schedule = { _, action -> callbacks += action },
                read = { token ->
                    reads++
                    if (failRead) throw IllegalStateException("unavailable read")
                    val result = when {
                        unavailable -> RecoveryClipboardRead.Unavailable
                        clipboardToken != token -> RecoveryClipboardRead.Foreign
                        clipboardDigest == null -> RecoveryClipboardRead.Foreign
                        else -> RecoveryClipboardRead.OwnedDigest(clipboardDigest!!.copyOf())
                    }
                    afterRead?.also { afterRead = null }?.invoke()
                    result
                },
                clear = {
                    if (failClear) throw IllegalStateException("unavailable clear")
                    clears++
                    clipboardToken = null
                    clipboardDigest = null
                },
            )
            init { owner.activate(activity, true) }
            fun copy(digest: ByteArray, failPublish: Boolean = false): Boolean =
                owner.copy(digest) { token ->
                    if (failPublish) throw IllegalStateException("publish rejected")
                    clipboardToken = token
                    clipboardDigest = digest.copyOf()
                }
            fun focus() = owner.focusChanged(activity, true)
        }
        val digest = ByteArray(32) { 7 }
        val other = ByteArray(32) { 9 }
        run {
            val f = Fixture()
            assertTrue(f.copy(digest))
            f.time = 30_000
            assertTrue(f.copy(digest))
            f.time = 60_000
            f.callbacks[0]()
            assertEquals(0, f.reads)
            assertEquals(0, f.clears)
            f.focus()
            assertEquals(0, f.reads)
            f.time = 90_000
            f.callbacks[1]()
            assertEquals(1, f.clears)
            f.focus()
            f.callbacks[0]()
            assertEquals(1, f.reads)
            assertEquals(1, f.clears)
        }
        run {
            val f = Fixture()
            assertTrue(f.copy(digest))
            val originalToken = f.clipboardToken
            f.time = 30_000
            assertFalse(f.copy(other, failPublish = true))
            assertEquals(originalToken, f.clipboardToken)
            assertEquals(1, f.callbacks.size)
            f.time = 60_000
            f.callbacks.single()()
            assertEquals(1, f.clears)
        }
        run {
            val f = Fixture()
            assertTrue(f.copy(digest))
            f.owner.focusChanged(f.activity, false)
            f.unavailable = true
            f.time = 60_000
            f.callbacks.single()()
            assertEquals(1, f.reads)
            assertEquals(0, f.clears)
            f.focus()
            assertEquals(0, f.clears)
            f.unavailable = false
            f.failRead = true
            f.focus()
            assertEquals(0, f.clears)
            f.failRead = false
            f.failClear = true
            f.focus()
            assertEquals(0, f.clears)
            f.failClear = false
            f.focus()
            assertEquals(1, f.clears)
            f.focus()
            assertEquals(1, f.clears)
        }
        run {
            val f = Fixture()
            assertTrue(f.copy(digest))
            f.owner.focusChanged(f.activity, false)
            f.time = 60_000
            // An app-owned dialog may retain clipboard access after the Activity loses focus.
            f.callbacks.single()()
            assertEquals(1, f.reads)
            assertEquals(1, f.clears)
        }
        for (foreignToken in listOf<String?>(null, "foreign")) {
            val f = Fixture()
            assertTrue(f.copy(digest))
            f.clipboardToken = foreignToken
            f.time = 60_000
            f.callbacks.single()()
            assertEquals(0, f.clears)
            val reads = f.reads
            f.focus()
            assertEquals(reads, f.reads)
        }
        run {
            val f = Fixture()
            assertTrue(f.copy(digest))
            f.clipboardDigest = other
            f.time = 60_000
            f.callbacks.single()()
            assertEquals(0, f.clears)
            val reads = f.reads
            f.focus()
            assertEquals(reads, f.reads)
        }
        run {
            val f = Fixture()
            assertTrue(f.copy(digest))
            val replacementActivity = Any()
            f.time = 20_000
            f.owner.activate(replacementActivity, false)
            f.owner.deactivate(f.activity)
            f.unavailable = true
            f.time = 60_000
            f.callbacks.single()()
            assertEquals(1, f.reads)
            assertEquals(0, f.clears)
            f.unavailable = false
            f.owner.focusChanged(replacementActivity, true)
            assertEquals(1, f.clears)
            val freshProcess = Fixture()
            freshProcess.clipboardToken = "prior-process-copy"
            freshProcess.clipboardDigest = digest.copyOf()
            freshProcess.time = 90_000
            freshProcess.focus()
            assertEquals(0, freshProcess.reads)
            assertEquals(0, freshProcess.clears)
        }
        run {
            val f = Fixture()
            assertTrue(f.copy(digest))
            f.time = 60_000
            f.afterRead = { assertTrue(f.copy(digest)) }
            f.callbacks[0]()
            assertEquals(0, f.clears)
            assertEquals("copy-2", f.clipboardToken)
            f.time = 120_000
            f.callbacks[1]()
            assertEquals(1, f.clears)
        }
    }

    @Test
    fun replacementActivityObservesPendingJoinAndItsCompletion() {
        val bootstrapCalls = AtomicInteger()
        val owner = AccountOperationOwner(
            bootstrap = { bootstrapCalls.incrementAndGet(); "signed-out" },
            signedOut = "signed-out",
            dispatch = { it() },
        )
        val first = CopyOnWriteArrayList<AccountOperationState<String>>()
        val second = CopyOnWriteArrayList<AccountOperationState<String>>()
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        try {
            val firstBinding = owner.subscribe { first.add(it) }
            awaitState(owner) { it.identity == "signed-out" && it.operation == null }
            assertTrue(owner.submit(AccountOperation.Join) {
                entered.countDown()
                check(unblock.await(3, TimeUnit.SECONDS))
                "joined"
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            firstBinding.close()
            val oldCount = first.size
            val secondBinding = owner.subscribe { second.add(it) }
            assertEquals(AccountOperation.Join, second.last().operation)
            assertFalse(owner.submit(AccountOperation.Create) { fail("Conflicting account creation"); "created" })
            assertFalse(owner.reconcile())
            assertEquals(1, bootstrapCalls.get())
            unblock.countDown()
            awaitState(owner) { it.identity == "joined" && it.operation == null }
            assertEquals("joined", second.last().identity)
            assertEquals(oldCount, first.size)
            secondBinding.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun joinFailureWhileUnboundSurvivesRebindAndReconciliation() {
        val owner = AccountOperationOwner(bootstrap = { "signed-out" }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        try {
            val binding = owner.subscribe {}
            awaitState(owner) { it.identity == "signed-out" && it.operation == null }
            assertTrue(owner.submit(AccountOperation.Join) {
                entered.countDown()
                check(unblock.await(3, TimeUnit.SECONDS))
                error("Pairing was declined")
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            binding.close()
            unblock.countDown()
            awaitState(owner) { it.operation == null && it.error == "Pairing was declined" }
            val replacement = CopyOnWriteArrayList<AccountOperationState<String>>()
            val newBinding = owner.subscribe { replacement.add(it) }
            awaitState(owner) { it.operation == null }
            assertEquals("Pairing was declined", owner.snapshot().error)
            assertEquals("signed-out", owner.snapshot().identity)
            assertTrue(replacement.any { it.error == "Pairing was declined" })
            owner.clearError()
            assertNull(owner.snapshot().error)
            newBinding.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun disposedActivityDoesNotReceiveAlreadyQueuedCallbacks() {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        val owner = AccountOperationOwner(bootstrap = { "signed-out" }, signedOut = "signed-out", dispatch = { callbacks.put(it) })
        var obsoleteCallbacks = 0
        try {
            val binding = owner.subscribe { obsoleteCallbacks++ }
            awaitState(owner) { it.identity == "signed-out" && it.operation == null }
            binding.close()
            while (true) (callbacks.poll() ?: break).invoke()
            assertEquals(0, obsoleteCallbacks)
            assertTrue(owner.submit(AccountOperation.Join) { "joined" })
            awaitState(owner) { it.identity == "joined" && it.operation == null }
            while (true) (callbacks.poll() ?: break).invoke()
            assertEquals(0, obsoleteCallbacks)
        } finally { owner.close() }
    }

    @Test
    fun bootstrapCannotOverlapAnAcceptedMutationOrDuplicateBootstrap() {
        val calls = AtomicInteger()
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val owner = AccountOperationOwner(
            bootstrap = { calls.incrementAndGet(); entered.countDown(); check(unblock.await(3, TimeUnit.SECONDS)); "signed-out" },
            signedOut = "signed-out",
            dispatch = { it() },
        )
        try {
            val first = owner.subscribe {}
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            val replacement = owner.subscribe {}
            assertFalse(owner.submit(AccountOperation.Join) { fail("Bootstrap overlap"); "joined" })
            assertEquals(1, calls.get())
            unblock.countDown()
            awaitState(owner) { it.operation == null && it.identity == "signed-out" }
            first.close()
            replacement.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun failedBootstrapClearsAfterSuccessfulLifecycleRebind() {
        val calls = AtomicInteger()
        val owner = AccountOperationOwner(
            bootstrap = {
                if (calls.incrementAndGet() == 1) error("Provider startup failed")
                "authenticated"
            },
            signedOut = "signed-out",
            dispatch = { it() },
        )
        try {
            val first = owner.subscribe {}
            awaitState(owner) { it.operation == null && it.error == "Provider startup failed" }
            assertEquals("signed-out", owner.snapshot().identity)
            val failedRevision = owner.snapshot().revision
            first.close()
            val replacement = owner.subscribe {}
            awaitState(owner) { it.revision > failedRevision && it.operation == null }
            assertEquals(2, calls.get())
            assertEquals("authenticated", owner.snapshot().identity)
            assertNull(owner.snapshot().error)
            replacement.close()
        } finally { owner.close() }
    }

    @Test
    fun bootstrapFailureAndRecoveryPreserveUnrelatedAccountError() {
        val calls = AtomicInteger()
        val accountFailure = "Pairing was declined\nRequest a new invitation"
        val owner = AccountOperationOwner(
            bootstrap = {
                when (calls.incrementAndGet()) {
                    2 -> error("Provider startup failed")
                    3 -> error(accountFailure)
                }
                "signed-out"
            },
            signedOut = "signed-out",
            dispatch = { it() },
        )
        try {
            val first = owner.subscribe {}
            awaitState(owner) { it.identity == "signed-out" && it.operation == null }
            assertTrue(owner.submit(AccountOperation.Join) { error(accountFailure) })
            awaitState(owner) { it.operation == null && it.error == accountFailure }
            first.close()
            val replacement = owner.subscribe {}
            awaitState(owner) { it.operation == null }
            assertEquals("$accountFailure\nProvider startup failed", owner.snapshot().error)
            assertTrue(owner.reconcile())
            awaitState(owner) { it.operation == null }
            assertEquals(accountFailure, owner.snapshot().error)
            assertTrue(owner.reconcile())
            awaitState(owner) { it.operation == null }
            assertEquals(4, calls.get())
            assertEquals(accountFailure, owner.snapshot().error)
            owner.clearError()
            assertNull(owner.snapshot().error)
            replacement.close()
        } finally { owner.close() }
    }

    @Test
    fun dismissDuringBootstrapDoesNotRestoreEarlierAccountFailure() {
        val calls = AtomicInteger()
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val owner = AccountOperationOwner(
            bootstrap = {
                if (calls.incrementAndGet() == 2) {
                    entered.countDown()
                    check(unblock.await(3, TimeUnit.SECONDS))
                    error("Provider startup failed")
                }
                "signed-out"
            },
            signedOut = "signed-out",
            dispatch = { it() },
        )
        try {
            val binding = owner.subscribe {}
            awaitState(owner) { it.identity == "signed-out" && it.operation == null }
            assertTrue(owner.submit(AccountOperation.Join) { error("Pairing was declined") })
            awaitState(owner) { it.operation == null && it.error == "Pairing was declined" }
            assertTrue(owner.reconcile())
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            owner.clearError()
            assertEquals(AccountOperation.Bootstrap, owner.snapshot().operation)
            assertNull(owner.snapshot().error)
            unblock.countDown()
            awaitState(owner) { it.operation == null }
            assertEquals("Provider startup failed", owner.snapshot().error)
            assertTrue(owner.reconcile())
            awaitState(owner) { it.operation == null }
            assertNull(owner.snapshot().error)
            binding.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun accountReadRunsOffCallerAndCanRetryWithoutChangingOwnerErrors() = runBlocking {
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { it() })
        val caller = Thread.currentThread()
        try {
            owner.subscribe {}
            awaitState(owner) { it.operation == null && it.identity == "account" }
            assertTrue(owner.submit(AccountOperation.Join) { error("Unrelated account warning") })
            awaitState(owner) { it.operation == null && it.error == "Unrelated account warning" }
            val before = owner.snapshot()
            val failure = owner.readIfCurrent("account") {
                assertNotSame(caller, Thread.currentThread())
                error("Recovery storage unavailable")
            }
            assertEquals("Recovery storage unavailable", failure?.exceptionOrNull()?.message)
            assertEquals(before, owner.snapshot())
            val recovered = owner.readIfCurrent("account") {
                assertNotSame(caller, Thread.currentThread())
                "test-only-key"
            }
            assertEquals("test-only-key", recovered?.getOrThrow())
            assertEquals(before, owner.snapshot())
        } finally { owner.close() }
    }

    @Test
    fun accountReadRejectsBusyMismatchedAndRejoinedAccounts() = runBlocking {
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val logoutEntered = CountDownLatch(1)
        val finishLogout = CountDownLatch(1)
        try {
            owner.subscribe {}
            awaitState(owner) { it.operation == null && it.identity == "account" }
            val originalRevision = owner.snapshot().revision
            val pending = async(start = CoroutineStart.UNDISPATCHED) {
                owner.readIfCurrent("account") {
                    entered.countDown()
                    check(unblock.await(3, TimeUnit.SECONDS))
                    "obsolete-test-key"
                }
            }
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            assertTrue(owner.submit(AccountOperation.Logout) {
                logoutEntered.countDown()
                check(finishLogout.await(3, TimeUnit.SECONDS))
                "signed-out"
            })
            assertTrue(logoutEntered.await(3, TimeUnit.SECONDS))
            assertNull(owner.readIfCurrent("account") { error("Busy account read must not run") })
            finishLogout.countDown()
            awaitState(owner) { it.operation == null && it.identity == "signed-out" }
            assertTrue(owner.submit(AccountOperation.Restore) { "account" })
            awaitState(owner) { it.operation == null && it.identity == "account" && it.revision > originalRevision }
            unblock.countDown()
            assertNull(withTimeout(3_000) { pending.await() })
            assertNull(owner.readIfCurrent("outgoing-dashboard") { error("Wrong account read must not run") })
        } finally {
            unblock.countDown()
            finishLogout.countDown()
            owner.close()
        }
    }

    @Test
    fun cancelledAccountReadNeverPublishesItsLateValue() = runBlocking {
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val published = AtomicBoolean(false)
        try {
            owner.subscribe {}
            awaitState(owner) { it.operation == null && it.identity == "account" }
            val pending = async(start = CoroutineStart.UNDISPATCHED) {
                val result = owner.readIfCurrent("account") {
                    entered.countDown()
                    check(unblock.await(3, TimeUnit.SECONDS))
                    "late-test-key"
                }
                if (result?.isSuccess == true) published.set(true)
            }
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            pending.cancel()
            unblock.countDown()
            withTimeout(3_000) { pending.cancelAndJoin() }
            assertTrue(pending.isCancelled)
            assertFalse(published.get())
            assertEquals("account", owner.snapshot().identity)
            assertNull(owner.snapshot().error)
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun accountReadAdmissionCancelsWaitersAndRechecksRevision() = runBlocking {
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val finished = AtomicBoolean(false)
        val published = AtomicBoolean(false)
        val cancelledEntered = AtomicBoolean(false)
        val latestEntered = AtomicBoolean(false)
        val nextEntered = CountDownLatch(1)
        val finishNext = CountDownLatch(1)
        val staleEntered = AtomicBoolean(false)
        try {
            owner.subscribe {}
            awaitState(owner) { it.operation == null && it.identity == "account" }
            val before = owner.snapshot()
            val token = Any()
            owner.attachDashboardUi(token, "account", before.accountGeneration)
            val old = async(start = CoroutineStart.UNDISPATCHED) {
                val result = owner.readIfCurrent("account") {
                    entered.countDown()
                    try {
                        check(unblock.await(3, TimeUnit.SECONDS))
                        "obsolete-value"
                    } finally {
                        finished.set(true)
                    }
                }
                if (result != null) published.set(true)
            }
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            old.cancel()
            // Cancellation does not pretend that an already-entered JNI call has finished.
            assertFalse(old.isCompleted)
            assertFalse(finished.get())
            val cancelled = async(start = CoroutineStart.UNDISPATCHED) {
                owner.readIfCurrent("account") {
                    cancelledEntered.set(true)
                    "must-not-enter"
                }
            }
            withTimeout(3_000) { cancelled.cancelAndJoin() }
            assertTrue(cancelled.isCancelled)
            assertFalse(cancelledEntered.get())
            // The first reader still holds admission. The transfer barrier can close
            // before the account owner publishes any new revision.
            val transferReady = AtomicBoolean(true)
            val exportEntries = AtomicInteger()
            val queuedExport = async(start = CoroutineStart.UNDISPATCHED) {
                owner.readExportIfCurrent("account", token, before, transferReady::get) {
                    exportEntries.incrementAndGet()
                    "fixture"
                }
            }
            assertFalse(queuedExport.isCompleted)
            transferReady.set(false)
            val latest = async(start = CoroutineStart.UNDISPATCHED) {
                owner.readIfCurrent("account") {
                    latestEntered.set(true)
                    check(finished.get()) { "A fresh read overlapped the cancelled native call" }
                    "fresh-value"
                }
            }
            unblock.countDown()
            withTimeout(3_000) { old.cancelAndJoin() }
            assertTrue(old.isCancelled)
            assertTrue(finished.get())
            assertFalse(published.get())
            assertEquals("fresh-value", withTimeout(3_000) { latest.await() }?.getOrThrow())
            assertTrue(latestEntered.get())
            assertFalse(cancelledEntered.get())
            assertNull(withTimeout(3_000) { queuedExport.await() })
            assertEquals(0, exportEntries.get())
            assertSame(before, owner.snapshot())
            transferReady.set(true)
            assertEquals("fixture", owner.readExportIfCurrent("account", token, before, transferReady::get) {
                exportEntries.incrementAndGet()
                "fixture"
            }?.getOrThrow())
            assertEquals(1, exportEntries.get())
            assertEquals(before, owner.snapshot())

            val held = async(start = CoroutineStart.UNDISPATCHED) {
                owner.readIfCurrent("account") {
                    nextEntered.countDown()
                    check(finishNext.await(3, TimeUnit.SECONDS))
                    "old-revision"
                }
            }
            assertTrue(nextEntered.await(3, TimeUnit.SECONDS))
            val stale = async(start = CoroutineStart.UNDISPATCHED) {
                owner.readIfCurrent("account", requireDashboardIdle = true) {
                    staleEntered.set(true)
                    "must-not-read-a-later-revision"
                }
            }
            // Identity remains equal: admission must re-check the original revision too.
            val revision = owner.snapshot().revision
            owner.clearError()
            assertTrue(owner.snapshot().revision > revision)
            finishNext.countDown()
            assertNull(withTimeout(3_000) { held.await() })
            assertNull(withTimeout(3_000) { stale.await() })
            assertFalse(staleEntered.get())
            assertNull(owner.readExportIfCurrent("account", token, before, transferReady::get) {
                exportEntries.incrementAndGet()
                "stale"
            })
            assertEquals(1, exportEntries.get())
            assertEquals("current-revision", owner.readIfCurrent("account") { "current-revision" }?.getOrThrow())
            assertEquals("account", owner.snapshot().identity)
            assertNull(owner.snapshot().error)
        } finally {
            unblock.countDown()
            finishNext.countDown()
            owner.close()
        }
    }

    @Test
    fun dashboardRequestSurvivesRecreationAndSharesAccountAdmission() = runBlocking {
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val calls = AtomicInteger()
        val first = CopyOnWriteArrayList<AccountOperationState<String>>()
        val second = CopyOnWriteArrayList<AccountOperationState<String>>()
        val oldUi = Any()
        val newUi = Any()
        try {
            val firstBinding = owner.subscribe { first.add(it) }
            awaitState(owner) { it.identity == "account" && it.operation == null }
            val generation = owner.snapshot().accountGeneration
            owner.attachDashboardUi(oldUi, "account", generation)
            assertTrue(owner.submitDashboard("account", oldUi, DashboardRequest.Mutation) {
                calls.incrementAndGet()
                entered.countDown()
                check(unblock.await(3, TimeUnit.SECONDS))
                null
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            owner.detachDashboardUi(oldUi)
            firstBinding.close()
            val oldCount = first.size
            owner.attachDashboardUi(newUi, "account", generation)
            val secondBinding = owner.subscribe { second.add(it) }
            assertEquals(DashboardRequest.Mutation, second.last().dashboard.operation)
            assertFalse(owner.submitDashboard("account", newUi, DashboardRequest.Mutation) { error("Duplicate request") })
            assertFalse(owner.submit(AccountOperation.Logout) { error("Account overlap") })
            assertFalse(owner.reconcile())
            assertNull(owner.readIfCurrent("account", requireDashboardIdle = true) { error("Read must wait for Dashboard") })
            unblock.countDown()
            awaitState(owner) { it.dashboard.operation == null }
            assertEquals(oldCount, first.size)
            assertEquals(1, calls.get())
            assertTrue(owner.reconcile())
            awaitState(owner) { it.operation == null }
            assertEquals(generation, owner.snapshot().accountGeneration)
            assertFalse(owner.submitDashboard("account", oldUi, DashboardRequest.Mutation) { error("Disposed UI request") })
            secondBinding.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun dashboardFailureSurvivesUnboundCompletionAndSameIdentityReconciliation() {
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val oldUi = Any()
        val newUi = Any()
        try {
            val binding = owner.subscribe {}
            awaitState(owner) { it.identity == "account" && it.operation == null }
            val generation = owner.snapshot().accountGeneration
            owner.attachDashboardUi(oldUi, "account", generation)
            assertTrue(owner.submitDashboard("account", oldUi, DashboardRequest.Mutation) { null })
            awaitState(owner) { it.dashboard.operation == null }
            assertFalse(owner.submitDashboard("account", Any(), DashboardRequest.Mutation) { error("Unattached UI request") })
            assertTrue(owner.submitDashboard("account", oldUi, DashboardRequest.Mutation) {
                entered.countDown()
                check(unblock.await(3, TimeUnit.SECONDS))
                error("Policy change was rejected")
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            assertFalse(owner.submitDashboard("account", oldUi, DashboardRequest.Mutation) { error("Duplicate request") })
            owner.detachDashboardUi(oldUi)
            binding.close()
            unblock.countDown()
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.error != null }
            owner.attachDashboardUi(newUi, "account", generation)
            val rebound = CopyOnWriteArrayList<AccountOperationState<String>>()
            val replacement = owner.subscribe { rebound.add(it) }
            awaitState(owner) { it.operation == null }
            assertEquals("Policy change was rejected", owner.snapshot().dashboard.error)
            assertFalse(rebound.any { it.dashboard.error != null })
            assertEquals(generation, owner.snapshot().accountGeneration)
            assertTrue(rebound.any { it.dashboard.error == "Policy change was rejected" })
            assertNull(owner.snapshot().error)
            owner.clearDashboardError()
            assertNull(owner.snapshot().dashboard.error)
            assertTrue(owner.submitDashboard("account", newUi, DashboardRequest.Mutation) { null })
            awaitState(owner) { it.dashboard.operation == null }
            assertTrue(owner.submitDashboard("account", newUi, DashboardRequest.Mutation) { null })
            awaitState(owner) { it.dashboard.operation == null }
            assertNull(owner.snapshot().dashboard.error)
            replacement.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun dashboardAccountChangeRejectsOldTokensAndQueuedCompletion() {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { callbacks.put(it) })
        val seen = CopyOnWriteArrayList<AccountOperationState<String>>()
        val oldUi = Any()
        val newUi = Any()
        val calls = AtomicInteger()
        val logoutEntered = CountDownLatch(1)
        val finishLogout = CountDownLatch(1)
        try {
            owner.subscribe { seen.add(it) }
            awaitState(owner) { it.identity == "account" && it.operation == null }
            val generation = owner.snapshot().accountGeneration
            val sessionGeneration = owner.snapshot().sessionGeneration
            owner.attachDashboardUi(oldUi, "account", generation)
            assertFalse(owner.submitDashboard("different-account", oldUi, DashboardRequest.Mutation) { error("Wrong account") })
            assertTrue(owner.submitDashboard("account", oldUi, DashboardRequest.Mutation) { calls.incrementAndGet(); null })
            awaitState(owner) { it.dashboard.operation == null }
            assertEquals(sessionGeneration, owner.snapshot().sessionGeneration)
            assertTrue(owner.submit(AccountOperation.Logout) {
                logoutEntered.countDown()
                check(finishLogout.await(3, TimeUnit.SECONDS))
                error("Logout did not complete")
            })
            assertTrue(logoutEntered.await(3, TimeUnit.SECONDS))
            assertTrue(owner.snapshot().accountGeneration > generation)
            assertEquals(sessionGeneration, owner.snapshot().sessionGeneration)
            finishLogout.countDown()
            awaitState(owner) { it.operation == null && it.error == "Logout did not complete" }
            assertEquals("account", owner.snapshot().identity)
            assertEquals(sessionGeneration, owner.snapshot().sessionGeneration)
            assertTrue(owner.snapshot().accountGeneration > generation)
            assertFalse(owner.submitDashboard("account", oldUi, DashboardRequest.Mutation) { error("Old UI regained admission") })
            assertNull(owner.dashboardInvite(oldUi))
            while (true) (callbacks.poll() ?: break).invoke()
            assertTrue(seen.isNotEmpty())
            assertTrue(owner.reconcile())
            awaitState(owner) { it.operation == null }
            assertEquals(sessionGeneration, owner.snapshot().sessionGeneration)
            owner.attachDashboardUi(newUi, "account", owner.snapshot().accountGeneration)
            assertTrue(owner.submitDashboard("account", newUi, DashboardRequest.Mutation) { calls.incrementAndGet(); null })
            awaitState(owner) { it.dashboard.operation == null }
            assertEquals(2, calls.get())

            assertTrue(owner.submit(AccountOperation.Logout) { "signed-out" })
            awaitState(owner) { it.operation == null && it.identity == "signed-out" }
            val signedOutSession = owner.snapshot().sessionGeneration
            assertTrue(signedOutSession > sessionGeneration)
            assertTrue(owner.reconcile())
            awaitState(owner) { it.operation == null && it.identity == "account" }
            assertTrue(owner.snapshot().sessionGeneration > signedOutSession)
            assertFalse(owner.submitDashboard("account", oldUi, DashboardRequest.Mutation) { error("Old session regained admission") })
            assertFalse(owner.submitDashboard("account", newUi, DashboardRequest.Mutation) { error("Logged-out session regained admission") })
            while (true) (callbacks.poll() ?: break).invoke()
            assertEquals(owner.snapshot().sessionGeneration, seen.last().sessionGeneration)
            assertEquals(2, calls.get())
        } finally {
            finishLogout.countDown()
            owner.close()
        }
    }

    @Test
    fun dashboardInviteIsDiscardedAcrossPendingAndCompletedRecreation() {
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val oldUi = Any()
        val newUi = Any()
        val finalUi = Any()
        try {
            val first = owner.subscribe {}
            awaitState(owner) { it.identity == "account" && it.operation == null }
            val generation = owner.snapshot().accountGeneration
            owner.attachDashboardUi(oldUi, "account", generation)
            assertTrue(owner.submitDashboard("account", oldUi, DashboardRequest.DeviceInvite) {
                entered.countDown()
                check(unblock.await(3, TimeUnit.SECONDS))
                "discarded-test-capability"
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            owner.detachDashboardUi(oldUi)
            first.close()
            owner.attachDashboardUi(newUi, "account", generation)
            val second = owner.subscribe {}
            assertEquals(DashboardRequest.DeviceInvite, owner.snapshot().dashboard.operation)
            unblock.countDown()
            awaitState(owner) { it.dashboard.operation == null }
            assertTrue(owner.snapshot().dashboard.inviteDiscarded)
            assertFalse(owner.snapshot().dashboard.inviteAvailable)
            assertNull(owner.dashboardInvite(oldUi))
            assertNull(owner.dashboardInvite(newUi))
            assertTrue(owner.submitDashboard("account", newUi, DashboardRequest.DeviceInvite) { "visible-test-capability" })
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.inviteAvailable }
            assertEquals("visible-test-capability", owner.dashboardInvite(newUi))
            assertFalse(owner.snapshot().toString().contains("visible-test-capability"))
            owner.detachDashboardUi(newUi)
            second.close()
            owner.attachDashboardUi(finalUi, "account", generation)
            val third = owner.subscribe {}
            awaitState(owner) { it.operation == null }
            assertFalse(owner.snapshot().dashboard.inviteAvailable)
            assertNull(owner.dashboardInvite(newUi))
            assertNull(owner.dashboardInvite(finalUi))
            third.close()
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun dashboardInviteDismissalAndAccountReplacementRejectQueuedCapabilities() {
        val callbacks = LinkedBlockingQueue<() -> Unit>()
        val owner = AccountOperationOwner(bootstrap = { "account" }, signedOut = "signed-out", dispatch = { callbacks.put(it) })
        val seen = CopyOnWriteArrayList<AccountOperationState<String>>()
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val ui = Any()
        val inviteCalls = AtomicInteger()
        try {
            owner.subscribe { seen.add(it) }
            awaitState(owner) { it.identity == "account" && it.operation == null }
            owner.attachDashboardUi(ui, "account", owner.snapshot().accountGeneration)
            assertTrue(owner.submitDashboard("account", ui, DashboardRequest.DeviceInvite) {
                inviteCalls.incrementAndGet()
                entered.countDown()
                check(unblock.await(3, TimeUnit.SECONDS))
                "late-dismissed-test-capability"
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            owner.discardDashboardInvite(ui)
            unblock.countDown()
            awaitState(owner) { it.dashboard.operation == null }
            assertTrue(owner.snapshot().dashboard.inviteDiscarded)
            assertNull(owner.dashboardInvite(ui))
            assertTrue(owner.submitDashboard("account", ui, DashboardRequest.DeviceInvite) {
                inviteCalls.incrementAndGet()
                "queued-test-capability"
            })
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.inviteAvailable }
            assertEquals("queued-test-capability", owner.dashboardInvite(ui))
            val completedInvite = owner.snapshot()
            assertNull(completedInvite.dashboard.operation)
            assertEquals(2, inviteCalls.get())
            assertFalse(seen.any { it.dashboard.inviteAvailable })
            // The Add-device callback can still be queued before the observer opens the modal.
            assertFalse(owner.submitDashboard("account", ui, DashboardRequest.DeviceInvite) {
                inviteCalls.incrementAndGet()
                "duplicate-test-capability"
            })
            assertEquals(completedInvite, owner.snapshot())
            assertEquals("queued-test-capability", owner.dashboardInvite(ui))
            assertEquals(2, inviteCalls.get())

            // The existing Done/Back path explicitly releases the completed invitation.
            owner.discardDashboardInvite(ui)
            assertNull(owner.dashboardInvite(ui))
            while (true) (callbacks.poll() ?: break).invoke()
            assertFalse(seen.any { it.dashboard.inviteAvailable })
            assertTrue(owner.submitDashboard("account", ui, DashboardRequest.DeviceInvite) {
                inviteCalls.incrementAndGet()
                error("temporary invite failure")
            })
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.error == "temporary invite failure" }
            assertEquals(3, inviteCalls.get())
            assertNull(owner.dashboardInvite(ui))
            assertFalse(owner.snapshot().dashboard.inviteAvailable)
            // A failed request owns no payload and must allow a normal retry.
            assertTrue(owner.submitDashboard("account", ui, DashboardRequest.DeviceInvite) {
                inviteCalls.incrementAndGet()
                "old-account-test-capability"
            })
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.inviteAvailable }
            assertEquals(4, inviteCalls.get())
            assertEquals("old-account-test-capability", owner.dashboardInvite(ui))
            assertTrue(owner.submit(AccountOperation.Logout) { "signed-out" })
            assertNull(owner.dashboardInvite(ui))
            awaitState(owner) { it.operation == null && it.identity == "signed-out" }
            assertTrue(owner.submit(AccountOperation.Restore) { "account" })
            awaitState(owner) { it.operation == null && it.identity == "account" }
            assertNull(owner.dashboardInvite(ui))
            assertFalse(owner.submitDashboard("account", ui, DashboardRequest.Mutation) { error("Old account UI token") })
            assertFalse(owner.snapshot().dashboard.inviteAvailable)
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun deviceRemovalRequiresFreshConsentForAnActiveNoncurrentDevice() {
        val account = "a1".repeat(32)
        val ui = Any()
        val target = DeviceRevokeTarget("device-b", "Shared name", revoked = false, current = false)
        val other = DeviceRevokeTarget("device-c", "Shared name", revoked = false, current = false)
        val requests = mutableListOf<String>()
        val submit: (String) -> Boolean = { requests.add(it); true }
        val controller = DeviceRevokeConfirmationController(account, 7, ui)

        assertFalse(controller.open(target.copy(id = "")))
        assertFalse(controller.open(target.copy(revoked = true)))
        assertFalse(controller.open(target.copy(current = true)))
        assertNull(controller.snapshot())
        assertTrue(controller.open(target))
        val cancelled = controller.snapshot()!!
        assertFalse(controller.open(other))
        assertTrue(controller.dismiss(cancelled))
        assertFalse(controller.confirm(cancelled, account, 7, ui, target, true, submit))
        assertTrue(requests.isEmpty())

        assertTrue(controller.open(other))
        val current = controller.snapshot()!!
        assertFalse(controller.dismiss(cancelled))
        assertFalse(controller.confirm(cancelled, account, 7, ui, other, true, submit))
        assertSame(current, controller.snapshot())
        assertFalse(controller.confirm(current, account, 7, ui, other, false, submit))
        assertTrue(controller.confirm(current, account, 7, ui, other.copy(name = "Renamed"), true, submit))
        assertEquals(listOf(other.id), requests)
        assertFalse(controller.confirm(current, account, 7, ui, other, true, submit))
        assertFalse(controller.dismiss(controller.snapshot()!!))
        assertEquals(listOf(other.id), requests)

        for (missingOrDifferent in listOf(null, other, target.copy(revoked = true), target.copy(current = true))) {
            val changed = DeviceRevokeConfirmationController(account, 7, ui)
            assertTrue(changed.open(target))
            assertFalse(changed.confirm(changed.snapshot()!!, account, 7, ui, missingOrDifferent, true) {
                fail("A missing, different, revoked or current device must not be removed")
                true
            })
            assertNotNull(changed.snapshot()!!.error)
        }
        for ((identity, generation, token) in listOf(
            Triple("d4".repeat(32), 7L, ui),
            Triple(account, 8L, ui),
            Triple(account, 7L, Any()),
        )) {
            val stale = DeviceRevokeConfirmationController(account, 7, ui)
            assertTrue(stale.open(target))
            assertFalse(stale.confirm(stale.snapshot()!!, identity, generation, token, target, true) {
                fail("Account replacement or a detached UI invalidates consent")
                true
            })
            assertNull(stale.snapshot())
        }
        val disposed = DeviceRevokeConfirmationController(account, 7, ui)
        assertTrue(disposed.open(target))
        val obsolete = disposed.snapshot()!!
        disposed.invalidate()
        assertFalse(disposed.confirm(obsolete, account, 7, ui, target, true, submit))
        val replacement = DeviceRevokeConfirmationController(account, 7, Any())
        assertTrue(replacement.open(target))
        assertFalse(replacement.dismiss(obsolete))
        assertNotSame(obsolete, replacement.snapshot())
        assertEquals(listOf(other.id), requests)
    }

    @Test
    fun deviceRemovalOwnerFailureRequiresAnExplicitRetryWithoutDuplicateDispatch() {
        val account = "a1".repeat(32)
        val target = DeviceRevokeTarget("device-b", "Laptop", revoked = false, current = false)
        val owner = AccountOperationOwner(bootstrap = { account }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val requests = CopyOnWriteArrayList<String>()
        try {
            owner.subscribe {}
            awaitState(owner) { it.identity == account && it.operation == null }
            val generation = owner.snapshot().accountGeneration
            val ui = Any()
            owner.attachDashboardUi(ui, account, generation)
            val controller = DeviceRevokeConfirmationController(account, generation, ui)
            assertTrue(controller.open(target))
            val first = controller.snapshot()!!
            assertTrue(controller.confirm(first, account, generation, ui, target, true) { key ->
                owner.submitDashboard(account, ui, DashboardRequest.Mutation) {
                    requests.add(key)
                    entered.countDown()
                    check(unblock.await(3, TimeUnit.SECONDS))
                    error("Device removal could not be saved")
                }
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            assertFalse(controller.confirm(first, account, generation, ui, target, true) {
                fail("A repeated Confirm must not dispatch again")
                true
            })
            assertFalse(controller.dismiss(controller.snapshot()!!))
            unblock.countDown()
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.error != null }
            val failed = owner.snapshot()
            controller.observe(failed.identity, failed.accountGeneration, ui, false, failed.dashboard.error)
            val retry = controller.snapshot()!!
            assertEquals(failed.dashboard.error, retry.error)
            assertFalse(retry.submitting)
            assertEquals(target.id, retry.target.id)
            assertFalse(controller.confirm(first, account, generation, ui, target, true) {
                fail("The original callback is not renewed consent")
                true
            })

            owner.detachDashboardUi(ui)
            assertFalse(controller.confirm(retry, account, generation, ui, target, true) { key ->
                owner.submitDashboard(account, ui, DashboardRequest.Mutation) { requests.add(key); null }
            })
            assertEquals(listOf(target.id), requests.toList())
            assertFalse(controller.snapshot()!!.submitting)
            owner.attachDashboardUi(ui, account, generation)
            val current = controller.snapshot()!!
            assertTrue(controller.confirm(current, account, generation, ui, target, true) { key ->
                owner.submitDashboard(account, ui, DashboardRequest.Mutation) { requests.add(key); null }
            })
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.error == null }
            val succeeded = owner.snapshot()
            controller.observe(succeeded.identity, succeeded.accountGeneration, ui, false, succeeded.dashboard.error)
            assertNull(controller.snapshot())
            assertEquals(listOf(target.id, target.id), requests.toList())
        } finally {
            unblock.countDown()
            owner.close()
        }
    }

    @Test
    fun appRemovalRequiresFreshConsentForTheCurrentRegistration() {
        val account = "a1".repeat(32)
        val ui = Any()
        val target = AppRemoveTarget("com.example.notes", "Shared name")
        val other = AppRemoveTarget("com.example.photos", "Shared name")
        val requests = mutableListOf<String>()
        val submit: (String) -> Boolean = { requests.add(it); true }
        val controller = AppRemoveConfirmationController(account, 7, ui)

        assertFalse(controller.open(target.copy(id = "")))
        assertNull(controller.snapshot())
        assertTrue(controller.open(target))
        val cancelled = controller.snapshot()!!
        assertFalse(controller.open(other))
        assertTrue(controller.dismiss(cancelled))
        assertFalse(controller.confirm(cancelled, account, 7, ui, target, true, submit))
        assertTrue(requests.isEmpty())

        assertTrue(controller.open(other))
        val current = controller.snapshot()!!
        assertFalse(controller.dismiss(cancelled))
        assertFalse(controller.confirm(cancelled, account, 7, ui, other, true, submit))
        assertSame(current, controller.snapshot())
        assertFalse(controller.confirm(current, account, 7, ui, other, false, submit))
        assertTrue(controller.confirm(current, account, 7, ui, other.copy(displayName = "Renamed"), true, submit))
        assertEquals(listOf(other.id), requests)
        assertFalse(controller.confirm(current, account, 7, ui, other, true, submit))
        assertFalse(controller.dismiss(controller.snapshot()!!))
        assertEquals(listOf(other.id), requests)

        for (missingOrDifferent in listOf(null, other)) {
            val changed = AppRemoveConfirmationController(account, 7, ui)
            assertTrue(changed.open(target))
            assertFalse(changed.confirm(changed.snapshot()!!, account, 7, ui, missingOrDifferent, true) {
                fail("An absent or different app registration must not be removed")
                true
            })
            assertNotNull(changed.snapshot()!!.error)
        }
        for ((identity, generation, token) in listOf(
            Triple("d4".repeat(32), 7L, ui),
            Triple(account, 8L, ui),
            Triple(account, 7L, Any()),
        )) {
            val stale = AppRemoveConfirmationController(account, 7, ui)
            assertTrue(stale.open(target))
            assertFalse(stale.confirm(stale.snapshot()!!, identity, generation, token, target, true) {
                fail("Account replacement or a detached UI invalidates consent")
                true
            })
            assertNull(stale.snapshot())
        }
        val disposed = AppRemoveConfirmationController(account, 7, ui)
        assertTrue(disposed.open(target))
        val obsolete = disposed.snapshot()!!
        disposed.invalidate()
        assertFalse(disposed.confirm(obsolete, account, 7, ui, target, true, submit))
        assertEquals(listOf(other.id), requests)
    }

    @Test
    fun appRemovalOwnerFailureRequiresAnExplicitRetryWithoutDuplicateDispatch() {
        val account = "a1".repeat(32)
        val target = AppRemoveTarget("com.example.notes", "Notes")
        val owner = AccountOperationOwner(bootstrap = { account }, signedOut = "signed-out", dispatch = { it() })
        val entered = CountDownLatch(1)
        val unblock = CountDownLatch(1)
        val requests = CopyOnWriteArrayList<String>()
        try {
            owner.subscribe {}
            awaitState(owner) { it.identity == account && it.operation == null }
            val generation = owner.snapshot().accountGeneration
            val ui = Any()
            owner.attachDashboardUi(ui, account, generation)
            val controller = AppRemoveConfirmationController(account, generation, ui)
            assertTrue(controller.open(target))
            val first = controller.snapshot()!!
            assertTrue(controller.confirm(first, account, generation, ui, target, true) { key ->
                owner.submitDashboard(account, ui, DashboardRequest.Mutation) {
                    requests.add(key)
                    entered.countDown()
                    check(unblock.await(3, TimeUnit.SECONDS))
                    error("App removal could not be saved")
                }
            })
            assertTrue(entered.await(3, TimeUnit.SECONDS))
            assertFalse(controller.confirm(first, account, generation, ui, target, true) {
                fail("A repeated Confirm must not dispatch again")
                true
            })
            assertFalse(controller.dismiss(controller.snapshot()!!))
            unblock.countDown()
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.error != null }
            val failed = owner.snapshot()
            controller.observe(failed.identity, failed.accountGeneration, ui, false, failed.dashboard.error)
            val retry = controller.snapshot()!!
            assertEquals(failed.dashboard.error, retry.error)
            assertFalse(retry.submitting)
            assertEquals(target.id, retry.target.id)
            assertFalse(controller.confirm(first, account, generation, ui, target, true) {
                fail("The original callback is not renewed consent")
                true
            })

            owner.detachDashboardUi(ui)
            assertFalse(controller.confirm(retry, account, generation, ui, target, true) { key ->
                owner.submitDashboard(account, ui, DashboardRequest.Mutation) { requests.add(key); null }
            })
            assertEquals(listOf(target.id), requests.toList())
            assertFalse(controller.snapshot()!!.submitting)
            owner.attachDashboardUi(ui, account, generation)
            val current = controller.snapshot()!!
            assertTrue(controller.confirm(current, account, generation, ui, target, true) { key ->
                owner.submitDashboard(account, ui, DashboardRequest.Mutation) { requests.add(key); null }
            })
            awaitState(owner) { it.dashboard.operation == null && it.dashboard.error == null }
            val succeeded = owner.snapshot()
            controller.observe(succeeded.identity, succeeded.accountGeneration, ui, false, succeeded.dashboard.error)
            assertNull(controller.snapshot())
            assertEquals(listOf(target.id, target.id), requests.toList())
        } finally {
            unblock.countDown()
            owner.close()
        }
    }
}
