package com.smallthingz.centeral

import com.smallthingz.centeral.network.VpnWire
import com.smallthingz.centeral.transfer.FileTransferProvider

/** Main-owned integrations retain their feature's worker and configuration lifecycle. */
internal enum class BuiltInIntegration { FolderSync, FileSending, Tunnels, Internet }

internal fun builtInIntegration(appId: String): BuiltInIntegration? = when (appId) {
    BuildConfig.BUILTIN_SYNC_APP_ID -> BuiltInIntegration.FolderSync
    FileTransferProvider.applicationId() -> BuiltInIntegration.FileSending
    BuildConfig.BUILTIN_TUNNELS_APP_ID -> BuiltInIntegration.Tunnels
    VpnWire.APP_ID -> BuiltInIntegration.Internet
    else -> null
}
