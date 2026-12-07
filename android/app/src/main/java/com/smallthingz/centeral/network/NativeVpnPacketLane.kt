package com.smallthingz.centeral.network

import android.os.Looper
import com.smallthingz.centeral.RustBridge
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean
import org.json.JSONObject

internal data class VpnPacketBinding(
    val owner: VpnOwner,
    val operation: VpnOperation,
    val sessionId: String,
    val exit: VpnExit,
    val network: VpnNetwork,
    val handshakeNonce: String,
    val afterEventSequence: Long,
) {
    fun json(): JSONObject {
        require(sessionId.isNotBlank() && sessionId.length <= 256 && sessionId.none(Char::isISOControl))
        require(handshakeNonce.matches(Regex("[0-9a-f]{32}")) && afterEventSequence >= 0)
        return JSONObject().put("account_generation", owner.accountGeneration)
            .put("provider_generation", owner.providerGeneration)
            .put("binding", JSONObject().put("version", 1)
                .put("account_public_key", owner.account.lowercase()).put("operation", operation.json())
                .put("session_id", sessionId).put("peer_account", exit.account.lowercase())
                .put("peer_device", exit.device).put("network", network.json())
                .put("access", exit.access.wire).put("handshake_nonce", handshakeNonce)
                .put("after_sequence", afterEventSequence))
    }
}

internal data class VpnPacketStatus(
    val stopping: Boolean,
    val joined: Boolean,
    val queuesClosed: Boolean,
    val providerLaneClosed: Boolean,
    val failure: String?,
)

/** Attach may have admitted an owner; retain this binding even without a returned handle. */
internal class VpnPacketAttachFailure(val lane: NativeVpnPacketLane, cause: Throwable) :
    IllegalStateException("VPN attach validation failed; native cleanup remains owned", cause)

/** Binary copy boundary; no direct buffers, borrowed pointers, descriptors or JSON packet arrays. */
internal object VpnPacketBatch {
    const val MAX_PACKETS = 16
    const val MAX_PACKET_BYTES = 9008
    const val MAX_BYTES = 8 + MAX_PACKETS * (2 + MAX_PACKET_BYTES)
    private val prefix = byteArrayOf(0x43, 0x56, 0x4a, 0x42, 1, 0)
    fun encode(packets: List<ByteArray>): ByteArray {
        require(packets.size <= MAX_PACKETS)
        require(packets.all { it.isNotEmpty() && it.size <= MAX_PACKET_BYTES })
        val size = 8 + packets.sumOf { 2 + it.size }
        val buffer = ByteBuffer.allocate(size).order(ByteOrder.BIG_ENDIAN)
        buffer.put(prefix).putShort(packets.size.toShort())
        packets.forEach { buffer.putShort(it.size.toShort()).put(it) }
        return buffer.array()
    }
    fun decode(bytes: ByteArray, maximumPackets: Int = MAX_PACKETS): List<ByteArray> {
        require(maximumPackets in 1..MAX_PACKETS && bytes.size in 8..MAX_BYTES)
        val buffer = ByteBuffer.wrap(bytes).order(ByteOrder.BIG_ENDIAN)
        require(ByteArray(prefix.size).also(buffer::get).contentEquals(prefix)) { "Invalid native VPN batch" }
        val count = buffer.short.toInt() and 65535
        require(count <= maximumPackets)
        val result = ArrayList<ByteArray>(count)
        repeat(count) {
            require(buffer.remaining() >= 2)
            val length = buffer.short.toInt() and 65535
            require(length in 1..MAX_PACKET_BYTES && buffer.remaining() >= length)
            result += ByteArray(length).also(buffer::get)
        }
        require(!buffer.hasRemaining()) { "Trailing native VPN batch data" }
        return result
    }
}

internal interface VpnPacketNative {
    fun attach(request: String): String
    fun send(handle: String, batch: ByteArray): String
    fun poll(handle: String, maximumPackets: Int, timeoutMillis: Int): ByteArray
    fun status(handle: String): String
    fun retire(bindingJson: String, timeoutMillis: Int): String
    fun release(handle: String): String
}
private object JniVpnPacketNative : VpnPacketNative {
    override fun attach(request: String) = RustBridge.nativeVpnPacketAttach(request)
    override fun send(handle: String, batch: ByteArray) = RustBridge.nativeVpnPacketSend(handle, batch)
    override fun poll(handle: String, maximumPackets: Int, timeoutMillis: Int) =
        RustBridge.nativeVpnPacketPoll(handle, maximumPackets, timeoutMillis)
    override fun status(handle: String) = RustBridge.nativeVpnPacketStatus(handle)
    override fun retire(bindingJson: String, timeoutMillis: Int) = RustBridge.nativeVpnPacketRetire(bindingJson, timeoutMillis)
    override fun release(handle: String) = RustBridge.nativeVpnPacketRelease(handle)
}

/** One immutable operation/session/Provider owner. Never reconnects or replays an uncertain send. */
internal class NativeVpnPacketLane private constructor(
    private val expectedOwner: JSONObject,
    private val native: VpnPacketNative,
) {
    private val released = AtomicBoolean(false)
    @Volatile private var handle: String? = null
    @Volatile private var retirementStatus: VpnPacketStatus? = null
    companion object {
        fun attach(binding: VpnPacketBinding, native: VpnPacketNative = JniVpnPacketNative): NativeVpnPacketLane {
            offMain()
            val request = binding.json()
            // Own the immutable binding BEFORE dispatch: even a missing raw handle is
            // retired through the same native lifecycle barrier, without replaying attach.
            val lane = NativeVpnPacketLane(request, native)
            try {
                val response = JSONObject(native.attach(request.toString()))
                val handle = response.getString("handle")
                check(handle.matches(Regex("[0-9a-f]{32}"))) { "Invalid native VPN handle" }
                lane.handle = handle
                lane.verifyOwner(response)
                check(response.getBoolean("ready")) { "Native VPN transport is not ready" }
                return lane
            } catch (failure: Throwable) {
                // The binding remains owned even if the response or raw handle was lost.
                // The service drives its retirement barrier before closing the session.
                throw VpnPacketAttachFailure(lane, failure)
            }
        }
        private fun offMain() {
            check(Looper.myLooper() != Looper.getMainLooper()) { "VPN packet work must run off the UI thread" }
        }
    }
    private fun active() { offMain(); check(!released.get()) { "VPN packet owner was released" } }
    private fun knownHandle(): String = checkNotNull(handle) { "VPN attach outcome is uncertain; retire the original binding" }
    private fun verifyOwner(response: JSONObject) {
        val expected = expectedOwner.getJSONObject("binding")
        val owner = response.getJSONObject("owner")
        check(owner.getString("account_public_key") == expected.getString("account_public_key") &&
            owner.getLong("account_generation") == expectedOwner.getLong("account_generation") &&
            owner.getString("provider_generation") == expectedOwner.getString("provider_generation") &&
            owner.getString("session_id") == expected.getString("session_id") &&
            owner.getString("operation_namespace") == expected.getJSONObject("operation").getString("namespace") &&
            owner.getLong("operation_sequence") == expected.getJSONObject("operation").getLong("sequence")) {
            "Native VPN operation owner changed"
        }
    }
    /** true = copied into owned bounded queue, not peer delivery; false = no admission. */
    fun send(packets: List<ByteArray>): Boolean {
        active()
        val response = JSONObject(native.send(knownHandle(), VpnPacketBatch.encode(packets)))
        verifyOwner(response)
        return response.getBoolean("queued")
    }
    fun poll(maxPackets: Int = 16, timeoutMillis: Int = 20): List<ByteArray> {
        active(); require(maxPackets in 1..16 && timeoutMillis in 0..100)
        return VpnPacketBatch.decode(native.poll(knownHandle(), maxPackets, timeoutMillis), maxPackets)
    }
    fun status(): VpnPacketStatus { active(); return retirementStatus ?: parseStatus(native.status(knownHandle())) }
    fun stopAndAwait(timeoutMillis: Int): VpnPacketStatus {
        active(); require(timeoutMillis in 0..5000)
        return parseStatus(native.retire(expectedOwner.toString(), timeoutMillis)).also { retirementStatus = it }
    }
    private fun parseStatus(raw: String): VpnPacketStatus {
        val response = JSONObject(raw); verifyOwner(response)
        if (!response.isNull("handle") && response.has("handle")) {
            val returned = response.getString("handle")
            check(returned.matches(Regex("[0-9a-f]{32}")) && (handle == null || handle == returned))
            handle = returned
        }
        return VpnPacketStatus(response.getBoolean("stopping"), response.getBoolean("joined"),
            response.getBoolean("queues_closed"), response.getBoolean("provider_lane_closed"),
            if (response.isNull("failure")) null else response.getString("failure"))
    }
    /** Caller retains returned status/failure and still retires the original Provider session. */
    fun release() {
        active()
        val status = retirementStatus
        check(status != null && status.joined && status.queuesClosed) { "Native VPN binding retirement is pending" }
        val response = JSONObject(native.release(expectedOwner.toString())); verifyOwner(response)
        check(response.getBoolean("released")) { "Native VPN owner is still retained" }
        released.set(true)
    }
}
