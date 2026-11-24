package com.smallthingz.centeral

import android.app.Application
import com.smallthingz.centeralsync.SyncFeatureHost
import com.smallthingz.centeralsync.SyncProviderTransport
import com.smallthingz.centeralsync.SyncRootReservationBackend
import com.smallthingz.centeral.managedsync.ManagedRootBackend
import com.smallthingz.centeral.managedsync.ManagedSyncHost
import com.smallthingz.centeral.managedsync.ManagedSyncProcessOwner
import com.smallthingz.centeral.managedsync.ManagedSyncAccess

/** The Worker can resolve its transport after process recreation without an Activity. */
open class CenteralApplication : Application(), SyncFeatureHost, ManagedSyncHost {
    internal val builtinRequests by lazy { BuiltinProviderRequests(this) }
    internal val managedRoots by lazy { ManagedRootBackend(this) }
    internal val managedSync by lazy { ManagedSyncProcessOwner(this, managedRoots) }
    internal val liveFolders by lazy { com.smallthingz.centeral.livefolder.SafExportProcessOwner(this, managedRoots) }
    internal val sharedFolderInitialInventory by lazy { com.smallthingz.centeral.livefolder.SafCopyInitialInventory(this) }
    internal val sharedFolderCopies get() = com.smallthingz.centeral.livefolder.SafCopyProcessOwner.get(this)
    internal val sharedFolderUploads get() = com.smallthingz.centeral.livefolder.SafUploadProcessOwner.get(this)
    internal val liveFolderDrafts by lazy { com.smallthingz.centeral.livefolder.SafExportDraftProcessOwner(this) }
    internal val managedRemovalRecovery by lazy {
        com.smallthingz.centeral.managedsync.ManagedRemovalRecoveryModel.get(this)
    }
    internal val managedFoldersUi by lazy {
        com.smallthingz.centeral.managedsync.ManagedFoldersUiModel(
            com.smallthingz.centeral.managedsync.ActualManagedFoldersGateway(this))
    }
    override val syncRootReservations: SyncRootReservationBackend get() = managedRoots

    override val managedSyncAccess: ManagedSyncAccess by lazy { ManagedSyncAccess(managedSync) }

    override fun onCreate() {
        super.onCreate()
        // Construction performs no disk or Provider I/O. Until initialized, this object refuses cleanup.
        managedRoots
    }

    override val nativeFolderExecutions: com.smallthingz.centeralsync.NativeFolderExecutionFactory by lazy {
        com.smallthingz.centeralsync.NativeFolderSessionFactory(builtinRequests::nativeFolderSession) { session, reservation ->
            check(reservation != null) { "Folder reservation outcome is unknown; Provider retirement is required." }
            check(org.json.JSONObject(RustBridge.nativeFolderSessionRetire(session, reservation)).getBoolean("admission_retired"))
        }
    }

    override val syncProviderTransport: SyncProviderTransport by lazy {
        builtinRequests.syncTransport()
    }
}

