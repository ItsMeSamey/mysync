package com.smallthingz.centeral.network

/** Local wait budget for the existing reviewed System DNS handshake only. */
internal class VpnSystemDnsConfigurationWindow(private val startedAtNanos: Long) {
    private var firstHelloNanos: Long? = null
    val helloDispatched: Boolean get() = firstHelloNanos != null

    fun expired(nowNanos: Long): Boolean {
        val firstHello = firstHelloNanos
        return if (firstHello == null) nowNanos - startedAtNanos >= 20_000_000_000L
        else nowNanos - firstHello >= 120_000_000_000L
    }

    /** Called after the peer fence, immediately before dispatch. Retries never renew it. */
    fun beforeHello(nowNanos: Long): Boolean {
        if (expired(nowNanos)) return false
        if (firstHelloNanos == null) firstHelloNanos = nowNanos
        return true
    }
}

/** Ignore unrelated session events without reading their status. Terminal events end this poll. */
internal inline fun observesVpnSessionOpen(sessionId: String?, eventId: String, status: () -> String): Boolean {
    if (sessionId != eventId) return false
    return when (status()) {
        "open" -> true
        "closed", "rejected" -> error("Exit closed the VPN session")
        else -> false
    }
}

/** Owns only the wait. The supplied operations retain the Provider/session/nonce fences. */
internal fun <Network : Any> awaitVpnConfiguration(
    reviewedSystemDns: Boolean,
    stopped: () -> Boolean,
    nowNanos: () -> Long,
    startedAtNanos: Long = nowNanos(),
    pause: () -> Unit,
    sessionOpen: () -> Boolean,
    verifyPeer: () -> Unit,
    sendHello: (beforeDispatch: () -> Unit) -> Unit,
    pollConfiguration: (helloDispatched: Boolean) -> Network?,
): Network {
    val legacyDeadline = startedAtNanos + 20_000_000_000L
    val reviewed = if (reviewedSystemDns) VpnSystemDnsConfigurationWindow(startedAtNanos) else null
    var lastHello: Long? = null
    fun pending(): Boolean {
        val now = nowNanos()
        return !stopped() && (reviewed?.expired(now)?.not() ?: (now < legacyDeadline))
    }
    while (pending()) {
        val configured = pollConfiguration(reviewed?.helloDispatched ?: (lastHello != null))
        if (reviewed != null && !pending()) break
        if (configured != null) return configured
        val sent = lastHello
        if (sessionOpen() && (sent == null || nowNanos() - sent >= 300_000_000L)) {
            verifyPeer()
            if (reviewed != null && !pending()) break
            sendHello {
                // The caller invokes this under the existing final Provider owner
                // fence, after any time spent waiting to enter the IPC action.
                if (reviewed != null) check(!stopped() && reviewed.beforeHello(nowNanos())) {
                    "VPN configuration was not completed"
                }
            }
            lastHello = nowNanos()
        }
        pause()
    }
    error("VPN configuration was not completed")
}
