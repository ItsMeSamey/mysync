package com.smallthingz.centeralssh

internal data class ShellOwner(val accountId: String, val deviceId: String)
internal data class SavedShell(val id: String, val name: String, val enabled: Boolean = true,
    val owner: ShellOwner? = null)
