// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.Closeable
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.*
import org.junit.Test

class KeyboardOwnerFenceTest {
    private val id=Identity("a".repeat(64),"b".repeat(64),"c".repeat(64))
    private val provider=KeyboardInstallation(10421,1,2,37,"d".repeat(64))
    private val ime=KeyboardInstallation(10422,1,3,36,"e".repeat(64))
    private val installed=KeyboardInstallations(provider,ime)
    private val original=KeyboardOriginal(installed,id)

    @Test fun wrongUidSignerInstallOrEpochNeverAdmitsControl() {
        val changes=listOf(installed.copy(provider=provider.copy(uid=10423)),
            installed.copy(provider=provider.copy(observation="f".repeat(64))),
            installed.copy(ime=ime.copy(first=2)),
            installed.copy(ime=ime.copy(updated=4)),null)
        for(change in changes){
            val pending=Pending<Unit>(null)
            val fence=KeyboardEffectFence(original,pending)
            assertSame(Result.OwnerChanged,fence.beginControl(id,change))
            assertFalse(pending.uncertain())
            assertSame(Result.Rejected,fence.beginControl(id,installed))
        }
        for((actual,expected) in listOf(id.copy(account="0".repeat(64)) to Result.AccountChanged,
            id.copy(local="0".repeat(64)) to Result.AccountChanged,
            id.copy(epoch="0".repeat(64)) to Result.OwnerChanged)){
            val pending=Pending<Unit>(null)
            assertSame(expected,KeyboardEffectFence(original,pending).beginControl(actual,installed))
            assertFalse(pending.uncertain())
        }
    }
    @Test fun exactlyOneControlAndOneApplicationWriteThenConfirmedReply() {
        val pending=Pending<Unit>(null)
        val fence=KeyboardEffectFence(original,pending)
        assertNull(fence.beginControl(id,installed));assertTrue(pending.uncertain())
        assertSame(Result.Rejected,fence.beginControl(id,installed))
        var writes=0
        assertNull(fence.beginPayload(id,installed){writes++;true})
        assertSame(Result.Rejected,fence.beginPayload(id,installed){writes++;true})
        assertEquals(1,writes)
        assertEquals(Result.Ok(Unit),fence.acceptTerminal(id,installed,true,true))
        assertSame(Result.Rejected,fence.acceptTerminal(id,installed,true,true))
    }
    @Test fun cancelledOriginalLeaseClosesOnlyItsDescriptorAndNoPayload() {
        val pending=Pending<Unit>(null)
        val successor=Pending<Unit>(null)
        val closed=CountDownLatch(1)
        val count=AtomicInteger()
        val nextCount=AtomicInteger()
        assertTrue(pending.install(Closeable {count.incrementAndGet();closed.countDown()}))
        assertTrue(successor.install(Closeable {nextCount.incrementAndGet()}))
        val fence=KeyboardEffectFence(original,pending)
        assertNull(fence.beginControl(id,installed))
        assertTrue(pending.stop(Result.Cancelled))
        assertSame(Result.Unknown,pending.future.get(2,TimeUnit.SECONDS))
        assertTrue(closed.await(2,TimeUnit.SECONDS))
        assertSame(Result.Unknown,fence.beginPayload(id,installed){fail("Cancelled original must not write");true})
        assertFalse(pending.stop(Result.Cancelled));assertEquals(1,count.get())
        assertEquals(0,nextCount.get());assertTrue(successor.active())
    }
    @Test fun deniedOrRetiredAfterControlIsUnknownNeverReplayed() {
        for(change in listOf(installed,installed.copy(ime=ime.copy(updated=5)))){
            val pending=Pending<Unit>(null);val fence=KeyboardEffectFence(original,pending)
            assertNull(fence.beginControl(id,installed))
            var attempts=0
            assertSame(Result.Unknown,fence.beginPayload(id,change){attempts++;false})
            assertSame(Result.Rejected,fence.beginPayload(id,installed){attempts++;true})
            assertEquals(if(change==installed)1 else 0,attempts)
        }
    }
    @Test fun wakeRequiresItsOwnConfirmedTerminalAndLostReplyIsNotSuccess(){
        val wake=KeyboardEffectFence(original,Pending<Unit>(null))
        assertNull(wake.beginControl(id,installed))
        assertEquals(Result.Ok(Unit),wake.acceptTerminal(id,installed,false,true))
        assertSame(Result.Rejected,wake.beginPayload(id,installed){true})
        val lost=KeyboardEffectFence(original,Pending<Unit>(null))
        assertNull(lost.beginControl(id,installed))
        assertNull(lost.beginPayload(id,installed){true})
        assertSame(Result.Unknown,lost.acceptTerminal(id,installed,true,false))
        assertSame(Result.Rejected,lost.beginPayload(id,installed){true})
        val retired=KeyboardEffectFence(original,Pending<Unit>(null))
        assertNull(retired.beginControl(id,installed))
        assertNull(retired.beginPayload(id,installed){true})
        assertSame(Result.Unknown,retired.acceptTerminal(id.copy(epoch="0".repeat(64)),installed,true,true))
    }
}
