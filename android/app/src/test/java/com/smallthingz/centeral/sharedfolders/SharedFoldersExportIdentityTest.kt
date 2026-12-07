package com.smallthingz.centeral.sharedfolders

import android.app.Application
import com.smallthingz.centeral.livefolder.SafExportOwner
import com.smallthingz.centeral.livefolder.SafExportPhase
import com.smallthingz.centeral.livefolder.SafExportRecord
import com.smallthingz.centeral.livefolder.SafExportResource
import com.smallthingz.centeral.livefolder.SafExportRuntimeView
import com.smallthingz.centeral.livefolder.SafExportStatus
import com.smallthingz.centeral.livefolder.SafProviderClosureKind
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.LooperMode

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, manifest = Config.NONE)
@LooperMode(LooperMode.Mode.PAUSED)
class SharedFoldersExportIdentityTest {
    private val owner = SafExportOwner("a".repeat(64), 4, "b".repeat(64), "centeral", "c".repeat(64), "d".repeat(32))
    private val resource = SafExportResource("centeral", "photos", "e".repeat(64))
    private fun record() = SafExportRecord("f".repeat(32), 5, owner, resource, "content://folder.provider/tree/root",
        "Photos", "1".repeat(32), 3, SafExportPhase.Reserved, null)

    @Test fun originalOwnerNonceAndGenerationRemainPartOfActionContext() {
        val mapped = owner.sharedFoldersOwner()
        assertEquals(owner.account, mapped.accountId)
        assertEquals(owner.accountGeneration, mapped.accountGeneration)
        assertEquals(owner.device, mapped.deviceId)
        assertEquals(owner.app, mapped.appId)
        assertEquals(owner.providerGeneration, mapped.providerGeneration)
        assertEquals(owner.nonce, mapped.runtimeNonce)
        assertNotEquals(mapped, owner.copy(nonce = "2".repeat(32)).sharedFoldersOwner())
        assertNotEquals(mapped, owner.copy(accountGeneration = 5).sharedFoldersOwner())
    }

    @Test fun exactResourceAndExportIdentityDoNotExposeLocalTreeOrInferActivation() {
        val original = record()
        val mapped = original.sharedFolderExport()
        assertEquals(original.id, mapped.exportId)
        assertEquals(original.exportRevision, mapped.exportRevision)
        assertFalse(mapped.resourceBinding.contains("content://"))
        assertFalse(mapped.resourceBinding.contains(original.tree))
        assertNotEquals(mapped, original.copy(resource = resource.copy(publicKey = "2".repeat(64))).sharedFolderExport())
        assertNotEquals(mapped, original.copy(rootIdentity = "2".repeat(32)).sharedFolderExport())
        assertNotEquals(mapped, original.copy(exportRevision = 4).sharedFolderExport())
        // Store transitions preserve export identity but cannot manufacture a usable host or session.
        assertEquals(mapped, original.copy(revision = 6, phase = SafExportPhase.Active, providerInstance = "old-provider").sharedFolderExport())
        assertEquals(mapped, original.copy(revision = 7, phase = SafExportPhase.Stopping).sharedFolderExport())
        assertNull(sharedFoldersRoute(null, null))
    }

    @Test fun runtimeProjectionCannotTurnPrimitiveReadSupportIntoCopyOrUsablePane() {
        val view = SafExportRuntimeView(record(), SafExportStatus.Active, true, false, false, false, false, null, true)
        val state = view.sharedFoldersHostState(9, owner, "This device", "Family")
        assertEquals(SharedFolderOwnerState.Starting,
            ((state.ui.page as SharedFoldersPage.Overview).own as SharedFolderListing.Ready<SharedFolderRow>).entries.single().ownerState)
        val published = view.copy(published = true).sharedFoldersHostState(10, owner, "This device", "Family")
        assertEquals(SharedFolderOwnerState.Sharing,
            ((published.ui.page as SharedFoldersPage.Overview).own as SharedFolderListing.Ready<SharedFolderRow>).entries.single().ownerState)
        assertFalse(state.usable)
        assertTrue(state.capabilities.isEmpty())
        assertEquals(SharedFoldersAvailability.Unavailable, state.ui.availability)
        assertFalse(state.ui.accepts(SharedFoldersIntent.SelectFolder(state.ui.context)))
        assertTrue(state.ui.accepts(SharedFoldersIntent.Stop(state.ui.context, record().sharedFolderExport())))
        assertNull(state.cleanupEvidence?.activeTicket)
        assertEquals(false, state.cleanupEvidence?.providerJoined)
        assertTrue(state.hasRetainedWork)
        val failedPump = view.copy(hostPumpJoined = false, hostPumpFailure = "IOException")
            .sharedFoldersHostState(10, owner, "This device", "Family")
        assertTrue(failedPump.ui.accepts(SharedFoldersIntent.FinishSharingCleanup(failedPump.ui.context, record().sharedFolderExport())))
        assertEquals("IOException", failedPump.cleanupEvidence?.hostPumpFailure)
    }

    @Test fun typedSettlementKeepsEveryUnjoinedOriginalOperationVisible() {
        val closed = SafExportRuntimeView(record(), SafExportStatus.Settled, true, true, true, true, false, null,
            providerClosureKind = SafProviderClosureKind.OriginalProviderJoined)
        assertFalse(closed.sharedFoldersHostState(12, owner, null, "Family").hasRetainedWork)
        assertFalse(closed.copy(providerJoined = false, providerClosureKind = SafProviderClosureKind.NoNativeOwner)
            .sharedFoldersHostState(12, owner, null, "Family").hasRetainedWork)
        assertFalse(closed.copy(providerClosureKind = SafProviderClosureKind.NoApprovalEntered)
            .sharedFoldersHostState(12, owner, null, "Family").hasRetainedWork)
        val pending = listOf(closed.copy(localIoJoined = false), closed.copy(hostPumpJoined = false), closed.copy(copyOwnersJoined = false), closed.copy(providerJoined = false),
            closed.copy(reservationSettled = false), closed.copy(foregroundReleased = false),
            closed.copy(pendingNativeInvocation = true), closed.copy(activeTicket = "original-ticket"),
            closed.copy(providerClosureKind = SafProviderClosureKind.Pending),
            closed.copy(providerJoined = false, providerClosureKind = SafProviderClosureKind.NoApprovalEntered))
        for (view in pending) {
            val state = view.sharedFoldersHostState(12, owner.copy(nonce = "2".repeat(32)), null, "Family")
            assertTrue(state.hasRetainedWork)
            assertFalse(state.usable)
            assertEquals(owner.sharedFoldersOwner(), state.ui.context.owner)
            assertTrue(state.ui.accepts(SharedFoldersIntent.FinishSharingCleanup(state.ui.context, record().sharedFolderExport())))
            assertFalse(state.ui.accepts(SharedFoldersIntent.FinishSharingCleanup(state.ui.context,
                record().sharedFolderExport().copy(exportRevision = 99))))
            assertEquals(view.localIoJoined, state.cleanupEvidence?.localIoJoined)
            assertEquals(view.hostPumpJoined, state.cleanupEvidence?.hostPumpJoined)
            assertEquals(view.providerJoined, state.cleanupEvidence?.providerJoined)
            assertEquals(view.reservationSettled, state.cleanupEvidence?.reservationSettled)
            assertEquals(view.foregroundReleased, state.cleanupEvidence?.foregroundReleased)
            assertEquals(view.providerClosureKind.name, state.cleanupEvidence?.providerClosureKind?.name)
        }
    }
}
