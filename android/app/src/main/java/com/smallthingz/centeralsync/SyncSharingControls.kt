package com.smallthingz.centeralsync

internal fun NativeSyncScreen.bindSharingOptions(set: SyncSet) {
    val screen = this
    val belongs = controlsReady && set.accountId != null && set.accountId == snapshot.accountId
    val allowed = belongs && !busy
    val known = belongs && snapshot.sharingProjectionAvailable
    modal("sharing:${set.accountId}:${set.id}", "Sharing · ${set.name}", cancel = ::closeRoute, content = {
        label("hint", "Choose a group to share this folder, or review current access. Changes require confirmation.")
        action("refresh", "Refresh sharing", allowed) { owner.submit(SyncForegroundAction.RefreshSharing) }
        if (!known) label("unknown", "Access could not be confirmed. Refresh sharing before reviewing a change.")
        else {
            val groups = snapshot.groups
            if (groups.isEmpty()) label("empty", "No groups are available. Create or join a group in Centeral, then refresh sharing.")
            groups.sortedWith(compareBy<Group> { it.name }.thenBy { it.id }).forEach { group ->
                card(group.id) {
                    label("name", group.name.ifBlank { "Unnamed group" }, title = true)
                    label("access", folderGroupAccessLabel(set, group))
                    label("id", "Group ID: ${group.id}", selectable = true)
                    if (group.id in set.groupIds) label("required", "Saved sync requires this group to have the complete folder.")
                    if (!group.canShareNewSpace) label("admin", "Only a current group administrator can change sharing.")
                    else {
                        val count = sharedFolderResourceCount(set, group)
                        fun request(revoke: Boolean) {
                            if (owner.submit(SyncForegroundAction.ReviewGroupSharing(set, group.id, revoke))) screen.closeRoute()
                        }
                        if (set.mode.publishes) action("share", if (count == 3) "Review sharing" else "Share folder…", allowed) {
                            request(false)
                        } else label("receive", "Receive-only folders cannot grant new access. You can stop existing sharing.")
                        if ((count ?: 0) > 0) action("revoke", "Stop sharing…", allowed) { request(true) }
                    }
                }
            }
            (set.groupIds - groups.map { it.id }.toSet()).sorted().forEach { id ->
                card("missing:$id") {
                    label("unavailable", "Required group unavailable", title = true)
                    label("id", "Group ID: $id", selectable = true)
                    label("hint", "Current access is unknown. Refresh sharing or restore access to this group.")
                }
            }
        }
    }, actions = { action("done", "Done", click = ::closeRoute) })
}

internal fun NativeSyncScreen.bindSharingReview(review: SyncSharingReview) {
    val revoke = review.isRevocation
    val title = if (revoke) "Stop sharing ${review.expectedSet.name} with ${review.groupName}?"
        else "Share ${review.expectedSet.name} with ${review.groupName}?"
    val allowed = !busy && !pickerPending && review.expectedSet in snapshot.sets &&
        snapshot.providerGeneration == review.providerGeneration
    val cancel = { if (!repository.busy.value) owner.dismissSharingReview(review.id) }
    modal("sharing-review:${review.id}", title, guarded = true, dismissible = !repository.busy.value, cancel = cancel, content = {
        label("change", if (revoke) "This removes all three folder resources from this group. Other groups, group members and roles are unchanged."
            else "This grants the complete folder to this group. Members with Admin or Member roles can publish changes; Spectators can read.", selectable = true)
        if (revoke && review.groupId in review.expectedSet.groupIds) label("required", if (review.expectedSet.mode.publishes)
            "This group is a saved sync requirement. Sync will pause until the complete folder is shared with it again."
            else "This group is a saved sync requirement. If you later enable sending, sync will require it to have the complete folder again.")
        label("group", "Group ID: ${review.groupId}", selectable = true)
        label("members", "Current members and roles", title = true)
        review.members.forEach { label("member:${it.accountId}", "${it.accountId}\n${it.role}", selectable = true) }
        label("resources", "Resources already shared with this group", title = true)
        if (review.existingResources.isEmpty()) label("none", "None")
        review.existingResources.forEach { label("resource:${it.appId}:${it.resourceId}", "${it.appId}\n${it.resourceId}", selectable = true) }
        label("bundle", if (revoke) "Folder grants to remove together" else "Folder resources to grant together", title = true)
        review.bundle.forEach { label("grant:${it.id}", "${it.id}\nIdentity: ${it.publicKey}", selectable = true) }
        label("explanation", "Other grants and group roles stay as shown. If this group or these resource identities change, confirmation is rejected and a new review is required.")
    }, actions = {
        actions("review", SyncAction("Cancel", !repository.busy.value, click = cancel),
            SyncAction(if (revoke) "Stop sharing" else "Share folder", allowed) {
                if (!busy && !pickerPending && snapshot.sharingReview == review && review.expectedSet in snapshot.sets &&
                    snapshot.providerGeneration == review.providerGeneration && review.expectedSet.accountId == snapshot.accountId)
                    owner.submit(SyncForegroundAction.ApplySharing(review))
            })
    })
}
