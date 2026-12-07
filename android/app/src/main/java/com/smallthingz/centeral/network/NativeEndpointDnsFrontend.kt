package com.smallthingz.centeral.network

/** Thin typed adapter to the same original JNI packet owner; never a second lease. */
internal class NativeEndpointDnsFrontend(private val lane: NativeMeshPacketLane) : EndpointDnsFrontend {
    override val address = lane.configureDns()
    override fun ingest(packet: ByteArray): EndpointDnsIngress = when (lane.ingestDns(packet)) {
        "not_dns" -> EndpointDnsIngress.NotDns
        "consumed" -> EndpointDnsIngress.Consumed
        "backpressure" -> EndpointDnsIngress.Backpressure
        else -> error("Unknown original DNS packet disposition")
    }
    override fun nextQuery() = lane.nextDnsQuery()?.let { EndpointDnsRequest(it.token, it.bytes) }
    override fun answer(token: Long, bytes: ByteArray) = lane.answerDns(token, bytes)
    override fun fail(token: Long) = lane.failDns(token)
    override fun pollPacket() = lane.pollDnsPacket()
    override fun stop() = lane.stopDns()
}
