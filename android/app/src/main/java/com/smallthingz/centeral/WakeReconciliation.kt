package com.smallthingz.centeral

/** Caller holds the FGS collector monitor. Retain the original worker until
 * it exits; a burst of changed inputs never queues a worker per change.
 */
internal class WakeReconciliation<T : Any> {
    class Work<T : Any>(val owner: T, val epoch: Long)
    private var running: Work<T>? = null
    fun begin(owner: T, epoch: Long): Work<T>? {
        if (running != null) return null
        return Work(owner, epoch).also { running = it }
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
