package com.smallthingz.centeral

/** A separately loaded journal entry must never seed choices for a newer review revision. */
internal fun localPermissionEntryMatchesReview(entry: LocalGrantEntry?, review: LocalPermissionReview): Boolean =
    if (entry == null) review.expectedRevision == 0L else
        entry.policy.revision == review.expectedRevision && entry.policy.accountId == review.owner.accountId &&
            entry.policy.principal.packageName == review.principal.packageName

/** One rendered review can submit once. A failed or unknown result requires a fresh review. */
internal class LocalPermissionReviewGate(val review: LocalPermissionReview) {
    private enum class Phase { Ready, Queued, Finished }
    private var phase = Phase.Ready

    @Synchronized fun begin(): Boolean {
        if (phase != Phase.Ready) return false
        phase = Phase.Queued
        return true
    }

    /** Only the account owner returning false before admission may make this draft usable again. */
    @Synchronized fun notAdmitted() {
        check(phase == Phase.Queued)
        phase = Phase.Ready
    }

    @Synchronized fun complete() { phase = Phase.Finished }
}
