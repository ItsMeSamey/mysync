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
    group.grantedResourceIds?.let { ids -> syncResourceKinds(set.id).keys.count { it in ids } }

internal fun folderGroupAccessLabel(set: SyncSet, group: Group): String = when (sharedFolderResourceCount(set, group)) {
    null -> "Sharing needs attention"
    0 -> "Not shared"
    3 -> "Shared"
    else -> "Sharing needs attention"
}

internal fun folderSharingSummary(set: SyncSet, groups: List<Group>, sharingKnown: Boolean): String =
    sharingDisplay(set.id, groups, sharingKnown, SharingFields.Summary).summary

private fun sharingSummary(complete: Int, partial: Int, missing: Boolean): String {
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
    sharingDisplay(set.id, groups, sharingKnown, SharingFields.Overview).overview

private fun overviewGroupName(group: Group): String {
    val name = group.name.map { if (it.isWhitespace()) ' ' else it }.joinToString("")
        .trim().replace(Regex(" +"), " ").ifBlank { "Unnamed group" }
    val end = name.offsetByCodePoints(0, minOf(24, name.codePointCount(0, name.length)))
    return name.take(end) + if (end < name.length) "…" else ""
}

internal class FolderSharingDisplay(
    val summary: String, val overview: String, val details: List<Pair<Group, String>>,
)

private enum class SharingFields { Summary, Overview, Expanded }
private val sharingOrder = compareBy<Group> { it.name }.thenBy { it.id }

// One observed occurrence contributes once, even if another Group compares equal.
// Only an expanded card needs the full ordered list; the overview needs two names.
private fun sharingDisplay(
    spaceId: String, groups: List<Group>, known: Boolean, fields: SharingFields,
): FolderSharingDisplay {
    if (!known) {
        val unavailable = "Group sharing status unavailable"
        return FolderSharingDisplay(unavailable, unavailable, emptyList())
    }
    var required: Array<String>? = null
    var complete = 0
    var partial = 0
    var missing = false
    var first: Group? = null
    var second: Group? = null
    val details = if (fields == SharingFields.Expanded) mutableListOf<Pair<Group, String>>() else null
    for (group in groups) {
        val ids = group.grantedResourceIds
        if (ids == null) {
            missing = true
            continue
        }
        val keys = required ?: syncResourceKinds(spaceId).keys.toTypedArray().also { required = it }
        when (keys.count { it in ids }) {
            3 -> {
                complete++
                if (fields != SharingFields.Summary) {
                    if (first == null || sharingOrder.compare(group, first) < 0) {
                        second = first
                        first = group
                    } else if (second == null || sharingOrder.compare(group, second) < 0) {
                        second = group
                    }
                }
                details?.add(group to "Shared")
            }
            1, 2 -> {
                partial++
                details?.add(group to "Sharing needs attention")
            }
        }
    }
    details?.sortWith { left, right -> sharingOrder.compare(left.first, right.first) }
    val summary = sharingSummary(complete, partial, missing)
    val lead = first
    val overview = if (lead == null) summary else buildString {
        append(summary)
        append(if (complete == 1) "\nGroup: " else "\nGroups: ")
        append(overviewGroupName(lead))
        second?.let { append(", "); append(overviewGroupName(it)) }
        if (complete > 2) append(" · +${complete - 2} more")
    }
    return FolderSharingDisplay(summary, overview, details.orEmpty())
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

/** Observed sharing labels only; setup and write admission use the live owner. */
internal fun availableFolderSharing(
    item: AvailableSet, groups: List<Group>, accountId: String?, discoveryKnown: Boolean, expanded: Boolean,
): FolderSharingDisplay = sharingDisplay(
    item.id, groups, availableContextKnown(item, accountId, discoveryKnown),
    if (expanded) SharingFields.Expanded else SharingFields.Overview,
)
