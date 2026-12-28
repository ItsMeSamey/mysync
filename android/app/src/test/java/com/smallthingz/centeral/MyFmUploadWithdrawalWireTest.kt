package com.smallthingz.centeral

import android.app.Application
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk=[28,35],manifest=Config.NONE,application=Application::class)
class MyFmUploadWithdrawalWireTest {
    private val approval=MyFmUploadApproval("a".repeat(64),"b".repeat(64),"a".repeat(64),"c".repeat(64),
        "centeral.shared-folders","owned-metadata","d".repeat(64),"owned-export",1,
        MyFmUploadProfile(67108864,67108864,8,65503))
    private fun receipt(offer:Boolean,admission:Boolean,joined:Boolean)=MyFmUploadWithdrawalReceipt(
        "1".repeat(64),"2".repeat(64),"3".repeat(64),approval,offer,admission,joined)

    @Test fun exactNestedReceiptAndIndependentNativeJoinFacts() {
        val pending=receipt(true,true,false)
        val bytes=MyFmUploadWire.withdrawalReceiptBytes(pending)
        assertEquals(pending,MyFmUploadWire.withdrawalReceipt(bytes))
        assertFalse(pending.nativeSessionsJoined)
        fun changed(k:String,v:Any)=JSONObject(bytes.decodeToString()).put(k,v).toString().encodeToByteArray()
        assertTrue(runCatching {MyFmUploadWire.withdrawalReceipt(changed("native_sessions_joined","true"))}.isFailure)
        assertTrue(runCatching {MyFmUploadWire.withdrawalReceipt(changed("worker_joined",true))}.isFailure)
        assertTrue(runCatching {MyFmUploadWire.withdrawalReceipt(changed("root_identity",pending.grant))}.isFailure)
        assertTrue(runCatching {receipt(false,false,true)}.isFailure)
    }

    @Test fun statusCanAdvanceOnlySameOriginalWithoutClaimingMyFmClosure() {
        val pending=receipt(false,true,false)
        val joined=receipt(true,true,true)
        assertTrue(joined.currentOrLater(pending))
        assertFalse(pending.currentOrLater(joined))
        val foreign=MyFmUploadWithdrawalReceipt("4".repeat(64),joined.grant,joined.rootIdentity,approval,true,true,true)
        assertFalse(foreign.currentOrLater(pending))
        val json=MyFmUploadWire.withdrawalReceiptBytes(joined).decodeToString()
        assertFalse(json.contains("worker_joined"))
        assertFalse(json.contains("recovery_durable"))
    }
}
