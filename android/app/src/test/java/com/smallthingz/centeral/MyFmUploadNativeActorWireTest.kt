package com.smallthingz.centeral
import org.junit.Assert.*
import org.junit.Test
import java.nio.ByteBuffer
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.junit.runner.RunWith

/** Actual dedicated JNI wire decoder only. Synthetic binary fixtures do
 * not imply native worker, signed Binder or remote transfer execution. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk=[28,35],manifest=Config.NONE)
class MyFmUploadNativeActorWireTest {
    private val attempt="a".repeat(64)
    private fun decodeHex(s:String)=ByteArray(s.length/2){i->s.substring(i*2,i*2+2).toInt(16).toByte()}
    @Test fun rawWorkFrameRetainsOriginalSdkIdAndPayload() {
        val metadata="""{"kind":"chunk","operation":"owned","offset":0,"length":3}""".encodeToByteArray()
        val chunk=byteArrayOf(0,127,-1)
        val request=77L;val sequence=2L
        val fingerprint=MyFmUploadWire.fingerprint(request,metadata,chunk)
        val binary=ByteBuffer.allocate(1+32+16+32+8+metadata.size+chunk.size)
            .put(2).put(decodeHex(attempt)).putLong(request).putLong(sequence).put(decodeHex(fingerprint))
            .putInt(metadata.size).putInt(chunk.size).put(metadata).put(chunk).array()
        val decoded=MyFmUploadWire.nativeEvent(binary) as MyFmUploadHostEvent.Work
        assertEquals(attempt,decoded.attempt);assertEquals(request,decoded.command.requestId)
        assertEquals(sequence,decoded.command.sequence);assertArrayEquals(metadata,decoded.command.metadata())
        assertArrayEquals(chunk,decoded.command.chunk());assertEquals(fingerprint,decoded.command.fingerprint)
        assertThrows(Exception::class.java){MyFmUploadWire.nativeEvent(binary.copyOf(binary.size-1))}
        assertThrows(Exception::class.java){MyFmUploadWire.nativeEvent(binary+byteArrayOf(0))}
        val corrupt=binary.copyOf().also{it[it.lastIndex]=(it.last().toInt() xor 1).toByte()}
        assertThrows(Exception::class.java){MyFmUploadWire.nativeEvent(corrupt)}
        val setup=MyFmUploadWire.nativeEvent(byteArrayOf(4)+decodeHex(attempt)) as MyFmUploadHostEvent.RetireSetup
        assertEquals(attempt,setup.attempt);assertNull(MyFmUploadWire.nativeEvent(byteArrayOf()))
    }
    @Test fun ownerAndSessionReceiptsRequireSeparateExactTerminalFacts() {
        val join="""{"owner_attempt_serial":9,"service_instance":"${"1".repeat(32)}","android_generation":"${"2".repeat(64)}","account_generation":3,"fgs_nonce":"${"4".repeat(64)}","admission_stopped":true,"native_workers_joined":true,"all_acks_settled":true,"endpoint_detached":true}"""
        val parsed=MyFmUploadWire.ownerJoinReceipt(join)
        assertTrue(parsed.fullyJoined());assertEquals(9L,parsed.serial)
        assertThrows(Exception::class.java){MyFmUploadWire.ownerJoinReceipt(org.json.JSONObject(join).put("all_acks_settled",false).toString())}
        assertThrows(Exception::class.java){MyFmUploadWire.ownerJoinReceipt(org.json.JSONObject(join).put("extra",true).toString())}
        val session="""{"attempt":"$attempt","session":"owned-session","grant":"${"b".repeat(64)}","root_identity":"${"c".repeat(64)}","lease":null,"ack_digest":null,"recovery_required":false,"native_workers_joined":true}"""
        val exact=requireNotNull(MyFmUploadWire.sessionSettlement(session))
        assertEquals(attempt,exact.attempt);assertNull(exact.ackDigest)
        assertNull(MyFmUploadWire.sessionSettlement("null"))
        assertThrows(Exception::class.java){MyFmUploadWire.sessionSettlement(org.json.JSONObject(session).put("native_workers_joined",false).toString())}
        assertThrows(Exception::class.java){MyFmUploadWire.sessionSettlement(org.json.JSONObject(session).put("lease","d".repeat(64)).toString())}
    }
}
