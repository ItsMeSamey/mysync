package com.smallthingz.mysync.client

import java.io.ByteArrayInputStream
import java.io.DataInputStream
import org.junit.Assert.*
import org.junit.Test

class KeyboardWireTest {
    private fun input(bytes:ByteArray)=DataInputStream(ByteArrayInputStream(bytes))
    @Test fun exactMode4OpenStopsAtProofNotTlsBytes(){
        val proof="a".repeat(64)+"b".repeat(64)
        val tls=byteArrayOf(22,3,3,0,1,9)
        val io=input(byteArrayOf(1)+proof.toByteArray()+tls)
        assertEquals(Result.Ok(proof),keyboardOpenReply(io))
        assertArrayEquals(tls,io.readBytes())
    }
    @Test fun wakeAndOpenRejectMalformedOrTrailingReceipts(){
        assertEquals(Result.Ok(Unit),keyboardWakeReply(input(byteArrayOf(1))))
        assertEquals(Result.Rejected,keyboardWakeReply(input(byteArrayOf(0))))
        assertEquals(Result.Rejected,keyboardOpenReply(input(byteArrayOf(0))))
        for(bytes in listOf(byteArrayOf(),byteArrayOf(2),byteArrayOf(1,0),byteArrayOf(0,1))){
            assertTrue(runCatching{keyboardWakeReply(input(bytes))}.isFailure)
        }
        for(bytes in listOf(byteArrayOf(),byteArrayOf(2),byteArrayOf(1,0),byteArrayOf(0,1),
            byteArrayOf(1)+"A".repeat(128).toByteArray(),byteArrayOf(1)+"a".repeat(127).toByteArray())){
            assertTrue(runCatching{keyboardOpenReply(input(bytes))}.isFailure)
        }
    }
}
