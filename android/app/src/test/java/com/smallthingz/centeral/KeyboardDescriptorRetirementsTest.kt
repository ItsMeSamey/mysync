// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test

class KeyboardDescriptorRetirementsTest {
    private data class Lease(val native:Long)
    @Test fun equalValueSuccessorNeverRetiredByOriginalObject(){
        val original=Lease(7);val successor=Lease(7)
        val registry=KeyboardDescriptorRetirements<Lease>()
        var old=0;var next=0
        registry.add(original){old++}
        registry.add(successor){next++}
        val callbacks=registry.retire(original)
        assertEquals(0,old);assertEquals(0,next) // execute outside owner lock
        callbacks.forEach {it()}
        assertEquals(1,old);assertEquals(0,next)
        assertTrue(registry.retire(original).isEmpty())
        registry.retire(successor).forEach{it()}
        assertEquals(1,next)
    }
    @Test fun workerCloseRemovesOnlyItsOwnSubscription(){
        val lease=Lease(1)
        val registry=KeyboardDescriptorRetirements<Lease>()
        var closed=0;var retained=0
        val finished=registry.add(lease){closed++}
        registry.add(lease){retained++}
        registry.remove(finished);registry.remove(finished)
        val callbacks=registry.retire(lease)
        assertEquals(1,callbacks.size)
        callbacks.forEach{it()}
        assertEquals(0,closed);assertEquals(1,retained)
    }
}
