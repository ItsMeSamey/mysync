package com.smallthingz.centeral.transfer

import java.util.concurrent.CompletableFuture
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class SharedFileReviewFeedbackTest {
    @Test fun recipientRevisionRecoversAfterLookupFailure() {
        for (found in listOf(listOf(PEER), emptyList())) {
            val review = ReviewFixture()
            review.recipientRevisionChanged()
            review.failLatestLookup()
            assertFalse(review.feedback.recipientsResolved)
            assertNotNull(review.feedback.error)

            review.recipientRevisionChanged()
            review.reads.last().complete(found)
            review.deliver()

            assertTrue(review.feedback.recipientsResolved)
            assertEquals(found, review.feedback.recipients)
            assertNull(review.feedback.error)
            assertEquals(2, review.reads.size)
        }
    }

    @Test fun automaticLookupDoesNotReplaceOrClearAnUnconfirmedSendError() {
        val review = ReviewFixture()
        val submissionError = "Send did not complete. Check the existing transfer before trying again."
        review.feedback.actionError = submissionError

        review.recipientRevisionChanged()
        review.failLatestLookup()
        assertEquals(submissionError, review.feedback.error)

        review.recipientRevisionChanged()
        review.reads.last().complete(listOf(PEER))
        review.deliver()
        assertTrue(review.feedback.recipientsResolved)
        assertEquals(submissionError, review.feedback.error)
    }

    @Test fun aClosedLookupCannotPublishItsLateSuccess() {
        val review = ReviewFixture()
        review.recipientRevisionChanged()
        review.failLatestLookup()
        val lookupError = checkNotNull(review.feedback.error)

        review.recipientRevisionChanged()
        review.refresh.close()
        review.reads.last().complete(listOf(PEER))
        review.deliver()

        assertFalse(review.feedback.recipientsResolved)
        assertTrue(review.feedback.recipients.isEmpty())
        assertEquals(lookupError, review.feedback.error)
    }

    private class ReviewFixture {
        val feedback = SharedFileReviewFeedback()
        val reads = mutableListOf<CompletableFuture<List<TransferRecipient>>>()
        private val posted = ArrayDeque<() -> Unit>()
        val refresh = TransferRecipientRefresh(
            isCurrent = { true },
            fetch = { CompletableFuture<List<TransferRecipient>>().also { reads += it } },
            post = { posted.addLast(it) },
            loading = {},
            result = feedback::recordRecipientResult,
        )

        fun recipientRevisionChanged() = refresh.refresh()

        fun failLatestLookup() {
            reads.last().completeExceptionally(IllegalStateException("recipient lookup failed"))
            deliver()
        }

        fun deliver() {
            while (posted.isNotEmpty()) posted.removeFirst().invoke()
        }
    }

    companion object {
        private val PEER = TransferRecipient("c".repeat(64), "d".repeat(64))
    }
}
