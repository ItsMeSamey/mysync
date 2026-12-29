// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.*
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction

/** Account/device and opaque provider epoch for one sync pass. No identifier grants authority. */
data class Identity(val account: String, val local: String, val epoch: String) {
    init { require(canonical(account) && canonical(local) && canonical(epoch)) }
}
sealed interface Result<out T> {
    data class Ok<T>(val value: T) : Result<T>
    data object Rejected : Result<Nothing>
    data object Absent : Result<Nothing>
    data object AccountChanged : Result<Nothing>
    data object OwnerChanged : Result<Nothing>
    data object Unavailable : Result<Nothing>
    data object Cancelled : Result<Nothing>
    data object TimedOut : Result<Nothing>
    /** A request may have reached the service. Reconcile before another write. */
    data object Unknown : Result<Nothing>
}

internal const val MAX_VALUE = 3 * 1024 * 1024
internal const val MAX_FRAME = MAX_VALUE + 4096 + 128 + 32
internal fun canonical(value: String) = value.length == 64 &&
    value.all { it in '0'..'9' || it in 'a'..'f' }
internal fun resource(value: String): ByteArray {
    require(value.length in 1..128 && value != "." && value != ".." &&
        value.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it in "._-" })
    return value.toByteArray(Charsets.US_ASCII)
}
internal fun textBytes(value: String, ceiling: Int): ByteArray {
    require(value.isNotEmpty() && value.length <= ceiling && !value.any { Character.isISOControl(it) })
    val encoder = Charsets.UTF_8.newEncoder().onMalformedInput(CodingErrorAction.REPORT)
    val encoded = try { encoder.encode(java.nio.CharBuffer.wrap(value)) }
    catch (e: java.nio.charset.CharacterCodingException) { throw IllegalArgumentException("Invalid Unicode", e) }
    require(encoded.remaining() in 1..ceiling)
    return ByteArray(encoded.remaining()).also(encoded::get)
}
internal fun payload(value: ByteArray, nonempty: Boolean = false): ByteArray {
    require(value.size <= MAX_VALUE && (!nonempty || value.isNotEmpty()))
    return value
}
internal fun frame(op: Int, vararg fields: ByteArray): ByteArray {
    val size = 1L + fields.sumOf { 4L + it.size }
    require(size <= MAX_FRAME)
    val b = ByteBuffer.allocate(size.toInt())
    b.put(op.toByte())
    fields.forEach { b.putInt(it.size); b.put(it) }
    return b.array()
}
internal fun readIdentity(input: DataInputStream): Identity {
    val raw = ByteArray(196).also(input::readFully)
    if (!raw.copyOfRange(0, 4).contentEquals("ORE2".toByteArray(Charsets.US_ASCII))) throw IOException("Protocol")
    val account = String(raw, 4, 64, Charsets.US_ASCII)
    val local = String(raw, 68, 64, Charsets.US_ASCII)
    val epoch = String(raw, 132, 64, Charsets.US_ASCII)
    if (!canonical(account) || !canonical(local) || !canonical(epoch)) throw IOException("Identity")
    return Identity(account, local, epoch)
}
internal fun inspectWire(input: DataInputStream, output: DataOutputStream): Identity {
    val identity = readIdentity(input)
    output.writeByte(0)
    output.flush()
    if (input.read() != -1) throw IOException("Probe trailing data")
    return identity
}
internal fun mismatch(actual: Identity, expected: Identity): Result<Nothing>? =
    when {
        actual.account != expected.account || actual.local != expected.local -> Result.AccountChanged
        actual.epoch != expected.epoch -> Result.OwnerChanged
        else -> null
    }

internal fun request(input: DataInputStream, output: DataOutputStream, expected: Identity,
                     frame: ByteArray, beforeEffect: () -> Boolean): Result<ByteArray> {
    mismatch(readIdentity(input), expected)?.let { return it }
    // Commit to the uncertainty boundary before any request byte is handed to the OS.
    if (!beforeEffect()) return Result.Cancelled
    output.writeByte(2)
    output.write(expected.account.toByteArray(Charsets.US_ASCII))
    output.write(expected.epoch.toByteArray(Charsets.US_ASCII))
    output.writeInt(frame.size)
    output.write(frame)
    output.flush()
    val op = frame[0].toInt()
    val answer = when (input.readUnsignedByte()) {
        0 -> Result.Rejected
        1 -> if (op in listOf(1, 3, 4)) Result.Ok(ByteArray(0)) else throw IOException("Response kind")
        2 -> {
            if (op !in listOf(2, 5, 6, 7)) throw IOException("Response kind")
            val size = input.readInt()
            if (size !in 0..MAX_VALUE) throw IOException("Response length")
            Result.Ok(ByteArray(size).also(input::readFully))
        }
        3 -> if (op == 2) Result.Absent else throw IOException("Response kind")
        else -> throw IOException("Response kind")
    }
    if (input.read() != -1) throw IOException("Trailing data")
    return answer
}
internal fun roster(raw: ByteArray, local: String): List<String> {
    val b = ByteBuffer.wrap(raw)
    if (b.remaining() < 2) throw IOException("Roster count")
    val count = b.short.toInt() and 0xffff
    if (count !in 1..128 || b.remaining() != count * 64) throw IOException("Roster length")
    val items = ArrayList<String>(count)
    repeat(count) {
        val s = String(ByteArray(64).also(b::get), Charsets.US_ASCII)
        if (!canonical(s) || (items.isNotEmpty() && s <= items.last())) throw IOException("Roster order")
        items.add(s)
    }
    if (local !in items) throw IOException("Roster local identity")
    return items
}
internal inline fun <A, B> Result<A>.map(f: (A) -> B): Result<B> = when (this) {
    is Result.Ok -> Result.Ok(f(value))
    Result.Rejected -> Result.Rejected
    Result.Absent -> Result.Absent
    Result.AccountChanged -> Result.AccountChanged
    Result.OwnerChanged -> Result.OwnerChanged
    Result.Unavailable -> Result.Unavailable
    Result.Cancelled -> Result.Cancelled
    Result.TimedOut -> Result.TimedOut
    Result.Unknown -> Result.Unknown
}
