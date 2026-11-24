package com.smallthingz.centeral

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import kotlinx.coroutines.CancellationException
import org.json.JSONObject

/** The read worker is cancelable. Confirmed permission work belongs to Main's retained owner. */
@Composable
internal fun LocalIntegrationSharingDialog(
    permission: LocalPermissionReview,
    snapshot: JSONObject,
    existing: LocalGrantEntry?,
    enabled: Boolean,
    busy: Boolean,
    error: String?,
    loadReview: suspend (LocalResourceChoice, String, LocalSharingAction) -> LocalSharingReview,
    onConfirm: (LocalSharingReview, LocalResourceChoice) -> Unit,
    onDismiss: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    val identity = listOf(permission, snapshot.toString())
    var choice by remember(identity) { mutableStateOf<LocalResourceChoice?>(null) }
    var groupId by remember(identity) { mutableStateOf<String?>(null) }
    var action by remember(identity) { mutableStateOf<LocalSharingAction?>(null) }
    var reviewed by remember(identity) { mutableStateOf<LocalSharingReview?>(null) }
    var loading by remember(identity) { mutableStateOf(false) }
    var consumed by remember(identity) { mutableStateOf(false) }
    var readError by remember(identity) { mutableStateOf<String?>(null) }
    var verificationDetails by remember(identity) { mutableStateOf(false) }
    val choices = runCatching { localSharingChoices(snapshot, permission.principal.packageName) }
    val groups = runCatching { localSharingGroups(snapshot, permission.owner.accountId) }
    val selected = choice?.takeIf { it in choices.getOrDefault(emptyList()) }
    val selectedGroup = groupId?.takeIf { id -> groups.getOrDefault(emptyList()).any { it.id == id } }
    val selectedAction = action
    val pending = existing?.pending == true
    val availableChoices = choices.getOrDefault(emptyList())
    val availableGroups = groups.getOrDefault(emptyList())
    val choiceLabelCounts = availableChoices.groupingBy { it.label }.eachCount()
    val groupNameCounts = availableGroups.groupingBy { it.name }.eachCount()
    val choiceDisplayIds = sharingShortIds(availableChoices.map { it.resources.minOf { resource -> resource.resourceId } })
    val groupDisplayIds = sharingShortIds(availableGroups.map { it.id })
    val resourceTitles = sharingDataTitles(snapshot)
    val sharedResources = reviewed?.group?.resources.orEmpty()
    val sharedTitleCounts = sharedResources.groupingBy {
        it.appId to (resourceTitles[it.appId to it.resourceId] ?: "Unnamed app data")
    }.eachCount()
    val sharedDisplayIds = sharingShortIds(sharedResources.map { it.resourceId })
    fun read() {
        if (!enabled || busy || loading || pending || selected == null || selectedGroup == null || selectedAction == null) return
        reviewed = null
        consumed = false
        readError = null
        loading = true
        scope.launch {
            val result = runCatching { loadReview(selected, selectedGroup, selectedAction) }
            result.exceptionOrNull()?.let { if (it is CancellationException) throw it }
            reviewed = result.getOrNull()
            readError = result.exceptionOrNull()?.message
            loading = false
        }
    }
    AlertDialog(
        onDismissRequest = { if (!busy) onDismiss() },
        title = { Text("Allow a sharing change") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(permission.principal.packageName, style = MaterialTheme.typography.titleMedium)
                Text("Choose what this app may share and with whom. This does not give it access to the contents or permission to manage group members.")
                Text("Saving updates this app's permissions and may close its active connections or published services.", style = MaterialTheme.typography.bodySmall)
                TextButton(enabled = !busy && !loading, onClick = { verificationDetails = !verificationDetails }) {
                    Text(if (verificationDetails) "Hide verification details" else "Show verification details")
                }
                if (verificationDetails) Text("Account: ${permission.owner.accountId}", style = MaterialTheme.typography.bodySmall)
                if (pending) Text("A permission change is unresolved. Reconcile it in Review permissions before creating another approval.", color = MaterialTheme.colorScheme.error)
                error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                readError?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                if (choices.isFailure || groups.isFailure) Text("Current folders, resources or groups could not be read. Close this dialog and refresh App access.", color = MaterialTheme.colorScheme.error)
                if (busy || loading) {
                    CircularProgressIndicator()
                    Text(if (busy) "Saving permission..." else "Loading sharing details...")
                }
                val confirmed = reviewed
                if (confirmed == null) {
                    Text("Folder or app data", style = MaterialTheme.typography.titleSmall)
                    Text("Folder access covers its files and sync information together. Incomplete folders are not available here.", style = MaterialTheme.typography.bodySmall)
                    if (choices.getOrDefault(emptyList()).isEmpty()) Text("No folders or app data are ready to share.")
                    for (item in choices.getOrDefault(emptyList())) {
                        val showChoiceId = sharingChoiceNeedsId(item.label, choiceLabelCounts)
                        TextButton(
                            enabled = enabled && !busy && !loading && !pending,
                            shape = if (showChoiceId) MaterialTheme.shapes.small else ButtonDefaults.textShape,
                            onClick = { choice = item; readError = null },
                        ) {
                            val label = (if (choice == item) "Selected: " else "Choose: ") + item.label
                            if (showChoiceId) {
                                Column {
                                    Text(label)
                                    Text(choiceDisplayIds.getValue(item.resources.minOf { it.resourceId }), style = MaterialTheme.typography.bodySmall)
                                }
                            } else Text(label)
                        }
                        if (verificationDetails) item.resources.forEach { Text(localPermissionDisplayId(it.resourceId), style = MaterialTheme.typography.bodySmall) }
                    }
                    HorizontalDivider()
                    Text("Group", style = MaterialTheme.typography.titleSmall)
                    if (groups.getOrDefault(emptyList()).isEmpty()) Text("No groups you manage are available.")
                    for (group in groups.getOrDefault(emptyList())) {
                        val showChoiceId = group.name.isBlank() || (groupNameCounts[group.name] ?: 0) > 1
                        TextButton(
                            enabled = enabled && !busy && !loading && !pending,
                            shape = if (showChoiceId) MaterialTheme.shapes.small else ButtonDefaults.textShape,
                            onClick = { groupId = group.id; readError = null },
                        ) {
                            val label = (if (groupId == group.id) "Selected: " else "Choose: ") + group.name
                            if (showChoiceId) {
                                Column {
                                    Text(label)
                                    Text(groupDisplayIds.getValue(group.id), style = MaterialTheme.typography.bodySmall)
                                }
                            } else Text(label)
                        }
                        if (verificationDetails) Text(localPermissionDisplayId(group.id), style = MaterialTheme.typography.bodySmall)
                    }
                    Text("Action", style = MaterialTheme.typography.titleSmall)
                    for (value in LocalSharingAction.entries) {
                        TextButton(enabled = enabled && !busy && !loading && !pending, onClick = { action = value; readError = null }) {
                            Text((if (action == value) "Selected: " else "Choose: ") + value.title)
                        }
                    }
                } else {
                    Text(confirmed.approval.action.title, style = MaterialTheme.typography.titleMedium)
                    Text(confirmed.bundleLabel, style = MaterialTheme.typography.titleSmall)
                    if (sharingChoiceNeedsId(confirmed.bundleLabel, choiceLabelCounts)) {
                        Text(choiceDisplayIds.getValue(confirmed.approval.resources.minOf { it.resourceId }), style = MaterialTheme.typography.bodySmall)
                    }
                    Text("Group: ${confirmed.group.name}")
                    if (confirmed.group.name.isBlank() || (groupNameCounts[confirmed.group.name] ?: 0) > 1) {
                        Text(groupDisplayIds.getValue(confirmed.group.id), style = MaterialTheme.typography.bodySmall)
                    }
                    if (verificationDetails) {
                        Text("Group ID: ${localPermissionDisplayId(confirmed.group.id)}", style = MaterialTheme.typography.bodySmall)
                        Text("Reviewed revision: ${localPermissionDisplayId(confirmed.approval.expectedGroupRevision)}", style = MaterialTheme.typography.bodySmall)
                        confirmed.approval.resources.forEach { resource ->
                            Text("${localPermissionDisplayId(resource.resourceId)}\n${resource.expectedPublicKey}", style = MaterialTheme.typography.bodySmall)
                        }
                    }
                    HorizontalDivider()
                    Text("Who has access in this group", style = MaterialTheme.typography.titleSmall)
                    confirmed.group.members.forEach { member ->
                        Text("${member.publicKey}\n${member.role.label}: ${member.role.description}", style = MaterialTheme.typography.bodySmall)
                    }
                    Text("Roles apply to everything shared with this group. Other groups or grants can still provide access.", style = MaterialTheme.typography.bodySmall)
                    Text("Already shared with this group", style = MaterialTheme.typography.titleSmall)
                    if (confirmed.group.resources.isEmpty()) Text("Nothing is shared with this group yet.")
                    confirmed.group.resources.forEach { resource ->
                        val title = resourceTitles[resource.appId to resource.resourceId] ?: "Unnamed app data"
                        Text(title, style = MaterialTheme.typography.bodySmall)
                        Text("App: ${localPermissionDisplayId(resource.appId)}", style = MaterialTheme.typography.bodySmall)
                        if (title == "Unnamed app data" || (sharedTitleCounts[resource.appId to title] ?: 0) > 1) {
                            Text(sharedDisplayIds.getValue(resource.resourceId), style = MaterialTheme.typography.bodySmall)
                        }
                        if (verificationDetails) Text("Resource: ${localPermissionDisplayId(resource.resourceId)}", style = MaterialTheme.typography.bodySmall)
                    }
                    Text("The app can see this group's members, roles and shared data names while this approval is valid. It cannot read the contents through this permission.", style = MaterialTheme.typography.bodySmall)
                    Text("Saving lets the app make this change; it does not change sharing now. If sharing or the group changes, review and approve again.", style = MaterialTheme.typography.bodySmall)
                    if (existing?.policy?.let { LocalIntegrationScope.GroupAdmin in it.scopes && it.resources.any(LocalResourceGrant::share) } == true) {
                        Text("This app already has broader group-management and resource-sharing permissions. This approval does not reduce or replace them.", color = MaterialTheme.colorScheme.error)
                    }
                    if (confirmed.approval.action == LocalSharingAction.Unshare) Text("This removes only this group's grant. It does not delete files, settings or access provided by other grants.", style = MaterialTheme.typography.bodySmall)
                    TextButton(enabled = !busy && !loading, onClick = { reviewed = null; consumed = false; readError = null }) { Text("Change selection") }
                }
            }
        },
        confirmButton = {
            val confirmed = reviewed
            if (confirmed == null) Button(enabled = enabled && !busy && !loading && !pending && selected != null && selectedGroup != null && selectedAction != null,
                onClick = ::read) { Text("Review sharing") }
            else Button(enabled = enabled && !busy && !loading && !pending && !consumed && selected != null, onClick = {
                if (!consumed && selected != null) {
                    consumed = true
                    onConfirm(confirmed, selected)
                }
            }) { Text("Save approval") }
        },
        dismissButton = { TextButton(enabled = !busy, onClick = onDismiss) { Text("Cancel") } },
    )
}

private fun sharingDataTitles(snapshot: JSONObject): Map<Pair<String, String>, String> {
    val titles = mutableMapOf<Pair<String, String>, String>()
    val rows = snapshot.optJSONArray("resources") ?: return titles
    for (index in 0 until rows.length()) {
        val row = rows.optJSONObject(index) ?: continue
        val key = row.optJSONObject("key") ?: continue
        titles[key.optString("app_id") to key.optString("resource_id")] = row.optString("display_name").ifBlank { "Unnamed app data" }
    }
    return titles
}

private fun sharingChoiceNeedsId(label: String, counts: Map<String, Int>): Boolean =
    label.isBlank() || label in setOf("Resource", "Shared folder") || (counts[label] ?: 0) > 1

private fun sharingShortIds(ids: List<String>): Map<String, String> {
    fun short(value: String): String = if (value.length <= 24) value else value.take(10) + "..." + value.takeLast(10)
    val unique = ids.distinct()
    val counts = unique.groupingBy(::short).eachCount()
    return unique.associateWith { id ->
        val shortened = short(id)
        localPermissionDisplayId(if (counts.getValue(shortened) > 1) id else shortened)
    }
}
