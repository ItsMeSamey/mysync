package com.smallthingz.centeral.managedsync

/** Application-owned lookup handle. It does not expose a runtime, native command or constructor to callers. */
class ManagedSyncAccess internal constructor(private val owner: ManagedSyncProcessOwner) {
    internal suspend fun runtime(account: String, accountGeneration: Long, providerGeneration: String,
        ownerNonce: String): ManagedSyncRuntime? =
        owner.managedSyncRuntime(account, accountGeneration, providerGeneration, ownerNonce)
}
