package com.smallthingz.centeral.network

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AndroidExitHostLifecycleTest {
    @Test fun retiredSystemDnsCandidateDiscardsQueuedReviewAndSettlesNormally() {
        var elapsed = 0L
        val original = Original().apply { offer = OFFER.copy(usesAndroidSystemDns = true) }
        val lifecycle = AndroidExitHostLifecycle(original) { elapsed }
        lifecycle.step()
        assertEquals(AndroidExitHostLifecycle.State.Accepting(emptyList(), listOf(original.offer)), lifecycle.state.value)
        lifecycle.review(original.offer)

        original.candidateRetired = true
        original.cleanupSettled = false
        elapsed = 1_000L
        lifecycle.step()
        assertEquals(AndroidExitHostLifecycle.State.CleanupPending, lifecycle.state.value)
        assertEquals(0, original.reviews)
        assertEquals(0, original.confirmations)
        assertEquals(1, original.fences)

        original.cleanupSettled = true
        lifecycle.step()
        assertEquals(AndroidExitHostLifecycle.State.Stopped, lifecycle.state.value)
        assertTrue(lifecycle.cleanupComplete())
        assertEquals(2, original.finishes)
        assertEquals(listOf(true, true, false), original.publications)
    }

    @Test fun realOfferPollFailureRemainsVisibleAfterCleanup() {
        var elapsed = 0L
        val original = Original().apply { offer = OFFER.copy(usesAndroidSystemDns = true) }
        val lifecycle = AndroidExitHostLifecycle(original) { elapsed }
        lifecycle.step()
        original.offerPollFails = true
        elapsed = 1_000L
        lifecycle.step()
        assertInterrupted(lifecycle)
        assertTrue(lifecycle.cleanupComplete())
        assertEquals(1, original.fences)
        assertEquals(1, original.finishes)
        assertEquals(listOf(true, true, false), original.publications)
    }

    @Test fun confirmationErrorRemainsVisibleAfterOriginalCleanupRetry() {
        val original = Original().apply {
            confirmFails = true
            cleanupSettled = false
        }
        val lifecycle = AndroidExitHostLifecycle(original) { 0L }
        lifecycle.reviewAndConfirm()

        assertEquals(AndroidExitHostLifecycle.State.CleanupPending, lifecycle.state.value)
        assertFalse(lifecycle.cleanupComplete())
        assertEquals(1, original.finishes)
        assertEquals(1, original.fences)

        original.cleanupSettled = true
        lifecycle.step()
        assertTrue(lifecycle.cleanupComplete())
        assertInterrupted(lifecycle)
        lifecycle.step()
        assertInterrupted(lifecycle)
        assertEquals(1, original.confirmations)
        assertEquals(0, original.launches)
        assertEquals(1, original.fences)
        assertEquals(2, original.finishes)
        assertEquals(listOf(true, false), original.publications)
    }

    @Test fun failedWorkerRemainsVisibleAfterItsOriginalOwnerRetires() {
        val original = Original()
        val lifecycle = AndroidExitHostLifecycle(original) { 0L }
        lifecycle.reviewAndConfirm()
        lifecycle.step()
        assertEquals(AndroidExitHostLifecycle.State.Serving(OFFER), lifecycle.state.value)

        original.worker = AndroidExitHostLifecycle.WorkerOutcome.Failed
        lifecycle.step()
        assertTrue(lifecycle.cleanupComplete())
        assertInterrupted(lifecycle)
        lifecycle.step()
        assertInterrupted(lifecycle)
        assertEquals(1, original.launches)
        assertEquals(1, original.finishes)
        assertEquals(1, original.fences)
        assertEquals(listOf(true, false), original.publications)
    }

    private fun AndroidExitHostLifecycle.reviewAndConfirm() {
        step()
        review(OFFER)
        step()
        confirm(OFFER)
        step()
    }

    private fun assertInterrupted(lifecycle: AndroidExitHostLifecycle) {
        val error = lifecycle.state.value as AndroidExitHostLifecycle.State.Unavailable
        assertTrue(error.reason.startsWith("Internet sharing was interrupted"))
        assertFalse(error.reason.contains(PRIVATE_FAILURE))
    }

    private class Original : AndroidExitHostLifecycle.Original {
        var offer = OFFER
        var candidateRetired = false
        var offerPollFails = false
        var confirmFails = false
        var cleanupSettled = true
        var worker: AndroidExitHostLifecycle.WorkerOutcome? = null
        var confirmations = 0
        var reviews = 0
        var launches = 0
        var fences = 0
        var finishes = 0
        val publications = mutableListOf<Boolean>()

        override fun current() = true
        override fun publish(accepting: Boolean, issuedAtMillis: Long) { publications += accepting }
        override fun offers(): List<AndroidExitHostLifecycle.Offer>? {
            if (offerPollFails) error(PRIVATE_FAILURE)
            return if (candidateRetired) null else listOf(offer)
        }
        override fun incoming() = emptyList<AndroidExitHostLifecycle.TransportRequest>()
        override fun acceptTransport(request: AndroidExitHostLifecycle.TransportRequest) = error("Unexpected transport")
        override fun retainReview(offer: AndroidExitHostLifecycle.Offer) { reviews++ }
        override fun reviewCurrent(offer: AndroidExitHostLifecycle.Offer) = true
        override fun confirm(offer: AndroidExitHostLifecycle.Offer) {
            confirmations++
            if (confirmFails) error(PRIVATE_FAILURE)
        }
        override fun launch(offer: AndroidExitHostLifecycle.Offer): Boolean {
            launches++
            return true
        }
        override fun workerOutcome() = worker
        override fun fence() { fences++ }
        override fun finish(): Boolean {
            finishes++
            return cleanupSettled
        }
    }

    private companion object {
        const val PRIVATE_FAILURE = "fixture private detail"
        val OFFER = AndroidExitHostLifecycle.Offer("original-offer", "Linked device", "account", "device", listOf("192.168.1.1"))
    }
}
