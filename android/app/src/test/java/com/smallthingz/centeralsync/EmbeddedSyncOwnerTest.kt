package com.smallthingz.centeralsync

import android.os.Looper
import kotlinx.coroutines.CompletableDeferred
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
class EmbeddedSyncOwnerTest {
    private class Backend : SyncForegroundBackend {
        val actions = mutableListOf<SyncForegroundAction>()
        var preparation: String? = null
        var account = ACCOUNT_A
        var discovered = emptyList<AvailableSet>()
        var published = emptyList<AvailableSet>()
        var heldSync: CompletableDeferred<Unit>? = null
        override fun snapshot() = SyncForegroundSnapshot(accountId = account, available = published)
        override fun hasPendingPicker() = preparation != null
        override fun observe(changed: () -> Unit) = AutoCloseable { }
        override suspend fun execute(action: SyncForegroundAction) {
            actions += action
            if (action is SyncForegroundAction.SyncOne) heldSync?.await()
            if (action == SyncForegroundAction.RefreshAndSync) published = discovered
            when (action) {
                is SyncForegroundAction.PrepareFolderSelection -> preparation = action.preparationId
                is SyncForegroundAction.CancelPreparedFolderSelection -> {
                    if (preparation == action.preparationId) preparation = null
                }
                else -> Unit
            }
        }
    }

    private lateinit var store: ViewModelStore
    private lateinit var backend: Backend
    private lateinit var owner: SyncForegroundOwner

    @Before fun prepare() {
        store = ViewModelStore()
        backend = Backend()
        val holder = object : ViewModelStoreOwner { override val viewModelStore = store }
        val factory = object : ViewModelProvider.Factory {
            override fun <T : ViewModel> create(modelClass: Class<T>): T {
                require(modelClass == SyncForegroundOwner::class.java)
                @Suppress("UNCHECKED_CAST")
                return SyncForegroundOwner(backend) as T
            }
        }
        owner = ViewModelProvider(holder, factory)[SyncForegroundOwner::class.java]
    }

    @After fun finish() { store.clear(); idle() }
    private fun idle() = shadowOf(Looper.getMainLooper()).idle()
    private fun show() { owner.embeddedContextChanged(ACCOUNT_A, 1L, true); idle() }
    private fun prepareChooser(): SyncPickerLaunch {
        assertTrue(owner.prepareFolderSelection(PendingFolderOperation("Owned folder", emptySet(), null, ACCOUNT_A)))
        idle()
        return requireNotNull(owner.state.value.pickerLaunchRequest)
    }

    @Test fun hiddenWorkspaceDoesNotDiscoverAndVisibleWorkspaceRefreshesOnce() {
        owner.embeddedContextChanged(ACCOUNT_A, 1L, false)
        idle()
        assertTrue(backend.actions.isEmpty())
        show()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync), backend.actions)
        owner.embeddedContextChanged(ACCOUNT_A, 1L, false)
        assertFalse(owner.submit(SyncForegroundAction.RefreshAndSync))
        idle()
        assertEquals(1, backend.actions.size)
        val fresh = AvailableSet("fresh-space", "Fresh folder", ACCOUNT_A)
        backend.discovered = listOf(fresh)
        show()
        owner.embeddedContextChanged(ACCOUNT_A, 1L, true)
        owner.embeddedContextChanged(ACCOUNT_A, 1L, true)
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync, SyncForegroundAction.RefreshAndSync), backend.actions)
        assertEquals(listOf(fresh), owner.state.value.snapshot.available)
    }

    @Test fun retainedVisibleFolderRefreshesOnForegroundReturnButNotRepeatedResume() {
        owner.embeddedLifecycleChanged(false)
        owner.embeddedContextChanged(ACCOUNT_A, 1L, true)
        idle()
        assertTrue(backend.actions.isEmpty())
        owner.embeddedLifecycleChanged(true)
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync), backend.actions)
        owner.embeddedLifecycleChanged(false)
        assertFalse(owner.submit(SyncForegroundAction.RefreshAndSync))
        val fresh = AvailableSet("returned-space", "Shared while away", ACCOUNT_A)
        backend.discovered = listOf(fresh)
        owner.embeddedLifecycleChanged(true)
        owner.embeddedLifecycleChanged(true)
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync, SyncForegroundAction.RefreshAndSync), backend.actions)
        assertEquals(listOf(fresh), owner.state.value.snapshot.available)
        owner.embeddedContextChanged(ACCOUNT_A, 1L, false)
        owner.embeddedLifecycleChanged(false)
        owner.embeddedLifecycleChanged(true)
        idle()
        assertEquals(2, backend.actions.size)
        owner.embeddedContextChanged(ACCOUNT_A, 1L, true, enabled = false)
        owner.embeddedLifecycleChanged(false)
        owner.embeddedLifecycleChanged(true)
        idle()
        assertEquals(2, backend.actions.size)
        assertFalse(owner.submit(SyncForegroundAction.RefreshAndSync))
    }

    @Test fun newPresentationWaitsForItsOwnPaneBeforeRetainedOwnerRefreshes() {
        show()
        val request = prepareChooser()
        assertTrue(owner.pickerLaunched(request.token))
        val before = backend.actions.toList()
        owner.embeddedPresentationAttached()
        owner.embeddedLifecycleChanged(true)
        idle()
        assertEquals("First resume must not reuse the previous Activity's visible pane", before, backend.actions)
        assertEquals("Launched picker journal must survive presentation replacement", request.preparationId, backend.preparation)
        assertFalse(owner.submit(SyncForegroundAction.RefreshAndSync))
        owner.embeddedContextChanged(ACCOUNT_A, 1L, false)
        idle()
        assertEquals(before, backend.actions)
        owner.embeddedContextChanged(ACCOUNT_A, 1L, true)
        idle()
        assertEquals(before + SyncForegroundAction.RefreshAndSync, backend.actions)
        assertEquals(request.preparationId, backend.preparation)
    }

    @Test fun foregroundReturnCoalescesBehindOwnedWorkAndStillUsesRefreshAndSync() {
        show()
        val gate = CompletableDeferred<Unit>()
        backend.heldSync = gate
        try {
            assertTrue(owner.submit(SyncForegroundAction.SyncOne("existing-folder")))
            idle()
            assertTrue(owner.state.value.busy)
            owner.embeddedPresentationAttached()
            owner.embeddedLifecycleChanged(true)
            idle()
            assertTrue("Presentation replacement must not cancel owned sync", owner.state.value.busy)
            assertEquals(2, backend.actions.size)
            owner.embeddedContextChanged(ACCOUNT_A, 1L, true)
            val fresh = AvailableSet("queued-space", "Shared during sync", ACCOUNT_A)
            backend.discovered = listOf(fresh)
            repeat(2) {
                owner.embeddedLifecycleChanged(false)
                owner.embeddedLifecycleChanged(true)
            }
            idle()
            assertEquals(2, backend.actions.size)
            assertTrue(owner.state.value.busy)
            gate.complete(Unit)
            idle()
            assertFalse(owner.state.value.busy)
            assertEquals(listOf(SyncForegroundAction.RefreshAndSync,
                SyncForegroundAction.SyncOne("existing-folder"), SyncForegroundAction.RefreshAndSync), backend.actions)
            assertEquals(listOf(fresh), owner.state.value.snapshot.available)
        } finally {
            gate.complete(Unit)
            idle()
        }
    }

    @Test fun changedSessionCancelsExactUnlaunchedPreparationBeforeItCanBeReplayed() {
        show()
        val request = prepareChooser()
        owner.embeddedContextChanged(ACCOUNT_A, 2L, true)
        assertNull(owner.state.value.pickerLaunchRequest)
        idle()
        val cancellations = backend.actions.filterIsInstance<SyncForegroundAction.CancelPreparedFolderSelection>()
        assertEquals(listOf(request.preparationId), cancellations.map { it.preparationId })
        assertNull(backend.preparation)
        assertFalse(owner.pickerLaunched(request.token))
    }

    @Test fun changedAccountPreservesAlreadyLaunchedJournalForBoundResultSettlement() {
        show()
        val request = prepareChooser()
        assertTrue(owner.pickerLaunched(request.token))
        backend.account = ACCOUNT_B
        owner.embeddedContextChanged(ACCOUNT_B, 2L, false)
        idle()
        assertEquals(request.preparationId, backend.preparation)
        assertTrue(backend.actions.none { it is SyncForegroundAction.CancelPreparedFolderSelection })
        assertFalse(owner.submit(SyncForegroundAction.RefreshAndSync))
    }

    @Test fun disabledVisibleWorkspaceRejectsNewIntentsAndResumesOnEnable() {
        show()
        owner.embeddedContextChanged(ACCOUNT_A, 1L, visible = true, enabled = false)
        assertFalse(owner.submit(SyncForegroundAction.RefreshAndSync))
        assertFalse(owner.prepareFolderSelection(PendingFolderOperation("Kept draft", emptySet(), null, ACCOUNT_A)))
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync), backend.actions)
        owner.embeddedContextChanged(ACCOUNT_A, 1L, visible = true, enabled = true)
        idle()
        assertEquals(listOf(SyncForegroundAction.RefreshAndSync, SyncForegroundAction.RefreshAndSync), backend.actions)
    }

    @Test fun disablingWithoutAccountChangeCancelsOnlyUnlaunchedPreparation() {
        show()
        val request = prepareChooser()
        owner.embeddedContextChanged(ACCOUNT_A, 1L, visible = true, enabled = false)
        assertNull(owner.state.value.pickerLaunchRequest)
        idle()
        val cancellations = backend.actions.filterIsInstance<SyncForegroundAction.CancelPreparedFolderSelection>()
        assertEquals(listOf(request.preparationId), cancellations.map { it.preparationId })
        assertNull(backend.preparation)
        assertEquals(1, backend.actions.count { it == SyncForegroundAction.RefreshAndSync })
        assertFalse(owner.pickerLaunched(request.token))
        owner.embeddedContextChanged(ACCOUNT_A, 1L, visible = true, enabled = true)
        idle()
        assertNull(owner.state.value.pickerLaunchRequest)
    }

    @Test fun disabledWorkspaceKeepsLaunchedJournalAndQueuesItsRefresh() {
        show()
        val request = prepareChooser()
        assertTrue(owner.pickerLaunched(request.token))
        owner.embeddedContextChanged(ACCOUNT_A, 1L, visible = true, enabled = false)
        owner.pickerReady()
        idle()
        assertEquals(request.preparationId, backend.preparation)
        assertTrue(backend.actions.none { it is SyncForegroundAction.CancelPreparedFolderSelection })
        assertEquals(1, backend.actions.count { it == SyncForegroundAction.RefreshAndSync })
        owner.embeddedContextChanged(ACCOUNT_A, 1L, visible = true, enabled = true)
        idle()
        assertEquals(2, backend.actions.count { it == SyncForegroundAction.RefreshAndSync })
    }

    companion object {
        private const val ACCOUNT_A = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        private const val ACCOUNT_B = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    }
}
