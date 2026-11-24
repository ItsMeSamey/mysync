package com.smallthingz.centeral.network

import android.os.Looper
import com.smallthingz.centeral.RustBridge
import java.nio.ByteBuffer
import java.nio.ByteOrder
import org.json.JSONObject

internal data class SubnetPacketExpectation(
    val account: String, val localDevice: String, val remoteDevice: String,
    val providerInstance: String, val prefix: String,
    val grantRevision: Long, val publicationRevision: Long, val expiresAtMillis: Long,
) {
    init {
        require(listOf(account, localDevice, remoteDevice).all { it.matches(Regex("[0-9a-f]{64}")) })
        require(localDevice != remoteDevice && providerInstance.isNotBlank() && providerInstance.length <= 256)
        require(SubnetRoutePrefix.parse(prefix).bits > 0)
        require(grantRevision > 0 && publicationRevision > 0 && expiresAtMillis > 0)
    }
}

/** Comparison data never grants routing; the original Rust Consumer lease does. */
internal class NativeSubnetPacketLane private constructor(
    val owner: VpnOwner, private val binding: String, private val lease: String,
    val connection: String, val localAddress: String, val prefix: SubnetRoutePrefix, val mtu: Int,
) : MeshPacketIo {
    companion object {
        fun fromReceipt(owner: VpnOwner, binding: JSONObject, connection: String,
            expected: SubnetPacketExpectation, value: JSONObject): NativeSubnetPacketLane {
            require(binding.getString("account") == owner.account.lowercase() && binding.getString("provider_generation") == owner.providerGeneration)
            require(binding.getString("owner").matches(Regex("[0-9a-f]{32}")))
            require(value.getString("kind") == "subnet" && !value.getBoolean("native_ready"))
            require(connection.matches(Regex("[0-9a-f]{32}")) && value.getString("connection") == connection)
            val lease = value.getString("lease"); require(lease.matches(Regex("[0-9a-f]{32}")))
            require(value.getString("account") == expected.account && expected.account == owner.account.lowercase())
            require(value.getString("local_device") == expected.localDevice && value.getString("remote_device") == expected.remoteDevice)
            require(value.getString("provider_instance") == expected.providerInstance)
            require(value.getString("prefix") == expected.prefix)
            require(value.getLong("grant_revision") == expected.grantRevision && value.getLong("publication_revision") == expected.publicationRevision)
            require(value.getLong("expires_at_ms") == expected.expiresAtMillis)
            require(value.getLong("generation") > 0 && value.getString("session").let { it.isNotBlank() && it.length <= 256 })
            val local = value.getString("local_address"); require(Ipv4.usable(Ipv4.parse(local)))
            require(local == value.getString("consumer_address")) { "Only the reviewed Consumer role is supported" }
            val mtu = value.getInt("mtu"); require(mtu in 576..1280)
            return NativeSubnetPacketLane(owner, binding.toString(), lease, connection, local, SubnetRoutePrefix.parse(expected.prefix), mtu)
        }
    }
    private fun request() = JSONObject().put("binding", JSONObject(binding)).put("lease", lease).put("kind", "subnet")
    private fun worker() { check(Looper.myLooper() != Looper.getMainLooper()) }
    override fun send(packet: ByteArray): Boolean {
        worker(); require(packet.size in 20..mtu)
        return JSONObject(RustBridge.nativeMeshPacketSend(request().toString(), packet)).getBoolean("queued")
    }
    override fun poll(): MeshTunWrite? {
        worker(); val bytes = RustBridge.nativeMeshPacketPoll(request().toString())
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
}

/** Uses the same original control ledger, never an independent command owner. */
internal class SubnetVpnEnrollment(val owner: VpnOwner, binding: JSONObject, private val sequence: Long,
    val connection: String, val expected: SubnetPacketExpectation) {
    private val bindingJson = binding.toString()
    init {
        require(sequence > 0 && connection.matches(Regex("[0-9a-f]{32}")))
        require(binding.getString("account") == owner.account.lowercase() && binding.getString("provider_generation") == owner.providerGeneration)
        require(binding.getString("owner").matches(Regex("[0-9a-f]{32}")))
        require(expected.account == owner.account.lowercase())
    }
    fun open(): NativeSubnetPacketLane {
        check(Looper.myLooper() != Looper.getMainLooper())
        val request = JSONObject().put("binding", JSONObject(bindingJson)).put("sequence", sequence)
            .put("action", JSONObject().put("command", "subnet_packet_open").put("connection", connection))
        val receipt = JSONObject(RustBridge.nativeDeviceMeshInvoke(request.toString()))
        val actual = receipt.getJSONObject("binding"); val original = JSONObject(bindingJson)
        for (key in listOf("account", "provider_generation", "owner")) check(actual.getString(key) == original.getString(key))
        check(receipt.getLong("sequence") == sequence)
        check(!receipt.optBoolean("pending")) { "Original network enrollment is still pending; stop and reconcile its cleanup" }
        check(receipt.getBoolean("ok")) { receipt.optString("error", "Network enrollment failed") }
        return NativeSubnetPacketLane.fromReceipt(owner, original, connection, expected, receipt.getJSONObject("value"))
    }
    fun requestStop() { RustBridge.nativeDeviceMeshRequestStop(bindingJson) }
    fun cleanupAfterWriterJoined(): Long {
        check(Looper.myLooper() != Looper.getMainLooper())
        val receipt = JSONObject(RustBridge.nativeMeshPacketCleanup(bindingJson))
        check(receipt.getBoolean("writer_joined") && receipt.getBoolean("cleanup_complete"))
        return receipt.getLong("unknown_delivery")
    }
}
