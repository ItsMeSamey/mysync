// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.IOException

internal const val CONTROL_CHUNK_BYTES = 49_152
private const val CONTROL_KEY_BYTES = 152
private const val CONTROL_MODE = 5
internal enum class ControlOp(val code: Int) { READ(1), WRITE(2), CLOSE(3) }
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
        ControlOp.CLOSE -> { require(key == null && value == null); null }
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
        1 -> if (op != ControlOp.READ) Result.Ok(ByteArray(0)) else throw IOException("Control receipt kind")
        2 -> {
            if (op != ControlOp.READ) throw IOException("Control receipt kind")
            val size = input.readInt()
            if (size !in 0..CONTROL_CHUNK_BYTES) throw IOException("Control receipt bound")
            Result.Ok(ByteArray(size).also(input::readFully))
        }
        3 -> if (op == ControlOp.READ) Result.Absent else throw IOException("Control receipt kind")
        else -> throw IOException("Control receipt kind")
    }
    // Successful retained read/write replies have no EOF; only Close is
    // terminal. A rejection retires original connection, never another one.
    if (op == ControlOp.CLOSE && input.read() != -1) throw IOException("Control close trailing data")
    return answer
}
