package com.smallthingz.centeral

import android.app.Application
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk=[28,35],manifest=Config.NONE,application=Application::class)
class MyFmUploadObservationWireTest {
    private val approval=MyFmUploadApproval("a".repeat(64),"b".repeat(64),"a".repeat(64),"c".repeat(64),
        "centeral.shared-folders","owned-metadata","d".repeat(64),"owned-export",1,
        MyFmUploadProfile(67108864,67108864,8,65503))
    private fun root(draft:String="1".repeat(64),grant:String="2".repeat(64),identity:String="3".repeat(64))=
        JSONObject().put("draft",draft).put("grant",grant).put("root_identity",identity)
            .put("approval",JSONObject(MyFmUploadWire.reviewRequestBytes(approval).decodeToString()))
    private fun work(kind:String,vararg roots:JSONObject)=JSONObject().put("ticket","4".repeat(64))
        .put("kind",kind).put("roots",JSONArray(roots.toList()))
    @Test fun requestedExactOneRootAndDiscoveryCanObserveNothing(){
        val requested=MyFmUploadWire.observationWork(work("requested",root()).toString().encodeToByteArray())
        assertEquals(MyFmUploadObservationKind.Requested,requested.kind)
        assertEquals(approval,requested.roots.single().approval)
        val empty=MyFmUploadWire.observationWork(work("discovery").toString().encodeToByteArray())
        assertTrue(empty.roots.isEmpty())
        assertTrue(runCatching{MyFmUploadWire.observationWork(work("requested").toString().encodeToByteArray())}.isFailure)
    }
    @Test fun noDuplicateTicketAliasGenericPeerOrRootAuthority(){
        fun refused(value:JSONObject)=runCatching{MyFmUploadWire.observationWork(value.toString().encodeToByteArray())}.isFailure
        assertTrue(refused(work("discovery",root(),root())))
        assertTrue(refused(work("discovery",root(grant="4".repeat(64)))))
        assertTrue(refused(work("requested",root().put("path","/owned-fixture"))))
        assertTrue(refused(work("requested",root()).put("peer","synthetic-peer")))
        assertTrue(refused(work("generic",root())))
    }
}
