package com.smallthingz.centeral

import android.os.Binder
import android.os.Bundle
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.security.MessageDigest
import java.nio.ByteBuffer

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE)
class MyFmUploadBrokerWireTest {
    private val grant = "1".repeat(64)
    private val attempt = "2".repeat(64)
    private val lease = "3".repeat(64)
    private fun binding() = JSONObject().put("account", "a".repeat(64)).put("device", "b".repeat(64))
        .put("peer_account", "c".repeat(64)).put("peer_device", "d".repeat(64))
        .put("app", "centeral.shared-folders").put("resource", "opaque-resource")
        .put("public_key", "e".repeat(64)).put("export", "root-1").put("revision", 1L)
        .put("root_identity", "f".repeat(64)).put("provider", "4".repeat(32))
        .put("registration_revision", "original-registration").put("session", "original-session")
        .put("protocol", MYFM_UPLOAD_PROTOCOL)
        .put("profile", JSONObject().put("kind", "stream_v2").put("limits", JSONObject()
            .put("max_file_bytes", 67108864L).put("max_receiving_bytes", 67108864L)
            .put("max_operations", 8).put("max_chunk_bytes", 65503)))
    private fun JSONObject.bytes() = toString().encodeToByteArray()
    private fun receipt() = JSONObject().put("grant", grant).put("attempt", attempt).put("lease", lease)
        .put("binding", binding()).put("admission_stopped", true).put("worker_joined", true)
        .put("staging_retired", true).put("recovery_required", false).put("recovery_durable", false)
    private fun denied(action: () -> Unit) { assertThrows(Exception::class.java) { action() } }

    @Suppress("DEPRECATION")
    @Test fun originalOpenAnchorAndSdkIdFingerprintAreExact() {
        val anchor = Binder()
        val open = MyFmUploadBrokerWire.openExtras(grant, attempt, binding().bytes(), anchor)
        assertEquals(setOf("grant", "attempt", "binding", "owner"), open.keySet())
        assertSame(anchor, open.getBinder("owner"))
        val metadata = """{"kind":"chunk","operation":11,"offset":0,"length":3}""".encodeToByteArray()
        val chunk = byteArrayOf(1,2,3)
        val fingerprint = MyFmUploadWire.fingerprint(19, metadata, chunk)
        val independent = MessageDigest.getInstance("SHA-256").apply {
            update("centeral-myfm-original-upload-command-v1".encodeToByteArray())
            update(ByteBuffer.allocate(8).putLong(19).array())
            update(ByteBuffer.allocate(8).putLong(metadata.size.toLong()).array()); update(metadata)
            update(ByteBuffer.allocate(8).putLong(3).array()); update(chunk)
        }.digest().joinToString("") { "%02x".format(it.toInt() and 255) }
        assertEquals(independent, fingerprint)
        val request = MyFmUploadBrokerWire.requestExtras(lease, binding().bytes(), 1, 19, fingerprint, metadata, chunk)
        assertEquals(19L, request.getLong("request_id"))
        assertEquals(1L, request.getLong("sequence"))
        denied { MyFmUploadBrokerWire.requestExtras(lease, binding().bytes(), 1, 20, fingerprint, metadata, chunk) }
        denied { MyFmUploadBrokerWire.requestExtras(lease, binding().bytes(), 1, 19, fingerprint, metadata, byteArrayOf(1,2,4)) }
    }

    @Test fun exactEchoAndReplyBoundNeverAcceptRelabelledOriginalWork() {
        val fingerprint = "5".repeat(64)
        fun reply() = Bundle().apply {
            putString("lease", lease); putLong("sequence", 1); putLong("request_id", 19)
            putString("fingerprint", fingerprint); putByteArray("reply", ByteArray(65536))
        }
        assertEquals(65536, MyFmUploadBrokerWire.requestReply(reply(), lease, 1, 19, fingerprint).size)
        denied { MyFmUploadBrokerWire.requestReply(reply().apply { putLong("request_id", 20) }, lease, 1, 19, fingerprint) }
        denied { MyFmUploadBrokerWire.requestReply(reply().apply { putLong("sequence", 2) }, lease, 1, 19, fingerprint) }
        denied { MyFmUploadBrokerWire.requestReply(reply().apply { putString("fingerprint", "6".repeat(64)) }, lease, 1, 19, fingerprint) }
        denied { MyFmUploadBrokerWire.requestReply(reply().apply { putByteArray("reply", ByteArray(65537)) }, lease, 1, 19, fingerprint) }
        denied { MyFmUploadBrokerWire.requestReply(reply().apply { putString("path", "/not-wire") }, lease, 1, 19, fingerprint) }
    }

    @Test fun coldCleanupNeverConvertsUnobservedIntoNotAdmitted() {
        val parsed = MyFmUploadWire.binding(binding().bytes())
        fun abandoned(state: String) = Bundle().apply {
            putString("grant", grant); putString("attempt", attempt)
            putByteArray("binding", binding().bytes()); putString("state", state)
        }
        assertSame(MyFmUploadBrokerWire.AbandonObservation.Unobserved,
            MyFmUploadBrokerWire.abandonObservation(abandoned("unobserved"), grant, attempt, parsed, cold = true))
        assertSame(MyFmUploadBrokerWire.AbandonObservation.Pending,
            MyFmUploadBrokerWire.abandonObservation(abandoned("pending"), grant, attempt, parsed, cold = true))
        denied { MyFmUploadBrokerWire.abandonObservation(abandoned("not_admitted"), grant, attempt, parsed, cold = true) }
        denied { MyFmUploadBrokerWire.abandonObservation(abandoned("not_admitted"),grant,attempt,parsed,cold=false) }
        val original=binding().bytes()
        val observedNotAdmitted=MyFmUploadBrokerWire.abandonObservation(abandoned("not_admitted"),
            grant,attempt,parsed,cold=false,originalBindingBytes=original) as MyFmUploadBrokerWire.AbandonObservation.NotAdmitted
        val payload=observedNotAdmitted.payloadForOriginalCleanup()
        assertEquals(96,payload.size)
        assertArrayEquals(MyFmUploadBrokerWire.notAdmittedPayload(grant,attempt,original),payload)
        payload[0]=(payload[0].toInt() xor 1).toByte()
        assertArrayEquals(MyFmUploadBrokerWire.notAdmittedPayload(grant,attempt,original),
            observedNotAdmitted.payloadForOriginalCleanup())
        denied { MyFmUploadBrokerWire.abandonObservation(abandoned("not_admitted").apply{
            putByteArray("binding",original+byteArrayOf(32))
        },grant,attempt,parsed,cold=false,originalBindingBytes=original) }
        val raw = receipt().bytes()
        val observed = MyFmUploadBrokerWire.abandonObservation(abandoned("retirement").apply {
            putByteArray("receipt", raw)
        }, grant, attempt, parsed, cold = true) as MyFmUploadBrokerWire.AbandonObservation.Retirement
        assertArrayEquals(raw, observed.receiptForOriginalCleanup())
        denied { MyFmUploadBrokerWire.abandonObservation(abandoned("retirement").apply {
            putByteArray("receipt", receipt().put("attempt", "9".repeat(64)).bytes())
        }, grant, attempt, parsed, cold = true) }
    }
}
