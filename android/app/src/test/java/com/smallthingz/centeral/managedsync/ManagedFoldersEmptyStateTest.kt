package com.smallthingz.centeral.managedsync

import org.junit.Assert.*
import org.junit.Test

class ManagedFoldersEmptyStateTest {
    private val owner = ManagedFoldersOwner("a".repeat(64), 2, "b".repeat(64))
    private val binding = ManagedNativeBinding(owner.account, owner.accountGeneration, owner.providerGeneration, "c".repeat(32))
    private val loaded = ManagedFoldersUiState(owner = owner, binding = binding)

    @Test fun initialReplacedAndFailedOwnersNeverClaimCompleteEmptyLists() {
        for ((current, state) in listOf(
            null to loaded,
            owner.copy(accountGeneration = 3) to loaded,
            owner to loaded.copy(binding = null),
            owner to loaded.copy(binding = binding.copy(account = "d".repeat(64))),
            owner to loaded.copy(binding = binding.copy(accountGeneration = 1)),
            owner to loaded.copy(binding = binding.copy(providerGeneration = "e".repeat(64))),
            owner to loaded.copy(busy = true),
            owner to loaded.copy(error = "The retained owner changed"),
        )) {
            assertNotEquals("No pending requests.", managedRequestsEmptyMessage(current, state))
            assertNotEquals("No saved folders in this view.", managedFoldersEmptyMessage(current, state))
        }
    }

    @Test fun partialRequestPagesStayExplicitWhileCurrentSavedFoldersAreComplete() {
        val partial = loaded.copy(nextPage = ManagedPageCursor("org.example.browser", "d".repeat(32), 1))
        assertEquals("No pending requests found so far.", managedRequestsEmptyMessage(owner, partial))
        assertEquals("No saved folders in this view.", managedFoldersEmptyMessage(owner, partial))
        assertEquals("No pending requests.", managedRequestsEmptyMessage(owner, loaded))
        assertEquals("Updating requests...", managedRequestsEmptyMessage(owner, partial.copy(busy = true)))
        assertEquals("Requests could not be checked. Refresh to try again.",
            managedRequestsEmptyMessage(owner, partial.copy(error = "Refresh failed")))
    }
}
