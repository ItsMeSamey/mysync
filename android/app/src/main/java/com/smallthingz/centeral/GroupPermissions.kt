package com.smallthingz.centeral

import android.os.Bundle
import android.view.View
import androidx.core.view.doOnAttach
import androidx.lifecycle.ViewModelProvider
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import org.json.JSONObject
import java.util.UUID

/** Mutations are admitted and executed by the dashboard's account owner. */
internal class GroupPermissionsDialog(
    private val ui: CenteralNativeUi,
    savedState: Bundle? = null,
) : AutoCloseable {
    private data class Binding(
        val snapshot: JSONObject,
        val groupId: String,
        val accountId: String,
        val accountGeneration: Long,
        val revision: Long,
        val operationRunning: Boolean,
        val mutationError: String?,
        val onApply: (GroupPermissionCommand) -> Boolean,
        val onRefresh: () -> Unit,
        val onDismiss: () -> Unit,
    ) {
        val identity get() = Triple(accountId, accountGeneration, groupId)
    }

    private var binding: Binding? = null
    private var controller: GroupPermissionReviewController? = null
    private var modal: NativeLocalModal? = null
    private var reviewModal: NativeLocalModal? = null
    private var waitingForReviewAnchor: View? = null
    private val expandedIdentities = mutableSetOf<Pair<String, String>>()
    private val retained get() = ViewModelProvider(ui.activity)[NativeLocalGroupSavedState::class.java]
    private var pendingState = savedState
    private var restoredReviewError: String? = null
    private var restoredUncertain = false
    private var restoreNotice: String? = null
    private var refreshAtRevision: Long? = null

    fun bind(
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
        val next = Binding(snapshot, groupId, accountId, accountGeneration, revision, operationRunning,
            mutationError, onApply, onRefresh, onDismiss)
        if (binding?.identity != next.identity) {
            close()
            controller = restoredController(next) ?: GroupPermissionReviewController(accountId, accountGeneration)
        }
        binding = next
        render()
    }

    private fun render() {
        val current = binding ?: return
        val owner = controller ?: return
        val (snapshot, groupId, accountId, accountGeneration, revision, operationRunning, mutationError) = current
        owner.observe(accountId, accountGeneration, revision, operationRunning, mutationError)
        if (!operationRunning && refreshAtRevision?.let { revision > it } == true) {
            refreshAtRevision = null
            restoreNotice = null
        }
        val review = owner.snapshot()
        val submitting = review?.submittedAtRevision != null
        val group = snapshot.permissionGroup(groupId)
        val people = snapshot.permissionPeople()
        val resources = snapshot.permissionResources()
        val admin = group?.isAdmin(accountId) == true
        val canManage = admin && !operationRunning && restoreNotice == null
        val groupTitle = group?.name?.takeIf { it.isNotBlank() } ?: "Group access"
        val groupDialog = modal ?: NativeLocalModal(ui, groupTitle) {
            if (controller?.snapshot()?.submittedAtRevision == null) {
                val dismiss = binding?.onDismiss
                close()
                dismiss?.invoke()
            }
        }.apply {
            body.onInteraction = ::render
            actions.onInteraction = ::render
        }.also { modal = it }

        fun open(change: PermissionChange) {
            if (group != null && canManage && binding === current && owner.open(group, change)) {
                restoredReviewError = null
                restoredUncertain = false
                restoreNotice = null
            }
        }

        groupDialog.setTitle(groupTitle)
        groupDialog.setDismissalAllowed(!submitting && review == null)
        groupDialog.body.render {
            restoreNotice?.let { error(it) }
            if (group == null) {
                text("This group is unavailable or its membership cannot be verified. Refresh to load its current access.")
                return@render
            }
            small("Roles apply to every resource shared with this group.")
            if (!admin) small("Only group admins can change this access.")
            expandableIdentity("Group ID", group.id)
            title("People")
            group.members.forEach { member ->
                section("member" to member.publicKey, grouped = true) {
                    val isSelf = member.publicKey.equals(accountId, ignoreCase = true)
                    val name = if (isSelf) "You" else people.singleOrNull { it.publicKey == member.publicKey }?.name
                        ?: "Account ${member.publicKey.take(8)}"
                    title(name)
                    small(member.role.label)
                    expandableIdentity("Account ID", member.publicKey)
                    small(member.role.description)
                    if (!isSelf && admin) {
                        action("Change access", canManage, accessibilityLabel = "Change access for $name") {
                            open(PermissionChange.SetRole(member.publicKey, member.role))
                        }
                        action("Remove from group", canManage, accessibilityLabel = "Remove $name from this group") {
                            open(PermissionChange.RemovePerson(member.publicKey))
                        }
                    }
                }
            }
            if (group.members.isEmpty()) text("No people in this group.")
            val eligible = people.filter { person -> group.members.none { it.publicKey == person.publicKey } }
            if (admin && eligible.isNotEmpty()) {
                title("Add a connected account")
                eligible.forEach { person ->
                    section("eligible" to person.publicKey, grouped = true) {
                        title(person.name)
                        small("Not a member")
                        action("Review access", canManage, accessibilityLabel = "Review adding ${person.name} to this group") {
                            open(PermissionChange.AddPerson(person.publicKey, PermissionRole.ReadOnly))
                        }
                    }
                }
            }
            divider("shared resources")
            title("Shared resources")
            small("Read-only members can read these resources. Read & write members and admins can also change their data.")
            if (group.resources.isEmpty()) text("No resources are shared with this group.")
            group.resources.forEach { resource ->
                section("shared" to resource, grouped = true) {
                    val reviewedResource = resources.singleOrNull { it.key == resource }
                    val name = reviewedResource?.name ?: "Unavailable resource"
                    title(name)
                    small(resource.appId)
                    expandableIdentity("Resource ID", resource.resourceId)
                    if (admin) action("Stop sharing with group", canManage,
                        accessibilityLabel = "Stop sharing $name with this group") {
                        open(PermissionChange.ShareResource(resource, false, reviewedResource))
                    }
                }
            }
            val available = resources.filter { it.key !in group.resources }
            if (admin && available.isNotEmpty()) {
                title("Available to share")
                available.forEach { resource ->
                    section("available" to resource.key, grouped = true) {
                        title(resource.name)
                        small(resource.key.appId)
                        action("Review sharing", canManage,
                            accessibilityLabel = "Review sharing ${resource.name} with this group") {
                            open(PermissionChange.ShareResource(resource.key, true, resource))
                        }
                    }
                }
            }
            small("Other groups can grant additional access. Removing a group grant does not remove copies already received.")
        }
        groupDialog.actions.render {
            action("Refresh", !operationRunning && !submitting) {
                if (restoreNotice != null) refreshAtRevision = revision
                current.onRefresh()
            }
            action("Close", !submitting, onClick = groupDialog::requestDismiss)
        }

        if (review == null) {
            waitingForReviewAnchor = null
            reviewModal?.close()
            reviewModal = null
        } else renderReview(groupDialog, current, owner, review)
    }

    private fun renderReview(
        group: NativeLocalModal,
        current: Binding,
        owner: GroupPermissionReviewController,
        expected: PermissionReviewState,
    ) {
        val anchor = group.body.view
        if (!anchor.isAttachedToWindow) {
            if (waitingForReviewAnchor !== anchor) {
                waitingForReviewAnchor = anchor
                anchor.doOnAttach {
                    anchor.post {
                        if (waitingForReviewAnchor === anchor && modal === group) {
                            waitingForReviewAnchor = null
                            render()
                        }
                    }
                }
            }
            return
        }
        val command = expected.command
        val pending = expected.submittedAtRevision != null
        val validation = command.validationError(current.snapshot)
        val role = when (val change = command.change) {
            is PermissionChange.SetRole -> change.role
            is PermissionChange.AddPerson -> change.role
            else -> null
        }
        val reviewTitle = when (val change = command.change) {
            is PermissionChange.SetRole -> "Change group access"
            is PermissionChange.AddPerson -> "Add person to group"
            is PermissionChange.RemovePerson -> "Remove group access?"
            is PermissionChange.ShareResource -> if (change.shared) "Share with this group?" else "Stop group sharing?"
        }
        val review = reviewModal ?: NativeLocalModal(ui, reviewTitle, anchor = anchor) {
            owner.snapshot()?.let(owner::dismiss)
            if (restoredUncertain) restoreNotice = "The earlier change could not be confirmed. Refresh the group before reviewing another change."
            restoredUncertain = false
            restoredReviewError = null
            render()
        }.apply {
            body.onInteraction = ::render
            actions.onInteraction = ::render
        }.also { reviewModal = it }

        review.setTitle(reviewTitle)
        review.setDismissalAllowed(!pending)
        review.body.render {
            title(command.group.name)
            when (val change = command.change) {
                is PermissionChange.SetRole -> selectableIdentity("Account", change.publicKey)
                is PermissionChange.AddPerson -> selectableIdentity("Account", change.publicKey)
                is PermissionChange.RemovePerson -> selectableIdentity("Account", change.publicKey)
                is PermissionChange.ShareResource -> {
                    title(change.reviewedResource?.name ?: "Resource")
                    selectableIdentity("App", change.resource.appId)
                    selectableIdentity("Resource", change.resource.resourceId)
                }
            }
            if (role != null) {
                text("Choose access for all ${command.group.resources.size} resources in this group.")
                PermissionRole.entries.forEach { choice ->
                    radio("${choice.label}\n${choice.description}", role == choice, !pending && !restoredUncertain, choice) {
                        restoredReviewError = null
                        owner.chooseRole(expected, choice)
                    }
                }
            }
            when (val change = command.change) {
                is PermissionChange.ShareResource -> if (change.shared) {
                    text("All ${command.group.members.size} group members receive access according to their group role. Future members will receive the same group access.")
                } else {
                    text("This removes the resource grant from this group. Other groups may still grant access, and copies already received remain on those devices.")
                }
                is PermissionChange.RemovePerson -> text("This removes access provided by this group. Other groups may still grant access. Copies already received are not deleted.")
                else -> text("This role also applies to resources shared with the group in the future.")
            }
            if (pending) small("Applying change...")
            if (restoredUncertain) error("The earlier change could not be confirmed. Close this review and refresh the group.")
            (expected.error ?: restoredReviewError ?: validation?.takeUnless { it == "Choose a different access level." })?.let { error(it) }
        }
        review.actions.render {
            action(if (pending) "Applying..." else "Apply change", !pending && !restoredUncertain && !current.operationRunning && validation == null,
                key = "submit", tier = CenteralButtonTier.FILLED) {
                val latest = binding ?: return@action
                restoredReviewError = null
                owner.confirm(expected, latest.snapshot, latest.accountId, latest.accountGeneration, latest.revision,
                    !latest.operationRunning, latest.onApply)
            }
            action("Cancel", !pending, onClick = review::requestDismiss)
        }
    }

    private fun NativeLocalContent.expandableIdentity(label: String, value: String) {
        val identity = label to value
        val expanded = identity in expandedIdentities
        action(if (expanded) "Hide $label" else "Show $label", key = identity) {
            if (expanded) expandedIdentities.remove(identity) else expandedIdentities.add(identity)
        }
        if (expanded) selectableIdentity(label, value)
    }

    private fun restoredController(next: Binding): GroupPermissionReviewController? {
        val state = pendingState ?: return null
        pendingState = null
        if (state.getString("account") != next.accountId || state.getLong("generation") != next.accountGeneration ||
            state.getString("groupId") != next.groupId) return null
        state.getStringArrayList("expanded")?.chunked(2)?.forEach { if (it.size == 2) expandedIdentities += it[0] to it[1] }
        restoreNotice = state.getString("notice")
        val preserved = retained.access?.takeIf { it.token == state.getString("token") && it.identity == next.identity }
        if (preserved != null) {
            retained.access = null
            restoredReviewError = state.getString("reviewError")
            restoredUncertain = state.getBoolean("reviewUncertain")
            return preserved.controller
        }
        val savedReview = state.getBundle("review") ?: return null
        val reviewed = runCatching { savedReview.nativeLocalRestoreReview(next.groupId) }.getOrNull()
        if (reviewed == null) {
            restoreNotice = if (savedReview.getBoolean("submitted") || state.getBoolean("reviewUncertain"))
                "The earlier change could not be confirmed. Refresh the group before reviewing another change."
            else "Open the review again to check the current group."
            return null
        }
        restoredReviewError = state.getString("reviewError") ?: savedReview.getString("error")
        restoredUncertain = savedReview.getBoolean("submitted") || state.getBoolean("reviewUncertain")
        val owner = GroupPermissionReviewController(next.accountId, next.accountGeneration)
        owner.open(reviewed.first, reviewed.second)
        return owner
    }

    fun saveState(): Bundle = pendingState ?: Bundle().apply {
        val current = binding ?: return@apply
        val owner = controller ?: return@apply
        val token = UUID.randomUUID().toString()
        retained.access = NativeLocalGroupSavedState.Access(token, current.identity, owner)
        putString("token", token)
        putString("account", current.accountId)
        putLong("generation", current.accountGeneration)
        putString("groupId", current.groupId)
        putString("notice", restoreNotice)
        putString("reviewError", restoredReviewError)
        putBoolean("reviewUncertain", restoredUncertain)
        putStringArrayList("expanded", ArrayList(expandedIdentities.flatMap { listOf(it.first, it.second) }.take(120)))
        putBundle("review", owner.snapshot()?.nativeLocalSaveReview())
    }

    override fun close() {
        binding = null
        controller?.let { owner ->
            val saved = retained.access?.controller === owner
            if (!saved || !ui.activity.isChangingConfigurations) {
                if (saved) retained.access = null
                owner.invalidate()
            }
        }
        controller = null
        waitingForReviewAnchor = null
        reviewModal?.close()
        reviewModal = null
        modal?.close()
        modal = null
        expandedIdentities.clear()
        restoredReviewError = null
        restoredUncertain = false
        restoreNotice = null
        refreshAtRevision = null
    }
}

internal class CreatePermissionGroupDialog(
    private val ui: CenteralNativeUi,
    savedState: Bundle? = null,
) : AutoCloseable {
    private data class Binding(
        val accountId: String,
        val accountGeneration: Long,
        val revision: Long,
        val operationRunning: Boolean,
        val mutationError: String?,
        val onCreate: (String) -> Boolean,
        val onRefresh: () -> Unit,
        val onDismiss: () -> Unit,
    ) {
        val identity get() = accountId to accountGeneration
    }

    private var binding: Binding? = null
    private var controller: GroupCreationController? = null
    private var modal: NativeLocalModal? = null
    private val retained get() = ViewModelProvider(ui.activity)[NativeLocalGroupSavedState::class.java]
    private var pendingState = savedState
    private var restoredError: String? = null
    private var restoredUncertain = false

    fun bind(
        accountId: String,
        accountGeneration: Long,
        revision: Long,
        operationRunning: Boolean,
        mutationError: String?,
        onCreate: (String) -> Boolean,
        onRefresh: () -> Unit,
        onDismiss: () -> Unit,
    ) {
        val next = Binding(accountId, accountGeneration, revision, operationRunning, mutationError,
            onCreate, onRefresh, onDismiss)
        if (binding?.identity != next.identity) {
            close()
            controller = restoredController(next) ?: GroupCreationController(accountId, accountGeneration)
        }
        binding = next
        render()
    }

    private fun dismiss() {
        val callback = binding?.onDismiss
        close()
        callback?.invoke()
    }

    private fun render() {
        val current = binding ?: return
        val owner = controller ?: return
        val (accountId, accountGeneration, revision, operationRunning, mutationError) = current
        owner.observe(accountId, accountGeneration, revision, operationRunning, mutationError)
        val state = owner.snapshot()
        val uncertainty = state.outcomeUncertain || restoredUncertain
        if (state.completed) {
            dismiss()
            return
        }
        val pending = state.submittedAtRevision != null
        val dialog = modal ?: NativeLocalModal(ui, "New sharing group") {
            if (controller?.snapshot()?.submittedAtRevision == null) dismiss()
        }.apply {
            body.onInteraction = ::render
            actions.onInteraction = ::render
        }.also { modal = it }

        dialog.setDismissalAllowed(!pending)
        dialog.body.render {
            text("Create a group, then choose its people and resources. A new group shares nothing until you add a resource.")
            field("Group name", state.name, state.editable && !uncertainty,
                error = "Use a group name of up to 256 UTF-8 bytes.".takeIf { state.name.isNotBlank() && !state.validName }) {
                restoredError = null
                owner.edit(it)
            }
            (state.error ?: restoredError)?.let { error(it) }
            if (uncertainty) text("Creation could not be confirmed. A group may already have been created. Check the current group list before starting another request.")
        }
        dialog.actions.render {
            if (uncertainty) {
                action("View groups", !operationRunning, tier = CenteralButtonTier.FILLED) {
                    current.onRefresh()
                    if (binding?.identity == current.identity) dismiss()
                }
            } else {
                action(if (pending) "Creating..." else "Create group", state.editable && !operationRunning && state.validName,
                    key = "submit", tier = CenteralButtonTier.FILLED) {
                    val latest = binding ?: return@action
                    restoredError = null
                    owner.submit(state, latest.accountId, latest.accountGeneration, latest.revision,
                        !latest.operationRunning, latest.onCreate)
                }
            }
            action("Cancel", !pending, onClick = dialog::requestDismiss)
        }
    }

    private fun restoredController(next: Binding): GroupCreationController? {
        val state = pendingState ?: return null
        pendingState = null
        if (state.getString("account") != next.accountId || state.getLong("generation") != next.accountGeneration)
            return null
        val preserved = retained.creation?.takeIf { it.token == state.getString("token") && it.identity == next.identity }
        restoredError = state.getString("restoredError")
        restoredUncertain = state.getBoolean("restoredUncertain")
        if (preserved != null) {
            retained.creation = null
            return preserved.controller
        }
        restoredError = restoredError ?: state.getString("error")
        restoredUncertain = restoredUncertain || state.getBoolean("outcomeUncertain") || state.getBoolean("submitted")
        return GroupCreationController(next.accountId, next.accountGeneration).also { owner ->
            state.getString("name")?.let(owner::edit)
        }
    }

    fun saveState(): Bundle = pendingState ?: Bundle().apply {
        val current = binding ?: return@apply
        val owner = controller ?: return@apply
        val state = owner.snapshot()
        val token = UUID.randomUUID().toString()
        retained.creation = NativeLocalGroupSavedState.Creation(token, current.identity, owner)
        putString("token", token)
        putString("account", current.accountId)
        putLong("generation", current.accountGeneration)
        putString("name", state.name.take(16_384))
        putString("error", state.error)
        putBoolean("outcomeUncertain", state.outcomeUncertain)
        putBoolean("submitted", state.submittedAtRevision != null)
        putString("restoredError", restoredError)
        putBoolean("restoredUncertain", restoredUncertain)
    }

    override fun close() {
        binding = null
        controller?.let { owner ->
            val saved = retained.creation?.controller === owner
            if (!saved || !ui.activity.isChangingConfigurations) {
                if (saved) retained.creation = null
                owner.invalidate()
            }
        }
        controller = null
        modal?.close()
        modal = null
        restoredError = null
        restoredUncertain = false
    }
}
