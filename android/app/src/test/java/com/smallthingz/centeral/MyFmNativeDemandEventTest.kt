// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

/** These protocol fixtures require actual Android JSON semantics, never the mockable android.jar. */
@org.junit.runner.RunWith(org.robolectric.RobolectricTestRunner::class)
@org.robolectric.annotation.Config(sdk = [28, 35], application = android.app.Application::class)
class MyFmNativeDemandEventTest {
    private val owner=JSONObject().put("token","a".repeat(32)).put("account","b".repeat(64))
        .put("local","c".repeat(64)).put("epoch","d".repeat(64))
    private fun start()=JSONObject(owner.toString()).put("kind","start").put("remaining_millis",1234)
    @Test fun onlyExactOriginalDemandAndBoundedRemainingTime(){
        val event=parseMyFmNativeDemand(start().toString()) as MyFmNativeDemandEvent.Start
        assertEquals("a".repeat(32),event.demand.token)
        assertEquals("c".repeat(64),event.demand.owner.local)
        assertEquals(1234L,event.remainingMillis)
        val retire=parseMyFmNativeDemand(JSONObject(owner.toString()).put("kind","retire").toString()) as MyFmNativeDemandEvent.Retire
        assertEquals(event.demand,retire.demand)
    }
    @Test fun noPeerPayloadOrMalformedTokenOrInvalidDeadline(){
        assertThrows(Exception::class.java){parseMyFmNativeDemand(start().toString()+" trailing")}
        for(q in listOf(start().put("peer","foreign"),start().put("remaining_millis",15001),
            start().put("remaining_millis",0),start().put("remaining_millis",1.5),start().put("token","A".repeat(32)),
            start().put("epoch","x".repeat(64)),start().put("kind","retire"),start().put("kind","other"))){
            assertThrows(Exception::class.java){parseMyFmNativeDemand(q.toString())}
        }
    }
}
