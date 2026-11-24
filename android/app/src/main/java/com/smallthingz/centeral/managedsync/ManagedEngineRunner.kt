package com.smallthingz.centeral.managedsync

import android.content.Context
import com.smallthingz.centeralsync.ManagedFolderEngine
import com.smallthingz.centeralsync.ManagedFolderEngineBinding
import com.smallthingz.centeralsync.ManagedFolderEngineOutcome
import com.smallthingz.centeralsync.ManagedFolderRunProgress
import com.smallthingz.centeralsync.SyncProviderTransport

internal interface ManagedEngineRunner {
    suspend fun run(context: Context, binding: ManagedFolderEngineBinding, transport: SyncProviderTransport,
        onProgress: (ManagedFolderRunProgress?) -> Unit,
        onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome
    suspend fun remove(context: Context, binding: ManagedFolderEngineBinding,
        onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome
    suspend fun recover(context: Context, binding: ManagedFolderEngineBinding, admit: () -> Unit,
        onClosed: (ManagedFolderEngineOutcome) -> Unit): ManagedFolderEngineOutcome
}
internal object ActualManagedEngineRunner : ManagedEngineRunner {
    override suspend fun run(context: Context, binding: ManagedFolderEngineBinding, transport: SyncProviderTransport,
        onProgress: (ManagedFolderRunProgress?) -> Unit,
        onClosed: (ManagedFolderEngineOutcome) -> Unit) = ManagedFolderEngine.run(context, binding, transport, onProgress, onClosed)
    override suspend fun remove(context: Context, binding: ManagedFolderEngineBinding,
        onClosed: (ManagedFolderEngineOutcome) -> Unit) = ManagedFolderEngine.removeLocal(context, binding, onClosed)
    override suspend fun recover(context: Context, binding: ManagedFolderEngineBinding, admit: () -> Unit,
        onClosed: (ManagedFolderEngineOutcome) -> Unit) = ManagedFolderEngine.recoverLocal(context, binding, admit, onClosed)
}
