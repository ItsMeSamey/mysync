package com.smallthingz.centeral.sharedfolders

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp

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
@Composable
internal fun SharedFolderPolicyAudience(preview: SharedFolderPolicyPreviewUi) {
    var details by remember(preview.previewId) { mutableStateOf(false) }
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(when (preview.kind) {
            SharedFolderPolicyPreviewKind.Current -> "Current folder access"
            SharedFolderPolicyPreviewKind.BeforeStart -> "Access after Start"
            SharedFolderPolicyPreviewKind.BeforeApply -> "Access after Apply"
        }, style = MaterialTheme.typography.titleSmall)
        if (!preview.current) Text("Access changed. Review it again before continuing.", color = MaterialTheme.colorScheme.error)
        if (preview.accounts.isEmpty()) Text("No accounts were listed in this preview.")
        preview.accounts.forEach { row ->
            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(row.name?.takeIf { it.isNotBlank() } ?: "Account ${row.accountId.take(12)}", style = MaterialTheme.typography.titleSmall)
                Text(sharedPolicyRequestedLabel(row))
                Text(sharedPolicyEffectiveLabel(row))
                if (row.requestedWrite) Text("Writing is unavailable for this folder.")
                if (details) {
                    Text("Account: ${row.accountId}", style = MaterialTheme.typography.bodySmall)
                    row.sources.forEach { Text("Access source: $it", style = MaterialTheme.typography.bodySmall) }
                }
            }
        }
        if (!preview.remoteDeviceInventoryComplete)
            Text("This preview does not list every remote device. Offline devices may connect later.")
        Text("Group membership alone does not grant access beyond this folder's effective permissions.")
        TextButton(onClick = { details = !details }) { Text(if (details) "Hide access details" else "Access details") }
    }
}
