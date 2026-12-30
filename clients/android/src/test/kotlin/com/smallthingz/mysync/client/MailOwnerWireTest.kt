package com.smallthingz.mysync.client

import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import org.junit.Assert.*
import org.junit.Test

class MailOwnerWireTest {
    private val id=Identity("a".repeat(64),"b".repeat(64),"c".repeat(64))
    private fun hex(bytes:ByteArray)=bytes.joinToString(""){"%02x".format(it.toInt() and 255)}
    private fun stream(reply:ByteArray,identity:Identity=id)=DataInputStream(ByteArrayInputStream(
        ("ORE2"+identity.account+identity.local+identity.epoch).toByteArray(Charsets.US_ASCII)+reply))
    private fun rejection(body:()->Unit) { assertTrue(runCatching(body).isFailure) }

    @Test fun exactHistoricalSelectorsAndKeys() {
        assertEquals("01",hex(MailFrame.registerApp().bytes))
        assertEquals("020000000101",hex(MailFrame.registerResource(MailResource.Credentials).bytes))
        assertEquals("020000000102",hex(MailFrame.registerResource(MailResource.Settings).bytes))
        assertEquals("030000000101000000087661756c742d7631",hex(MailFrame.get(MailResource.Credentials,"vault-v1").bytes))
        assertEquals("030000000102000000057468656d65",hex(MailFrame.get(MailResource.Settings,"theme").bytes))
        assertEquals("040000000102000000057468656d650000000132",hex(MailFrame.put(MailResource.Settings,"theme",byteArrayOf(50)).bytes))
        assertEquals("07",hex(MailFrame.devices(MailDeviceList.Own).bytes))
        assertEquals("08",hex(MailFrame.devices(MailDeviceList.AppData).bytes))
        assertEquals("090000000f666978747572652d73657373696f6e",hex(MailFrame.session("fixture-session").bytes))
        assertEquals("0a0000000f666978747572652d73657373696f6e",hex(MailFrame.sessionPeer("fixture-session").bytes))
        assertTrue(mailSettingsKey("avatar."+"A".repeat(43)+"="))
        assertFalse(mailSettingsKey("avatar."+"A".repeat(42)+"B="))
        rejection{MailFrame.get(MailResource.Credentials,"theme")}
        rejection{MailFrame.put(MailResource.Credentials,"vault-v1",byteArrayOf(1))}
        rejection{MailFrame.session("")}
    }

    @Test fun exactOre2ModeAndBoundedReceipts() {
        val req=MailFrame.get(MailResource.Settings,"theme")
        fun call(reply:ByteArray,out:ByteArrayOutputStream,identity:Identity=id, effect:()->Boolean={true}) =
            requestMode(stream(reply,identity),DataOutputStream(out),id,MAIL_MODE,req.bytes,effect,
                req.allowApplied,req.allowValue,req.allowAbsent,req.maxReply)
        val out=ByteArrayOutputStream()
        val result=call(byteArrayOf(2,0,0,0,1,50),out)
        assertArrayEquals(byteArrayOf(50),(result as Result.Ok).value)
        val expected=ByteArrayOutputStream().also {
            val writer=DataOutputStream(it)
            writer.writeByte(11);writer.write(id.account.toByteArray());writer.write(id.epoch.toByteArray())
            writer.writeInt(req.bytes.size);writer.write(req.bytes)
        }.toByteArray()
        assertArrayEquals(expected,out.toByteArray())
        assertEquals(Result.Absent,call(byteArrayOf(3),ByteArrayOutputStream()))
        rejection{call(byteArrayOf(1),ByteArrayOutputStream())}
        rejection{call(byteArrayOf(2,0,0,(-128).toByte(),1),ByteArrayOutputStream())} // 32769; reject before allocating/reading body
        rejection{call(byteArrayOf(2,0,0,0,0,1),ByteArrayOutputStream())} // trailing receipt byte
        val stopped=ByteArrayOutputStream()
        assertEquals(Result.OwnerChanged,call(byteArrayOf(),stopped,id.copy(epoch="d".repeat(64))))
        assertEquals(0,stopped.size())
        assertEquals(Result.AccountChanged,call(byteArrayOf(),stopped,id.copy(local="e".repeat(64))))
        assertEquals(0,stopped.size())
        assertEquals(Result.Cancelled,call(byteArrayOf(),stopped,effect={false}))
        assertEquals(0,stopped.size())
    }
    @Test fun reviewedCredentialSeedHasNoResourceSelectorAndIsAppliedOnly() {
        val key="vault-device-v2:"+id.local
        val cipher="CTRAP1".toByteArray()+ByteArray(40)
        val seed=MailFrame.seedCredentials(key,cipher)
        val expected=ByteArrayOutputStream().also{out->
            val w=DataOutputStream(out);w.writeByte(11)
            w.writeInt(key.toByteArray().size);w.write(key.toByteArray())
            w.writeInt(cipher.size);w.write(cipher)
        }.toByteArray()
        assertArrayEquals(expected,seed.bytes)
        assertTrue(seed.allowApplied);assertFalse(seed.allowAbsent);assertFalse(seed.allowValue)
        assertEquals(0,seed.maxReply)
        rejection{MailFrame.seedCredentials("vault-v1",cipher)}
        rejection{MailFrame.seedCredentials("vault-device-v2:bad",cipher)}
        rejection{MailFrame.seedCredentials(key,byteArrayOf(1))}
    }

}
