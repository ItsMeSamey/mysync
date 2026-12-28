package com.smallthingz.centeral

import android.graphics.Rect
import android.view.View
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import smallthingz.ui.text.NativeTypographyRole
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
/** One modal per prepared review. A new review starts a new draft. */
internal class NativeLocalPermissionDialog(
    ui: CenteralNativeUi,
    private val review: LocalPermissionReview,
    private val snapshot: JSONObject,
    private val choices: List<LocalResourceChoice>,
    requestedConnections: List<LocalConnectionRule>,
    requestedPublications: List<LocalPublicationRule>,
    existing: LocalGrantEntry?,
    allowGrant: Boolean,
    private val savedAppFolderCount: Int?,
    private val appFolderCountError: String?,
    displayName: String?,
    verificationIssue: LocalPackageVerificationIssue?,
    private val onConfirm: (
        Set<LocalIntegrationScope>, List<LocalResourceGrant>, List<LocalConnectionRule>,
        List<LocalPublicationRule>, List<LocalSharingApproval>,
    ) -> Unit,
    private val onRevoke: () -> Unit,
    private val onReconcile: () -> Unit,
    private val onManageAppFolders: () -> Unit,
    onDismiss: () -> Unit,
) : AutoCloseable {
    private var requestedConnections = requestedConnections
    private var requestedPublications = requestedPublications
    private var existing = existing
    private var allowGrant = allowGrant
    private var displayName = displayName
    private var verificationIssue = verificationIssue
    private val initial = existing?.policy?.takeIf { it.principal == review.principal && !it.revoked }
    private var scopes = initial?.scopes.orEmpty()
    private var keyboardPeer = initial?.takeIf { it.scopes == setOf(LocalIntegrationScope.KeyboardSync) }
        ?.connectionRules?.singleOrNull()?.takeIf(::isExactKeyboardRule)?.target?.deviceId
    private var resources = initial?.resources.orEmpty()
    private var connections = initial?.connectionRules.orEmpty()
    private val removedSavedTunnels = mutableSetOf<LocalSavedTunnel>()
    private var publications = initial?.publicationRules.orEmpty()
    private var sharing = initial?.sharingApprovals.orEmpty()
    private var details = false
    private var connectionDetails = false
    private val connectionsEditor = NativeLocalConnectionsEditor()
    private var busy = false
    private var error: String? = null
    private var closed = false
    private var scopeTarget: View? = null

    private val modal = NativeLocalPermissionModal(ui) {
        if (!closed && !busy) onDismiss()
    }.apply {
        body.onInteraction = ::render
        actions.onInteraction = ::render
    }

    fun bind(
        busy: Boolean,
        error: String?,
        requestedConnections: List<LocalConnectionRule> = this.requestedConnections,
        requestedPublications: List<LocalPublicationRule> = this.requestedPublications,
        existing: LocalGrantEntry? = this.existing,
        allowGrant: Boolean = this.allowGrant,
        displayName: String? = this.displayName,
        verificationIssue: LocalPackageVerificationIssue? = this.verificationIssue,
    ) {
        if (requestedConnections != this.requestedConnections || requestedPublications != this.requestedPublications) {
            connectionDetails = false
        }
        this.busy = busy
        this.error = error
        this.requestedConnections = requestedConnections
        this.requestedPublications = requestedPublications
        if (this.existing?.policy != existing?.policy) removedSavedTunnels.clear()
        this.existing = existing
        this.allowGrant = allowGrant
        this.displayName = displayName
        this.verificationIssue = verificationIssue
        render()
    }

    private fun render() {
        if (closed) return
        if (review.principal.packageName == KEYBOARD_PACKAGE) {
            renderKeyboard()
            return
        }
        if (requiresTypedPasswords(review.principal.packageName)) {
            renderPasswords()
            return
        }
        val entry = existing
        val pending = entry?.pending == true
        val reduction = entry?.policy?.takeIf {
            !allowGrant && !pending && !it.revoked && it.principal == review.principal &&
                it.connectionRules.savedOutgoingTunnels().isNotEmpty()
        }
        // Only explicit removal actions in this review contribute to a reduction of the saved
        // rules. Editing and then restoring a grant can change its grouping without changing access.
        val removed = reduction?.connectionRules?.savedOutgoingTunnels()?.intersect(removedSavedTunnels).orEmpty()
        val displayedConnections = when {
            reduction == null -> connections
            removed.isEmpty() -> reduction.connectionRules
            else -> reduction.connectionRules.removeSavedTunnels(removed)
        }
        val connectionReviewRequired = requestedConnections.isNotEmpty() || requestedPublications.isNotEmpty() ||
            displayedConnections.isNotEmpty() || publications.isNotEmpty() ||
            LocalIntegrationScope.UseConnections in scopes || LocalIntegrationScope.PublishServices in scopes
        val outgoingCount = displayedConnections.flatMap(::localConnectionAtoms).filter { it.allowOutgoing }.distinct().size
        val outgoingSummary = when (outgoingCount) {
            0 -> "No outgoing permissions selected"
            1 -> "1 outgoing permission selected"
            else -> "$outgoingCount outgoing permissions selected"
        }
        val requestedConnectionScope = when {
            requestedConnections.any { it.allowOutgoing } -> LocalIntegrationScope.UseConnections
            requestedConnections.any { it.allowIncoming } || requestedPublications.isNotEmpty() -> LocalIntegrationScope.PublishServices
            else -> null
        }
        val navigationEnabled = !busy && !pending && allowGrant
        val resourceSubtitles = localResourceSubtitles(choices)
        val unavailable = resources.filter { saved -> choices.none { choice -> choice.resources.any {
            it.resourceId == saved.resourceId && it.expectedPublicKey == saved.expectedPublicKey
        } } }
        val draftEnabled = !busy && !pending && allowGrant
        scopeTarget = null
        modal.setDismissalAllowed(!busy)
        modal.header.render {
            text(displayName ?: review.principal.packageName, NativeTypographyRole.BODY_MEDIUM, key = "app title")
                .setTextLayout(maxLines = 2, overflow = smallthingz.ui.text.style.TextOverflow.Ellipsis)
            if (connectionReviewRequired || connectionDetails) small(outgoingSummary, key = "outgoing summary")
        }
        modal.body.render {
            text("Choose what this app can do on this account. Permissions for other people are managed separately.")
            small("Changing permissions can close this app's active connections and published services.")
            action(if (details) "Hide identity details" else "Show identity details", key = "identity details") {
                details = !details
            }
            if (details) {
                small("Application ID: ${review.principal.packageName}")
                small("Account: ${review.owner.accountId}")
                small("Android UID: ${review.principal.uid}")
                review.principal.signerSha256.sorted().forEach { small("Signing certificate: $it") }
            }
            if (busy) {
                progress()
                text("Saving permissions. Work already admitted may still be finishing.")
            }
            if (pending) text("The last change has not been confirmed. Reconcile that exact change or revoke access; do not submit a replacement grant.")
            verificationIssue?.let {
                error(it.message)
                small(if (reduction != null) "Remove this app’s access to saved remote services. Save removals to apply. To add permissions, close this review and refresh the app list."
                    else "Saved permissions are shown for review. New permissions remain unavailable. Close this review and use Refresh to check again.")
            }
            error?.let { error(it) }
            if (requestedConnectionScope != null) {
                action("Go to connection permissions", navigationEnabled) {
                    scopeTarget?.let { target ->
                        target.isFocusableInTouchMode = true
                        target.requestFocus()
                        target.requestRectangleOnScreen(Rect(0, 0, target.width, target.height), true)
                    }
                }
            }
            if (reduction != null) {
                title("Saved remote services")
                for (tunnel in displayedConnections.savedOutgoingTunnels()) {
                    section(tunnel) {
                        val target = localTargetLabel(tunnel.target)
                        val service = localPermissionDisplayId(tunnel.id)
                        small("$target\nRemote service ID: $service")
                        action("Remove access", enabled = !busy, accessibilityLabel = "Remove access to $service on $target") {
                            removedSavedTunnels.add(tunnel)
                        }
                    }
                }
            }
            divider("resources")
            title("Resource access")
            if (choices.isEmpty()) text("This app has no current resources. Resource creation can be approved separately.")
            for (choice in choices) {
                title(choice.label)
                val subtitle = resourceSubtitles[choice]
                subtitle?.let { small(it) }
                val exactIdentity = subtitle?.let {
                    val id = choice.folderId ?: choice.resources.single().resourceId
                    val kind = if (choice.folderId == null) "Resource ID" else "Folder ID"
                    "$kind ${localPermissionDisplayId(id)}"
                }
                if (choice.resources.size == 3 || choice !in resourceSubtitles) {
                    small(if (choice.resources.size == 3) "These choices apply to this folder and its sync records." else "One resource.")
                }
                for ((label, field) in listOf("Read contents" to "read", "Change or delete contents" to "write", "Share with groups" to "share")) {
                    val checked = choice.resources.all { expected -> resources.any { current ->
                        current.resourceId == expected.resourceId && current.expectedPublicKey == expected.expectedPublicKey &&
                            when (field) { "read" -> current.read; "write" -> current.write; else -> current.share }
                    } }
                    toggle(label, checked, draftEnabled, key = choice to field,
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
                        small(localPermissionDisplayId(resource.resourceId))
                        small(resource.expectedPublicKey)
                    }
                }
            }
            if (unavailable.isNotEmpty()) {
                text("Some saved grants no longer match a current resource. Remove them before saving, or revoke all app access.")
                for (saved in unavailable) {
                    small(localPermissionDisplayId(saved.resourceId))
                    small(saved.expectedPublicKey)
                    action("Remove this grant", draftEnabled, key = saved) { resources = resources - saved }
                }
            }
            if (resources.any { it.share } && LocalIntegrationScope.GroupAdmin !in scopes) {
                small("Broad sharing requires Manage groups and membership. To allow just one change, use Approve one sharing change from App access instead.")
            }
            divider("capabilities")
            title("Account capabilities")
            for (scope in LocalIntegrationScope.entries.filter { it !in setOf(LocalIntegrationScope.KeyboardSync, LocalIntegrationScope.PasswordsSync, LocalIntegrationScope.PasswordsLocalResume) }) {
                val row = toggle(scope.title, scope in scopes, draftEnabled, key = scope) {
                    scopes = if (it) scopes + scope else scopes - scope
                }
                if (scope == requestedConnectionScope) scopeTarget = row
                if (scope == LocalIntegrationScope.UseConnections && scope in scopes) {
                    small(when (outgoingCount) {
                        0 -> "Select outgoing permissions below to use connections."
                        1 -> "If saved, Use connections applies to the selected outgoing permission."
                        else -> "If saved, Use connections applies to all $outgoingCount selected outgoing permissions."
                    })
                }
            }
            small("Creating resources does not grant access to their contents. Managing groups can change who receives shared access.")
            if (!connectionReviewRequired) {
                val expansion = action(
                    if (connectionDetails) "Hide connection permissions" else "Show connection permissions",
                    key = "connection details",
                ) { connectionDetails = !connectionDetails }
                androidx.core.view.ViewCompat.setStateDescription(expansion,
                    if (connectionDetails) "Expanded" else "Collapsed")
            }
            if (connectionReviewRequired || connectionDetails) {
                section("connections editor") {
                    connectionsEditor.render(this, snapshot, review.principal.packageName, requestedConnections,
                        requestedPublications, displayedConnections, publications, draftEnabled,
                        { connections = it }, { publications = it })
                }
                if (displayedConnections.any { it.allowOutgoing } && LocalIntegrationScope.UseConnections !in scopes) {
                    small("Outgoing rules take effect only when Use connections is enabled.")
                }
                if ((displayedConnections.any { it.allowIncoming } || publications.isNotEmpty()) && LocalIntegrationScope.PublishServices !in scopes) {
                    small("Incoming rules take effect only when Publish services is enabled.")
                }
            }
            if (sharing.isNotEmpty()) {
                divider("reviewed sharing")
                title("Reviewed sharing actions")
                small("Each approval applies only to its displayed group revision and complete bundle. Its current availability has not been checked here. Any group change expires it; saving these permissions does not renew or execute it.")
                for (approval in sharing) {
                    title(approval.action.title)
                    small("Group: ${localPermissionDisplayId(approval.groupId)}\nReviewed revision: ${localPermissionDisplayId(approval.expectedGroupRevision)}")
                    approval.resources.forEach { resource ->
                        small("${localPermissionDisplayId(resource.resourceId)}\n${resource.expectedPublicKey}")
                    }
                    action("Remove this approval", draftEnabled, key = approval) { sharing = sharing - approval }
                }
            }
            if (existing != null) {
                small(savedAppFolderCount?.let { "$it saved app folders (including paused or pending folders)." }
                    ?: "Saved app folder count is unavailable.")
                appFolderCountError?.let { error(it) }
                action("Manage app folders", enabled = !busy, onClick = onManageAppFolders)
                action("Revoke app access", enabled = !busy, onClick = onRevoke)
                small("Blocks future calls from this app. Saved files and settings remain. App folders you approved separately keep running until you pause or stop them. Older connections may still need separate cleanup.")
            }
        }
        modal.actions.render {
            when {
                pending && entry != null -> action("Reconcile change",
                    !busy && (allowGrant || entry.policy.revoked || entry.beforeConnectionReduction != null),
                    tier = CenteralButtonTier.FILLED, onClick = onReconcile)
                reduction != null -> action("Save removals", !busy && removed.isNotEmpty(),
                    tier = CenteralButtonTier.FILLED) {
                    onConfirm(scopes, resources, displayedConnections, publications, sharing)
                }
                else -> action("Save permissions", !busy && allowGrant && unavailable.isEmpty(), tier = CenteralButtonTier.FILLED) {
                    onConfirm(scopes, resources, connections, publications, sharing)
                }
            }
            action("Cancel", !busy, onClick = modal::requestDismiss)
        }
    }

    /** Dedicated review only: one actual linked desktop and the fixed
     * keyboard protocol/tunnels. No generic capability checklist or automatic
     * peer selection. A prior broad grant is not silently imported. */
    private fun renderKeyboard() {
        val entry = existing
        val pending = entry?.pending == true
        val pinned = isPinnedKeyboardPrincipal(review.principal, KEYBOARD_SIGNER_SHA256)
        val devices = snapshot.getJSONArray("devices")
        val linked = (0 until devices.length()).map(devices::getJSONObject).filter {
            !it.getBoolean("current") && !it.getBoolean("revoked") &&
                !it.getString("platform").contains("android", ignoreCase = true)
        }
        val choices = linked.map { it.getString("id") }.toSet()
        check(choices.size == linked.size && choices.all { localPermissionHex(it, 64) })
        val enabled = !busy && !pending && allowGrant && pinned
        modal.setDismissalAllowed(!busy)
        modal.header.render { text(displayName ?: "MyKB", NativeTypographyRole.BODY_MEDIUM, key = "keyboard title") }
        modal.body.render {
            small("Allow the selected keyboard to sync with one linked desktop on this account.")
            if (!pinned) error("The installed keyboard signing identity could not be verified.")
            verificationIssue?.let { error(it.message) }
            error?.let { error(it) }
            if (busy) progress()
            if (pending) small("Reconcile the saved permission change before continuing.")
            if (linked.isEmpty()) small("No linked desktop is available.")
            linked.forEach { device ->
                val id = device.getString("id")
                val name = device.optString("name").ifBlank { "Linked desktop" }
                val duplicate = linked.count { it.optString("name") == device.optString("name") } > 1
                val label = if (duplicate) "$name · ${id.takeLast(8)}" else name
                toggle(label, keyboardPeer == id, enabled, key = id) { selected ->
                    keyboardPeer = if (selected) id else null
                }
            }
            if (entry != null) action("Revoke keyboard access", !busy, onClick = onRevoke)
        }
        modal.actions.render {
            if (pending) action("Reconcile change", !busy && (allowGrant || entry?.policy?.revoked == true),
                tier = CenteralButtonTier.FILLED, onClick = onReconcile)
            else action("Allow keyboard sync", enabled && keyboardPeer?.let { it in choices } == true,
                tier = CenteralButtonTier.FILLED) {
                val peer = checkNotNull(keyboardPeer)
                check(peer in choices)
                onConfirm(setOf(LocalIntegrationScope.KeyboardSync), emptyList(), listOf(keyboardRule(peer)), emptyList(), emptyList())
            }
            action("Cancel", !busy, onClick = modal::requestDismiss)
        }
    }

    /** Only the exact reviewed resource and all current linked devices.
     * No generic toggles, implicit approval, provisioning or local resume. */
    private fun renderPasswords() {
        val entry = existing
        val pending = entry?.pending == true
        val pinned = isPinnedPasswordsPrincipal(review.principal)
        val meta = review.passwords
        val enabled = !busy && !pending && allowGrant && pinned && meta != null
        modal.setDismissalAllowed(!busy)
        modal.header.render {
            text("MyPass login synchronization", NativeTypographyRole.BODY_MEDIUM, key = "passwords title")
        }
        modal.body.render {
            small("Allow MyPass to sync encrypted login history with all current linked devices.")
            small("Centeral already replicates encrypted account data to linked devices.")
            if (!pinned) error("The installed MyPass signing identity could not be verified.")
            verificationIssue?.let { error(it.message) }
            error?.let { error(it) }
            if (busy) progress()
            if (pending) small("Reconcile or revoke the saved permission change.")
            if (meta == null && !pending && pinned) error("The existing login-sync resource is unavailable. No resource will be created.")
            meta?.let { shown ->
                small("Login history · ${shown.resourceKey.takeLast(12)}", key = "passwords resource")
                if (shown.devices.isEmpty()) small("No other linked devices.")
                for (device in shown.devices) {
                    val name = device.name.filterNot(Char::isISOControl).take(128).ifBlank { "Linked device" }
                    val suffix = device.id.takeLast(12)
                    val identity = if (shown.devices.count { it.id.takeLast(12) == suffix } > 1) device.id else suffix
                    small("$name · $identity", key = "passwords device-${device.id}")
                }
            }
            if (entry != null) action("Revoke MyPass access", !busy, onClick = onRevoke)
        }
        modal.actions.render {
            if (pending) {
                val canRetry = entry?.policy?.let { it.revoked || isExactPasswordsGrant(it) } == true
                action("Reconcile change", !busy && canRetry && (allowGrant || entry?.policy?.revoked == true),
                    tier = CenteralButtonTier.FILLED, onClick = onReconcile)
            } else action("Allow login sync", enabled, tier = CenteralButtonTier.FILLED) {
                val shown = checkNotNull(meta)
                onConfirm(setOf(LocalIntegrationScope.PasswordsSync), shown.resources, shown.connections, emptyList(), emptyList())
            }
            action("Cancel", !busy, onClick = modal::requestDismiss)
        }
    }

    override fun close() {
        closed = true
        scopeTarget = null
        modal.close()
    }
}
