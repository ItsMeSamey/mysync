package com.smallthingz.centeral.sharedfolders

/** Display evidence from one checked native preview, never an approval or replacement policy. */
internal data class SharedFolderPolicyAccountUi(
    val accountId: String,
    val name: String?,
    val requestedRead: Boolean,
    val requestedWrite: Boolean,
    val effectiveRead: Boolean,
    val effectiveWrite: Boolean,
    val sources: List<String>,
) {
    init {
        require(accountId.isNotBlank())
        require(!requestedWrite || requestedRead)
        require(!effectiveWrite) // This product supports read-only folder exports.
        require(!effectiveRead || requestedRead)
    }
}
// accountId is an opaque choice key: an account, an existing group, or the read ceiling.
internal data class SharedFolderPolicyChoiceUi(val accountId: String, val name: String?, val read: Boolean,
    val retainedWrite: Boolean = false, val unavailable: Boolean = false, val edited: Boolean = false)

internal enum class SharedFolderPolicyPreviewKind { Current, BeforeStart, BeforeApply }
internal data class SharedFolderPolicyPreviewUi(
    val previewId: String,
    val current: Boolean,
    val accounts: List<SharedFolderPolicyAccountUi>,
    val remoteDeviceInventoryComplete: Boolean,
    val kind: SharedFolderPolicyPreviewKind = SharedFolderPolicyPreviewKind.Current,
) {
    init {
        require(previewId.isNotBlank())
        require(accounts.map { it.accountId }.distinct().size == accounts.size)
    }
}

internal fun sharedPolicyRequestedLabel(row: SharedFolderPolicyAccountUi): String = when {
    row.requestedWrite -> "Requested: Read and write"
    row.requestedRead -> "Requested: Read"
    else -> "Requested: No access"
}

internal fun sharedPolicyEffectiveLabel(row: SharedFolderPolicyAccountUi): String =
    if (row.effectiveRead) "Effective access: Read-only" else "Effective access: No access"
