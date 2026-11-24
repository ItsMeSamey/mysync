package com.smallthingz.centeralsync

import android.net.LocalSocket
import android.net.LocalSocketAddress
import java.io.IOException
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.Resetter

/** JVM-only bind/close model. This does not exercise Android kernel ownership or SELinux. */
@Implements(LocalSocket::class)
class ShadowSyncLocalSocket {
    private var name: String? = null
    private var closed = false

    @Implementation
    fun __constructor__(socketType: Int) {
        check(socketType == LocalSocket.SOCKET_STREAM)
        synchronized(owners) { created++ }
    }

    @Implementation
    fun bind(address: LocalSocketAddress) = synchronized(owners) {
        check(!closed)
        check(address.namespace == LocalSocketAddress.Namespace.ABSTRACT)
        check(address.name == "com.smallthingz.centeralsync.operation.v1")
        if (name != null || owners.containsKey(address.name)) throw IOException("Address already in use")
        name = address.name
        owners[address.name] = this
    }

    @Implementation
    fun close() = synchronized(owners) {
        if (!closed) {
            closed = true
            closedCount++
            name?.let { if (owners[it] === this) owners.remove(it) }
        }
    }

    companion object {
        private val owners = linkedMapOf<String, ShadowSyncLocalSocket>()
        private var created = 0
        private var closedCount = 0

        fun boundNames(): Set<String> = synchronized(owners) { owners.keys.toSet() }
        fun counts(): Pair<Int, Int> = synchronized(owners) { created to closedCount }

        @JvmStatic
        @Resetter
        fun reset() = synchronized(owners) {
            owners.clear()
            created = 0
            closedCount = 0
        }
    }
}
