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

    @Test fun interruptionIsExactOnceEvenBeforeNativeRegistration() {
        val gate = WakeReconciliation<Any>()
        val owner=Any()
        val original=requireNotNull(gate.begin(owner,1))
        assertNull(gate.retireIfChanged(owner,1))
        assertEquals(original.token,gate.retireIfChanged(owner,2))
        repeat(1000){assertNull(gate.retireIfChanged(owner,3))}
        assertNull(gate.begin(owner,3)) // interrupt is not completion
        assertTrue(gate.finish(original,owner,3))
        val successor=requireNotNull(gate.begin(owner,3))
        assertNotEquals(original.token,successor.token)
        assertFalse(gate.finish(original,owner,3))
        assertNull(gate.retireIfChanged(owner,3))
        assertEquals(successor.token,gate.retireIfChanged(null,null))
        assertNull(gate.retireIfChanged(null,null))
        assertFalse(gate.finish(successor,null,null))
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
