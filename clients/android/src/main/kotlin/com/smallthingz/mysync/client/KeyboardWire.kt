// SPDX-License-Identifier: MIT
package com.smallthingz.mysync.client

import java.io.DataInputStream
import java.io.IOException

/** ORE2 selected keyboard mode. Unlike ORE1 desktop mode 4, these are
 * Android installed-provider Wake and OpenRaw effects on one original FD. */
internal const val KEYBOARD_MODE=4
internal const val KEYBOARD_WAKE=1
internal const val KEYBOARD_OPEN_RAW=2

internal fun keyboardWakeReply(input:DataInputStream):Result<Unit> {
    val status=input.read()
    if(status !in 0..1 || input.read()!=-1)throw IOException("Invalid keyboard wake receipt")
    return if(status==1)Result.Ok(Unit) else Result.Rejected
}

internal fun keyboardOpenReply(input:DataInputStream):Result<String> {
    return when(input.read()) {
        0 -> {
            if(input.read()!=-1)throw IOException("Keyboard rejection trailing data")
            Result.Rejected
        }
        1 -> {
            val proof=ByteArray(128).also(input::readFully)
            if(proof.any { v -> val b=v.toInt(); b !in 48..57 && b !in 97..102 })
                throw IOException("Invalid keyboard proof")
            // No EOF read: the following bytes belong to the same TLS stream.
            Result.Ok(proof.toString(Charsets.US_ASCII))
        }
        else -> throw IOException("Keyboard open receipt unavailable")
    }
}
