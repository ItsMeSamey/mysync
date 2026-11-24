package com.smallthingz.centeralsync

import org.json.JSONObject

/** Missing resources means unknown access, never an authoritative empty grant. */
internal fun JSONObject.syncGroup(accountId: String, appId: String): Group {
    val members = optJSONArray("members")
    val local = members?.let { rows -> (0 until rows.length()).map { rows.getJSONObject(it) }
        .singleOrNull { it.optString("public_key").equals(accountId, ignoreCase = true) } }
    val resourceIds = optJSONArray("resources")?.let { rows ->
        val scopes = (0 until rows.length()).map { index ->
            val entry = rows.getJSONObject(index)
            val key = entry.optJSONObject("key") ?: entry
            key.getString("app_id") to key.getString("resource_id")
        }
        check(scopes.distinct().size == scopes.size) { "The group resource list is ambiguous. Refresh sharing." }
        scopes.filter { it.first == appId }.mapTo(linkedSetOf()) { it.second }
    }
    return Group(getString("id"), getString("name"), local?.optString("role") == "admin", resourceIds)
}

/** The saved groupIds are sync requirements, not proof of the current remote grant. */
internal fun sharedFolderResourceCount(set: SyncSet, group: Group): Int? =
    sharedFolderResourceCount(set.id, group)

private fun sharedFolderResourceCount(spaceId: String, group: Group): Int? =
    group.grantedResourceIds?.let { ids -> syncResourceKinds(spaceId).keys.count { it in ids } }

internal fun folderGroupAccessLabel(set: SyncSet, group: Group): String = when (sharedFolderResourceCount(set, group)) {
    null -> "Sharing needs attention"
    0 -> "Not shared"
    3 -> "Shared"
    else -> "Sharing needs attention"
}

internal fun folderSharingSummary(set: SyncSet, groups: List<Group>, sharingKnown: Boolean): String =
    folderSharingSummary(set.id, groups, sharingKnown)

private fun folderSharingSummary(spaceId: String, groups: List<Group>, sharingKnown: Boolean): String {
    if (!sharingKnown) return "Group sharing status unavailable"
    val counts = groups.map { sharedFolderResourceCount(spaceId, it) }
    val complete = counts.count { it == 3 }
    val partial = counts.count { it == 1 || it == 2 }
    val missing = counts.any { it == null }
    val confirmed = when {
        complete == 1 -> "Shared with 1 group"
        complete > 1 -> "Shared with $complete groups"
        partial > 0 -> "Partly shared with $partial ${if (partial == 1) "group" else "groups"}"
        missing -> "Group sharing status unavailable"
        else -> "Not shared with a group"
    }
    val attention = if (complete > 0 && partial > 0) "$confirmed; sharing needs attention" else confirmed
    return if (missing && (complete > 0 || partial > 0)) "$attention; other access unavailable" else attention
}

/** Null preserves the existing attention presentation for incomplete or uncertain access. */
internal fun completeConfiguredSharingGroups(set: SyncSet, groups: List<Group>, sharingKnown: Boolean): List<Group>? {
    if (!sharingKnown) return null
    val counts = groups.associateWith { sharedFolderResourceCount(set, it) }
    if (counts.values.any { it != 0 && it != 3 }) return null
    val complete = counts.filterValues { it == 3 }.keys
    if (!complete.map { it.id }.containsAll(set.groupIds)) return null
    return complete.sortedWith(compareBy<Group> { it.name }.thenBy { it.id })
}

/** Labels for confirmed group sharing, never connected peers or new access authority. */
internal fun folderSharingOverview(set: SyncSet, groups: List<Group>, sharingKnown: Boolean): String =
    folderSharingOverview(set.id, groups, sharingKnown)

private fun folderSharingOverview(spaceId: String, groups: List<Group>, sharingKnown: Boolean): String {
    val summary = folderSharingSummary(spaceId, groups, sharingKnown)
    if (!sharingKnown) return summary
    val shared = groups.filter { sharedFolderResourceCount(spaceId, it) == 3 }
        .sortedWith(compareBy<Group> { it.name }.thenBy { it.id })
    if (shared.isEmpty()) return summary
    val names = shared.take(2).joinToString(", ") { group ->
        val name = group.name.map { if (it.isWhitespace()) ' ' else it }.joinToString("")
            .trim().replace(Regex(" +"), " ").ifBlank { "Unnamed group" }
        val end = name.offsetByCodePoints(0, minOf(24, name.codePointCount(0, name.length)))
        name.take(end) + if (end < name.length) "…" else ""
    }
    val remaining = if (shared.size > 2) " · +${shared.size - 2} more" else ""
    val label = if (shared.size == 1) "Group" else "Groups"
    return "$summary\n$label: $names$remaining"
}

private fun availableContextKnown(item: AvailableSet, accountId: String?, discoveryKnown: Boolean): Boolean =
    discoveryKnown && !accountId.isNullOrBlank() && item.accountId == accountId

/** Discovery checks read access for the complete bundle; publishing requires every resource writable. */
internal fun confirmedAvailableFolderWriteAccess(item: AvailableSet, accountId: String?, discoveryKnown: Boolean): Boolean? =
    item.canWrite.takeIf { availableContextKnown(item, accountId, discoveryKnown) }

internal fun availableFolderSetupStillCurrent(item: AvailableSet, mode: SyncMode, providerGeneration: String?,
    snapshot: SyncForegroundSnapshot): Boolean {
    val canWrite = confirmedAvailableFolderWriteAccess(item, snapshot.accountId, snapshot.availableAccessCurrent) ?: return false
    return snapshot.providerGeneration == providerGeneration && item in snapshot.available && (!mode.publishes || canWrite)
}

internal fun availableFolderAccessLabel(item: AvailableSet, accountId: String?, discoveryKnown: Boolean): String =
    when (confirmedAvailableFolderWriteAccess(item, accountId, discoveryKnown)) {
        true -> "Folder access: Read and write"
        false -> "Folder access: Read only"
        null -> "Folder access not confirmed"
    }

internal fun availableFolderSharingOverview(item: AvailableSet, groups: List<Group>, accountId: String?, discoveryKnown: Boolean): String =
    folderSharingOverview(item.id, groups, availableContextKnown(item, accountId, discoveryKnown))

internal fun availableFolderSharingSummary(item: AvailableSet, groups: List<Group>, accountId: String?, discoveryKnown: Boolean): String =
    folderSharingSummary(item.id, groups, availableContextKnown(item, accountId, discoveryKnown))

/** Association from observed resource grants, not a folder creator, sender or connected peer. */
internal fun availableFolderSharingGroups(item: AvailableSet, groups: List<Group>, accountId: String?, discoveryKnown: Boolean): List<Pair<Group, String>> {
    if (!availableContextKnown(item, accountId, discoveryKnown)) return emptyList()
    return groups.mapNotNull { group ->
        when (sharedFolderResourceCount(item.id, group)) {
            3 -> group to "Shared"
            1, 2 -> group to "Sharing needs attention"
            else -> null
        }
    }.sortedWith(compareBy<Pair<Group, String>> { it.first.name }.thenBy { it.first.id })
}
