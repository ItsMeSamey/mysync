// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.*
import java.nio.ByteBuffer
import org.junit.Assert.*
import org.junit.Test

class WireTest {
    private val id = Identity("a".repeat(64), "b".repeat(64), "c".repeat(64))
    private val hello = ("ORE2" + id.account + id.local + id.epoch).toByteArray(Charsets.US_ASCII)
    private fun invoke(op: Int, response: ByteArray, before: () -> Boolean = { true },
                       greeting: ByteArray = hello): Pair<Result<ByteArray>, ByteArray> {
        val out = ByteArrayOutputStream()
        val value = request(DataInputStream(ByteArrayInputStream(greeting + response)),
            DataOutputStream(out), id, frame(op, resource("example")), before)
        return value to out.toByteArray()
    }
    private fun value(data: ByteArray) = ByteBuffer.allocate(5 + data.size)
        .put(2).putInt(data.size).put(data).array()
    @Test fun discoveryUsesOneResourceFieldAndOnlyAcceptsBoundedValues() {
        val bytes = description(false)
        val (answer, wire) = invoke(8, value(bytes))
        assertTrue(answer is Result.Ok && bytes.contentEquals(answer.value))
        val body = byteArrayOf(8, 0, 0, 0, 7) + "example".toByteArray()
        assertArrayEquals(byteArrayOf(2) + id.account.toByteArray() + id.epoch.toByteArray()
            + ByteBuffer.allocate(4).putInt(body.size).array() + body, wire)
        assertSame(Result.Rejected, invoke(8, byteArrayOf(0)).first)
        for (invalid in listOf(byteArrayOf(1), byteArrayOf(3), value(ByteArray(769))))
            assertThrows(IOException::class.java) { invoke(8, invalid) }
    }

    // Mirrors MyCal desktop's ODR1 fixture before and after registration.
    private fun description(registered: Boolean): ByteArray {
        val out = ByteArrayOutputStream()
        DataOutputStream(out).use {
            it.writeBytes("ODR1")
            it.writeByte(1)
            it.writeInt(1)
            it.writeShort(20)
            it.writeBytes("app.itsmesamey.mycal")
            it.writeShort(4)
            it.writeBytes("test")
            it.writeByte(1)
            it.writeBytes("s".repeat(32))
            it.writeByte(8)
            it.writeBytes("mycal-v1")
            it.writeBoolean(registered)
            if (registered) {
                it.writeBytes("k".repeat(32))
                it.writeShort(3)
                it.writeBytes("rev")
            }
        }
        return out.toByteArray()
    }

    @Test fun validatesOwnerEvidenceBeforeAndAfterRegistration() {
        for (registered in listOf(false, true)) {
            val raw = description(registered)
            val evidence = decodeDescription(raw, "mycal-v1")
            assertEquals("app.itsmesamey.mycal", evidence.family)
            assertEquals("test", evidence.namespace)
            assertEquals("mycal-v1", evidence.resourceId)
            assertArrayEquals("s".repeat(32).toByteArray(), evidence.bindingSha256)
            if (registered) {
                val entry = checkNotNull(evidence.registration)
                assertArrayEquals("k".repeat(32).toByteArray(), entry.publicKey)
                assertEquals("rev", entry.revision)
            } else assertNull(evidence.registration)
            fun reject(bytes: ByteArray) {
                assertThrows(IOException::class.java) { decodeDescription(bytes, "mycal-v1") }
            }
            for (n in raw.indices) reject(raw.copyOf(n))
            for ((index, value) in listOf(0 to 0, 4 to 0, 5 to 1, 8 to 2, 8 to 33,
                33 to 47, 37 to 0, 70 to 9, 71 to 97, 79 to 2))
                reject(raw.copyOf().also { it[index] = value.toByte() })
            reject(raw + byteArrayOf(0))
            if (registered) reject(raw.copyOf().also { it[it.lastIndex] = -1 })
            assertThrows(IOException::class.java) { decodeDescription(raw, "other") }
        }
    }
    @Test fun exactFrameAndEmptyValue() {
        val (result, out) = invoke(2, value(byteArrayOf()))
        assertTrue(result is Result.Ok && result.value.isEmpty())
        val expected = frame(2, resource("example"))
        assertArrayEquals(ByteBuffer.allocate(1 + 64 + 64 + 4 + expected.size).put(2)
            .put(id.account.toByteArray()).put(id.epoch.toByteArray()).putInt(expected.size).put(expected).array(), out)
    }
    @Test fun absenceDiffersFromEmpty() {
        assertSame(Result.Absent, invoke(2, byteArrayOf(3)).first)
        assertTrue(invoke(2, value(byteArrayOf())).first is Result.Ok)
        assertSame(Result.Rejected, invoke(3, byteArrayOf(0)).first)
        assertTrue(invoke(3, byteArrayOf(1)).first is Result.Ok)
    }
    @Test fun pinMismatchDoesNotWrite() {
        val mismatch = ("ORE2" + id.account + "d".repeat(64) + id.epoch).toByteArray()
        val (result, wire) = invoke(3, byteArrayOf(1), { fail("crossed effect"); false }, mismatch)
        assertSame(Result.AccountChanged, result)
        assertEquals(0, wire.size)
    }
    @Test fun modeZeroCapturesEpochWithoutAnyEffectingConfirmation() {
        val out = ByteArrayOutputStream()
        assertEquals(id, inspectWire(DataInputStream(ByteArrayInputStream(hello)), DataOutputStream(out)))
        assertArrayEquals(byteArrayOf(0), out.toByteArray())
        assertThrows(IOException::class.java) {
            inspectWire(DataInputStream(ByteArrayInputStream(hello + byteArrayOf(1))), DataOutputStream(ByteArrayOutputStream()))
        }
    }
    @Test fun missingTerminalAfterEpochConfirmationIsUncertainAndNotReplayed() {
        val state = Pending<Unit>(null)
        val out = ByteArrayOutputStream()
        assertThrows(IOException::class.java) {
            request(DataInputStream(ByteArrayInputStream(hello)), DataOutputStream(out), id,
                frame(3, resource("fixture"), textBytes("key", 4096), byteArrayOf()), state::effect)
        }
        assertTrue(state.uncertain())
        assertTrue(state.stop(Result.TimedOut))
        assertSame(Result.Unknown, state.future.get(2, java.util.concurrent.TimeUnit.SECONDS))
        val sent = out.toByteArray()
        assertEquals(2, sent[0].toInt())
        assertEquals(id.epoch, String(sent, 65, 64, Charsets.US_ASCII))
        assertFalse(state.effect())
        assertArrayEquals(sent, out.toByteArray())
    }
    @Test fun rotatedEpochRejectsBeforeAnyWriteEvenForSameAccountAndDevice() {
        val rotated = ("ORE2" + id.account + id.local + "d".repeat(64)).toByteArray()
        val (result, wire) = invoke(3, byteArrayOf(1), { fail("crossed effect"); false }, rotated)
        assertSame(Result.OwnerChanged, result)
        assertEquals(0, wire.size)
        assertSame(Result.AccountChanged, mismatch(Identity("e".repeat(64), id.local, "d".repeat(64)), id))
    }
    @Test fun legacyAndMalformedEpochFailBeforeEffect() {
        for (greeting in listOf(("ORE1" + id.account + id.local).toByteArray(),
            hello.copyOf().also { it[195] = 'G'.code.toByte() })) {
            assertThrows(IOException::class.java) { invoke(3, byteArrayOf(1), { fail("crossed effect"); false }, greeting) }
        }
    }
    @Test fun interruptionBeforeEffectDoesNotWrite() {
        val (result, wire) = invoke(3, byteArrayOf(1), { false })
        assertSame(Result.Cancelled, result)
        assertEquals(0, wire.size)
    }
    @Test fun malformedGreetingsAndResponses() {
        for (greeting in listOf(hello.copyOf(195), hello.copyOf().also { it[0] = 0 },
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
