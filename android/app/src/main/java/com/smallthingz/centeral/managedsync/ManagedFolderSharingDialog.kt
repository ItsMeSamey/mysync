package com.smallthingz.centeral.managedsync

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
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
import com.smallthingz.centeral.PermissionRole

@Composable
@OptIn(ExperimentalLayoutApi::class)
internal fun ManagedFolderSharingDialog(state: ManagedFoldersUiState, owner: ManagedFoldersOwner?,
    model: ManagedFoldersUiModel, appName: (String) -> String) {
    val access = state.folderAccess ?: return
    if (owner == null || state.owner != owner || state.binding != access.binding || access.folder !in state.folders) return
    val review = state.accessReview
    var details by remember(access, review) { mutableStateOf(false) }
    val folder = access.folder
    AlertDialog(
        onDismissRequest = model::hideFolderAccess,
        title = { Text(if (review == null) "Folder group access" else if (review.revoke) "Remove group access?" else "Share this folder?") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(folder.localName, style = MaterialTheme.typography.titleMedium)
                Text(appName(folder.request.appId))
                if (review == null) {
                    Text("Review configured group access to this whole app folder. Other or direct access may still apply. Sync direction does not change anyone's permissions.")
                    if (access.groups.isEmpty()) Text("No groups are listed. Manage groups in People before sharing this folder.")
                    access.groups.forEach { group ->
                        val count = access.count(group)
                        val name = group.name.ifBlank { "Unnamed group" }
                        Text("$name · ${when (count) { 0 -> "Not shared"; 3 -> "Shared"; else -> "Sharing needs attention" }}")
                        if (group.name.isBlank() || access.groups.count { it.name == group.name } > 1) {
                            Text("Group ID: ${group.id}", style = MaterialTheme.typography.bodySmall)
                        }
                        if (group.isAdmin(access.binding.account)) {
                            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (count < 3) TextButton(onClick = { model.reviewGroupAccess(access, group.id, false) }, enabled = !state.busy) {
                                    Text(if (count == 0) "Review sharing" else "Review sharing repair")
                                }
                                if (count > 0) TextButton(onClick = { model.reviewGroupAccess(access, group.id, true) }, enabled = !state.busy) {
                                    Text("Review removal")
                                }
                            }
                        } else Text("Only a current group admin can change this access.", style = MaterialTheme.typography.bodySmall)
                    }
                } else {
                    Text(review.group.name.ifBlank { "Unnamed group" }, style = MaterialTheme.typography.titleSmall)
                    Text("Current group: ${review.group.members.count { it.role == PermissionRole.ReadOnly }} read only, " +
                        "${review.group.members.count { it.role == PermissionRole.ReadWrite }} read & write, " +
                        "${review.group.members.count { it.role == PermissionRole.Admin }} admin.")
                    Text("Group members", style = MaterialTheme.typography.titleSmall)
                    review.group.members.forEach { member ->
                        Text("${member.publicKey}\n${member.role.label}: ${member.role.description}",
                            style = MaterialTheme.typography.bodySmall)
                    }
                    Text(if (review.revoke) "Remove this group's access to the whole folder. Local and remote files are not deleted; other grants remain."
                        else "Share the whole folder with this group. Current and future group members inherit access according to their group roles.")
                    Text("Access to the folder's files, manifest and entries changes together. Local sync direction and Android folder access stay unchanged.")
                }
                TextButton(onClick = { details = !details }) { Text(if (details) "Hide verification details" else "Verification details") }
                if (details) {
                    Text("Account: ${access.binding.account}\nApplication: ${folder.request.appId}\nFolder request revision: ${folder.request.revision}", style = MaterialTheme.typography.bodySmall)
                    review?.let { Text("Group ID: ${it.group.id}\nAccess revision: ${it.revision}", style = MaterialTheme.typography.bodySmall) }
                    folder.request.intent.expectedBundle.forEach {
                        Text("${it.displayName}\n${it.key.resourceId}\n${it.publicKey}", style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
        },
        confirmButton = {
            if (review != null) TextButton(onClick = { model.confirmFolderAccess(review) }, enabled = !state.busy) {
                Text(if (review.revoke) "Remove group access" else "Share folder")
            } else TextButton(onClick = { model.reviewFolderAccess(folder) }, enabled = !state.busy) { Text("Refresh access") }
        },
        dismissButton = { TextButton(onClick = model::hideFolderAccess, enabled = !state.busy) { Text(if (review == null) "Close" else "Cancel") } },
    )
}
