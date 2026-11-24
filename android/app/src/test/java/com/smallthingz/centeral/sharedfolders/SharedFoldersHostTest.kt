package com.smallthingz.centeral.sharedfolders

import androidx.compose.runtime.mutableStateOf
import com.smallthingz.centeral.transfer.FilesPane
import org.junit.Assert.*
import org.junit.Test

class SharedFoldersHostTest {
    private val owner = SharedFoldersOwner("account-original", 4, "device-original", "provider-original", "centeral", "runtime-original")
    private val context = SharedFoldersContext(owner, 7)
    private val export = SharedFolderExport(owner.accountId, owner.deviceId, owner.appId, "export-original", 2, "resource-original")
    private val empty = SharedFoldersPage.Overview(SharedFolderListing.Ready(emptyList()), SharedFolderListing.Ready(emptyList()))
    private fun state() = SharedFoldersHostState(SharedFoldersSnapshot(context, owner, empty, SharedFoldersAvailability.Ready),
        SharedFoldersCapability.entries.toSet())
    private class Host(initial: SharedFoldersHostState) : SharedFoldersHostBinding {
        override val state = mutableStateOf(initial)
        val sent = mutableListOf<SharedFoldersIntent>()
        override fun dispatch(intent: SharedFoldersIntent) { sent += intent }
    }

    @Test fun onlyActualCapabilitiesEnableTheirOwnActions() {
        assertNull(sharedFoldersRoute(null, null))
        assertNull(sharedFoldersRoute(Host(state().copy(capabilities = emptySet())), null))
        val browseOnly = Host(state().copy(capabilities = setOf(SharedFoldersCapability.Browse)))
        val browseRoute = checkNotNull(sharedFoldersRoute(browseOnly, null))
        assertEquals(SharedFoldersRouteMode.Usable, browseRoute.mode)
        assertFalse(browseRoute.ui.accepts(SharedFoldersIntent.SelectFolder(context)))
        assertTrue(browseRoute.ui.accepts(SharedFoldersIntent.Refresh(context)))
        val host = Host(state())
        assertEquals(SharedFoldersRouteMode.Usable, sharedFoldersRoute(host, null)?.mode)
        host.state.value = host.state.value.copy(ui = host.state.value.ui.copy(currentOwner = null))
        assertNull(sharedFoldersRoute(host, null))
    }

    @Test fun replacedRuntimeKeepsOnlyOriginalCleanupReachableUntilSettlement() {
        val row = SharedFolderRow(export, "Photos", "This device", "Family", SharedFolderOwnerState.Sharing)
        val old = Host(state().copy(ui = state().ui.copy(page = empty.copy(own = SharedFolderListing.Ready(listOf(row))))))
        val replacement = Host(state().copy(ui = state().ui.copy(context = context.copy(owner = owner.copy(providerGeneration = "new-provider")))))
        val route = checkNotNull(sharedFoldersRoute(replacement, old))
        assertSame(old, route.binding)
        assertEquals(SharedFoldersRouteMode.CleanupOnly, route.mode)
        assertFalse(route.dispatch(SharedFoldersIntent.SelectFolder(context), replacement))
        assertTrue(route.dispatch(SharedFoldersIntent.Stop(context, export), replacement))
        assertEquals(listOf(SharedFoldersIntent.Stop(context, export)), old.sent)
        assertTrue(replacement.sent.isEmpty())
        assertSame(old, checkNotNull(sharedFoldersRoute(null, old)).binding)
        old.state.value = old.state.value.copy(ui = old.state.value.ui.copy(page = empty))
        assertNull(sharedFoldersRoute(null, old))
    }

    @Test fun callbackCannotRetargetAfterRuntimeOrPublishedRevisionChanges() {
        val original = Host(state())
        val route = checkNotNull(sharedFoldersRoute(original, null))
        val replacement = Host(state())
        val select = SharedFoldersIntent.SelectFolder(context)
        assertFalse(route.dispatch(select, replacement))
        assertTrue(original.sent.isEmpty())
        original.state.value = original.state.value.copy(ui = original.state.value.ui.copy(context = context.copy(revision = 8)))
        assertFalse(route.dispatch(select, original))
        assertTrue(original.sent.isEmpty())
        assertTrue(replacement.sent.isEmpty())
    }

    @Test fun existingWiresAndDefaultRemainStableWhenFourthPaneIsAbsent() {
        assertEquals(listOf("sync", "send", "apps", "shared"), FilesPane.entries.map { it.wire })
        for (wire in listOf("sync", "send", "apps")) {
            assertEquals(wire, sharedFoldersFilesMode(wire, false))
            assertEquals(wire, sharedFoldersFilesMode(wire, true))
        }
        assertEquals("sync", sharedFoldersFilesMode("shared", false))
        assertEquals("shared", sharedFoldersFilesMode("shared", true))
    }
}
