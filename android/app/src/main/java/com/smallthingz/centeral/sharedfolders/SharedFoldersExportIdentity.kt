package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.livefolder.SafExportOwner
import com.smallthingz.centeral.livefolder.SafExportRecord

/** Typed identity mapping only. A persisted Active intention is not proof of a live sharing lease. */
internal fun SafExportOwner.sharedFoldersOwner() = SharedFoldersOwner(
    accountId = account,
    accountGeneration = accountGeneration,
    deviceId = device,
    providerGeneration = providerGeneration,
    appId = app,
    runtimeNonce = nonce,
)

/** Local tree/document URIs never become remote entries, identity details or action identifiers. */
internal fun SafExportRecord.sharedFolderExport() = SharedFolderExport(
    accountId = owner.account,
    deviceId = owner.device,
    appId = owner.app,
    exportId = id,
    exportRevision = exportRevision,
    resourceBinding = listOf(resource.appId, resource.resourceId, resource.publicKey, rootIdentity)
        .joinToString(separator = "") { "${it.length}:$it" },
)
