package com.smallthingz.centeralsync

import java.io.Closeable

/** Actual retained execution factory; null means an explicit pre-Begin reporting capacity refusal. */
interface NativeFolderExecutionFactory {
    fun open(binding: NativeFolderExecutionBinding): NativeFolderExecution?
}

data class NativeFolderExecutionBinding(
    val accountId: String,
    val accountGeneration: Long?,
    val providerGeneration: String,
    val attachmentIncarnation: String,
    val bundle: ManagedFolderRunBundle,
    val treeUri: String,
    val mode: SyncMode,
)

/** Owned by the real repository/backend, not by a report query or a presentation receipt. */
interface NativeFolderExecution : Closeable {
    fun begin(): NativeFolderRun
    fun targets(): List<NativeFolderPeerTarget> = emptyList()
    fun check(target: NativeFolderPeerTarget): NativeCompletedDetails = NativeCompletedDetails.Unavailable
    /** Retire admission immediately; an outstanding run still retains its close responsibility. */
    override fun close()
}

interface NativeFolderRun {
    /** All actual admitted folder data requests use this same session. */
    fun request(requestJson: String): String
    /** Called only after the actual repository session and physical-folder owner have closed. */
    fun finish(completed: ManagedFolderRunCompletion?): Boolean
    fun cancel()
}

internal data class NativeAttachmentIdentity(
    val id: String, val accountId: String?, val treeUri: String, val mode: SyncMode, val enabled: Boolean,
) {
    companion object {
        fun of(set: SyncSet) = NativeAttachmentIdentity(set.id, set.accountId, set.treeUri, set.mode, set.enabled)
    }
}

data class NativeFolderPeerTarget(val accountPublicKey: String, val deviceId: String, val generation: Long) {
    init { require(Regex("[0-9a-f]{64}").matches(accountPublicKey) && Regex("[0-9a-f]{64}").matches(deviceId) && generation >= 0) }
}
