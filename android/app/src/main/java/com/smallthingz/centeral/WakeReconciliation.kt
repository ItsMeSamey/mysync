package com.smallthingz.centeral

/** Caller holds the FGS collector monitor. Retain the original worker until
 * it exits; a burst of changed inputs never queues a worker per change.
 */
internal class WakeReconciliation<T : Any> {
    class Work<T : Any>(val owner: T, val epoch: Long, val token: Long) {
        internal var cancellationRequested = false
    }
    private var running: Work<T>? = null
    private var nextToken = 0L
    fun begin(owner: T, epoch: Long): Work<T>? {
        if (running != null) return null
        check(nextToken < Long.MAX_VALUE) { "Resource wake owner token exhausted" }
        return Work(owner, epoch, ++nextToken).also { running = it }
    }
    /** Send one interruption to the actual predecessor. Do not clear it:
     * only its own completion is allowed to admit the successor. */
    fun retireIfChanged(desired: T?, epoch: Long?): Long? {
        val work = running ?: return null
        if (work.cancellationRequested || (desired === work.owner && epoch == work.epoch)) return null
        work.cancellationRequested = true
        return work.token
    }
    /** Only a different desired owner/version warrants one fresh attempt.
     * A failed unchanged attempt is not retried and stale completion cannot
     * clear a successor.
     */
    fun finish(work: Work<T>, desired: T?, epoch: Long?): Boolean {
        if (running !== work) return false
        running = null
        return desired != null && epoch != null && (desired !== work.owner || epoch != work.epoch)
    }
}
