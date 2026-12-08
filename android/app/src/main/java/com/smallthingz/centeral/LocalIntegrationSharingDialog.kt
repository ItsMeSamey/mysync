package com.smallthingz.centeral

import android.view.Gravity
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.LinearLayout
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import org.json.JSONObject
import smallthingz.ui.text.NativeTypographyRole

/** The read worker is cancelable. Confirmed permission work belongs to Main's retained owner. */
internal class NativeLocalSharingDialog(
    private val ui: CenteralNativeUi,
    private val permission: LocalPermissionReview,
    private val snapshot: JSONObject,
    private val existing: LocalGrantEntry?,
    private val loadReview: suspend (LocalResourceChoice, String, LocalSharingAction) -> LocalSharingReview,
    private val onConfirm: (LocalSharingReview, LocalResourceChoice) -> Unit,
    onDismiss: () -> Unit,
) : AutoCloseable {
    private var choice: LocalResourceChoice? = null
    private var groupId: String? = null
    private var action: LocalSharingAction? = null
    private var reviewed: LocalSharingReview? = null
    private var loading = false
    private var consumed = false
    private var readError: String? = null
    private var verificationDetails = false
    private var enabled = false
    private var busy = false
    private var error: String? = null
    private var closed = false
    private var reader: Job? = null

    private val choices = runCatching { localSharingChoices(snapshot, permission.principal.packageName) }
    private val groups = runCatching { localSharingGroups(snapshot, permission.owner.accountId) }
    private val availableChoices = choices.getOrDefault(emptyList())
    private val availableGroups = groups.getOrDefault(emptyList())
    private val choiceLabelCounts = availableChoices.groupingBy { it.label }.eachCount()
    private val groupNameCounts = availableGroups.groupingBy { it.name }.eachCount()
    private val choiceDisplayIds = sharingShortIds(availableChoices.map { it.resources.minOf { resource -> resource.resourceId } })
    private val groupDisplayIds = sharingShortIds(availableGroups.map { it.id })
    private val resourceTitles = sharingDataTitles(snapshot)
    private val pending = existing?.pending == true
    private val canChoose get() = enabled && !busy && !loading && !pending

    private val modal = NativeLocalModal(ui, "Allow a sharing change", wrapBodyActionWidth = true) {
        if (!closed && !busy) onDismiss()
    }.apply {
        body.onInteraction = ::render
        actions.onInteraction = ::render
    }

    fun bind(enabled: Boolean, busy: Boolean, error: String?) {
        this.enabled = enabled
        this.busy = busy
        this.error = error
        render()
    }

    private fun reviewIsOpen() = !closed && !modal.isDismissalPending

    private fun read() {
        val selected = choice?.takeIf { it in availableChoices } ?: return
        val selectedGroup = groupId?.takeIf { id -> availableGroups.any { it.id == id } } ?: return
        val selectedAction = action ?: return
        if (!canChoose || !reviewIsOpen()) return
        reviewed = null
        consumed = false
        readError = null
        loading = true
        reader = ui.scope.launch {
            val result = readSharingDetailsIfOpen(::reviewIsOpen) {
                loadReview(selected, selectedGroup, selectedAction)
            }
            if (closed) return@launch
            reviewed = result?.getOrNull()
            readError = result?.exceptionOrNull()?.message
            loading = false
            render()
        }
    }

    private fun render() {
        if (closed) return
        val selected = choice?.takeIf { it in availableChoices }
        val selectedGroup = groupId?.takeIf { id -> availableGroups.any { it.id == id } }
        val selectedAction = action
        val sharedResources = reviewed?.group?.resources.orEmpty()
        val sharedTitleCounts = sharedResources.groupingBy {
            it.appId to (resourceTitles[it.appId to it.resourceId] ?: "Unnamed app data")
        }.eachCount()
        val sharedDisplayIds = sharingShortIds(sharedResources.map { it.resourceId })
        modal.setDismissalAllowed(!busy)
        modal.body.render {
            reviewHeading(permission.principal.packageName)
            text("Choose what this app may share and with whom. This does not give it access to the contents or permission to manage group members.")
            small("Saving updates this app's permissions and may close its active connections or published services.")
            action(if (verificationDetails) "Hide verification details" else "Show verification details",
                !busy && !loading, key = "verification details") {
                verificationDetails = !verificationDetails
            }
            if (verificationDetails) small("Account: ${permission.owner.accountId}")
            if (pending) error("A permission change is unresolved. Reconcile it in Review permissions before creating another approval.")
            error?.let { error(it) }
            readError?.let { error(it) }
            if (choices.isFailure || groups.isFailure) error("Current folders, resources or groups could not be read. Close this dialog and refresh App access.")
            if (busy || loading) {
                progress()
                text(if (busy) "Saving permission..." else "Loading sharing details...")
            }
            val confirmed = reviewed
            if (confirmed == null) {
                title("Folder or app data")
                small("Folder access covers its files and sync information together. Incomplete folders are not available here.")
                if (choices.getOrDefault(emptyList()).isEmpty()) text("No folders or app data are ready to share.")
                for (item in choices.getOrDefault(emptyList())) {
                    val showChoiceId = sharingChoiceNeedsId(item.label, choiceLabelCounts)
                    val label = (if (choice == item) "Selected: " else "Choose: ") + item.label
                    val identity = if (showChoiceId) choiceDisplayIds.getValue(item.resources.minOf { it.resourceId }) else null
                    action(listOfNotNull(label, identity).joinToString("\n"), canChoose, key = item) {
                        choice = item
                        readError = null
                    }
                    if (verificationDetails) item.resources.forEach { small(localPermissionDisplayId(it.resourceId)) }
                }
                divider("groups")
                title("Group")
                if (groups.getOrDefault(emptyList()).isEmpty()) text("No groups you manage are available.")
                for (group in groups.getOrDefault(emptyList())) {
                    val showChoiceId = group.name.isBlank() || (groupNameCounts[group.name] ?: 0) > 1
                    val label = (if (groupId == group.id) "Selected: " else "Choose: ") + group.name
                    val identity = if (showChoiceId) groupDisplayIds.getValue(group.id) else null
                    action(listOfNotNull(label, identity).joinToString("\n"), canChoose, key = group.id) {
                        groupId = group.id
                        readError = null
                    }
                    if (verificationDetails) small(localPermissionDisplayId(group.id))
                }
                title("Action")
                for (value in LocalSharingAction.entries) {
                    action((if (action == value) "Selected: " else "Choose: ") + value.title,
                        canChoose, key = value) {
                        action = value
                        readError = null
                    }
                }
            } else {
                reviewHeading(confirmed.approval.action.title)
                title(confirmed.bundleLabel)
                if (sharingChoiceNeedsId(confirmed.bundleLabel, choiceLabelCounts)) {
                    small(choiceDisplayIds.getValue(confirmed.approval.resources.minOf { it.resourceId }))
                }
                text("Group: ${confirmed.group.name}")
                if (confirmed.group.name.isBlank() || (groupNameCounts[confirmed.group.name] ?: 0) > 1) {
                    small(groupDisplayIds.getValue(confirmed.group.id))
                }
                if (verificationDetails) {
                    small("Group ID: ${localPermissionDisplayId(confirmed.group.id)}")
                    small("Reviewed revision: ${localPermissionDisplayId(confirmed.approval.expectedGroupRevision)}")
                    confirmed.approval.resources.forEach { resource ->
                        small("${localPermissionDisplayId(resource.resourceId)}\n${resource.expectedPublicKey}")
                    }
                }
                divider("reviewed access")
                title("Who has access in this group")
                confirmed.group.members.forEach { member ->
                    small("${member.publicKey}\n${member.role.label}: ${member.role.description}")
                }
                small("Roles apply to everything shared with this group. Other groups or grants can still provide access.")
                title("Already shared with this group")
                if (confirmed.group.resources.isEmpty()) text("Nothing is shared with this group yet.")
                confirmed.group.resources.forEach { resource ->
                    val title = resourceTitles[resource.appId to resource.resourceId] ?: "Unnamed app data"
                    small(title)
                    small("App: ${localPermissionDisplayId(resource.appId)}")
                    if (title == "Unnamed app data" || (sharedTitleCounts[resource.appId to title] ?: 0) > 1) {
                        small(sharedDisplayIds.getValue(resource.resourceId))
                    }
                    if (verificationDetails) small("Resource: ${localPermissionDisplayId(resource.resourceId)}")
                }
                small("The app can see this group's members, roles and shared data names while this approval is valid. It cannot read the contents through this permission.")
                small("Saving lets the app make this change; it does not change sharing now. If sharing or the group changes, review and approve again.")
                if (existing?.policy?.let { LocalIntegrationScope.GroupAdmin in it.scopes && it.resources.any(LocalResourceGrant::share) } == true) {
                    error("This app already has broader group-management and resource-sharing permissions. This approval does not reduce or replace them.")
                }
                if (confirmed.approval.action == LocalSharingAction.Unshare) small("This removes only this group's grant. It does not delete files, settings or access provided by other grants.")
                action("Change selection", !busy && !loading) {
                    reviewed = null
                    consumed = false
                    readError = null
                }
            }
        }
        modal.actions.render {
            val confirmed = reviewed
            if (confirmed == null) {
                action("Review sharing", canChoose && selected != null && selectedGroup != null && selectedAction != null,
                    tier = CenteralButtonTier.FILLED, onClick = ::read)
            } else {
                action("Save approval", canChoose && !consumed && selected != null, tier = CenteralButtonTier.FILLED) {
                    if (canChoose && !consumed && selected != null && reviewed === confirmed) {
                        consumed = true
                        onConfirm(confirmed, selected)
                    }
                }
            }
            action("Cancel", !busy, onClick = modal::requestDismiss)
        }
    }

    override fun close() {
        closed = true
        reader?.cancel()
        modal.close()
    }
}

private fun NativeLocalContent.reviewHeading(value: String) {
    val heading = text(value, NativeTypographyRole.TITLE_MEDIUM)
    if (heading.layoutParams == null) {
        heading.layoutParams = LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply {
            gravity = Gravity.START
        }
    }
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
