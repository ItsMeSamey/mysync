package com.smallthingz.centeral.sharedfolders

import com.smallthingz.centeral.nativeui.CenteralButtonTier
import smallthingz.ui.text.NativeTypographyRole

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

/** Lives inside the existing review scroll; confirmation/cancellation remain in the fixed strip. */
internal fun SharedFoldersWorkspaceView.SharedFolderPolicyAudience(preview: SharedFolderPolicyPreviewUi) {
    val details = previewDetails == preview.previewId
    label(when (preview.kind) {
        SharedFolderPolicyPreviewKind.Current -> "Current folder access"
        SharedFolderPolicyPreviewKind.BeforeStart -> "Access after Start"
        SharedFolderPolicyPreviewKind.BeforeApply -> "Access after Apply"
    }, NativeTypographyRole.TITLE_SMALL)
    if (!preview.current) label("Access changed. Review it again before continuing.", error = true)
    if (preview.accounts.isEmpty()) label("No accounts were listed in this preview.")
    preview.accounts.forEach { row ->
        label(row.name?.takeIf { it.isNotBlank() } ?: "Account ${row.accountId.take(12)}", NativeTypographyRole.TITLE_SMALL)
        label(sharedPolicyRequestedLabel(row))
        label(sharedPolicyEffectiveLabel(row))
        if (row.requestedWrite) label("Writing is unavailable for this folder.")
        if (details) {
            label("Account: ${row.accountId}", NativeTypographyRole.BODY_SMALL)
            row.sources.forEach { label("Access source: $it", NativeTypographyRole.BODY_SMALL) }
        }
    }
    if (!preview.remoteDeviceInventoryComplete)
        label("This preview does not list every remote device. Offline devices may connect later.")
    label("Group membership alone does not grant access beyond this folder's effective permissions.")
    button(if (details) "Hide access details" else "Access details", id = "shared:policy-preview-details", tier = CenteralButtonTier.TEXT, click = { previewDetails = if (details) null else preview.previewId; redraw() })
}
