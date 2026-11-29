package com.smallthingz.centeralsync

import java.io.File
import java.io.IOException
import java.io.InputStream
import java.security.MessageDigest
import java.util.concurrent.CancellationException
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test

class FingerprintTest {
    companion object {
        @JvmStatic fun main(args: Array<String>) {
            require(args.isEmpty()) { "Configure the workload through R77_FINGERPRINT_* environment variables" }
            require(System.getenv("R77_FINGERPRINT_IMPL") != null) { "Select legacy or candidate" }
            FingerprintTest().fingerprintBatchWorkload()
        }
    }

    @Test fun reusedBufferMatchesLegacyAcrossLongShortAndEmptyFiles() {
        val buffer = ByteArray(CHUNK_SIZE) { 91 }
        val inputs = listOf(bytes(CHUNK_SIZE * 2 + 17), byteArrayOf(0, 1, -1), byteArrayOf(),
            "abc".toByteArray(Charsets.UTF_8)) + (0..255).map { byteArrayOf(it.toByte()) }
        for (data in inputs) {
            val input = RecordingInput(data)
            val actual = fingerprint(input, buffer)
            assertEquals(legacyFingerprint(data.inputStream()), actual)
            assertEquals(64, actual.hash.length)
            assertTrue(actual.hash.all { it in "0123456789abcdef" })
            assertTrue(input.buffers.isNotEmpty())
            input.buffers.forEach { assertSame(buffer, it) }
            assertFalse("The caller still owns the stream", input.closed)
            input.close()
            assertTrue(input.closed)
        }
        assertEquals("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            fingerprint(byteArrayOf().inputStream(), buffer).hash)
        assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            fingerprint("abc".toByteArray(Charsets.UTF_8).inputStream(), buffer).hash)
    }

    @Test fun allocatingEntryPointKeepsIndependentBuffersAndCallerOwnedStreams() {
        val first = RecordingInput(bytes(CHUNK_SIZE + 1))
        val second = RecordingInput(byteArrayOf())
        assertEquals(legacyFingerprint(bytes(CHUNK_SIZE + 1).inputStream()), fingerprint(first))
        assertEquals(legacyFingerprint(byteArrayOf().inputStream()), fingerprint(second))
        assertNotSame(first.buffers.first(), second.buffers.first())
        for (input in listOf(first, second)) {
            input.buffers.forEach {
                assertEquals(CHUNK_SIZE, it.size)
                assertSame(input.buffers.first(), it)
            }
            assertFalse(input.closed)
        }
    }

    @Test fun shortAndZeroReadsPreserveLegacyReadAndCheckOrder() {
        val buffer = ByteArray(CHUNK_SIZE)
        for (zeroReads in listOf(false, true)) for (data in listOf(byteArrayOf(), bytes(19))) {
            val expectedInput = RecordingInput(data, shortReads = true, zeroReads = zeroReads)
            val actualInput = RecordingInput(data, shortReads = true, zeroReads = zeroReads)
            val expected = legacyFingerprint(expectedInput) { expectedInput.events += "check" }
            val actual = fingerprint(actualInput, buffer) { actualInput.events += "check" }
            assertEquals(expected, actual)
            assertEquals(expectedInput.events, actualInput.events)
            assertTrue(actualInput.buffers.isNotEmpty())
            actualInput.buffers.forEach { assertSame(buffer, it) }
            assertFalse(actualInput.closed)
        }
    }

    @Test fun cancellationAtEveryCheckKeepsExceptionAndAllowsBufferReuse() {
        val buffer = ByteArray(CHUNK_SIZE)
        val data = bytes(19)
        for (zeroReads in listOf(false, true)) {
            val completed = RecordingInput(data, shortReads = true, zeroReads = zeroReads)
            legacyFingerprint(completed) { completed.events += "check" }
            for (stopAt in 1..completed.events.count { it == "check" }) {
                val cancelled = CancellationException("Stop at check $stopAt")
                val expected = RecordingInput(data, shortReads = true, zeroReads = zeroReads)
                var checks = 0
                assertSame(cancelled, assertThrows(CancellationException::class.java) {
                    legacyFingerprint(expected) {
                        expected.events += "check"
                        if (++checks == stopAt) throw cancelled
                    }
                })
                val actual = RecordingInput(data, shortReads = true, zeroReads = zeroReads)
                checks = 0
                assertSame(cancelled, assertThrows(CancellationException::class.java) {
                    fingerprint(actual, buffer) {
                        actual.events += "check"
                        if (++checks == stopAt) throw cancelled
                    }
                })
                assertEquals("Check $stopAt", expected.events, actual.events)
                actual.buffers.forEach { assertSame(buffer, it) }
                assertFalse(actual.closed)
                assertSuccessfulReuse(buffer)
            }
        }
    }

    @Test fun failedReadsKeepExceptionAndAllowBufferReuse() {
        val buffer = ByteArray(CHUNK_SIZE)
        val data = bytes(19)
        for (zeroReads in listOf(false, true)) {
            val completed = RecordingInput(data, shortReads = true, zeroReads = zeroReads)
            legacyFingerprint(completed)
            for (failAt in 1..completed.reads) {
                val failure = IOException("Read $failAt failed")
                val expected = RecordingInput(data, shortReads = true, zeroReads = zeroReads,
                    failAt = failAt, failure = failure)
                assertSame(failure, assertThrows(IOException::class.java) {
                    legacyFingerprint(expected) { expected.events += "check" }
                })
                val actual = RecordingInput(data, shortReads = true, zeroReads = zeroReads,
                    failAt = failAt, failure = failure)
                assertSame(failure, assertThrows(IOException::class.java) {
                    fingerprint(actual, buffer) { actual.events += "check" }
                })
                assertEquals("Read $failAt", expected.events, actual.events)
                actual.buffers.forEach { assertSame(buffer, it) }
                assertFalse(actual.closed)
                assertSuccessfulReuse(buffer)
            }
        }
    }

    @Test fun suppliedBufferCannotChangeReadGeometry() {
        for (size in listOf(0, CHUNK_SIZE - 1, CHUNK_SIZE + 1)) {
            val input = RecordingInput(bytes(3))
            assertThrows(IllegalArgumentException::class.java) { fingerprint(input, ByteArray(size)) }
            assertEquals(0, input.reads)
            assertFalse(input.closed)
        }
    }

    private fun assertSuccessfulReuse(buffer: ByteArray) {
        val data = byteArrayOf(9, 0, -1)
        val input = RecordingInput(data)
        assertEquals(legacyFingerprint(data.inputStream()), fingerprint(input, buffer))
        assertTrue(input.buffers.isNotEmpty())
        input.buffers.forEach { assertSame(buffer, it) }
        assertFalse(input.closed)
    }

    private fun bytes(size: Int) = ByteArray(size) { (it * 31 + 7).toByte() }

    private class RecordingInput(
        private val data: ByteArray,
        private val shortReads: Boolean = false,
        private val zeroReads: Boolean = false,
        private val failAt: Int = 0,
        private val failure: IOException = IOException("Injected read failure"),
    ) : InputStream() {
        val events = mutableListOf<String>()
        val buffers = mutableListOf<ByteArray>()
        var reads = 0
            private set
        var closed = false
            private set
        private var position = 0
        private var bulkReads = 0

        private fun beginRead(event: String) {
            events += event
            reads++
            if (reads == failAt) throw failure
        }

        override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
            buffers += buffer
            beginRead("bulk:$length")
            bulkReads++
            val count = when {
                zeroReads && bulkReads % 2 == 1 -> 0
                position == data.size -> -1
                else -> minOf(length, data.size - position, if (shortReads) 3 else length)
            }
            if (count > 0) {
                data.copyInto(buffer, offset, position, position + count)
                position += count
            }
            events += "count:$count"
            return count
        }

        override fun read(): Int {
            beginRead("single")
            val value = if (position == data.size) -1 else data[position++].toInt() and 255
            events += "byte:$value"
            return value
        }

        override fun close() { closed = true; events += "close" }
    }

    @Test fun fingerprintBatchWorkload() {
        val selection = System.getenv("R77_FINGERPRINT_IMPL")
        assumeTrue("opt in with R77_FINGERPRINT_IMPL=legacy|candidate", selection != null)
        require(selection == "legacy" || selection == "candidate")
        val scenario = System.getenv("R77_FINGERPRINT_CASE") ?: "small"
        // A fixed payload pool bounds setup memory independently of file count.
        val payloads = when (scenario) {
            "small" -> listOf(byteArrayOf(), bytes(1024), bytes(4096))
            "large" -> listOf(bytes(4 * 1024 * 1024 + 1))
            else -> error("R77_FINGERPRINT_CASE must be small or large")
        }
        val count = System.getenv("R77_FINGERPRINT_FILES")?.toInt() ?: if (scenario == "small") 8_000 else 32
        require(count > 0)
        val warmups = System.getenv("R77_FINGERPRINT_WARMUPS")?.toInt() ?: 0
        require(warmups >= 0)
        val productionSource = Class.forName("com.smallthingz.centeralsync.SyncRepositoryKt")
            .protectionDomain?.codeSource?.location
        check(productionSource != null)
        // Initialize the common digest provider outside timing; neither fingerprint loop has run.
        MessageDigest.getInstance("SHA-256").digest()
        val run: () -> Array<Fingerprint> = if (selection == "legacy") {
            { Array(count) { index -> payloads[index % payloads.size].inputStream().use { legacyFingerprint(it) } } }
        } else {
            {
                // Scratch construction belongs to every measured/warmup batch, never to setup.
                val buffer = ByteArray(CHUNK_SIZE)
                Array(count) { index -> payloads[index % payloads.size].inputStream().use { fingerprint(it, buffer) } }
            }
        }
        var warmupChecksum = 0
        repeat(warmups) { warmupChecksum = warmupChecksum xor System.identityHashCode(run()) }
        val thread = runCatching {
            Class.forName("java.lang.management.ManagementFactory").getMethod("getThreadMXBean").invoke(null)
        }.getOrNull()
        val allocation = runCatching {
            val api = Class.forName("com.sun.management.ThreadMXBean")
            check(api.getMethod("isThreadAllocatedMemorySupported").invoke(thread) == true)
            check(api.getMethod("isThreadAllocatedMemoryEnabled").invoke(thread) == true)
            api.getMethod("getThreadAllocatedBytes", java.lang.Long.TYPE)
        }.getOrNull()
        val cpuCounter = runCatching {
            val api = Class.forName("java.lang.management.ThreadMXBean")
            check(api.getMethod("isCurrentThreadCpuTimeSupported").invoke(thread) == true)
            check(api.getMethod("isThreadCpuTimeEnabled").invoke(thread) == true)
            api.getMethod("getCurrentThreadCpuTime")
        }.getOrNull()
        val threadId = Thread.currentThread().id
        allocation?.invoke(thread, threadId)
        cpuCounter?.invoke(thread)
        val allocatedBefore = (allocation?.invoke(thread, threadId) as? Long)?.takeIf { it >= 0 }
        val cpuBefore = (cpuCounter?.invoke(thread) as? Long)?.takeIf { it >= 0 }
        val started = System.nanoTime()
        val result = run()
        val elapsed = System.nanoTime() - started
        val cpuAfter = (cpuCounter?.invoke(thread) as? Long)?.takeIf { it >= 0 }
        val allocatedAfter = (allocation?.invoke(thread, threadId) as? Long)?.takeIf { it >= 0 }
        val cpu = if (cpuBefore != null && cpuAfter != null && cpuAfter >= cpuBefore) cpuAfter - cpuBefore else null
        val allocated = if (allocatedBefore != null && allocatedAfter != null && allocatedAfter >= allocatedBefore)
            allocatedAfter - allocatedBefore else null
        val highWater = File("/proc/self/status").takeIf { it.isFile }?.readLines()
            ?.firstOrNull { it.startsWith("VmHWM:") }
        // Freeze measurements before the independent legacy oracle runs; verify every result.
        val expected = payloads.map { legacyFingerprint(it.inputStream()) }
        assertEquals(count, result.size)
        for (index in result.indices) assertEquals(expected[index % expected.size], result[index])
        val totalBytes = (0 until count).sumOf { payloads[it % payloads.size].size.toLong() }
        println("implementation=$selection case=$scenario files=$count input_bytes=$totalBytes warmups=$warmups " +
            "warmup_checksum=$warmupChecksum production_source=$productionSource elapsed_ns=$elapsed " +
            "thread_cpu_ns=${cpu ?: "unavailable"} thread_allocated_bytes=${allocated ?: "unavailable"} " +
            "${highWater ?: "VmHWM: unavailable"} verified=true")
    }

    // Frozen pre-R77 fingerprint, including allocation, read/check order and hexadecimal formatting.
    private fun legacyFingerprint(input: InputStream, checkActive: () -> Unit = {}): Fingerprint {
        val digest = MessageDigest.getInstance("SHA-256")
        val buffer = ByteArray(CHUNK_SIZE)
        var size = 0L
        while (true) {
            checkActive()
            val count = input.read(buffer)
            checkActive()
            if (count < 0) break
            if (count == 0) {
                checkActive()
                val byte = input.read()
                checkActive()
                if (byte < 0) break
                digest.update(byte.toByte())
                size++
            } else {
                digest.update(buffer, 0, count)
                size += count
            }
        }
        return Fingerprint(digest.digest().joinToString("") { "%02x".format(it) }, size)
    }
}
