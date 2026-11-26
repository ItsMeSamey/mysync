package com.smallthingz.centeralsync

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class NativeFolderSessionGuidanceTest {
    private val scopeError = """{"result":"error","data":{"code":"native_scope","message":"package grant does not admit exact bundle"}}"""
    private val admissionEnded = "The original folder execution admission ended."

    @Test fun publishingAttachShowsSetupGuidanceForTheSelectedMode() {
        for (mode in listOf(SyncMode.SendReceive, SyncMode.SendOnly)) {
            assertEquals("For ${mode.label}, enable Read contents and Change or delete contents " +
                "for this folder in ${BuildConfig.CENTERAL_PROVIDER_NAME}, or select Receive only in ${BuildConfig.APP_DISPLAY_NAME}.",
                failureMessage(mode))
        }
    }

    @Test fun receiveOnlyAndLaterCommandsKeepTheirRetirementMessage() {
        assertEquals(admissionEnded, failureMessage(SyncMode.ReceiveOnly))
        assertEquals(admissionEnded, failureMessage(SyncMode.SendReceive, rejectedCommand = "begin"))
    }

    @Test fun otherErrorsAndMalformedRepliesKeepTheirRetirementMessage() {
        val responses = listOf(
            """{"result":"error","data":{"code":"native_owner","message":"original Provider unavailable"}}""",
            """{"result":"applied"}""",
            """{"result":"error","data":{"code":"native_scope"}}""",
            """{"result":"error","data":{"code":"native_scope","message":false}}""",
            """null""",
        )
        for (response in responses) {
            assertEquals(admissionEnded, failureMessage(SyncMode.SendReceive, response))
        }
        assertEquals(admissionEnded, failureMessage(SyncMode.SendReceive, retired = "\"true\""))
        assertEquals("The original folder execution was rejected.", failureMessage(SyncMode.SendReceive, retired = "false"))
    }

    private fun failureMessage(mode: SyncMode, response: String = scopeError, rejectedCommand: String = "attach",
        retired: String = "true"): String? {
        val binding = NativeFolderExecutionBinding("1".repeat(64), null, "provider", "2".repeat(32),
            ManagedFolderRunBundle(CenteralClient.APP_ID, "3".repeat(32), "a".repeat(64), "b".repeat(64), "c".repeat(64)),
            "content://owned/tree/folder", mode)
        val reservation = "4".repeat(32)
        val calls = mutableListOf<String>()
        var sessionId: String? = null
        var closed = false
        val factory = NativeFolderSessionFactory({ _, session, request ->
            when (val action = request.getString("action")) {
                "reserve" -> {
                    calls += action
                    sessionId = session
                    """{"reserved":true,"reservation":"$reservation"}"""
                }
                "open" -> {
                    calls += action
                    """{"account":"${binding.accountId}","provider_instance":"provider"}"""
                }
                "command" -> {
                    val command = request.getJSONObject("command")
                    val operation = command.getString("operation")
                    calls += operation
                    if (operation == "attach") assertEquals(mode.wireName, command.getJSONObject("binding").getString("mode"))
                    if (operation == rejectedCommand) """{"response":$response,"retired":$retired}"""
                    else """{"response":{"result":"applied"},"retired":false}"""
                }
                else -> throw AssertionError("Unexpected action $action")
            }
        }, { session, nonce ->
            assertEquals(sessionId, session)
            assertEquals(reservation, nonce)
            closed = true
        })
        val failure = assertThrows(IllegalStateException::class.java) {
            val execution = factory.open(binding)
            if (rejectedCommand == "begin") checkNotNull(execution).begin()
        }
        val expected = listOf("reserve", "open", "attach")
        assertEquals(if (rejectedCommand == "begin") expected + "begin" else expected, calls)
        assertTrue(closed)
        return failure.message
    }
}
