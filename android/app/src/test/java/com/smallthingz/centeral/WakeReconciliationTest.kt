package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test

class WakeReconciliationTest {
    @Test fun changesCoalesceUntilOriginalCollectorActuallyExits() {
        val gate = WakeReconciliation<Any>()
        val owner = Any()
        val old = requireNotNull(gate.begin(owner, 1))
        for (epoch in 2L..1000L) assertNull(gate.begin(owner, epoch))
        assertTrue(gate.finish(old, owner, 1000))
        val latest = requireNotNull(gate.begin(owner, 1000))
        assertFalse(gate.finish(old, owner, 1000))
        assertNull(gate.begin(owner, 1001))
        // Unchanged unavailable attempt does not spin.
        assertFalse(gate.finish(latest, owner, 1000))
    }

    @Test fun oldSessionCannotRetireSuccessorAndCloseDoesNotRestart() {
        val gate = WakeReconciliation<Any>()
        val first = Any()
        val successor = Any()
        val original = requireNotNull(gate.begin(first, 8))
        assertNull(gate.begin(successor, 8))
        assertTrue(gate.finish(original, successor, 8))
        val work = requireNotNull(gate.begin(successor, 8))
        assertFalse(gate.finish(original, successor, 9))
        assertNull(gate.begin(successor, 9))
        assertFalse(gate.finish(work, null, null))
        assertNotNull(gate.begin(Any(), 1))
    }
}
