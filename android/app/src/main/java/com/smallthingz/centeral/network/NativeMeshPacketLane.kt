package com.smallthingz.centeral.network

import android.os.Looper
import com.smallthingz.centeral.RustBridge
import java.nio.ByteBuffer
import java.nio.ByteOrder
import org.json.JSONObject

internal data class MeshTunWrite(val id: Long, val bytes: ByteArray)
internal data class MeshPacketState(val stopping: Boolean, val writerJoined: Boolean, val unknownDelivery: Long, val currentBinding: Boolean)
internal data class NativeDnsQuery(val token: Long, val bytes: ByteArray) {
    override fun toString() = "NativeDnsQuery(token=$token, bytes=${bytes.size})"
}
internal interface MeshPacketIo {
    fun send(packet: ByteArray): Boolean
    fun poll(): MeshTunWrite?
    fun settle(id: Long, written: Boolean)
}
/** One writer only. A failed/unknown write or acknowledgment never re-enqueues bytes. */
internal class MeshWritePump(private val lane: MeshPacketIo) {
    private var incoming: MeshTunWrite? = null
    private var written = false
    fun step(write: (ByteArray) -> Boolean): Boolean {
        val packet = incoming ?: lane.poll()?.also { incoming = it } ?: return false
        if (!written) {
            if (!write(packet.bytes)) return false // EAGAIN keeps the same original write.
            written = true
        }
        lane.settle(packet.id, true)
        incoming = null; written = false
        return true
    }
}
internal class NativeMeshPacketLane private constructor(
    val owner: VpnOwner,
    private val binding: String,
    private val lease: String,
    val localAddress: String,
    val peerAddresses: Map<String, String>,
    val mtu: Int,
) : MeshPacketIo {
    companion object {
        /** Receipt of the original retained PacketOpen command, not a caller-created grant. */
        fun fromReceipt(owner: VpnOwner, binding: JSONObject, receipt: JSONObject, selected: Set<String>): NativeMeshPacketLane {
            require(!receipt.has("kind") || receipt.getString("kind") == "endpoint") { "An endpoint lease is required" }
            require(binding.getString("account").equals(owner.account, true))
            require(binding.getString("provider_generation") == owner.providerGeneration)
            require(binding.getString("owner").matches(Regex("[0-9a-f]{32}")))
            val lease = receipt.getString("lease"); require(lease.matches(Regex("[0-9a-f]{32}")))
            val local = receipt.getString("local_address"); Ipv4.parse(local)
            val peers = receipt.getJSONArray("peers"); require(peers.length() in 1..32)
            val addresses = (0 until peers.length()).associate { index ->
                val peer = peers.getJSONObject(index)
                peer.getString("device") to peer.getString("address").also { Ipv4.parse(it) }
            }
            require(addresses.size == peers.length() && addresses.keys == selected)
            require(addresses.values.toSet().size == addresses.size && local !in addresses.values)
            val mtu = receipt.getInt("mtu"); require(mtu in 576..1280)
            require(!receipt.getBoolean("native_ready"))
            return NativeMeshPacketLane(owner, binding.toString(), lease, local, addresses, mtu)
        }
    }
    private fun request() = JSONObject().put("binding", JSONObject(binding)).put("lease", lease)
    private fun worker() { check(Looper.myLooper() != Looper.getMainLooper()) }
    override fun send(packet: ByteArray): Boolean {
        worker(); require(packet.size in 20..mtu)
        return JSONObject(RustBridge.nativeMeshPacketSend(request().toString(), packet)).getBoolean("queued")
    }
    override fun poll(): MeshTunWrite? {
        worker()
        val bytes = RustBridge.nativeMeshPacketPoll(request().toString())
        if (bytes.isEmpty()) return null
        require(bytes.size in 28..(8 + mtu))
        val data = ByteBuffer.wrap(bytes).order(ByteOrder.BIG_ENDIAN)
        val id = data.long; require(id > 0)
        return MeshTunWrite(id, ByteArray(data.remaining()).also(data::get))
    }
    override fun settle(id: Long, written: Boolean) {
        worker(); require(id > 0)
        val result = JSONObject(RustBridge.nativeMeshPacketSettle(request().put("id", id).put("written", written).toString()))
        check(result.getLong("id") == id && result.getBoolean("written") == written)
    }
    fun state(): MeshPacketState {
        worker(); val value = JSONObject(RustBridge.nativeMeshPacketStatus(request().toString()))
        return MeshPacketState(value.getBoolean("stopping"), value.getBoolean("writer_joined"), value.getLong("unknown_delivery"), value.getBoolean("current_binding"))
    }

    /** Fresh local-zone observation only. The original slot must still fence TUN
     * delivery against Stop; this never resolves via a replacement Provider. */
    fun answerName(question: ByteArray): ByteArray {
        worker(); require(question.size in 12..4096)
        val answer = RustBridge.nativeMeshPacketAnswerName(request().put("kind", "endpoint").toString(), question)
        check(answer.size in 12..4096) { "Invalid bounded device-name response" }
        return answer
    }

    private fun dns(operation: JSONObject): String {
        worker()
        return RustBridge.nativeMeshPacketDns(request().put("kind", "endpoint").put("operation", operation).toString())
    }
    private fun dnsOperation(op: String) = JSONObject().put("op", op)
    private fun dnsHex(bytes: ByteArray, maximum: Int): String {
        require(bytes.size <= maximum)
        val digits = "0123456789abcdef"
        return buildString(bytes.size * 2) { for (byte in bytes) {
            val value = byte.toInt() and 255; append(digits[value ushr 4]); append(digits[value and 15])
        } }
    }
    private fun dnsBytes(encoded: String, minimum: Int, maximum: Int): ByteArray {
        require(encoded.length in (minimum * 2)..(maximum * 2) && encoded.length % 2 == 0)
        require(encoded.all { it in '0'..'9' || it in 'a'..'f' })
        return ByteArray(encoded.length / 2) { index ->
            ((encoded[index * 2].digitToInt(16) shl 4) or encoded[index * 2 + 1].digitToInt(16)).toByte()
        }
    }
    fun configureDns(): String {
        val address = JSONObject(dns(dnsOperation("configure"))).getString("address")
        Ipv4.parse(address)
        check(address != localAddress && address !in peerAddresses.values)
        return address
    }
    fun ingestDns(packet: ByteArray): String {
        require(packet.size in 20..mtu)
        val disposition = JSONObject(dns(dnsOperation("ingest").put("bytes", dnsHex(packet, mtu)))).getString("disposition")
        check(disposition in listOf("not_dns", "consumed", "backpressure"))
        return disposition
    }
    fun nextDnsQuery(): NativeDnsQuery? {
        val raw = dns(dnsOperation("query")); if (raw == "null") return null
        val value = JSONObject(raw)
        val token = value.getLong("token"); check(token > 0)
        return NativeDnsQuery(token, dnsBytes(value.getString("bytes"), 12, 4096))
    }
    fun answerDns(token: Long, answer: ByteArray): Boolean {
        require(token > 0 && answer.size in 12..4096)
        return JSONObject(dns(dnsOperation("answer").put("token", token).put("bytes", dnsHex(answer, 4096)))).getBoolean("accepted")
    }
    fun failDns(token: Long): Boolean {
        require(token > 0)
        return JSONObject(dns(dnsOperation("fail").put("token", token))).getBoolean("accepted")
    }
    fun pollDnsPacket(): ByteArray? {
        val raw = dns(dnsOperation("packet")); if (raw == "null") return null
        return dnsBytes(JSONObject(raw).getString("bytes"), 20, mtu)
    }
    fun stopDns() { check(JSONObject(dns(dnsOperation("stop"))).getBoolean("stopped")) }

}

/** The exact pending control command belongs to the VPN slot before dispatch. */
internal class MeshVpnEnrollment(val owner: VpnOwner, binding: JSONObject, sequence: Long, devices: List<String>) {
    private val bindingJson = binding.toString()
    val presentationId = java.util.UUID.randomUUID().toString()
    private val selected = devices.toSet()
    private val invocation: String
    init {
        require(sequence > 0 && devices.size in 1..32 && devices == devices.distinct().sorted())
        require(devices.all { it.matches(Regex("[0-9a-f]{64}")) })
        require(binding.getString("account").equals(owner.account, true) && binding.getString("provider_generation") == owner.providerGeneration)
        invocation = JSONObject().put("binding", JSONObject(bindingJson)).put("sequence", sequence)
            .put("action", JSONObject().put("command", "packet_open").put("devices", org.json.JSONArray(devices))).toString()
    }
    fun open(): NativeMeshPacketLane {
        check(Looper.myLooper() != Looper.getMainLooper())
        val receipt = JSONObject(RustBridge.nativeDeviceMeshInvoke(invocation))
        check(!receipt.optBoolean("pending")) { "Original mesh packet enrollment is still pending" }
        check(receipt.getBoolean("ok")) { receipt.optString("error", "Mesh packet enrollment failed") }
        return NativeMeshPacketLane.fromReceipt(owner, JSONObject(bindingJson), receipt.getJSONObject("value"), selected)
    }
    fun requestStop() { RustBridge.nativeDeviceMeshRequestStop(bindingJson) }
    fun cleanupAfterWriterJoined(): Long {
        check(Looper.myLooper() != Looper.getMainLooper())
        val receipt = JSONObject(RustBridge.nativeMeshPacketCleanup(bindingJson))
        check(receipt.getBoolean("writer_joined") && receipt.getBoolean("cleanup_complete"))
        return receipt.getLong("unknown_delivery")
    }
}

/** Interruption preserves the original writer reference; no completion is inferred. */
internal fun retireMeshWriter(original: Thread?, closeDescriptors: () -> Boolean, settle: () -> Unit) {
    check(original !== Thread.currentThread())
    original?.join()
    check(closeDescriptors()) { "Original mesh descriptor is still owned" }
    settle()
}
