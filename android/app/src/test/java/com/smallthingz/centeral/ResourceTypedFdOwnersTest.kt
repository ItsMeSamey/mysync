// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test

class ResourceTypedFdOwnersTest {
    @Test fun exactIdentityRetainsOriginalUntilWorkerExits() {
        val slots = ResourceTypedFdOwners<String>(2)
        val first = String(charArrayOf('x'))
        val equalButDifferent = String(charArrayOf('x'))
        val second = "second"
        val third = "third"
        assertTrue(slots.add(first))
        assertTrue(slots.add(second))
        assertFalse(slots.add(third))
        assertTrue(slots.beginRetained(first))
        assertFalse(slots.beginRetained(second))
        assertTrue(slots.add(third))
        assertTrue(slots.contains(first))
        slots.remove(equalButDifferent)
        assertTrue(slots.contains(first))
        assertFalse(slots.beginRetained(third))
        slots.remove(first)
        assertTrue(slots.beginRetained(third))
        slots.remove(first)
        assertTrue(slots.contains(third))
        assertTrue(slots.contains(second))
        assertFalse(slots.contains(equalButDifferent))
    }
    @Test fun cancellationBeforeHandoffNeverDetaches() {
        val transfer = ResourceTypedFdTransfer()
        assertFalse(transfer.cancel())
        assertFalse(transfer.live())
        assertEquals(-1, transfer.take { fail("must not detach"); 1 })
        assertTrue(transfer.closeLocal())
        assertFalse(transfer.cancel())
    }
    @Test fun ownershipAfterHandoffNeverLocalClosesOrDetachesAgain() {
        val transfer = ResourceTypedFdTransfer()
        assertEquals(42, transfer.take { 42 })
        assertFalse(transfer.closeLocal())
        assertEquals(-1, transfer.take { fail("second detach"); 43 })
        assertTrue(transfer.cancel())
        assertFalse(transfer.cancel())
        assertFalse(transfer.live())
        assertFalse(transfer.closeLocal())
    }
    @Test fun failedDetachmentKeepsLocalOwnership() {
        val transfer = ResourceTypedFdTransfer()
        try { transfer.take { error("fixture failed detach") }; fail("must throw") }
        catch (_: IllegalStateException) {}
        assertTrue(transfer.closeLocal())
        assertTrue(transfer.live())
        assertFalse(transfer.cancel())
    }
}
