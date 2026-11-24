package com.smallthingz.centeralsync

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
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

@Composable
internal fun SyncSharingButtons(set: SyncSet, groups: List<Group>, sharingKnown: Boolean,
    enabled: Boolean, refresh: () -> Unit, review: (String, Boolean) -> Unit, showSummary: Boolean = true) {
    var choosing by remember(set.id, set.accountId) { mutableStateOf(false) }
    if (showSummary) Text(folderSharingSummary(set, groups, sharingKnown), style = MaterialTheme.typography.bodySmall)
    TextButton(enabled = enabled, onClick = { choosing = true }, modifier = Modifier.fillMaxWidth()) {
        Text("Manage sharing")
    }
    if (choosing) AlertDialog(
        onDismissRequest = { choosing = false },
        title = { Text("Sharing · ${set.name}") },
        text = {
            Column(Modifier.heightIn(max = 420.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("Choose a group to share this folder, or review current access. Changes require confirmation.")
                TextButton(enabled = enabled, onClick = refresh) { Text("Refresh sharing") }
                if (!sharingKnown) Text("Access could not be confirmed. Refresh sharing before reviewing a change.")
                else {
                    if (groups.isEmpty()) Text("No groups are available. Create or join a group in Centeral, then refresh sharing.")
                    groups.sortedWith(compareBy<Group> { it.name }.thenBy { it.id }).forEach { group ->
                        HorizontalDivider()
                        Text(group.name.ifBlank { "Unnamed group" }, style = MaterialTheme.typography.titleSmall)
                        Text(folderGroupAccessLabel(set, group))
                        SelectionContainer { Text("Group ID: ${group.id}", style = MaterialTheme.typography.bodySmall) }
                        if (group.id in set.groupIds) Text("Saved sync requires this group to have the complete folder.",
                            style = MaterialTheme.typography.bodySmall)
                        if (!group.canShareNewSpace) Text("Only a current group administrator can change sharing.",
                            style = MaterialTheme.typography.bodySmall)
                        else {
                            if (set.mode.publishes) {
                                TextButton(enabled = enabled, onClick = { choosing = false; review(group.id, false) }) {
                                    Text(if (sharedFolderResourceCount(set, group) == 3) "Review sharing" else "Share folder…")
                                }
                            } else Text("Receive-only folders cannot grant new access. You can stop existing sharing.",
                                style = MaterialTheme.typography.bodySmall)
                            if ((sharedFolderResourceCount(set, group) ?: 0) > 0) {
                                TextButton(enabled = enabled, onClick = { choosing = false; review(group.id, true) }) {
                                    Text("Stop sharing…")
                                }
                            }
                        }
                    }
                    val missing = set.groupIds - groups.map { it.id }.toSet()
                    missing.sorted().forEach { id ->
                        HorizontalDivider()
                        Text("Required group unavailable", style = MaterialTheme.typography.titleSmall)
                        SelectionContainer { Text("Group ID: $id", style = MaterialTheme.typography.bodySmall) }
                        Text("Current access is unknown. Refresh sharing or restore access to this group.")
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = { choosing = false }) { Text("Done") } },
    )
}

@Composable
internal fun SyncSharingDialog(review: SyncSharingReview, enabled: Boolean, dismissEnabled: Boolean,
    dismiss: () -> Unit, apply: () -> Unit) {
    AlertDialog(
        onDismissRequest = { if (dismissEnabled) dismiss() },
        title = { Text(if (review.isRevocation) "Stop sharing ${review.expectedSet.name} with ${review.groupName}?"
            else "Share ${review.expectedSet.name} with ${review.groupName}?") },
        text = {
            SelectionContainer {
                Column(Modifier.heightIn(max = 420.dp).verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(if (review.isRevocation) "This removes all three folder resources from this group. Other groups, group members and roles are unchanged."
                        else "This grants the complete folder to this group. Members with Admin or Member roles can publish changes; Spectators can read.")
                    if (review.isRevocation && review.groupId in review.expectedSet.groupIds) {
                        Text(if (review.expectedSet.mode.publishes)
                            "This group is a saved sync requirement. Sync will pause until the complete folder is shared with it again."
                            else "This group is a saved sync requirement. If you later enable sending, sync will require it to have the complete folder again.")
                    }
                    Text("Group ID: ${review.groupId}", style = MaterialTheme.typography.bodySmall)
                    Text("Current members and roles", style = MaterialTheme.typography.titleSmall)
                    review.members.forEach { Text("${it.accountId}\n${it.role}", style = MaterialTheme.typography.bodySmall) }
                    HorizontalDivider()
                    Text("Resources already shared with this group", style = MaterialTheme.typography.titleSmall)
                    if (review.existingResources.isEmpty()) Text("None")
                    review.existingResources.forEach {
                        Text("${it.appId}\n${it.resourceId}", style = MaterialTheme.typography.bodySmall)
                    }
                    HorizontalDivider()
                    Text(if (review.isRevocation) "Folder grants to remove together" else "Folder resources to grant together", style = MaterialTheme.typography.titleSmall)
                    review.bundle.forEach {
                        Text("${it.id}\nIdentity: ${it.publicKey}", style = MaterialTheme.typography.bodySmall)
                    }
                    Text("Other grants and group roles stay as shown. If this group or these resource identities change, confirmation is rejected and a new review is required.",
                        style = MaterialTheme.typography.bodySmall)
                }
            }
        },
        confirmButton = { TextButton(enabled = enabled, onClick = apply) { Text(if (review.isRevocation) "Stop sharing" else "Share folder") } },
        dismissButton = { TextButton(enabled = dismissEnabled, onClick = dismiss) { Text("Cancel") } },
    )
}
