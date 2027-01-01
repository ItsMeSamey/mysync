// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.ByteArrayInputStream
import java.io.DataInputStream
import java.io.IOException

/** Provider-derived evidence for the inspected account, device and epoch. Never a grant. */
class OwnerDescription internal constructor(
    val scope: Int,
    val capabilities: Long,
    val family: String,
    val namespace: String,
    val bindingSha256: ByteArray,
    val resourceId: String,
    val registration: Registration?
) {
    class Registration internal constructor(val publicKey: ByteArray, val revision: String)
}

internal const val MAX_DESCRIPTION = 768
private val identifier = Regex("[a-zA-Z0-9._:-]{1,128}")

internal fun decodeDescription(raw: ByteArray, expected: String): OwnerDescription {
    fun validate(condition: Boolean) {
        if (!condition) throw IOException("Invalid ODR1 description")
    }
    validate(raw.size <= MAX_DESCRIPTION)
    val input = DataInputStream(ByteArrayInputStream(raw))
    fun bytes(n: Int) = ByteArray(n).also(input::readFully)
    fun text(size: Int, limit: Int): String {
        validate(size in 1..limit)
        return bytes(size).decodeToString(throwOnInvalidSequence = true)
    }
    fun id() = text(input.readUnsignedShort(), 128).also { validate(identifier.matches(it)) }

    validate(input.readInt() == 0x4f445231) // ODR1
    val scope = input.readUnsignedByte()
    val capabilities = input.readInt().toLong()
    validate(scope == 1 && capabilities in 1L..31L && (capabilities and 1L) != 0L)
    val family = id()
    val namespace = id()
    validate(input.readUnsignedByte() == 1)
    val binding = bytes(32)
    val resourceId = text(input.readUnsignedByte(), 128)
    validate(resourceId == expected)
    val registration = when (input.readUnsignedByte()) {
        0 -> null
        1 -> OwnerDescription.Registration(bytes(32), text(input.readUnsignedShort(), 256))
        else -> throw IOException("Invalid ODR1 registration flag")
    }
    validate(input.read() == -1)
    return OwnerDescription(scope, capabilities, family, namespace, binding, resourceId, registration)
}
