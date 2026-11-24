package com.smallthingz.centeralsync

import org.json.JSONObject

/** Local direction policy. Provider permissions remain authoritative for every request. */
enum class SyncMode(val wireName: String, val label: String, val publishes: Boolean, val receives: Boolean) {
    SendReceive("send_receive", "Send and receive", true, true),
    SendOnly("send_only", "Send only", true, false),
    ReceiveOnly("receive_only", "Receive only", false, true);

    companion object {
        internal fun fromJson(value: JSONObject): SyncMode {
            if (!value.has("mode")) return SendReceive
            val saved = value.get("mode")
            require(saved is String) { "Invalid saved sync mode" }
            return entries.singleOrNull { it.wireName == saved }
                ?: error("Unknown saved sync mode; the folder has been kept unchanged")
        }
    }
}

internal class SyncModeConflict(val mode: SyncMode, val path: String) : IllegalStateException(
    when (mode) {
        SyncMode.ReceiveOnly -> "Receive-only sync paused: local changes to '$path' have been kept. " +
            "Move those changes to another folder or choose Send and receive after reviewing them. " +
            "Resolve the difference before receiving more updates."
        SyncMode.SendOnly -> "Send-only sync paused: remote changes to '$path' require review. " +
            "Your local files and the remote revision have been kept. Choose Send and receive to reconcile them. " +
            "Resolve the difference before sending more updates."
        SyncMode.SendReceive -> error("Bidirectional sync uses the existing conflict policy")
    },
)

/** Compare filesystem content; a tombstone and an absent path both mean no local document. */
internal fun sameModeContent(left: Entry?, right: Entry?): Boolean {
    val leftAbsent = left == null || left.deleted
    val rightAbsent = right == null || right.deleted
    return if (leftAbsent || rightAbsent) leftAbsent == rightAbsent
    else left!!.hash == right!!.hash && left.size == right.size
}

/**
 * Called for every path before any upload, append, document replacement, or deletion.
 * Durable local observations must already be saved. A blocked plan never advances the base.
 */
internal fun mergeEntryForMode(
    mode: SyncMode,
    path: String,
    baseline: Entry?,
    local: Entry?,
    remote: Entry?,
): Pair<Entry?, Boolean> = when (mode) {
    SyncMode.SendReceive -> mergeEntry(baseline, local, remote)
    SyncMode.SendOnly -> {
        val selected = mergeEntry(baseline, local, remote)
        if (!sameModeContent(selected.first, local)) throw SyncModeConflict(mode, path)
        selected
    }
    SyncMode.ReceiveOnly -> {
        // An incomplete/stale peer view must not roll back an already applied revision.
        val target = newest(remote, baseline)
        if (local != baseline && !sameModeContent(local, target)) {
            throw SyncModeConflict(mode, path)
        }
        target to false
    }
}
