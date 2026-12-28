package com.smallthingz.centeral

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [28, 35], manifest = Config.NONE)
class MyFmUploadWireTest {
    private fun approval() = JSONObject().put("account", "a".repeat(64)).put("device", "b".repeat(64))
        .put("peer_account", "c".repeat(64)).put("peer_device", "d".repeat(64))
        .put("app", "centeral.shared-folders").put("resource", "opaque-resource")
        .put("public_key", "e".repeat(64)).put("export", "root-1").put("revision", 1L)
        .put("root_identity", "1".repeat(64))
        .put("profile", JSONObject().put("kind", "stream_v2").put("limits", JSONObject()
            .put("max_file_bytes", 67108864L).put("max_receiving_bytes", 67108864L)
            .put("max_operations", 8).put("max_chunk_bytes", 65503)))
    private fun JSONObject.bytes() = toString().encodeToByteArray()
    private fun denied(action: () -> Unit) { assertThrows(Exception::class.java) { action() } }

    @Test fun exactApprovalAndOriginalSessionOnly() {
        val expected = MyFmUploadWire.grantFacts(approval().bytes())
        val binding = MyFmUploadWire.binding(approval().put("provider", "f".repeat(32))
            .put("registration_revision", "revision-1").put("session", "session-1")
            .put("protocol", MYFM_UPLOAD_PROTOCOL).bytes())
        assertEquals(expected.approval, binding.approval)
        assertEquals(expected.rootIdentity, binding.rootIdentity)
        assertEquals("session-1", binding.session)
        denied { MyFmUploadWire.binding(approval().put("provider", "f".repeat(32))
            .put("registration_revision", "revision-1").put("session", "session-1")
            .put("protocol", "mysync.files.v1").bytes()) }
        denied { MyFmUploadWire.grantFacts(approval().put("root", "/owned/not-a-capability").bytes()) }
        denied { MyFmUploadWire.grantFacts(approval().apply { remove("root_identity") }.bytes()) }
        denied { MyFmUploadWire.grantFacts(approval().put("root_identity", "bad-root").bytes()) }
    }

    @Test fun duplicateCoercedMalformedOrUnsupportedProfileFailsClosed() {
        val raw = approval().toString()
        denied { MyFmUploadWire.grantFacts(raw.replace("\"revision\":1", "\"revision\":1,\"revision\":1").encodeToByteArray()) }
        denied { MyFmUploadWire.grantFacts(approval().put("revision", "1").bytes()) }
        denied { MyFmUploadWire.grantFacts(raw.replace("\"revision\":1", "\"revision\":1.0").encodeToByteArray()) }
        denied { MyFmUploadWire.grantFacts(raw.replace("stream_v2", "legacy_v1").encodeToByteArray()) }
        denied { MyFmUploadWire.grantFacts(raw.replace("65503", "65504").encodeToByteArray()) }
        denied { MyFmUploadWire.grantFacts((raw + "{}").encodeToByteArray()) }
        denied { MyFmUploadWire.grantFacts(byteArrayOf(0xc0.toByte(), 0x80.toByte())) }
        denied { MyFmUploadWire.grantFacts(ByteArray(8193)) }
    }
}
