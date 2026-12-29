package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test

class ResourceFdSlotsTest {
    @Test fun ordinaryAndReviewedHaveIndependentBoundedOriginalOwners() {
        val slots = ResourceFdSlots<Any>()
        val originals = List(8) { Any() }
        originals.forEach { assertTrue(slots.add(it, true)) }
        val reviewed = Any()
        assertTrue(slots.add(reviewed, false))
        assertFalse(slots.add(Any(), true))
        assertFalse(slots.add(Any(), false))
        assertEquals(9, slots.snapshot().size)
        slots.remove(originals.first())
        val newer = Any()
        assertTrue(slots.add(newer, true))
        slots.remove(originals.first())
        assertTrue(slots.contains(newer))
        assertTrue(slots.contains(reviewed))
        slots.remove(reviewed)
        assertTrue(slots.available(false))
        assertFalse(slots.available(true))
    }

    @Test fun equalObjectsCannotRetireOtherOriginal() {
        val slots = ResourceFdSlots<String>()
        val original = String(charArrayOf('x'))
        val equal = String(charArrayOf('x'))
        assertEquals(original, equal)
        assertNotSame(original, equal)
        assertTrue(slots.add(original, false))
        slots.remove(equal)
        assertTrue(slots.contains(original))
        assertFalse(slots.contains(equal))
        assertFalse(slots.add(original, true))
    }
}
