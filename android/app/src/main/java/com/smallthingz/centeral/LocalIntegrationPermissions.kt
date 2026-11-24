package com.smallthingz.centeral

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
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
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import org.json.JSONObject

internal data class LocalResourceChoice(
    val label: String,
    val resources: List<LocalResourceGrant>,
    val typeLabel: String = "Resource",
    val folderId: String? = null,
)

private fun localResourceType(kind: String): String = when (kind) {
    "key_value" -> "Key-value data"
    "append_only_log" -> "Append-only log"
    "hyperdrive" -> "Files"
    "blob_store" -> "Blob storage"
    else -> "Resource"
}

internal fun localResourceSubtitles(choices: List<LocalResourceChoice>): Map<LocalResourceChoice, String> = buildMap {
    for (peers in choices.groupBy { it.label }.values) {
        if (peers.size < 2) continue
        val ids = peers.associateWith { choice -> choice.folderId ?: choice.resources.single().resourceId }
        val suffixCounts = ids.values.groupingBy { it.takeLast(16) }.eachCount()
        for ((choice, id) in ids) {
            val suffix = id.takeLast(16)
            val compact = id.length > 24 && id.all { it in ' '..'~' } && suffixCounts[suffix] == 1
            val identityLabel = if (choice.folderId == null) "Resource ID" else "Folder ID"
            val identity = if (compact) "$identityLabel ending ${localPermissionDisplayId(suffix)}"
                else "$identityLabel ${localPermissionDisplayId(id)}"
            put(choice, "${choice.typeLabel} · $identity")
        }
    }
}

internal fun localPermissionDisplayId(value: String): String = buildString {
    append('"')
    for (character in value) when {
        character == '"' || character == '\\' -> { append('\\'); append(character) }
        character.isISOControl() || Character.getType(character) == Character.FORMAT.toInt() -> {
            append("\\u"); append(character.code.toString(16).padStart(4, '0'))
        }
        else -> append(character)
    }
    append('"')
}

/** Built only from a fresh internal Provider snapshot; folder choices retain the real three keys. */
internal fun localResourceChoices(snapshot: JSONObject, packageName: String): List<LocalResourceChoice> {
    val all = snapshot.getJSONArray("resources")
    val rows = (0 until all.length()).map { all.getJSONObject(it) }.filter {
        it.getJSONObject("key").getString("app_id") == packageName
    }
    val consumed = mutableSetOf<String>()
    val choices = mutableListOf<LocalResourceChoice>()
    fun grant(row: JSONObject): LocalResourceGrant = LocalResourceGrant(
        row.getJSONObject("key").getString("resource_id"), row.getString("public_key"), read = true, write = false, share = false)
    val grouped = rows.groupBy { it.optJSONObject("metadata")?.optString("centeralsync.set_id") }
    for ((setId, members) in grouped) {
        if (setId == null || !localPermissionHex(setId, 32)) continue
        val expected = mapOf("sync/$setId/files" to "hyperdrive", "sync/$setId/manifest" to "key_value", "sync/$setId/entries" to "append_only_log")
        if (members.size == 3 && members.map { it.getJSONObject("key").getString("resource_id") }.toSet() == expected.keys &&
            members.all { expected[it.getJSONObject("key").getString("resource_id")] == it.getString("kind") &&
                it.optJSONObject("metadata")?.optString("centeralsync.alpha") == "true" }) {
            val label = members.first().optJSONObject("metadata")?.optString("centeralsync.name").orEmpty().ifBlank { "Shared folder" }
            choices += LocalResourceChoice(label, members.map(::grant), "Folder sync", folderId = setId)
            consumed += expected.keys
        }
    }
    for (row in rows) {
        val resource = grant(row)
        if (resource.resourceId !in consumed) choices += LocalResourceChoice(
            row.optString("display_name").ifBlank { "Resource" }, listOf(resource), localResourceType(row.optString("kind")),
        )
    }
    check(choices.flatMap { it.resources }.map { it.resourceId }.distinct().size == rows.size) { "The resource snapshot contains duplicate identities." }
    return choices
}

/** Scope editor only; the owner serializes real account-bound review/commit and native completion. */
@Composable
internal fun LocalIntegrationPermissionDialog(
    review: LocalPermissionReview,
    snapshot: JSONObject,
    choices: List<LocalResourceChoice>,
    requestedConnections: List<LocalConnectionRule>,
    requestedPublications: List<LocalPublicationRule>,
    existing: LocalGrantEntry?,
    allowGrant: Boolean,
    savedAppFolderCount: Int?,
    appFolderCountError: String?,
    busy: Boolean,
    error: String?,
    displayName: String? = null,
    verificationIssue: LocalPackageVerificationIssue? = null,
    onConfirm: (Set<LocalIntegrationScope>, List<LocalResourceGrant>, List<LocalConnectionRule>, List<LocalPublicationRule>, List<LocalSharingApproval>) -> Unit,
    onRevoke: () -> Unit,
    onReconcile: () -> Unit,
    onManageAppFolders: () -> Unit,
    onDismiss: () -> Unit,
) {
    val key = listOf(review.owner.accountId, review.owner.providerGeneration, review.principal, review.expectedRevision)
    var scopes by remember(key) { mutableStateOf(existing?.policy?.takeIf { it.principal == review.principal && !it.revoked }?.scopes.orEmpty()) }
    var resources by remember(key) { mutableStateOf(existing?.policy?.takeIf { it.principal == review.principal && !it.revoked }?.resources.orEmpty()) }
    var connections by remember(key) { mutableStateOf(existing?.policy?.takeIf { it.principal == review.principal && !it.revoked }?.connectionRules.orEmpty()) }
    var publications by remember(key) { mutableStateOf(existing?.policy?.takeIf { it.principal == review.principal && !it.revoked }?.publicationRules.orEmpty()) }
    var sharing by remember(key) { mutableStateOf(existing?.policy?.takeIf { it.principal == review.principal && !it.revoked }?.sharingApprovals.orEmpty()) }
    var details by remember(key) { mutableStateOf(false) }
    var connectionDetails by remember(key, requestedConnections, requestedPublications) { mutableStateOf(false) }
    val connectionReviewRequired = requestedConnections.isNotEmpty() || requestedPublications.isNotEmpty() ||
        connections.isNotEmpty() || publications.isNotEmpty() ||
        LocalIntegrationScope.UseConnections in scopes || LocalIntegrationScope.PublishServices in scopes
    val outgoingCount = connections.flatMap(::localConnectionAtoms).filter { it.allowOutgoing }.distinct().size
    val outgoingSummary = when (outgoingCount) {
        0 -> "No outgoing permissions selected"
        1 -> "1 outgoing permission selected"
        else -> "$outgoingCount outgoing permissions selected"
    }
    val pending = existing?.pending == true
    val reduceOnly = !allowGrant && !pending && existing?.policy?.let {
        !it.revoked && it.principal == review.principal && it.connectionRules.savedOutgoingTunnels().isNotEmpty()
    } == true
    val requestedConnectionScope = when {
        requestedConnections.any { it.allowOutgoing } -> LocalIntegrationScope.UseConnections
        requestedConnections.any { it.allowIncoming } || requestedPublications.isNotEmpty() -> LocalIntegrationScope.PublishServices
        else -> null
    }
    val navigationEnabled = !busy && !pending && allowGrant
    val navigationKey = listOf(key, requestedConnections, requestedPublications, navigationEnabled)
    val requestedScopeFocus = remember(navigationKey) { FocusRequester() }
    val requestedScopeBounds = remember(navigationKey) { BringIntoViewRequester() }
    // A replaced review or disabled editor cancels navigation still in progress.
    val navigationScope = androidx.compose.runtime.key(navigationKey) { rememberCoroutineScope() }
    val resourceSubtitles = remember(choices) { localResourceSubtitles(choices) }
    val unavailable = resources.filter { saved -> choices.none { choice -> choice.resources.any {
        it.resourceId == saved.resourceId && it.expectedPublicKey == saved.expectedPublicKey
    } } }
    AlertDialog(
        onDismissRequest = { if (!busy) onDismiss() },
        title = {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text("App permissions")
                Text(displayName ?: review.principal.packageName,
                    style = MaterialTheme.typography.bodyMedium, maxLines = 2, overflow = TextOverflow.Ellipsis)
                if (connectionReviewRequired || connectionDetails) {
                    Text(outgoingSummary, style = MaterialTheme.typography.bodySmall)
                }
            }
        },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("Choose what this app can do on this account. Permissions for other people are managed separately.")
                Text("Changing permissions can close this app's active connections and published services.", style = MaterialTheme.typography.bodySmall)
                TextButton(onClick = { details = !details }) { Text(if (details) "Hide identity details" else "Show identity details") }
                if (details) {
                    Text("Application ID: ${review.principal.packageName}", style = MaterialTheme.typography.bodySmall)
                    Text("Account: ${review.owner.accountId}", style = MaterialTheme.typography.bodySmall)
                    Text("Android UID: ${review.principal.uid}", style = MaterialTheme.typography.bodySmall)
                    review.principal.signerSha256.sorted().forEach { Text("Signing certificate: $it", style = MaterialTheme.typography.bodySmall) }
                }
                if (busy) {
                    CircularProgressIndicator()
                    Text("Saving permissions. Work already admitted may still be finishing.")
                }
                if (pending) Text("The last change has not been confirmed. Reconcile that exact change or revoke access; do not submit a replacement grant.")
                verificationIssue?.let {
                    Text(it.message, color = MaterialTheme.colorScheme.error)
                    Text(if (reduceOnly) "Remove this app’s access to saved remote services. Save removals to apply. To add permissions, close this review and refresh the app list."
                        else "Saved permissions are shown for review. New permissions remain unavailable. Close this review and use Refresh to check again.",
                        style = MaterialTheme.typography.bodySmall)
                }
                error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                if (requestedConnectionScope != null) {
                    TextButton(enabled = navigationEnabled, onClick = {
                        navigationScope.launch {
                            requestedScopeFocus.requestFocus()
                            requestedScopeBounds.bringIntoView()
                        }
                    }) { Text("Go to connection permissions") }
                }
                if (reduceOnly) {
                    Text("Saved remote services", style = MaterialTheme.typography.titleSmall)
                    for (tunnel in connections.savedOutgoingTunnels()) {
                        androidx.compose.runtime.key(tunnel) {
                            val target = localTargetLabel(tunnel.target)
                            val service = localPermissionDisplayId(tunnel.id)
                            Text("$target\nRemote service ID: $service", style = MaterialTheme.typography.bodySmall)
                            TextButton(enabled = !busy,
                                modifier = Modifier.semantics { contentDescription = "Remove access to $service on $target" },
                                onClick = { connections = connections.removeSavedTunnels(setOf(tunnel)) }) {
                                Text("Remove access")
                            }
                        }
                    }
                }
                HorizontalDivider()
                Text("Resource access", style = MaterialTheme.typography.titleSmall)
                if (choices.isEmpty()) Text("This app has no current resources. Resource creation can be approved separately.")
                for (choice in choices) {
                    Text(choice.label, style = MaterialTheme.typography.titleSmall)
                    val subtitle = resourceSubtitles[choice]
                    subtitle?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
                    val exactIdentity = subtitle?.let {
                        val id = choice.folderId ?: choice.resources.single().resourceId
                        val kind = if (choice.folderId == null) "Resource ID" else "Folder ID"
                        "$kind ${localPermissionDisplayId(id)}"
                    }
                    if (choice.resources.size == 3 || choice !in resourceSubtitles) {
                        Text(if (choice.resources.size == 3) "These choices apply to this folder and its sync records." else "One resource.",
                            style = MaterialTheme.typography.bodySmall)
                    }
                    for ((label, field) in listOf("Read contents" to "read", "Change or delete contents" to "write", "Share with groups" to "share")) {
                        val checked = choice.resources.all { expected -> resources.any { current ->
                            current.resourceId == expected.resourceId && current.expectedPublicKey == expected.expectedPublicKey &&
                                when (field) { "read" -> current.read; "write" -> current.write; else -> current.share }
                        } }
                        LocalPermissionToggle(label, checked, !busy && !pending && allowGrant,
                            accessibilityLabel = exactIdentity?.let { "$label · ${choice.label} · $it" },
                        ) { selected ->
                            val ids = choice.resources.map { it.resourceId }.toSet()
                            val changed = choice.resources.mapNotNull { expected ->
                                val current = resources.singleOrNull { it.resourceId == expected.resourceId && it.expectedPublicKey == expected.expectedPublicKey }
                                val read = if (field == "read") selected else current?.read == true
                                val write = if (field == "write") selected else current?.write == true
                                val share = if (field == "share") selected else current?.share == true
                                if (read || write || share) expected.copy(read = read, write = write, share = share) else null
                            }
                            resources = resources.filterNot { it.resourceId in ids } + changed
                        }
                    }
                    if (details) {
                        for (resource in choice.resources) {
                            Text(localPermissionDisplayId(resource.resourceId), style = MaterialTheme.typography.bodySmall)
                            Text(resource.expectedPublicKey, style = MaterialTheme.typography.bodySmall)
                        }
                    }
                }
                if (unavailable.isNotEmpty()) {
                    Text("Some saved grants no longer match a current resource. Remove them before saving, or revoke all app access.")
                    for (saved in unavailable) {
                        Text(localPermissionDisplayId(saved.resourceId), style = MaterialTheme.typography.bodySmall)
                        Text(saved.expectedPublicKey, style = MaterialTheme.typography.bodySmall)
                        TextButton(enabled = !busy && !pending && allowGrant, onClick = { resources = resources - saved }) { Text("Remove this grant") }
                    }
                }
                if (resources.any { it.share } && LocalIntegrationScope.GroupAdmin !in scopes) {
                    Text("Broad sharing requires Manage groups and membership. To allow just one change, use Approve one sharing change from App access instead.", style = MaterialTheme.typography.bodySmall)
                }
                HorizontalDivider()
                Text("Account capabilities", style = MaterialTheme.typography.titleSmall)
                for (scope in LocalIntegrationScope.entries) {
                    val scopeModifier = if (scope == requestedConnectionScope) {
                        Modifier.focusRequester(requestedScopeFocus).bringIntoViewRequester(requestedScopeBounds)
                    } else Modifier
                    LocalPermissionToggle(scope.title, scope in scopes, !busy && !pending && allowGrant, scopeModifier) {
                        scopes = if (it) scopes + scope else scopes - scope
                    }
                    if (scope == LocalIntegrationScope.UseConnections && scope in scopes) {
                        Text(when (outgoingCount) {
                            0 -> "Select outgoing permissions below to use connections."
                            1 -> "If saved, Use connections applies to the selected outgoing permission."
                            else -> "If saved, Use connections applies to all $outgoingCount selected outgoing permissions."
                        }, style = MaterialTheme.typography.bodySmall)
                    }
                }
                Text("Creating resources does not grant access to their contents. Managing groups can change who receives shared access.", style = MaterialTheme.typography.bodySmall)
                if (!connectionReviewRequired) {
                    TextButton(onClick = { connectionDetails = !connectionDetails }, modifier = Modifier.semantics {
                        stateDescription = if (connectionDetails) "Expanded" else "Collapsed"
                    }) { Text(if (connectionDetails) "Hide connection permissions" else "Show connection permissions") }
                }
                if (connectionReviewRequired || connectionDetails) {
                    androidx.compose.runtime.key(key) {
                        LocalIntegrationConnectionsEditor(snapshot, review.principal.packageName, requestedConnections, requestedPublications,
                            connections, publications, !busy && !pending && allowGrant, { connections = it }, { publications = it })
                    }
                    if (connections.any { it.allowOutgoing } && LocalIntegrationScope.UseConnections !in scopes) {
                        Text("Outgoing rules take effect only when Use connections is enabled.", style = MaterialTheme.typography.bodySmall)
                    }
                    if ((connections.any { it.allowIncoming } || publications.isNotEmpty()) && LocalIntegrationScope.PublishServices !in scopes) {
                        Text("Incoming rules take effect only when Publish services is enabled.", style = MaterialTheme.typography.bodySmall)
                    }
                }
                if (sharing.isNotEmpty()) {
                    HorizontalDivider()
                    Text("Reviewed sharing actions", style = MaterialTheme.typography.titleSmall)
                    Text("Each approval applies only to its displayed group revision and complete bundle. Its current availability has not been checked here. Any group change expires it; saving these permissions does not renew or execute it.", style = MaterialTheme.typography.bodySmall)
                    for (approval in sharing) {
                        Text(approval.action.title, style = MaterialTheme.typography.titleSmall)
                        Text("Group: ${localPermissionDisplayId(approval.groupId)}\nReviewed revision: ${localPermissionDisplayId(approval.expectedGroupRevision)}", style = MaterialTheme.typography.bodySmall)
                        approval.resources.forEach { resource ->
                            Text("${localPermissionDisplayId(resource.resourceId)}\n${resource.expectedPublicKey}", style = MaterialTheme.typography.bodySmall)
                        }
                        TextButton(enabled = !busy && !pending && allowGrant, onClick = { sharing = sharing - approval }) { Text("Remove this approval") }
                    }
                }
                if (existing != null) {
                    Text(savedAppFolderCount?.let { "$it saved app folders (including paused or pending folders)." }
                        ?: "Saved app folder count is unavailable.", style = MaterialTheme.typography.bodySmall)
                    appFolderCountError?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                    TextButton(enabled = !busy, onClick = onManageAppFolders) { Text("Manage app folders") }
                    TextButton(enabled = !busy, onClick = onRevoke) { Text("Revoke app access") }
                    Text("Blocks future calls from this app. Saved files and settings remain. App folders you approved separately keep running until you pause or stop them. Older connections may still need separate cleanup.", style = MaterialTheme.typography.bodySmall)
                }
            }
        },
        confirmButton = {
            if (pending) Button(enabled = !busy && (allowGrant || existing.policy.revoked || existing.beforeConnectionReduction != null),
                onClick = onReconcile) { Text("Reconcile change") }
            else if (reduceOnly) Button(enabled = !busy && connections != existing?.policy?.connectionRules,
                onClick = { onConfirm(scopes, resources, connections, publications, sharing) }) { Text("Save removals") }
            else Button(enabled = !busy && allowGrant && unavailable.isEmpty(), onClick = { onConfirm(scopes, resources, connections, publications, sharing) }) { Text("Save permissions") }
        },
        dismissButton = { TextButton(enabled = !busy, onClick = onDismiss) { Text("Cancel") } },
    )
}

@Composable
private fun LocalPermissionToggle(
    label: String, checked: Boolean, enabled: Boolean, modifier: Modifier = Modifier,
    accessibilityLabel: String? = null, onChanged: (Boolean) -> Unit,
) {
    val name = if (accessibilityLabel == null) Modifier else Modifier.semantics { contentDescription = accessibilityLabel }
    Row(modifier.fillMaxWidth().then(name).toggleable(value = checked, enabled = enabled, role = Role.Checkbox, onValueChange = onChanged).padding(vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Checkbox(checked, onCheckedChange = null, enabled = enabled)
        val visualOnly = if (accessibilityLabel == null) Modifier else Modifier.clearAndSetSemantics { }
        Text(label, modifier = Modifier.weight(1f).then(visualOnly))
    }
}
