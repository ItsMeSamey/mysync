// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.IOException

internal const val CONTROL_CHUNK_BYTES = 49_152
private const val CONTROL_KEY_BYTES = 152
private const val CONTROL_MODE = 5
internal const val CONTROL_HEAD_CLIENT_TIMEOUT_MS = 340_000L
enum class ControlHeadEvent {
    INITIAL, CHANGED, RECONCILE_TIMEOUT;
    companion object {
        internal fun decode(bytes: ByteArray): ControlHeadEvent = when (bytes.singleOrNull()?.toInt()) {
            1 -> INITIAL
            2 -> CHANGED
            3 -> RECONCILE_TIMEOUT
            else -> throw IOException("Control head event invalid")
        }
    }
}
internal enum class ControlOp(val code: Int) { READ(1), WRITE(2), CLOSE(3), WAIT_HEADS(4) }
internal fun controlWriter(key: String): String {
    require(key.length in 1..CONTROL_KEY_BYTES)
    val fields = key.split('/')
    require(fields.size >= 3 && fields[0] == "writer" && canonical(fields[1]))
    require((fields.size == 3 && fields[2] == "index") ||
        (fields.size == 5 && fields[2] == "blob" && canonical(fields[3]) &&
            fields[4].toUIntOrNull()?.toString() == fields[4]))
    return fields[1]
}
internal fun startControl(input: DataInputStream, output: DataOutputStream, expected: Identity,
                          beforeEffect: () -> Boolean): Result<List<String>> {
    val confirmed=confirmResourceMode(input,output,expected,CONTROL_MODE,beforeEffect)
    if(confirmed !is Result.Ok)return confirmed.map{error("Unreachable successful mode confirmation")}
    // Provider binds authenticated installation, historical fixed resource,
    // exact account and original epoch before admitting the retained lease.
    output.flush()
    return when (input.readUnsignedByte()) {
        0 -> Result.Rejected
        2 -> {
            val size = input.readInt()
            if (size !in 66..8194) throw IOException("Control roster bound")
            Result.Ok(roster(ByteArray(size).also(input::readFully), expected.local))
        }
        else -> throw IOException("Control roster receipt kind")
    }
}
internal fun exchangeControl(input: DataInputStream, output: DataOutputStream, op: ControlOp,
                             key: String?, value: ByteArray?, beforeEffect: () -> Boolean): Result<ByteArray> {
    val keyBytes = when (op) {
        ControlOp.CLOSE, ControlOp.WAIT_HEADS -> { require(key == null && value == null); null }
        ControlOp.READ -> { require(key != null && value == null); controlWriter(key); key.toByteArray(Charsets.US_ASCII) }
        ControlOp.WRITE -> { require(key != null && value != null && value.size <= CONTROL_CHUNK_BYTES); controlWriter(key); key.toByteArray(Charsets.US_ASCII) }
    }
    if (!beforeEffect()) return Result.Cancelled
    output.writeInt(1 + (keyBytes?.let { 4 + it.size } ?: 0) + (value?.let { 4 + it.size } ?: 0))
    output.writeByte(op.code)
    if (keyBytes != null) { output.writeInt(keyBytes.size); output.write(keyBytes) }
    if (value != null) { output.writeInt(value.size); output.write(value) }
    output.flush()
    val answer = when (input.readUnsignedByte()) {
        0 -> Result.Rejected
        1 -> if (op == ControlOp.WRITE || op == ControlOp.CLOSE) Result.Ok(ByteArray(0)) else throw IOException("Control receipt kind")
        2 -> {
            if (op != ControlOp.READ && op != ControlOp.WAIT_HEADS) throw IOException("Control receipt kind")
            val size = input.readInt()
            if (if (op == ControlOp.WAIT_HEADS) size != 1 else size !in 0..CONTROL_CHUNK_BYTES) throw IOException("Control receipt bound")
            val bytes = ByteArray(size).also(input::readFully)
            if (op == ControlOp.WAIT_HEADS) ControlHeadEvent.decode(bytes)
            Result.Ok(bytes)
        }
        3 -> if (op == ControlOp.READ) Result.Absent else throw IOException("Control receipt kind")
        else -> throw IOException("Control receipt kind")
    }
    // Successful retained read/write replies have no EOF; only Close is
    // terminal. A rejection retires original connection, never another one.
    if (op == ControlOp.CLOSE && input.read() != -1) throw IOException("Control close trailing data")
    return answer
}
