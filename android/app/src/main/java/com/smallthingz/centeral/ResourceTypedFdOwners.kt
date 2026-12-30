// SPDX-License-Identifier: MIT
package com.smallthingz.centeral

/** Original descriptors only. All calls are serialized by the FGS owner lock.
 * A cancelled descriptor keeps its slot until its actual worker exits. */
internal class ResourceTypedFdOwners<T : Any>(private val maxShort: Int) {
    init { require(maxShort in 1..16) }
    private val short = ArrayList<T>(maxShort)
    private var retained: T? = null
    fun available() = short.size < maxShort
    fun contains(owner: T) = retained === owner || short.any { it === owner }
    fun add(owner: T): Boolean {
        if (!available() || contains(owner)) return false
        short.add(owner); return true
    }
    fun beginRetained(owner: T): Boolean {
        if (retained != null) return false
        val index = short.indexOfFirst { it === owner }
        if (index < 0) return false
        short.removeAt(index); retained = owner
        return true
    }
    fun snapshot() = short.toList() + listOfNotNull(retained)
    fun remove(owner: T) {
        if (retained === owner) retained = null
        else short.indexOfFirst { it === owner }.takeIf { it >= 0 }?.let { short.removeAt(it) }
    }
}

/** Only the original worker may hand the descriptor to native. A cancellation
 * before handoff denies it; a cancellation after handoff retires its exact token.
 * Calls serialized by the socket owner lock, never by a generic FD number. */
internal class ResourceTypedFdTransfer {
    private var transferred = false
    private var retired = false
    fun live() = !retired
    fun take(detach: () -> Int): Int {
        if (retired || transferred) return -1
        val fd = detach()
        check(fd >= 0)
        transferred = true
        return fd
    }
    fun cancel(): Boolean {
        if (retired) return false
        retired = true
        return transferred
    }
    fun closeLocal() = !transferred
}
