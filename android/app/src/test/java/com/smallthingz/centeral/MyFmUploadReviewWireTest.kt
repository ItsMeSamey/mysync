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
class MyFmUploadReviewWireTest {
    private val account="a".repeat(64)
    private val profile=MyFmUploadProfile(67108864,67108864,8,65503)
    private val approval=MyFmUploadApproval(account,"b".repeat(64),account,"c".repeat(64),
        "centeral.shared-folders","owned-root","d".repeat(64),"owned-export",1,profile)

    @Test fun draftOwnPeerOnlyAndNoLocalRootAuthority() {
        val bytes=MyFmUploadWire.reviewRequestBytes(approval)
        assertEquals(approval,MyFmUploadWire.reviewRequest(bytes))
        val original=JSONObject(bytes.decodeToString())
        assertFalse(original.has("root_identity"))
        fun changed(k:String,v:Any)=JSONObject(bytes.decodeToString()).put(k,v).toString().encodeToByteArray()
        for ((key,value) in listOf("peer_account" to "e".repeat(64),"peer_device" to approval.device,
            "root_identity" to "f".repeat(64),"draft" to "1".repeat(64))) {
            assertTrue(runCatching { MyFmUploadWire.reviewRequest(changed(key,value)) }.isFailure)
        }
    }

    @Test fun receiptExactDraftGrantRootApprovalAndPublishedState() {
        val value=MyFmUploadRegistrationReceipt("1".repeat(64),"2".repeat(64),"3".repeat(64),approval,true)
        val bytes=MyFmUploadWire.registrationReceiptBytes(value)
        assertEquals(value,MyFmUploadWire.registrationReceipt(bytes))
        fun altered(key:String,v:Any)=JSONObject(bytes.decodeToString()).put(key,v).toString().encodeToByteArray()
        assertTrue(runCatching { MyFmUploadWire.registrationReceipt(altered("grant",value.draft)) }.isFailure)
        assertTrue(runCatching { MyFmUploadWire.registrationReceipt(altered("published","true")) }.isFailure)
        assertTrue(runCatching { MyFmUploadWire.registrationReceipt(altered("unexpected",true)) }.isFailure)
        assertFalse(MyFmUploadWire.registrationReceipt(altered("published",false)).published)
    }

    @Test fun reviewedTargetTokensMustBeUniqueAndPrivate() {
        fun target(device:String,token:String)=JSONObject().put("account",account).put("device",device)
            .put("label","Owned device").put("review_token",token)
        val first=target("b".repeat(64),"1".repeat(64))
        val second=target("c".repeat(64),"2".repeat(64))
        fun bytes(vararg values:JSONObject)=JSONArray(values.toList()).toString().encodeToByteArray()
        val actual=MyFmUploadWire.reviewedTargets(bytes(first,second))
        assertEquals(2,actual.size);assertEquals("1".repeat(64),actual.first().reviewToken)
        assertTrue(runCatching { MyFmUploadWire.reviewedTargets(bytes(first,target("c".repeat(64),"1".repeat(64)))) }.isFailure)
        assertTrue(runCatching { MyFmUploadWire.reviewedTargets(bytes(first,target("b".repeat(64),"2".repeat(64)))) }.isFailure)
        assertTrue(runCatching { MyFmUploadWire.reviewedTargets(bytes(first,target("c".repeat(64),"short"))) }.isFailure)
        assertFalse(MyFmUploadWire.reviewRequestBytes(approval).decodeToString().contains("review_token"))
    }
}
