package com.smallthingz.centeral.network

/** One bounded service batch; ownership transfers only when send reports admission. */
internal class VpnPacketPumpBatch {
    val outgoing = ArrayList<ByteArray>(16)

    fun exchange(
        send: (List<ByteArray>) -> Boolean,
        poll: (Int, Int) -> List<ByteArray>,
    ): List<ByteArray> {
        val admitted = outgoing.isNotEmpty() && send(outgoing)
        if (admitted) outgoing.clear()
        // Drain replies without delaying the next TUN batch after outbound progress.
        // Idle and backpressured iterations retain the existing bounded wait.
        return poll(16, if (admitted) 0 else 20)
    }
}
