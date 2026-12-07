package com.smallthingz.centeral.managedsync

/** Presentation only: this does not admit approval, retain a URI, or call the Provider. */
internal fun managedReviewIsCurrent(
    owner: ManagedFoldersOwner?,
    state: ManagedFoldersUiState,
    request: ManagedSyncRequestRecord,
): Boolean {
    val binding = state.binding ?: return false
    if (owner == null || state.owner != owner || binding.account != owner.account ||
        binding.accountGeneration != owner.accountGeneration || binding.providerGeneration != owner.providerGeneration ||
        request.intent.expectedAccount != owner.account || request.status != ManagedSyncStatus.Pending) return false
    return state.requests.singleOrNull {
        it.appId == request.appId && it.operationId == request.operationId
    } == request
}

/** Full values from the captured review; never re-fetch or replace an approval intent. */
internal fun managedReviewDetails(request: ManagedSyncRequestRecord): List<String> = buildList {
    add("Application ID: ${request.appId}")
    add("Account: ${request.intent.expectedAccount}")
    add("Folder point: ${request.intent.descriptor.setId}")
    add("Request revision: ${request.revision}")
    request.intent.expectedBundle.forEach { resource ->
        add("Resource: ${resource.key.resourceId}\nKind: ${resource.kind}\nPublic key: ${resource.publicKey}")
    }
}
