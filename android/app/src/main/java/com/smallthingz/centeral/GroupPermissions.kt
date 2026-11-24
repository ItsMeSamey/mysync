package com.smallthingz.centeral

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.referentialEqualityPolicy
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import org.json.JSONObject

/** UI only: mutations are admitted and executed by the dashboard's account owner. */
@Composable
internal fun GroupPermissionsDialog(
    snapshot: JSONObject,
    groupId: String,
    accountId: String,
    accountGeneration: Long,
    revision: Long,
    operationRunning: Boolean,
    mutationError: String?,
    onApply: (GroupPermissionCommand) -> Boolean,
    onRefresh: () -> Unit,
    onDismiss: () -> Unit,
) {
    val controller = remember(accountId, accountGeneration, groupId) {
        GroupPermissionReviewController(accountId, accountGeneration)
    }
    var review by remember(controller) { mutableStateOf<PermissionReviewState?>(null, referentialEqualityPolicy()) }
    DisposableEffect(controller) { onDispose { controller.invalidate() } }
    LaunchedEffect(controller, revision, operationRunning, review?.submittedAtRevision) {
        controller.observe(accountId, accountGeneration, revision, operationRunning, mutationError)
        review = controller.snapshot()
    }
    val group = snapshot.permissionGroup(groupId)
    val people = snapshot.permissionPeople()
    val resources = snapshot.permissionResources()
    val canManage = group?.isAdmin(accountId) == true && !operationRunning
    fun open(change: PermissionChange) {
        if (group != null && canManage && controller.open(group, change)) review = controller.snapshot()
    }
    val submitting = review?.submittedAtRevision != null
    AlertDialog(
        onDismissRequest = { if (!submitting) onDismiss() },
        title = { Text(group?.name?.takeIf { it.isNotBlank() } ?: "Group access") },
        text = {
            Column(Modifier.fillMaxWidth().heightIn(max = 420.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(16.dp)) {
                if (group == null) {
                    Text("This group is unavailable or its membership cannot be verified. Refresh to load its current access.")
                } else {
                    Text("Roles apply to every resource shared with this group.", color = MaterialTheme.colorScheme.onSurfaceVariant)
                    if (!group.isAdmin(accountId)) Text("Only group admins can change this access.", color = MaterialTheme.colorScheme.onSurfaceVariant)
                    PermissionIdentity("Group ID", group.id)
                    Text("People", style = MaterialTheme.typography.titleMedium)
                    group.members.forEach { member ->
                        key(member.publicKey) {
                            val isSelf = member.publicKey.equals(accountId, ignoreCase = true)
                            val name = if (isSelf) "You" else people.singleOrNull { it.publicKey == member.publicKey }?.name
                                ?: "Account ${member.publicKey.take(8)}"
                            PermissionEntry(name, member.role.label) {
                                PermissionIdentity("Account ID", member.publicKey)
                                Text(member.role.description, style = MaterialTheme.typography.bodySmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                                if (!isSelf && group.isAdmin(accountId)) {
                                    TextButton(enabled = canManage, onClick = { open(PermissionChange.SetRole(member.publicKey, member.role)) },
                                        modifier = Modifier.semantics { contentDescription = "Change access for $name" }) { Text("Change access") }
                                    TextButton(enabled = canManage, onClick = { open(PermissionChange.RemovePerson(member.publicKey)) },
                                        modifier = Modifier.semantics { contentDescription = "Remove $name from this group" }) { Text("Remove from group") }
                                }
                            }
                        }
                    }
                    if (group.members.isEmpty()) Text("No people in this group.")
                    val eligible = people.filter { person -> group.members.none { it.publicKey == person.publicKey } }
                    if (group.isAdmin(accountId) && eligible.isNotEmpty()) {
                        Text("Add a connected account", style = MaterialTheme.typography.titleSmall)
                        eligible.forEach { person ->
                            key(person.publicKey) {
                                PermissionEntry(person.name, "Not a member") {
                                    TextButton(enabled = canManage, onClick = { open(PermissionChange.AddPerson(person.publicKey, PermissionRole.ReadOnly)) },
                                        modifier = Modifier.semantics { contentDescription = "Review adding ${person.name} to this group" }) { Text("Review access") }
                                }
                            }
                        }
                    }
                    HorizontalDivider()
                    Text("Shared resources", style = MaterialTheme.typography.titleMedium)
                    Text("Read-only members can read these resources. Read & write members and admins can also change their data.",
                        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    if (group.resources.isEmpty()) Text("No resources are shared with this group.")
                    group.resources.forEach { resource ->
                        key(resource.appId, resource.resourceId) {
                            val reviewedResource = resources.singleOrNull { it.key == resource }
                            val name = reviewedResource?.name ?: "Unavailable resource"
                            PermissionEntry(name, resource.appId) {
                                PermissionIdentity("Resource ID", resource.resourceId)
                                if (group.isAdmin(accountId)) TextButton(enabled = canManage,
                                    onClick = { open(PermissionChange.ShareResource(resource, false, reviewedResource)) },
                                    modifier = Modifier.semantics { contentDescription = "Stop sharing $name with this group" }) { Text("Stop sharing with group") }
                            }
                        }
                    }
                    val available = resources.filter { it.key !in group.resources }
                    if (group.isAdmin(accountId) && available.isNotEmpty()) {
                        Text("Available to share", style = MaterialTheme.typography.titleSmall)
                        available.forEach { resource ->
                            key(resource.key.appId, resource.key.resourceId) {
                                PermissionEntry(resource.name, resource.key.appId) {
                                    TextButton(enabled = canManage,
                                        onClick = { open(PermissionChange.ShareResource(resource.key, true, resource)) },
                                        modifier = Modifier.semantics { contentDescription = "Review sharing ${resource.name} with this group" }) { Text("Review sharing") }
                                }
                            }
                        }
                    }
                    Text("Other groups can grant additional access. Removing a group grant does not remove copies already received.",
                        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        },
        confirmButton = { TextButton(enabled = !submitting, onClick = onDismiss) { Text("Close") } },
        dismissButton = { TextButton(enabled = !operationRunning && !submitting, onClick = onRefresh) { Text("Refresh") } },
    )
    review?.let { expected ->
        val command = expected.command
        val pending = expected.submittedAtRevision != null
        val validation = command.validationError(snapshot)
        val role = when (val change = command.change) {
            is PermissionChange.SetRole -> change.role
            is PermissionChange.AddPerson -> change.role
            else -> null
        }
        val title = when (val change = command.change) {
            is PermissionChange.SetRole -> "Change group access"
            is PermissionChange.AddPerson -> "Add person to group"
            is PermissionChange.RemovePerson -> "Remove group access?"
            is PermissionChange.ShareResource -> if (change.shared) "Share with this group?" else "Stop group sharing?"
        }
        AlertDialog(
            onDismissRequest = { if (controller.dismiss(expected)) review = controller.snapshot() },
            title = { Text(title) },
            text = {
                Column(Modifier.fillMaxWidth().heightIn(max = 420.dp).verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text(command.group.name, style = MaterialTheme.typography.titleSmall)
                    when (val change = command.change) {
                        is PermissionChange.SetRole -> PermissionReviewedIdentity("Account", change.publicKey)
                        is PermissionChange.AddPerson -> PermissionReviewedIdentity("Account", change.publicKey)
                        is PermissionChange.RemovePerson -> PermissionReviewedIdentity("Account", change.publicKey)
                        is PermissionChange.ShareResource -> {
                            Text(change.reviewedResource?.name ?: "Resource", style = MaterialTheme.typography.titleSmall)
                            PermissionReviewedIdentity("App", change.resource.appId)
                            PermissionReviewedIdentity("Resource", change.resource.resourceId)
                        }
                    }
                    if (role != null) {
                        Text("Choose access for all ${command.group.resources.size} resources in this group.")
                        PermissionRole.entries.forEach { choice ->
                            Row(Modifier.fillMaxWidth().selectable(selected = role == choice, enabled = !pending,
                                role = Role.RadioButton, onClick = {
                                    controller.chooseRole(expected, choice); review = controller.snapshot()
                                }).padding(vertical = 4.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                RadioButton(selected = role == choice, enabled = !pending, onClick = null)
                                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                    Text(choice.label, style = MaterialTheme.typography.titleSmall)
                                    Text(choice.description, style = MaterialTheme.typography.bodySmall)
                                }
                            }
                        }
                    }
                    when (val change = command.change) {
                        is PermissionChange.ShareResource -> if (change.shared) {
                            Text("All ${command.group.members.size} group members receive access according to their group role. Future members will receive the same group access.")
                        } else {
                            Text("This removes the resource grant from this group. Other groups may still grant access, and copies already received remain on those devices.")
                        }
                        is PermissionChange.RemovePerson -> Text("This removes access provided by this group. Other groups may still grant access. Copies already received are not deleted.")
                        else -> Text("This role also applies to resources shared with the group in the future.")
                    }
                    if (pending) Text("Applying change...", color = MaterialTheme.colorScheme.onSurfaceVariant)
                    (expected.error ?: validation?.takeUnless { it == "Choose a different access level." })?.let {
                        Text(it, color = MaterialTheme.colorScheme.error)
                    }
                }
            },
            confirmButton = {
                Button(enabled = !pending && !operationRunning && validation == null, onClick = {
                    controller.confirm(expected, snapshot, accountId, accountGeneration, revision, !operationRunning, onApply)
                    review = controller.snapshot()
                }) { Text(if (pending) "Applying..." else "Apply change") }
            },
            dismissButton = { TextButton(enabled = !pending, onClick = {
                if (controller.dismiss(expected)) review = controller.snapshot()
            }) { Text("Cancel") } },
        )
    }
}

@Composable
private fun PermissionEntry(title: String, subtitle: String, content: @Composable () -> Unit) {
    Surface(shape = MaterialTheme.shapes.medium, color = MaterialTheme.colorScheme.surfaceContainerLow) {
        Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text(title, style = MaterialTheme.typography.titleSmall)
            Text(subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            content()
        }
    }
}

@Composable
private fun PermissionIdentity(label: String, value: String) {
    var expanded by remember(label, value) { mutableStateOf(false) }
    TextButton(onClick = { expanded = !expanded }) { Text(if (expanded) "Hide $label" else "Show $label") }
    if (expanded) PermissionReviewedIdentity(label, value)
}

@Composable
private fun PermissionReviewedIdentity(label: String, value: String) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(label, style = MaterialTheme.typography.labelMedium)
        SelectionContainer { Text(value, modifier = Modifier.fillMaxWidth(), softWrap = true, fontFamily = FontFamily.Monospace,
            style = MaterialTheme.typography.bodySmall) }
    }
}

@Composable
internal fun CreatePermissionGroupDialog(
    accountId: String,
    accountGeneration: Long,
    revision: Long,
    operationRunning: Boolean,
    mutationError: String?,
    onCreate: (String) -> Boolean,
    onRefresh: () -> Unit,
    onDismiss: () -> Unit,
) {
    val controller = remember(accountId, accountGeneration) { GroupCreationController(accountId, accountGeneration) }
    var state by remember(controller) { mutableStateOf(controller.snapshot(), referentialEqualityPolicy()) }
    DisposableEffect(controller) { onDispose { controller.invalidate() } }
    LaunchedEffect(controller, revision, operationRunning, state.submittedAtRevision) {
        controller.observe(accountId, accountGeneration, revision, operationRunning, mutationError)
        state = controller.snapshot()
        if (state.completed) onDismiss()
    }
    val pending = state.submittedAtRevision != null
    AlertDialog(
        onDismissRequest = { if (!pending) onDismiss() },
        title = { Text("New sharing group") },
        text = {
            Column(Modifier.fillMaxWidth().heightIn(max = 420.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("Create a group, then choose its people and resources. A new group shares nothing until you add a resource.")
                OutlinedTextField(value = state.name, onValueChange = { controller.edit(it); state = controller.snapshot() }, enabled = state.editable,
                    modifier = Modifier.fillMaxWidth(), singleLine = true, label = { Text("Group name") })
                if (state.name.isNotBlank() && !state.validName) Text("Use a group name of up to 256 UTF-8 bytes.", color = MaterialTheme.colorScheme.error)
                state.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                if (state.outcomeUncertain) Text("Creation could not be confirmed. A group may already have been created. Check the current group list before starting another request.")
            }
        },
        confirmButton = {
            if (state.outcomeUncertain) Button(enabled = !operationRunning, onClick = { onRefresh(); onDismiss() }) { Text("View groups") }
            else Button(enabled = state.editable && !operationRunning && state.validName, onClick = {
                controller.submit(state, accountId, accountGeneration, revision, !operationRunning, onCreate)
                state = controller.snapshot()
            }) { Text(if (pending) "Creating..." else "Create group") }
        },
        dismissButton = { TextButton(enabled = !pending, onClick = onDismiss) { Text("Cancel") } },
    )
}
