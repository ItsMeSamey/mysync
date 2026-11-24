package com.smallthingz.centeral.managedsync

/** Presentation only; never infer an empty result from a missing or retired owner. */
private fun currentEmptySnapshot(owner: ManagedFoldersOwner?, state: ManagedFoldersUiState): Boolean {
    val binding = state.binding ?: return false
    return owner != null && state.owner == owner && binding.account == owner.account &&
        binding.accountGeneration == owner.accountGeneration && binding.providerGeneration == owner.providerGeneration
}

internal fun managedRequestsEmptyMessage(owner: ManagedFoldersOwner?, state: ManagedFoldersUiState): String = when {
    owner == null || state.owner != owner -> "Requests are unavailable until the account is ready."
    state.busy -> "Updating requests..."
    state.error != null -> "Requests could not be checked. Refresh to try again."
    !currentEmptySnapshot(owner, state) -> "Refresh to load requests."
    state.nextPage != null -> "No pending requests found so far."
    else -> "No pending requests."
}

internal fun managedFoldersEmptyMessage(owner: ManagedFoldersOwner?, state: ManagedFoldersUiState): String = when {
    owner == null || state.owner != owner -> "Saved folders are unavailable until the account is ready."
    state.busy -> "Updating saved folders..."
    state.error != null -> "Saved folders could not be checked. Refresh to try again."
    !currentEmptySnapshot(owner, state) -> "Refresh to load saved folders."
    else -> "No saved folders in this view."
}
