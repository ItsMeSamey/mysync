package com.smallthingz.centeralsync

import android.content.res.Configuration
import android.os.Bundle
import android.os.Looper
import androidx.activity.ComponentActivity
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.android.controller.ActivityController
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode
import org.robolectric.util.ReflectionHelpers

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
class SyncForegroundOwnerTest {
    private lateinit var backend: FakeBackend
    private var controller: ActivityController<OwnerActivity>? = null
    private val observers = mutableListOf<CoroutineScope>()

    class OwnerActivity : ComponentActivity() {
        internal lateinit var owner: SyncForegroundOwner
        override fun onCreate(savedInstanceState: Bundle?) {
            super.onCreate(savedInstanceState)
            owner = ViewModelProvider(this, checkNotNull(factory))[SyncForegroundOwner::class.java]
            // The actual access gate supplies the same allowed value after recreation.
            owner.accessChanged(true)
        }
        companion object { var factory: ViewModelProvider.Factory? = null }
    }

    private class FakeBackend : SyncForegroundBackend {
        val actions = mutableListOf<SyncForegroundAction>()
        val actionJobs = mutableListOf<Job>()
        var gate: CompletableDeferred<Unit>? = null
        var afterPrepareGate: CompletableDeferred<Unit>? = null
        var cancelGate: CompletableDeferred<Unit>? = null
        var pendingPreparationId: String? = null
        var preparationIgnoresCancellation = false
        var failure: String? = null
        var snapshotFailure: String? = null
        var pendingPicker = false
        var reusedPickerSet: SyncSet? = null
        var failureAfterPickerConsumption: String? = null
        var cancelled = 0
        var observerClosed = 0
        var value = SyncForegroundSnapshot(sets = listOf(SyncSet("folder", "Owned fixture", "content://fixture/tree/root", emptySet())), accountId = "account-a")
        private var changed: (() -> Unit)? = null

        override fun snapshot(): SyncForegroundSnapshot {
            snapshotFailure?.let { error(it) }
            return value
        }
        override fun hasPendingPicker() = pendingPicker
        override fun observe(changed: () -> Unit): AutoCloseable {
            check(this.changed == null)
            this.changed = changed
            return AutoCloseable { check(this.changed != null); this.changed = null; observerClosed++ }
        }
        fun publishChange() { changed?.invoke() }
        fun recoverPersistentError() {
            failure = null
            value = value.copy(errors = emptyList())
            changed?.invoke()
        }
        override suspend fun execute(action: SyncForegroundAction) {
            actions += action
            actionJobs += checkNotNull(currentCoroutineContext()[Job])
            try {
                suspend fun perform() {
                    gate?.await()
                    failure?.let {
                        value = value.copy(errors = listOf(it))
                        changed?.invoke()
                        error(it)
                    }
                    if (action is SyncForegroundAction.PrepareFolderSelection) {
                        check(!pendingPicker)
                        pendingPicker = true
                        pendingPreparationId = action.preparationId
                        afterPrepareGate?.await()
                    } else if (action is SyncForegroundAction.CancelPreparedFolderSelection) {
                        cancelGate?.await()
                        if (pendingPreparationId == action.preparationId) {
                            pendingPicker = false
                            pendingPreparationId = null
                        }
                    } else if (action == SyncForegroundAction.RefreshAndSync && pendingPicker) {
                        pendingPicker = false
                        pendingPreparationId = null
                        value = value.copy(consumedPickerRevision = value.consumedPickerRevision + 1,
                            reusedFolderSelection = reusedPickerSet)
                        failureAfterPickerConsumption?.let { error(it) }
                    }
                    value = if (action is SyncForegroundAction.ConfirmAccount) {
                        check(value.accountId == action.accountId) { "Current account changed" }
                        check(value.sets.any { it == action.expectedSet && it.accountId == null }) { "Folder changed" }
                        value.copy(sets = value.sets.map {
                            if (it == action.expectedSet) it.copy(accountId = action.accountId) else it
                        })
                    } else if (action is SyncForegroundAction.PrepareFolderSelection ||
                        action is SyncForegroundAction.CancelPreparedFolderSelection) value
                    else value.copy(sets = value.sets.map { it.copy(lastSyncMs = it.lastSyncMs + 1) })
                    changed?.invoke()
                }
                if (action is SyncForegroundAction.PrepareFolderSelection && preparationIgnoresCancellation) {
                    withContext(NonCancellable) { perform() }
                } else perform()
            } catch (cancelled: kotlinx.coroutines.CancellationException) {
                this.cancelled++
                throw cancelled
            }
        }
    }

    @Before fun prepare() {
        backend = FakeBackend()
        OwnerActivity.factory = object : ViewModelProvider.Factory {
            override fun <T : ViewModel> create(modelClass: Class<T>): T {
                require(modelClass == SyncForegroundOwner::class.java)
                @Suppress("UNCHECKED_CAST")
                return SyncForegroundOwner(backend) as T
            }
        }
        controller = Robolectric.buildActivity(OwnerActivity::class.java).setup()
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync), backend.actions)
        assertFalse(owner().state.value.busy)
    }

    @After fun cleanUp() {
        // An assertion failure must not leave the deliberate non-cancellable gates suspended.
        backend.gate?.complete(Unit)
        backend.afterPrepareGate?.complete(Unit)
        backend.cancelGate?.complete(Unit)
        observers.forEach { it.cancel() }
        controller?.let { it.get().finish(); it.pause().stop().destroy() }
        controller = null
        idle()
        OwnerActivity.factory = null
    }

    private fun owner() = checkNotNull(controller).get().owner
    private fun idle() { shadowOf(Looper.getMainLooper()).idle() }
    private fun rotate(): OwnerActivity {
        val controller = checkNotNull(controller)
        val previous = controller.get()
        val configuration = Configuration(previous.resources.configuration).apply {
            orientation = if (orientation == Configuration.ORIENTATION_LANDSCAPE)
                Configuration.ORIENTATION_PORTRAIT else Configuration.ORIENTATION_LANDSCAPE
        }
        controller.configurationChange(configuration)
        idle()
        assertNotSame(previous, controller.get())
        return controller.get()
    }
    private fun observeCurrent(): MutableList<SyncForegroundState> {
        val values = mutableListOf<SyncForegroundState>()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
        observers += scope
        val current = owner()
        scope.launch(start = CoroutineStart.UNDISPATCHED) { current.state.collect { values += it } }
        return values
    }

    @Test fun scopedSyncFailureTransfersOwnershipBeforeObservedFolderSettlement() {
        val first = FolderSyncIssue("a".repeat(32), "local_read", "First folder", "Cannot read first folder")
        val second = FolderSyncIssue("b".repeat(32), "local_read", "Second folder", "Cannot read second folder")
        val merged = FolderSyncNotice(null, listOf(second, first)).text()
        backend.failure = merged
        assertTrue(owner().submit(SyncForegroundAction.SyncOne(first.setId)))
        idle()
        assertFalse(owner().state.value.busy)
        assertEquals(listOf(merged), owner().state.value.snapshot.errors)

        // A durable repository notification can settle one folder without a new
        // foreground submit (which would independently clear transient errors).
        backend.failure = null
        val remaining = FolderSyncNotice(null, listOf(second)).text()
        backend.value = backend.value.copy(errors = listOf(remaining))
        backend.publishChange()
        idle()
        assertEquals(listOf(remaining), owner().state.value.snapshot.errors)
        assertFalse(owner().state.value.snapshot.errors.any { it.contains(first.detail) })
        backend.value = backend.value.copy(errors = emptyList())
        backend.publishChange()
        idle()
        assertTrue(owner().state.value.snapshot.errors.isEmpty())
    }

    @Test fun folderActivityRequiresExactCurrentOwnerAndLatePublicationCannotRestoreIt() {
        val original = owner()
        backend.gate = CompletableDeferred()
        assertTrue(original.submit(SyncForegroundAction.SyncOne("folder")))
        idle()
        assertTrue(original.state.value.busy)
        assertNull("Global busy is not folder activity", original.state.value.snapshot.folderActivity)
        val set = backend.value.sets.single().copy(accountId = "account-a")
        val activity = SyncFolderActivity("original-run", set, "provider-a", null)
        backend.value = backend.value.copy(sets = listOf(set), providerGeneration = "provider-a",
            folderActivity = activity, errors = listOf("Earlier unresolved warning"))
        backend.publishChange(); idle()
        assertEquals(activity, original.state.value.snapshot.folderActivity)
        val file = SyncCurrentFile("Camera/November trip/Family-and-friends-at-the-riverside-report.zip",
            SyncFileDirection.Sending, 4L * 1024 * 1024, 20L * 1024 * 1024)
        val transferring = activity.copy(progress = SyncLocalProgress(SyncLocalPhase.Uploading, 1, 3, file))
        backend.value = backend.value.copy(folderActivity = transferring)
        backend.publishChange(); idle()
        assertEquals(transferring, original.state.value.snapshot.folderActivity)
        assertEquals("Sending changes · 1 of 3 local changes", transferring.progress.summary())
        assertEquals("4.0 MiB of 20.0 MiB for this file", file.payloadSummary())
        assertEquals(file, original.state.value.snapshot.folderActivity!!.progress.currentFile)
        assertThrows(IllegalArgumentException::class.java) { file.copy(observedBytes = file.expectedSize + 1) }

        val finishing = transferring.copy(progress = SyncLocalProgress(SyncLocalPhase.Finalizing, 3, 3))
        backend.value = backend.value.copy(folderActivity = finishing)
        backend.publishChange(); idle()
        assertEquals(finishing, original.state.value.snapshot.folderActivity)
        assertEquals("Finishing sync · 3 of 3 local changes", finishing.progress.summary())
        assertNull(finishing.progress.currentFile)

        assertTrue("Progress never completes the original owner job", original.state.value.busy)
        backend.value = backend.value.copy(folderActivity = transferring)
        backend.publishChange(); idle()
        backend.snapshotFailure = "The saved folder owner is unavailable"
        backend.publishChange(); idle()
        assertNull(original.state.value.snapshot.folderActivity)
        backend.snapshotFailure = null
        backend.publishChange(); idle()
        assertEquals(transferring, original.state.value.snapshot.folderActivity)
        rotate()
        assertSame(original, owner())
        assertEquals(transferring, original.state.value.snapshot.folderActivity)
        for (replacement in listOf(set.copy(treeUri = set.treeUri + "-replacement"),
                set.copy(mode = SyncMode.ReceiveOnly), set.copy(enabled = false),
                set.copy(groupIds = setOf("different-group")), set.copy(accountId = "account-b"))) {
            backend.value = backend.value.copy(sets = listOf(replacement))
            backend.publishChange(); idle()
            assertNull(original.state.value.snapshot.folderActivity)
        }
        backend.value = backend.value.copy(sets = listOf(set, set))
        backend.publishChange(); idle()
        assertNull(original.state.value.snapshot.folderActivity)
        backend.value = backend.value.copy(sets = listOf(set), providerGeneration = "provider-b")
        backend.publishChange(); idle()
        assertNull(original.state.value.snapshot.folderActivity)
        backend.value = backend.value.copy(providerGeneration = "provider-a")
        original.embeddedContextChanged("account-a", 1, true)
        backend.publishChange(); idle()
        assertNull("A worker without captured host generation cannot claim embedded activity",
            original.state.value.snapshot.folderActivity)
        val embeddedActivity = transferring.copy(accountGeneration = 1)
        backend.value = backend.value.copy(folderActivity = embeddedActivity)
        backend.publishChange(); idle()
        assertEquals(embeddedActivity, original.state.value.snapshot.folderActivity)
        original.embeddedContextChanged("account-a", 2, true)
        assertNull(original.state.value.snapshot.folderActivity)
        backend.publishChange(); idle()
        assertNull("Late publication cannot rebind an old generation", original.state.value.snapshot.folderActivity)
        original.embeddedContextChanged(null, 3, false)
        backend.publishChange(); idle()
        assertNull(original.state.value.snapshot.folderActivity)
        assertTrue("Earlier unresolved warning" in original.state.value.snapshot.errors)
        original.accessChanged(false)
        backend.publishChange(); idle()
        assertNull(original.state.value.snapshot.folderActivity)
        val current = checkNotNull(controller)
        current.get().finish(); current.pause().stop().destroy(); controller = null
        idle()
        assertNull(original.state.value.snapshot.folderActivity)
        assertEquals(1, backend.observerClosed)
    }

    @Test fun recreationRetainsTheSameJobAndOneAdmissionThenPublishesToNewObserver() {
        val original = owner()
        backend.gate = CompletableDeferred()
        assertTrue(original.submit(SyncForegroundAction.SyncOne("folder")))
        idle()
        val running = backend.actionJobs.last()
        assertTrue(original.state.value.busy)
        assertFalse(original.submit(SyncForegroundAction.SyncOne("folder")))
        val replacement = rotate()
        assertSame(original, replacement.owner)
        assertSame(running, backend.actionJobs.last())
        assertTrue(running.isActive)
        assertEquals(2, backend.actions.size)
        val observations = observeCurrent()
        backend.gate!!.complete(Unit)
        idle()
        assertEquals(0, backend.cancelled)
        assertEquals(2, backend.actions.size)
        assertTrue(observations.any { it.busy })
        assertTrue(observations.any { !it.busy && it.completionRevision == 2L && it.snapshot.sets.single().lastSyncMs == 2L })
        assertFalse(running.isActive)
    }

    @Test fun recreatedObserverReceivesFailureAndCanStartOneFreshRetry() {
        val original = owner()
        backend.gate = CompletableDeferred()
        backend.failure = "Owned fixture could not finish"
        assertTrue(original.submit(SyncForegroundAction.SyncOne("folder")))
        idle()
        rotate()
        val observations = observeCurrent()
        backend.gate!!.complete(Unit)
        idle()
        assertSame(original, owner())
        assertTrue(observations.any { !it.busy && "Owned fixture could not finish" in it.snapshot.errors })
        assertEquals(2, backend.actions.size)
        backend.gate = null
        backend.recoverPersistentError()
        idle()
        assertTrue(owner().state.value.snapshot.errors.isEmpty())
        assertTrue(owner().submit(SyncForegroundAction.SyncOne("folder")))
        idle()
        assertEquals(3, backend.actions.size)
        assertTrue(owner().state.value.snapshot.errors.isEmpty())
    }

    @Test fun finishingActivityCancelsTheOwnedJobAndRejectsNewWork() {
        val original = owner()
        backend.gate = CompletableDeferred()
        assertTrue(original.submit(SyncForegroundAction.SyncOne("folder")))
        idle()
        val running = backend.actionJobs.last()
        val current = checkNotNull(controller)
        current.get().finish()
        current.pause().stop().destroy()
        controller = null
        idle()
        assertTrue(running.isCancelled)
        assertEquals(1, backend.cancelled)
        assertEquals(1, backend.observerClosed)
        assertFalse(original.state.value.busy)
        assertFalse(original.submit(SyncForegroundAction.SyncOne("folder")))
    }

    @Test fun pickerReadyDuringRetainedWorkIsCoalescedAndNotLostOrReplayed() {
        backend.gate = CompletableDeferred()
        assertTrue(owner().submit(SyncForegroundAction.SyncOne("folder")))
        idle()
        backend.pendingPicker = true
        owner().pickerReady()
        owner().pickerReady()
        rotate()
        val gate = checkNotNull(backend.gate)
        backend.gate = null
        gate.complete(Unit)
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync, SyncForegroundAction.SyncOne("folder"),
            SyncForegroundAction.RefreshAndSync), backend.actions)
        assertEquals(1L, owner().state.value.snapshot.consumedPickerRevision)
        assertFalse(backend.pendingPicker)
        owner().pickerReady()
        idle()
        assertEquals(3, backend.actions.size)
    }

    @Test fun reusedPickerCompletionSurvivesFollowingSyncFailureAndRotation() {
        val existing = backend.value.sets.single()
        backend.reusedPickerSet = existing
        backend.failureAfterPickerConsumption = "Initial sync failed"
        backend.pendingPicker = true
        owner().pickerReady()
        idle()
        val original = owner()
        val token = checkNotNull(original.state.value.pickerCompletionToken)
        assertEquals(existing, original.state.value.snapshot.reusedFolderSelection)
        assertEquals(1L, original.state.value.snapshot.consumedPickerRevision)
        assertEquals(listOf("Initial sync failed"), original.state.value.snapshot.errors)
        assertFalse(original.state.value.busy)
        assertFalse(backend.pendingPicker)
        val actions = backend.actions.toList()

        rotate()
        assertSame(original, owner())
        assertEquals(token, owner().state.value.pickerCompletionToken)
        assertEquals(existing, owner().state.value.snapshot.reusedFolderSelection)
        assertEquals(listOf("Initial sync failed"), owner().state.value.snapshot.errors)
        assertEquals(actions, backend.actions)
    }

    @Test fun unchangedAccessAfterRotationDoesNotRefreshButRestoredAccessDoes() {
        val original = owner()
        rotate()
        assertSame(original, owner())
        assertEquals(1, backend.actions.size)
        owner().accessChanged(false)
        assertFalse(owner().submit(SyncForegroundAction.SyncOne("folder")))
        owner().accessChanged(true)
        owner().accessChanged(true)
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync, SyncForegroundAction.RefreshAndSync), backend.actions)
        assertEquals(0, backend.cancelled)
    }
    @Test fun freshOwnerAfterSavedStateRestorationDoesNotReusePickerAcknowledgments() {
        backend.pendingPicker = true
        owner().pickerReady()
        idle()
        val previousOwner = owner()
        val previousToken = checkNotNull(previousOwner.state.value.pickerCompletionToken)
        val saved = Bundle()
        val first = checkNotNull(controller)
        first.pause().saveInstanceState(saved).stop()
        saved.putString("saved-picker-acknowledgment", previousToken)
        first.get().finish()
        first.destroy()
        controller = null
        idle()

        // A new ViewModelStore, as after process death, restores saved UI state only.
        backend = FakeBackend()
        controller = Robolectric.buildActivity(OwnerActivity::class.java).setup(saved)
        idle()
        assertNotSame(previousOwner, owner())
        assertEquals(previousToken, saved.getString("saved-picker-acknowledgment"))
        assertNull(owner().state.value.pickerCompletionToken)
        backend.pendingPicker = true
        owner().pickerReady()
        idle()
        assertEquals(1L, owner().state.value.snapshot.consumedPickerRevision)
        val nextToken = checkNotNull(owner().state.value.pickerCompletionToken)
        assertNotEquals(previousToken, nextToken)
        rotate()
        assertEquals(nextToken, owner().state.value.pickerCompletionToken)
    }

    @Test fun restoredDraftCanRemoveUnavailableGroupsWithoutLosingItsOtherChoices() {
        val originalDraft = PendingFolderOperation("Restored folder name",
            linkedSetOf("missing-z", "kept", "missing-a"), null, TEST_SYNC_ACCOUNT)
        val saved = Bundle()
        val first = checkNotNull(controller)
        first.pause().saveInstanceState(saved).stop()
        saved.putString("saved-folder-draft", originalDraft.json().toString())
        val previousOwner = owner()
        first.get().finish()
        first.destroy()
        controller = null
        idle()

        // Restore UI values with a fresh owner whose discovery no longer contains two choices.
        backend = FakeBackend().apply {
            value = value.copy(accountId = TEST_SYNC_ACCOUNT,
                groups = listOf(Group("kept", "Still available", canShareNewSpace = true)))
        }
        controller = Robolectric.buildActivity(OwnerActivity::class.java).setup(saved)
        idle()
        assertNotSame(previousOwner, owner())
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync), backend.actions)
        var draft = PendingFolderOperation.parse(org.json.JSONObject(saved.getString("saved-folder-draft")!!))
        val removeSelection: (String) -> Unit = { id -> draft = draft.copy(groups = draft.groups - id) }
        val controls = unavailableFolderGroupControls(owner().state.value.snapshot.groups, draft.groups,
            canChooseNewFolder = true, onRemove = removeSelection)
        assertEquals(listOf("missing-a", "missing-z"), controls.map { it.id })
        assertEquals(originalDraft, draft) // Merely rediscovering does not silently change sharing intent.
        assertFalse(backend.pendingPicker)

        checkNotNull(controls.first().remove).invoke()
        assertEquals(originalDraft.copy(groups = setOf("kept", "missing-z")), draft)
        val remaining = unavailableFolderGroupControls(owner().state.value.snapshot.groups, draft.groups,
            canChooseNewFolder = true, onRemove = removeSelection)
        assertEquals(listOf("missing-z"), remaining.map { it.id })
        checkNotNull(remaining.single().remove).invoke()
        assertEquals(originalDraft.copy(groups = setOf("kept")), draft)
        assertTrue(unavailableFolderGroupControls(owner().state.value.snapshot.groups, draft.groups,
            canChooseNewFolder = true, onRemove = removeSelection).isEmpty())
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync), backend.actions)

        assertTrue(owner().prepareFolderSelection(draft))
        idle()
        val preparation = backend.actions.last() as SyncForegroundAction.PrepareFolderSelection
        assertEquals(originalDraft.copy(groups = setOf("kept")), preparation.operation)
        assertEquals(preparation.operation, checkNotNull(owner().state.value.pickerLaunchRequest).operation)
    }

    @Test fun unavailableGroupProjectionSkipsEmptySelectionAndStopsAtLastSelectedMatch() {
        val untouched = object : AbstractList<Group>() {
            override val size: Int get() = error("Empty selection inspected the catalog")
            override fun get(index: Int): Group = error("Empty selection read group $index")
        }
        assertTrue(unavailableFolderGroupControls(untouched, emptySet(), true) {
            error("Projection removed $it")
        }.isEmpty())

        val ids = linkedSetOf("first", "last")
        val selected = object : Set<String> by ids {
            // Complete coverage needs exact membership probes, not a copy of the whole draft.
            override fun iterator(): Iterator<String> = error("Complete coverage enumerated the draft")
        }
        var reads = 0
        val catalog = object : AbstractList<Group>() {
            override val size = 4096
            override fun get(index: Int): Group {
                check(index == reads++)
                val id = when (index) {
                    0 -> "last"
                    in 1..63 -> "other-$index"
                    64 -> "first"
                    else -> error("Read beyond the last required group")
                }
                return Group(id, "Same display name")
            }
        }
        assertTrue(unavailableFolderGroupControls(catalog, selected, false) {
            error("Projection removed $it")
        }.isEmpty())
        assertEquals(65, reads)
        assertEquals(setOf("first", "last"), ids)
    }

    @Test fun unavailableGroupControlsRetainBlockedAndRediscoveredSelections() {
        val member = Group("member", "Existing member group", canShareNewSpace = false)
        val selected = setOf("member", "missing")
        val removed = mutableListOf<String>()
        val blocked = unavailableFolderGroupControls(listOf(member), selected,
            canChooseNewFolder = false, onRemove = { removed += it })
        assertEquals(listOf("missing"), blocked.map { it.id })
        assertNull(blocked.single().remove)
        assertEquals(setOf("member", "missing"), selected)
        assertTrue(removed.isEmpty())

        // A known non-admin group stays in the existing group row; rediscovery restores that row too.
        assertTrue(unavailableFolderGroupControls(listOf(member, Group("missing", "Returned group")), selected,
            canChooseNewFolder = true, onRemove = { removed += it }).isEmpty())
        assertEquals(setOf("member", "missing"), selected)
        assertTrue(removed.isEmpty())
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync), backend.actions)
    }

    @Test fun accountConfirmationRetainsExactTargetAcrossRotationAndDoesNotStartSync() {
        val original = owner()
        val expected = original.state.value.snapshot.sets.single()
        assertTrue(original.requestAccountConfirmation(expected))
        val confirmation = checkNotNull(original.state.value.accountConfirmation)
        assertEquals(expected, confirmation.expectedSet)
        assertEquals("account-a", confirmation.accountId)
        rotate()
        assertSame(original, owner())
        assertEquals(confirmation, owner().state.value.accountConfirmation)

        // Use the same action projection as the actual AlertDialog Cancel/Back paths.
        // A WorkManager-owned repository operation does not belong to this foreground owner.
        val backgroundControls = accountConfirmationControls(owner().state.value,
            repositoryBusy = true, pickerWorking = false, onDismiss = owner()::dismissAccountConfirmation)
        assertFalse(backgroundControls.confirmEnabled)
        checkNotNull(backgroundControls.dismiss).invoke()
        assertNull(owner().state.value.accountConfirmation)
        assertEquals(expected, owner().state.value.snapshot.sets.single())
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync), backend.actions)
        assertEquals(0, backend.cancelled)
        rotate()
        assertNull(owner().state.value.accountConfirmation)

        assertTrue(owner().requestAccountConfirmation(expected))
        assertEquals(confirmation, owner().state.value.accountConfirmation)
        val idleControls = accountConfirmationControls(owner().state.value,
            repositoryBusy = false, pickerWorking = false, onDismiss = owner()::dismissAccountConfirmation)
        assertTrue(idleControls.confirmEnabled)
        val staleDismiss = checkNotNull(idleControls.dismiss)
        backend.gate = CompletableDeferred()
        val action = SyncForegroundAction.ConfirmAccount(expected, confirmation.accountId)
        assertTrue(owner().submit(action))
        assertFalse(owner().submit(action))
        val ownedControls = accountConfirmationControls(owner().state.value,
            repositoryBusy = false, pickerWorking = false, onDismiss = owner()::dismissAccountConfirmation)
        assertFalse(ownedControls.confirmEnabled)
        assertNull(ownedControls.dismiss)
        // An old enabled UI callback must not cancel newly accepted confirmation work.
        staleDismiss()
        assertEquals(confirmation, owner().state.value.accountConfirmation)
        idle()
        val running = backend.actionJobs.last()
        rotate()
        assertSame(running, backend.actionJobs.last())
        assertTrue(running.isActive)
        assertEquals(confirmation, owner().state.value.accountConfirmation)
        val rotatedControls = accountConfirmationControls(owner().state.value,
            repositoryBusy = true, pickerWorking = false, onDismiss = owner()::dismissAccountConfirmation)
        assertFalse(rotatedControls.confirmEnabled)
        assertNull(rotatedControls.dismiss)
        backend.gate!!.complete(Unit)
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync, action), backend.actions)
        assertEquals(expected.copy(accountId = "account-a"), owner().state.value.snapshot.sets.single())
        assertEquals(expected.lastSyncMs, owner().state.value.snapshot.sets.single().lastSyncMs)
        assertNull(owner().state.value.accountConfirmation)
        assertFalse(owner().state.value.busy)
        assertEquals(0, backend.cancelled)
    }

    @Test fun accountConfirmationRejectsChangedTargetsAndRetainsFailureForAnExplicitRetry() {
        val expected = owner().state.value.snapshot.sets.single()
        assertTrue(owner().requestAccountConfirmation(expected))
        val action = SyncForegroundAction.ConfirmAccount(expected, "account-a")
        backend.value = backend.value.copy(sets = listOf(expected.copy(treeUri = "content://fixture/tree/replacement")))
        backend.publishChange()
        idle()
        assertFalse(owner().submit(action))
        assertEquals(1, backend.actions.size)
        assertEquals(expected, owner().state.value.accountConfirmation?.expectedSet)

        backend.value = backend.value.copy(sets = listOf(expected), accountId = "account-b")
        backend.publishChange()
        idle()
        assertFalse(owner().submit(action))
        assertEquals(1, backend.actions.size)
        assertEquals("account-a", owner().state.value.accountConfirmation?.accountId)

        backend.value = backend.value.copy(accountId = "account-a")
        backend.publishChange()
        idle()
        backend.failure = "Scoped account validation failed"
        assertTrue(owner().submit(action))
        idle()
        rotate()
        assertEquals(expected, owner().state.value.snapshot.sets.single())
        assertEquals(expected, owner().state.value.accountConfirmation?.expectedSet)
        assertTrue("Scoped account validation failed" in owner().state.value.snapshot.errors)
        assertFalse(owner().state.value.busy)
        backend.recoverPersistentError()
        idle()
        assertTrue(owner().submit(action))
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync, action, action), backend.actions)
        assertEquals(expected.copy(accountId = "account-a"), owner().state.value.snapshot.sets.single())
        assertNull(owner().state.value.accountConfirmation)
    }

    @Test fun accountConfirmationRequiresKnownAccountAndAnUnownedCurrentFolder() {
        val expected = owner().state.value.snapshot.sets.single()
        backend.value = backend.value.copy(accountId = null)
        backend.publishChange()
        idle()
        assertFalse(owner().requestAccountConfirmation(expected))
        assertNull(owner().state.value.accountConfirmation)
        backend.value = backend.value.copy(accountId = "account-a", sets = listOf(expected.copy(accountId = "account-b")))
        backend.publishChange()
        idle()
        assertFalse(owner().requestAccountConfirmation(expected.copy(accountId = "account-b")))
        assertFalse(owner().submit(SyncForegroundAction.ConfirmAccount(expected, "account-a")))
        assertEquals(1, backend.actions.size)
        assertEquals("account-b", owner().state.value.snapshot.sets.single().accountId)
    }

    @Test fun folderPreparationRetainsAdmissionAndOneLaunchAcrossRotation() {
        val operation = PendingFolderOperation("Draft", setOf("group"), null, "account-a")
        val original = owner()
        backend.gate = CompletableDeferred()
        backend.afterPrepareGate = CompletableDeferred()
        assertTrue(original.prepareFolderSelection(operation))
        assertFalse(original.prepareFolderSelection(operation))
        idle()
        val running = backend.actionJobs.last()
        rotate()
        assertSame(original, owner())
        assertSame(running, backend.actionJobs.last())
        assertTrue(owner().state.value.preparingFolderSelection)
        backend.gate!!.complete(Unit)
        idle()
        assertTrue(backend.pendingPicker)
        assertNull(owner().state.value.pickerLaunchRequest)
        rotate()
        assertTrue(running.isActive)
        backend.afterPrepareGate!!.complete(Unit)
        idle()
        val request = checkNotNull(owner().state.value.pickerLaunchRequest)
        assertEquals(operation, request.operation)
        assertEquals(backend.pendingPreparationId, request.preparationId)
        assertFalse(owner().state.value.busy)
        assertFalse(owner().state.value.preparingFolderSelection)
        rotate()
        assertEquals(request, owner().state.value.pickerLaunchRequest)
        assertFalse(owner().pickerLaunched("stale-delivery"))
        assertEquals(request, owner().state.value.pickerLaunchRequest)
        assertTrue(owner().pickerLaunched(request.token))
        assertFalse(owner().pickerLaunched(request.token))
        rotate()
        assertNull(owner().state.value.pickerLaunchRequest)
        assertEquals(2, backend.actions.size)
        assertEquals(0, backend.cancelled)
    }

    @Test fun folderLaunchFailureNeedsExplicitRetryAndLocalCancelKeepsPreparationIdentity() {
        val operation = PendingFolderOperation("Draft", emptySet(), null, "account-a")
        assertTrue(owner().prepareFolderSelection(operation))
        idle()
        val first = checkNotNull(owner().state.value.pickerLaunchRequest)
        owner().pickerLaunchFailed(first.token, IllegalStateException("Chooser is unavailable"))
        rotate()
        val failed = checkNotNull(owner().state.value.pickerLaunchRequest)
        assertEquals(first.token, failed.token)
        assertEquals("Chooser is unavailable", failed.failure)
        assertEquals(2, backend.actions.size)
        assertTrue(owner().retryPickerLaunch())
        val retried = checkNotNull(owner().state.value.pickerLaunchRequest)
        assertNotEquals(first.token, retried.token)
        assertEquals(first.preparationId, retried.preparationId)
        assertEquals(first.operation, retried.operation)
        assertNull(retried.failure)
        assertFalse(owner().pickerLaunched(first.token))
        assertEquals(retried, owner().state.value.pickerLaunchRequest)

        backend.cancelGate = CompletableDeferred()
        owner().accessChanged(false)
        assertTrue(owner().cancelPreparedPicker())
        idle()
        assertTrue(owner().state.value.busy)
        assertNull(owner().state.value.pickerLaunchRequest)
        assertTrue(backend.pendingPicker)
        backend.cancelGate!!.complete(Unit)
        idle()
        assertFalse(owner().state.value.busy)
        assertFalse(backend.pendingPicker)
        assertEquals(SyncForegroundAction.CancelPreparedFolderSelection(first.preparationId), backend.actions.last())

        // A rejected preparation before persistence must not reserve this owner forever.
        owner().accessChanged(true)
        idle()
        backend.failure = "Account admission unavailable"
        assertTrue(owner().prepareFolderSelection(operation))
        idle()
        assertFalse(backend.pendingPicker)
        assertNull(owner().state.value.pickerLaunchRequest)
        backend.recoverPersistentError()
        idle()
        assertTrue(owner().prepareFolderSelection(operation))
        idle()
        assertNotNull(owner().state.value.pickerLaunchRequest)
    }

    @Test fun cancelDuringPreparationSettlesLateIntentBeforeReleasingTheOwner() {
        val operation = PendingFolderOperation("Draft", emptySet(), null, "account-a")
        backend.gate = CompletableDeferred()
        backend.afterPrepareGate = CompletableDeferred()
        backend.cancelGate = CompletableDeferred()
        // Keep the UI's pre-admission state while its already-rendered callback remains callable.
        val displayedBeforePreparation = owner().state.value
        var adding = true
        var cancellationCalls = 0
        val retainedClose = {
            closeSyncFolderDraft(owner(),
                cancelPicker = {
                    cancellationCalls++
                    assertTrue(owner().cancelPreparedPicker())
                },
                closeDraft = { adding = false })
        }
        assertFalse(requiresFolderDraftCancellation(displayedBeforePreparation))
        assertTrue(owner().prepareFolderSelection(operation))
        assertTrue(owner().state.value.preparingFolderSelection)
        // Deliberately invoke before idle()/state delivery, not after a new UI is rendered.
        retainedClose()
        assertFalse(adding)
        assertEquals(1, cancellationCalls)
        assertFalse(displayedBeforePreparation.preparingFolderSelection)
        assertNull(owner().state.value.pickerLaunchRequest)
        idle()
        val preparation = backend.actions.last() as SyncForegroundAction.PrepareFolderSelection
        assertFalse(backend.pendingPicker)
        backend.gate!!.complete(Unit)
        idle()
        assertTrue(backend.pendingPicker)
        assertEquals(preparation.preparationId, backend.pendingPreparationId)
        rotate()
        assertTrue(owner().state.value.busy)
        backend.afterPrepareGate!!.complete(Unit)
        idle()
        assertEquals(SyncForegroundAction.CancelPreparedFolderSelection(preparation.preparationId), backend.actions.last())
        assertTrue(owner().state.value.busy)
        assertNull(owner().state.value.pickerLaunchRequest)
        assertFalse(owner().prepareFolderSelection(operation))
        backend.cancelGate!!.complete(Unit)
        idle()
        assertFalse(backend.pendingPicker)
        assertNull(backend.pendingPreparationId)
        assertFalse(owner().state.value.busy)
        assertFalse(owner().state.value.preparingFolderSelection)
        assertNull(owner().state.value.pickerLaunchRequest)
        assertEquals(3, backend.actions.size)

        // A deliberate fresh prepare succeeds, but Cancel still owns its undelivered launch.
        adding = true
        assertTrue(owner().prepareFolderSelection(operation))
        idle()
        val undelivered = checkNotNull(owner().state.value.pickerLaunchRequest)
        assertNotEquals(preparation.preparationId, undelivered.preparationId)
        assertFalse(owner().state.value.preparingFolderSelection)
        assertTrue(requiresFolderDraftCancellation(owner().state.value))
        retainedClose()
        assertFalse(adding)
        assertEquals(2, cancellationCalls)
        assertNull(owner().state.value.pickerLaunchRequest)
        assertFalse(owner().pickerLaunched(undelivered.token))
        idle()
        assertEquals(SyncForegroundAction.CancelPreparedFolderSelection(undelivered.preparationId), backend.actions.last())
        assertFalse(backend.pendingPicker)
        assertNull(backend.pendingPreparationId)
        assertFalse(owner().state.value.busy)
        assertNull(owner().state.value.pickerLaunchRequest)
        assertEquals(5, backend.actions.size)

        // Failed launches retain the existing Close/explicit Retry behavior.
        adding = true
        assertTrue(owner().prepareFolderSelection(operation))
        idle()
        val ready = checkNotNull(owner().state.value.pickerLaunchRequest)
        owner().pickerLaunchFailed(ready.token, IllegalStateException("Chooser unavailable"))
        val failed = checkNotNull(owner().state.value.pickerLaunchRequest)
        assertNotNull(failed.failure)
        assertFalse(requiresFolderDraftCancellation(owner().state.value))
        retainedClose()
        assertFalse(adding)
        assertEquals(2, cancellationCalls)
        assertSame(failed, owner().state.value.pickerLaunchRequest)
        assertTrue(backend.pendingPicker)
        assertTrue(owner().retryPickerLaunch())
        val retried = checkNotNull(owner().state.value.pickerLaunchRequest)
        assertEquals(failed.preparationId, retried.preparationId)
        assertNotEquals(failed.token, retried.token)
        assertTrue(requiresFolderDraftCancellation(owner().state.value))

        // Once launch is acknowledged, ordinary Close must not cancel the external chooser.
        assertTrue(owner().pickerLaunched(retried.token))
        assertNull(owner().state.value.pickerLaunchRequest)
        assertFalse(requiresFolderDraftCancellation(owner().state.value))
        adding = true
        retainedClose()
        assertFalse(adding)
        assertEquals(2, cancellationCalls)
        assertTrue(backend.pendingPicker)
        assertEquals(retried.preparationId, backend.pendingPreparationId)
        assertEquals(6, backend.actions.size)
    }

    @Test fun finishingDuringPreparationWaitsForLatePersistenceAndExactLocalCleanup() {
        val original = owner()
        val operation = PendingFolderOperation("Draft", emptySet(), null, "account-a")
        backend.preparationIgnoresCancellation = true
        backend.gate = CompletableDeferred()
        backend.afterPrepareGate = CompletableDeferred()
        backend.cancelGate = CompletableDeferred()
        assertTrue(original.prepareFolderSelection(operation))
        idle()
        val preparation = backend.actions.last() as SyncForegroundAction.PrepareFolderSelection
        val running = backend.actionJobs.last()
        val current = checkNotNull(controller)
        current.get().finish()
        current.pause().stop().destroy()
        controller = null
        idle()
        assertTrue(running.isCancelled)
        assertFalse(running.isCompleted)
        assertFalse(backend.pendingPicker)
        assertNull(original.state.value.pickerLaunchRequest)

        // Model blocking local admission finishing after cancellation was requested.
        backend.gate!!.complete(Unit)
        idle()
        assertTrue(backend.pendingPicker)
        assertEquals(preparation.preparationId, backend.pendingPreparationId)
        assertFalse(running.isCompleted)
        backend.afterPrepareGate!!.complete(Unit)
        idle()
        assertEquals(SyncForegroundAction.CancelPreparedFolderSelection(preparation.preparationId), backend.actions.last())
        assertTrue(backend.pendingPicker)
        assertTrue(original.state.value.busy)
        assertNull(original.state.value.pickerLaunchRequest)
        backend.cancelGate!!.complete(Unit)
        idle()
        assertFalse(backend.pendingPicker)
        assertTrue(running.isCompleted)
        assertFalse(original.state.value.busy)
        assertNull(original.state.value.pickerLaunchRequest)
        assertFalse(original.prepareFolderSelection(operation))
        assertEquals(1, backend.observerClosed)
    }

    @Test fun finishingBeforeLaunchDeliveryCompletesRetainedPreparationCleanup() {
        val original = owner()
        val originalScope = ReflectionHelpers.getField<CoroutineScope>(original, "scope")
        val parentJob = checkNotNull(originalScope.coroutineContext[Job])
        val operation = PendingFolderOperation("Draft", emptySet(), null, "account-a")
        assertTrue(original.prepareFolderSelection(operation))
        idle()
        val request = checkNotNull(original.state.value.pickerLaunchRequest)
        backend.cancelGate = CompletableDeferred()
        val current = checkNotNull(controller)
        current.get().finish()
        current.pause().stop().destroy()
        controller = null
        idle()

        assertEquals(SyncForegroundAction.CancelPreparedFolderSelection(request.preparationId), backend.actions.last())
        val cleanup = backend.actionJobs.last()
        assertTrue(cleanup.isActive)
        assertFalse(cleanup.isCompleted)
        assertTrue(parentJob.isCancelled)
        assertFalse("Cancelled parent must retain its blocked cleanup child", parentJob.isCompleted)
        assertTrue(backend.pendingPicker)
        assertEquals(request.preparationId, backend.pendingPreparationId)
        assertNull(original.state.value.pickerLaunchRequest)
        assertFalse(original.pickerLaunched(request.token))
        assertFalse(original.prepareFolderSelection(operation))

        // Keep the same journal: cleanup must complete, not just protect a replacement.
        backend.cancelGate!!.complete(Unit)
        idle()
        assertFalse(backend.pendingPicker)
        assertNull(backend.pendingPreparationId)
        assertTrue(cleanup.isCompleted)
        assertFalse(cleanup.isCancelled)
        assertTrue("Parent completes only after exact cleanup returns", parentJob.isCompleted)
        assertEquals(1, backend.observerClosed)
    }

    @Test fun finishingBeforeLaunchDeliverySettlesOnlyTheRetainedPreparation() {
        for (cancelQueuedBehindWork in listOf(false, true)) {
            if (cancelQueuedBehindWork) {
                backend = FakeBackend()
                controller = Robolectric.buildActivity(OwnerActivity::class.java).setup()
                idle()
            }
            val original = owner()
            assertTrue(original.prepareFolderSelection(PendingFolderOperation("Draft", emptySet(), null, "account-a")))
            idle()
            val request = checkNotNull(original.state.value.pickerLaunchRequest)
            if (cancelQueuedBehindWork) {
                backend.gate = CompletableDeferred()
                assertTrue(original.submit(SyncForegroundAction.SyncOne("folder")))
                idle()
                assertTrue(original.cancelPreparedPicker())
                assertNull(original.state.value.pickerLaunchRequest)
                assertTrue(original.state.value.busy)
            }
            backend.cancelGate = CompletableDeferred()
            val current = checkNotNull(controller)
            current.get().finish()
            current.pause().stop().destroy()
            controller = null
            idle()
            assertNull(original.state.value.pickerLaunchRequest)
            assertFalse(original.pickerLaunched(request.token))
            assertEquals(SyncForegroundAction.CancelPreparedFolderSelection(request.preparationId), backend.actions.last())
            assertTrue(backend.pendingPicker)
            // A replacement intent is protected even if it has the same operation fields.
            backend.pendingPreparationId = "new-owner:prepare:1"
            backend.gate?.complete(Unit)
            backend.cancelGate!!.complete(Unit)
            idle()
            assertTrue(backend.pendingPicker)
            assertEquals("new-owner:prepare:1", backend.pendingPreparationId)
            assertEquals(1, backend.observerClosed)
        }
    }

}
