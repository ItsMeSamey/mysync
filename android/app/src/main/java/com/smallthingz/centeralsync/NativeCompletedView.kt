package com.smallthingz.centeralsync

/** A historical logical view from one fully closed run. This is not a freshness assertion. */
data class NativeCompletedView(
    val bundle: ManagedFolderRunBundle,
    val schema: Int,
    val mode: SyncMode,
    val checkpointHex: String,
    val logicalEntries: Long,
) {
    internal fun valid(): Boolean = schema == 1 && logicalEntries >= 0 &&
        bundle.appId.isNotBlank() && bundle.appId.toByteArray(Charsets.UTF_8).size <= 1024 &&
        Regex("[0-9a-f]{32}").matches(bundle.setId) &&
        listOf(bundle.filesPublicKey, bundle.manifestPublicKey, bundle.entriesPublicKey, checkpointHex)
            .all { Regex("[0-9a-f]{64}").matches(it) }

    companion object {
        internal fun from(completed: ManagedFolderRunCompletion): NativeCompletedView? =
            NativeCompletedView(completed.bundle, 1, completed.mode, completed.checkpointHex,
                completed.logicalEntries).takeIf { it.valid() }
    }
}

enum class NativeCompletedComparison(val label: String) {
    Match("Last completed syncs match"),
    Differ("Last completed syncs differ"),
    Unavailable("Comparison unavailable"),
}

/** Mode is disclosed separately: equal views can result from different sync directions. */
fun compareNativeCompletedViews(local: NativeCompletedView?, remote: NativeCompletedView?): NativeCompletedComparison {
    if (local?.valid() != true || remote?.valid() != true || local.bundle != remote.bundle || local.schema != remote.schema)
        return NativeCompletedComparison.Unavailable
    return if (local.checkpointHex == remote.checkpointHex && local.logicalEntries == remote.logicalEntries)
        NativeCompletedComparison.Match else NativeCompletedComparison.Differ
}

/** Sampled file transfers and local deletions in one peer run. */
data class NativePeerActionCounts(val handled: Long, val planned: Long) {
    init { require(planned in 0L..0xffff_ffffL && handled in 0L..planned) }
}

/** Already authorized, current-owner report. Age components remain separate and monotonic. */
data class NativePeerCompletedView(
    val accountId: String,
    val deviceId: String,
    val displayName: String,
    val view: NativeCompletedView?,
    val ageAtPeerSnapshotMs: Long,
    val queryElapsedMs: Long,
    val receivedAtElapsedMs: Long,
    val runningWhenChecked: Boolean = false,
    val actionCounts: NativePeerActionCounts? = null,
) {
    val runningSampleLabel: String?
        get() = if (runningWhenChecked) "Running status recorded ${ageAtPeerSnapshotMs / 1000}s before the report." else null

    val runningActionSampleLabel: String?
        get() = actionCounts?.let {
            if (it.planned == 0L) "The other device planned no file transfers or local deletions."
            else "${it.handled} of ${it.planned} file transfers and local deletions completed when reported."
        }

    init {
        require(!runningWhenChecked || view == null)
        require(actionCounts == null || runningWhenChecked)
        require(Regex("[0-9a-f]{64}").matches(accountId) && Regex("[0-9a-f]{64}").matches(deviceId))
        require(ageAtPeerSnapshotMs >= 0 && queryElapsedMs >= 0 && receivedAtElapsedMs >= 0)
    }
}

data class NativeCompletedDetails(
    val local: NativeCompletedView?,
    val localCompletedAtElapsedMs: Long?,
    val peers: List<NativePeerCompletedView> = emptyList(),
    val targets: List<NativeFolderPeerTarget> = emptyList(),
) {
    companion object { val Unavailable = NativeCompletedDetails(null, null) }
}

/** Elapsed times cannot silently overflow into a recent-looking age. */
internal fun completedViewAge(now: Long, then: Long): String {
    if (then < 0 || now < then) return "Age unavailable"
    val seconds = (now - then) / 1000
    return when {
        seconds < 60 -> "${seconds}s ago"
        seconds < 3600 -> "${seconds / 60}m ago"
        seconds < 86400 -> "${seconds / 3600}h ago"
        else -> "${seconds / 86400}d ago"
    }
}

internal fun nativeCompletedComparisonAt(details: NativeCompletedDetails, peer: NativePeerCompletedView, now: Long): NativeCompletedComparison {
    val localTime = details.localCompletedAtElapsedMs
    if (now < 0 || localTime == null || localTime !in 0..now || peer.receivedAtElapsedMs !in 0..now ||
        peer.ageAtPeerSnapshotMs < 0 || peer.queryElapsedMs < 0)
        return NativeCompletedComparison.Unavailable
    return compareNativeCompletedViews(details.local, peer.view)
}
