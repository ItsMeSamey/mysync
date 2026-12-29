package com.smallthingz.centeral

/** Original instance slots; the caller serializes on its service owner lock.
 * A cancel leaves the original slot retained until its worker actually exits.
 * No equality/descriptor reuse can silently remove a successor.
 */
internal class ResourceFdSlots<T : Any> {
    companion object { const val MAX_ORDINARY = 8 }
    private val ordinary = ArrayList<T>(MAX_ORDINARY)
    private var reviewed: T? = null
    fun available(isOrdinary: Boolean) = if (isOrdinary) ordinary.size < MAX_ORDINARY else reviewed == null
    fun contains(value: T) = reviewed === value || ordinary.any { it === value }
    fun add(value: T, isOrdinary: Boolean): Boolean {
        if (!available(isOrdinary) || contains(value)) return false
        if (isOrdinary) ordinary.add(value) else reviewed = value
        return true
    }
    fun snapshot(): List<T> = ordinary.toList() + listOfNotNull(reviewed)
    fun remove(value: T) {
        if (reviewed === value) reviewed = null
        else ordinary.indexOfFirst { it === value }.takeIf { it >= 0 }?.let { ordinary.removeAt(it) }
    }
}
