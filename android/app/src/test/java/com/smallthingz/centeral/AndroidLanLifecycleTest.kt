package com.smallthingz.centeral

import org.junit.Assert.*
import org.junit.Test
import java.util.ArrayDeque

/** Deterministic production lifecycle with fake platform effects, no LAN traffic. */
class AndroidLanLifecycleTest {
    private val account="a".repeat(64)
    private val epoch="b".repeat(64)
    private val link=LanLink(12,"wlan0",listOf(LanAddress("192.0.2.2",24)))
    private fun desired(session:Any=Any(),g:Long=1,network:LanLink=link)=LanDesired(session,account,g,network)
    private class Scheduler:LanScheduler {
        data class Job(val delay:Long,val work:()->Unit,var cancelled:Boolean=false)
        private val pending=ArrayDeque<Job>()
        var time=0L
        override fun schedule(delayMillis:Long,work:()->Unit):AutoCloseable {
            val job=Job(delayMillis,work);pending.add(job);return AutoCloseable{job.cancelled=true}
        }
        fun runOne():Boolean {
            while(pending.isNotEmpty()){
                val job=pending.removeFirst();if(job.cancelled)continue
                time+=job.delay;job.work();return true
            };return false
        }
        fun drain(){repeat(20){if(!runOne())return};error("Unexpected polling")}
    }
    private inner class Fixture {
        val log=mutableListOf<String>()
        val callbacks=mutableMapOf<Long,(Long)->Unit>()
        val scheduler=Scheduler()
        var nextOwner:LocalProviderOwner?=LocalProviderOwner(account,epoch)
        var beforePrepare:(()->Unit)?=null
        var duringActivate:(()->Unit)?=null
        var duringRetire:(()->Unit)?=null
        var acquireFailure=false
        val activateReceipts=ArrayDeque<String>()
        val retireReceipts=ArrayDeque<String>()
        val engine=LanLifecycle(object:LanPlatform {
            override fun owner()=nextOwner
            override fun prepare(owner:LocalProviderOwner,generation:Long,retired:(Long)->Unit):String {
                log+="prepare:$generation";callbacks[generation]=retired
                beforePrepare?.also{beforePrepare=null}?.invoke()
                return "prepared"
            }
            override fun multicast():AutoCloseable {
                if(acquireFailure)throw IllegalStateException("denied")
                log+="lock";return AutoCloseable{log+="release"}
            }
            override fun activate(generation:Long,link:LanLink):String {
                log+="activate:$generation"
                duringActivate?.also{duringActivate=null}?.invoke()
                return activateReceipts.pollFirst()?:"active"
            }
            override fun fence(generation:Long){log+="fence:$generation"}
            override fun retire(generation:Long):String {log+="retire:$generation";duringRetire?.also{duringRetire=null}?.invoke();return retireReceipts.pollFirst()?:"retired"}
        },scheduler,{scheduler.time})
    }
    @Test fun steadyActiveDoesNotPollAndReplacementWaitsForExactRelease(){
        val f=Fixture();val first=desired();f.engine.replace(first);f.scheduler.drain()
        assertEquals(listOf("prepare:1","lock","activate:1"),f.log)
        f.engine.replace(first);f.scheduler.drain();assertEquals(3,f.log.size)
        f.engine.replace(desired(g=2));f.scheduler.drain()
        assertTrue(f.log.indexOf("fence:1")<f.log.indexOf("retire:1"))
        assertTrue(f.log.indexOf("retire:1")<f.log.indexOf("release"))
        assertTrue(f.log.indexOf("release")<f.log.indexOf("prepare:2"))
        assertEquals(2,f.log.count{it=="lock"});assertEquals(1,f.log.count{it=="release"})
    }
    @Test fun pendingFreshnessRetainsOriginalAndNeverPollsHealthy(){
        val f=Fixture();f.activateReceipts.add("pending");f.engine.replace(desired())
        assertTrue(f.scheduler.runOne());assertEquals(listOf("prepare:1","lock","activate:1"),f.log)
        assertTrue(f.scheduler.runOne());assertEquals(4_000L,f.scheduler.time)
        assertEquals(listOf("prepare:1","lock","activate:1","activate:1"),f.log)
        assertFalse(f.scheduler.runOne())
    }
    @Test fun serviceReplacementInsideActivationFencesOriginalBeforeAcknowledgment(){
        val f=Fixture();val next=desired(g=2)
        f.duringActivate={f.engine.replace(next);assertEquals("fence:1",f.log.last())}
        f.engine.replace(desired());f.scheduler.drain()
        assertTrue(f.log.indexOf("fence:1")<f.log.indexOf("retire:1"))
        assertTrue(f.log.indexOf("release")<f.log.indexOf("prepare:2"))
        assertEquals(1,f.log.count{it=="activate:1"});assertEquals(1,f.log.count{it=="activate:2"})
    }
    @Test fun staleRetireNeverReleasesOrAdmitsSuccessorUntilExactReceipt(){
        val f=Fixture();f.engine.replace(desired());f.scheduler.drain()
        f.retireReceipts.add("stale");f.engine.replace(desired(g=2));f.scheduler.runOne()
        assertFalse("release" in f.log);assertFalse("prepare:2" in f.log)
        f.scheduler.drain();assertEquals(1,f.log.count{it=="release"})
        assertEquals(2,f.log.count{it=="retire:1"});assertTrue("activate:2" in f.log)
    }
    @Test fun prepareRaceRetiresNeverActivatedOriginalWithoutAcquiringLock(){
        val f=Fixture();f.beforePrepare={f.engine.replace(null)}
        f.engine.replace(desired());f.scheduler.drain()
        assertTrue("retire:1" in f.log);assertFalse("lock" in f.log);assertFalse("activate:1" in f.log)
    }
    @Test fun nativeEpochRetirementReleasesExactAndLateCallbackCannotTouchSuccessor(){
        val f=Fixture();f.engine.replace(desired());f.scheduler.drain()
        val old=f.callbacks.getValue(1);old(1);f.scheduler.drain()
        assertEquals(1,f.log.count{it=="release"})
        f.engine.replace(desired(g=2));f.scheduler.drain();val state=f.log.toList()
        old(1);f.scheduler.drain();assertEquals(state,f.log)
    }
    @Test fun providerReadyRechecksActualEpochWithoutChurningHealthyScope(){
        val f=Fixture();f.engine.replace(desired());f.scheduler.drain();val original=f.log.toList()
        f.engine.providerReady();f.scheduler.drain();assertEquals(original,f.log)
        val retired=f.callbacks.getValue(1)
        f.nextOwner=LocalProviderOwner(account,"c".repeat(64))
        f.duringRetire={retired(1)}
        f.engine.providerReady();f.scheduler.drain()
        assertTrue(f.log.indexOf("release")<f.log.indexOf("prepare:2"))
        assertTrue("activate:2" in f.log);assertEquals(1,f.log.count{it=="release"})
    }
    @Test fun providerReadyReopensOnlyAfterOldExactNativeRetirement(){
        val f=Fixture();f.engine.replace(desired());f.scheduler.drain();f.callbacks.getValue(1)(1)
        f.scheduler.drain();assertFalse("prepare:2" in f.log)
        f.nextOwner=LocalProviderOwner(account,"c".repeat(64));f.engine.providerReady();f.scheduler.drain()
        assertTrue("activate:2" in f.log);assertEquals(1,f.log.count{it=="release"})
    }
    @Test fun absentProviderNeverTakesLockAndOnlyActualReadyReadmits(){
        val f=Fixture();f.nextOwner=null;val input=desired();f.engine.replace(input);f.scheduler.drain()
        assertEquals(listOf("retire:1"),f.log)
        f.engine.replace(input);f.scheduler.drain();assertEquals(listOf("retire:1"),f.log)
        f.nextOwner=LocalProviderOwner(account,epoch);f.engine.providerReady();f.scheduler.drain()
        assertTrue("activate:2" in f.log);val state=f.log.toList()
        f.nextOwner=null;f.engine.providerReady();f.scheduler.drain()
        // A transient absent identity read isn't retirement proof. Native exact
        // owner event independently fences and confirms actual cleanup.
        assertEquals(state,f.log)
        f.callbacks.getValue(2)(2);f.scheduler.drain();assertEquals(1,f.log.count{it=="release"})
    }
    @Test fun partialStartupFailureRetiresWithoutGrantOrRepeatedAdmission(){
        val f=Fixture();f.acquireFailure=true;val input=desired();f.engine.replace(input);f.scheduler.drain()
        assertTrue("prepare:1" in f.log);assertTrue("retire:1" in f.log)
        assertFalse("activate:1" in f.log);assertFalse("release" in f.log)
        val before=f.log.toList();f.engine.replace(input);f.scheduler.drain();assertEquals(before,f.log)
    }
}
