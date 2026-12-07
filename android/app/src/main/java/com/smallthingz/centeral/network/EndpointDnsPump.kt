package com.smallthingz.centeral.network

internal enum class EndpointDnsIngress { NotDns, Consumed, Backpressure }
internal data class EndpointDnsRequest(val token: Long, val bytes: ByteArray) {
    override fun toString() = "EndpointDnsRequest(token=$token, bytes=${bytes.size})"
}
internal interface EndpointDnsFrontend {
    val address: String
    fun ingest(packet: ByteArray): EndpointDnsIngress
    fun nextQuery(): EndpointDnsRequest?
    fun answer(token: Long, bytes: ByteArray): Boolean
    fun fail(token: Long): Boolean
    fun pollPacket(): ByteArray?
    fun stop()
}
internal interface EndpointDnsUpstream {
    fun submit(question: ByteArray): Long
    fun poll(): EndpointDnsResult?
    fun requestStop()
    fun finishStop(): Boolean
}

/** One retained writer's local DNS pump. No callback owns a packet/descriptor.
 * The slot retains this object before its first side effect and through cleanup.
 * DNS tokens belong to one original native frontend and are never rebound. */
internal class EndpointDnsPump(
    private val frontend: EndpointDnsFrontend,
    private val upstream: EndpointDnsUpstream,
    private val localAnswer: (ByteArray) -> ByteArray,
    private val requireCurrent: () -> Unit,
    private val isOpen: () -> Boolean,
) {
    private val publication = Any()
    private var stopped = false
    private val requests = mutableMapOf<Long, Long>()
    private var outgoing: ByteArray? = null
    private var frontendClosed = false
    private var frontendStopFailure: Exception? = null
    private val destination = frontend.address.split('.').also { require(it.size == 4) }
        .map { it.toInt().also { value -> require(value in 0..255) }.toByte() }.toByteArray()

    private fun current() {
        try {
            requireCurrent()
            check(synchronized(publication) { !stopped && isOpen() }) { "The original device-name session is stopping" }
        } catch (failure: Exception) { requestStop(); throw failure }
    }
    /** The synthetic address is consumed locally even for invalid source/ports.
     * Malformed DNS traffic must never become a packet to a remote mesh peer. */
    fun ingest(packet: ByteArray): EndpointDnsIngress {
        if (packet.size < 20 || packet[0].toInt() ushr 4 != 4 ||
            !(0..3).all { packet[16 + it] == destination[it] }) return EndpointDnsIngress.NotDns
        current()
        return when (frontend.ingest(packet)) {
            EndpointDnsIngress.Backpressure -> EndpointDnsIngress.Backpressure
            EndpointDnsIngress.Consumed, EndpointDnsIngress.NotDns -> EndpointDnsIngress.Consumed
        }
    }
    /** At most one completed upstream answer and one new question per turn. */
    private fun resolve() {
        current()
        when (val result = upstream.poll()) {
            is EndpointDnsResult.Answer -> requests.remove(result.token)?.let { token ->
                current(); frontend.answer(token, result.bytes)
            }
            is EndpointDnsResult.Failed -> requests.remove(result.token)?.let { token ->
                current(); frontend.fail(token)
            }
            null -> Unit
        }
        val query = frontend.nextQuery() ?: return
        val parsed = try { EndpointDnsQuestion.parse(query.bytes) } catch (_: IllegalArgumentException) {
            frontend.fail(query.token); return
        } catch (_: IllegalStateException) {
            frontend.fail(query.token); return
        }
        current()
        if (parsed.deviceNamespace) {
            val response = try { localAnswer(parsed.bytes()) } catch (_: Exception) {
                current(); frontend.fail(query.token); return
            }
            current()
            // Local codec and original lease supply authority; correlation still
            // protects this frontend token from a mismatched JNI response.
            val rcode = response.getOrNull(3)?.toInt()?.and(15) ?: -1
            val checked = try { parsed.checkedAnswer(response, rcode) } catch (_: IllegalArgumentException) {
                frontend.fail(query.token); return
            } catch (_: IllegalStateException) {
                frontend.fail(query.token); return
            }
            frontend.answer(query.token, checked)
        } else {
            if (requests.size >= EndpointDnsQueries.MAX_PENDING) { frontend.fail(query.token); return }
            val token = try { upstream.submit(parsed.bytes()) } catch (_: Exception) {
                current(); frontend.fail(query.token); return
            }
            check(requests.put(token, query.token) == null) { "The original upstream token was reused" }
        }
    }
    /** False from write retains the exact output for nonblocking TUN backpressure.
     * Stop is serialized against admission to the actual write, not just poll. */
    fun step(write: (ByteArray) -> Boolean): Boolean {
        resolve()
        if (outgoing == null) outgoing = frontend.pollPacket()
        val packet = outgoing ?: return false
        current()
        return synchronized(publication) {
            if (stopped || !isOpen()) false
            else if (write(packet)) { outgoing = null; true } else false
        }
    }
    fun requestStop() {
        synchronized(publication) { stopped = true }
        upstream.requestStop()
    }
    /** Called only by the original writer or its joined cleanup successor. */
    fun finishStop(): Boolean {
        requestStop()
        if (!frontendClosed) {
            try {
                frontend.stop()
                frontendClosed = true
                frontendStopFailure = null
            } catch (failure: Exception) { frontendStopFailure = failure }
        }
        // Independent local cancellation/unregistration must be attempted even
        // while the original native frontend still needs another cleanup call.
        val closed = upstream.finishStop()
        if (closed && frontendClosed) { requests.clear(); outgoing = null }
        return frontendClosed && closed
    }
    fun cleanupProblem(): String? = if (frontendStopFailure != null) "The original device-name DNS frontend is still closing" else null
}
