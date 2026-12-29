package com.smallthingz.centeral.livefolder

import android.os.Looper
import com.smallthingz.centeral.CenteralApplication
import com.smallthingz.centeral.ProcessAccountOperations

/** Call on the same serialized account/root owner as native export admission.
 * The old preference is read only; no grant take/release, marker write, or
 * native registration occurs here. Re-observe before the actual migration. */
internal fun LegacySharedFolderMigration.inspect(application: CenteralApplication, owner: SafExportOwner,
    existing: List<SafExportRecord>, stopped: Set<LegacySharedFolderMigration.StopKey> = emptySet()): List<LegacySharedFolderMigration.Row> {
    check(Looper.myLooper()!=Looper.getMainLooper())
    fun requireAccount() {
        val state=ProcessAccountOperations.get(application).snapshot()
        check(state.operation==null && state.dashboard.operation==null &&
            state.accountGeneration==owner.accountGeneration &&
            state.identity?.let {it.authenticated && it.publicId==owner.account}==true)
    }
    requireAccount()
    val rows=application.getSharedPreferences("shared-trees",0).all
    val grants=application.contentResolver.persistedUriPermissions.map {
        LegacySharedFolderMigration.Grant(it.uri,it.isReadPermission,it.isWritePermission)
    }
    val result=plan(owner.account,rows,grants,existing,stopped)
    requireAccount()
    return result
}
