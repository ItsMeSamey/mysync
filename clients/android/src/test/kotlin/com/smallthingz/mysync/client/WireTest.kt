// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.*
import java.nio.ByteBuffer
import org.junit.Assert.*
import org.junit.Test

class WireTest {
    private val id = Identity("a".repeat(64), "b".repeat(64))
    private val hello = ("ORE1" + id.account + id.local).toByteArray(Charsets.US_ASCII)
    private fun invoke(op: Int, response: ByteArray, before: () -> Boolean = { true },
                       greeting: ByteArray = hello): Pair<Result<ByteArray>, ByteArray> {
        val out = ByteArrayOutputStream()
        val value = request(DataInputStream(ByteArrayInputStream(greeting + response)),
            DataOutputStream(out), id, frame(op, resource("example")), before)
        return value to out.toByteArray()
    }
    private fun value(data: ByteArray) = ByteBuffer.allocate(5 + data.size)
        .put(2).putInt(data.size).put(data).array()
    @Test fun exactFrameAndEmptyValue() {
        val (result, out) = invoke(2, value(byteArrayOf()))
        assertTrue(result is Result.Ok && result.value.isEmpty())
        val expected = frame(2, resource("example"))
        assertArrayEquals(ByteBuffer.allocate(1 + 64 + 4 + expected.size).put(2)
            .put(id.account.toByteArray()).putInt(expected.size).put(expected).array(), out)
    }
    @Test fun absenceDiffersFromEmpty() {
        assertSame(Result.Absent, invoke(2, byteArrayOf(3)).first)
        assertTrue(invoke(2, value(byteArrayOf())).first is Result.Ok)
        assertSame(Result.Rejected, invoke(3, byteArrayOf(0)).first)
        assertTrue(invoke(3, byteArrayOf(1)).first is Result.Ok)
    }
    @Test fun pinMismatchDoesNotWrite() {
        val mismatch = ("ORE1" + id.account + "c".repeat(64)).toByteArray()
        val (result, wire) = invoke(3, byteArrayOf(1), { fail("crossed effect"); false }, mismatch)
        assertSame(Result.IdentityChanged, result)
        assertEquals(0, wire.size)
    }
    @Test fun interruptionBeforeEffectDoesNotWrite() {
        val (result, wire) = invoke(3, byteArrayOf(1), { false })
        assertSame(Result.Cancelled, result)
        assertEquals(0, wire.size)
    }
    @Test fun malformedGreetingsAndResponses() {
        for (greeting in listOf(hello.copyOf(131), hello.copyOf().also { it[0] = 0 },
            hello.copyOf().also { it[6] = 'A'.code.toByte() })) {
            assertThrows(IOException::class.java) { invoke(3, byteArrayOf(1), greeting = greeting) }
        }
        for (response in listOf(byteArrayOf(), byteArrayOf(4), byteArrayOf(3),
            byteArrayOf(1, 99), value(byteArrayOf()))) {
            assertThrows(IOException::class.java) { invoke(3, response) }
        }
        for (response in listOf(byteArrayOf(1), byteArrayOf(2, 0), byteArrayOf(2, -1, -1, -1, -1),
            ByteBuffer.allocate(5).put(2).putInt(MAX_VALUE + 1).array(),
            byteArrayOf(2, 0, 0, 0, 1), value(byteArrayOf()) + byteArrayOf(0))) {
            assertThrows(IOException::class.java) { invoke(2, response) }
        }
    }
    @Test fun identifierAndFieldBounds() {
        assertEquals(128, resource("a".repeat(128)).size)
        for (input in listOf("", ".", "..", "a/b", "é", "a".repeat(129)))
            assertThrows(IllegalArgumentException::class.java) { resource(input) }
        assertEquals(4, textBytes("🙂", 4).size)
        for (input in listOf("", "\u0000", "\u007f", "\ud800", "🙂"))
            assertThrows(IllegalArgumentException::class.java) { textBytes(input, 3) }
        assertThrows(IllegalArgumentException::class.java) { payload(ByteArray(0), true) }
        assertThrows(IllegalArgumentException::class.java) { payload(ByteArray(MAX_VALUE + 1)) }
        assertTrue(frame(3, resource("a".repeat(128)), textBytes("b".repeat(4096), 4096),
            payload(ByteArray(MAX_VALUE))).size <= MAX_FRAME)
    }
    @Test fun rosterStrictness() {
        fun encode(vararg ids: String) = ByteBuffer.allocate(2 + 64 * ids.size)
            .putShort(ids.size.toShort()).also { b -> ids.forEach { b.put(it.toByteArray()) } }.array()
        assertEquals(listOf(id.account, id.local), roster(encode(id.account, id.local), id.local))
        for (raw in listOf(encode(), encode(id.account), encode(id.local, id.local),
            encode(id.local, id.account), encode(id.local.uppercase()), encode(id.local) + byteArrayOf(0))) {
            assertThrows(IOException::class.java) { roster(raw, id.local) }
        }
    }
}
