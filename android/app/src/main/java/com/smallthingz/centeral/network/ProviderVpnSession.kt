package com.smallthingz.centeral.network

import android.content.Context
import android.os.Looper
import android.os.SystemClock
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.RustBridge
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.atomic.AtomicBoolean

/** Control plane only. After Established, the retained binary lane becomes the sole event reader. */
internal class ProviderVpnSession(context: Context, val owner: VpnOwner, val exit: VpnExit, private val stopped: AtomicBoolean) {
    private val application = context.applicationContext
    private val journal = VpnJournal(application)
    val nonce = VpnWire.nonce()
    var sessionId: String? = null; private set
    var afterEventSequence = 0L; private set
    val operation: VpnOperation get() = checkNotNull(pending?.operation)
    private var pending: VpnPending? = null
    private var sessionOpen = false
    private var configured: VpnNetwork? = null
    private var lastPeerVerification = 0L
    private var readerTransferred = false
    fun ownerCurrent(): Boolean {
        val state = ProcessAccountOperations.get(application).snapshot()
        return state.accountGeneration == owner.accountGeneration && state.identity?.let { it.authenticated && it.publicId.equals(owner.account, true) } == true
    }
    private fun request(value: JSONObject, expected: String, before: () -> Unit = {}, received: (JSONObject) -> Unit = {}): JSONObject {
        check(Looper.myLooper() != Looper.getMainLooper())
        check(!stopped.get() && ownerCurrent()) { "VPN owner changed or stopped" }
        val raw = ProcessAccountOperations.get(application).executeBuiltin(
            eligible = { state -> !stopped.get() && state.accountGeneration == owner.accountGeneration &&
                state.identity?.let { it.authenticated && it.publicId.equals(owner.account, true) } == true },
            action = { before(); RustBridge.nativeRequestForOwner(VpnWire.APP_ID, value.toString(), owner.account, owner.providerGeneration) },
        )
        val reply = JSONObject(raw); received(reply)
        check(reply.optString("provider_generation") == owner.providerGeneration) { "VPN Provider instance changed" }
        check(reply.optString("result") == expected) { "VPN Provider operation failed" }
        return reply
    }
    fun open() {
        check(pending == null && !journal.exists())
        request(op("register_app").put("display_name", "Centeral Network").put("protocols", JSONArray().put(VpnWire.PROTOCOL)), "app")
        val offerExpires = exit.systemDns?.let(::verifySystemDnsOffer)
        pending = journal.allocate(owner, exit, nonce)
        val intent = checkNotNull(pending)
        val reply = request(op("open_session_idempotent").put("operation_id", checkNotNull(intent.operation).json())
            .put("target", target(owner, exit)).put("protocol", VpnWire.PROTOCOL).put("transport", "datagram")
            .put("metadata", exit.metadata(nonce)), "session", before = {
                if (offerExpires != null && SystemClock.elapsedRealtime() >= offerExpires) throw VpnDnsReviewChanged()
                val before = checkNotNull(pending); val dispatched = before.copy(dispatched = true)
                journal.update(before, dispatched); pending = dispatched
                // A slow durable write can consume the lease. Keep the exact operation
                // for the existing retirement barrier if its dispatch fence is already stored.
                if (offerExpires != null && SystemClock.elapsedRealtime() >= offerExpires) throw VpnDnsReviewChanged()
            }, received = { response ->
                if (response.optString("result") == "session" && response.optString("provider_generation") == owner.providerGeneration) {
                    val record = response.getJSONObject("data"); validateSession(record, intent)
                    val before = checkNotNull(pending); val identified = before.copy(sessionId = record.getString("id"))
                    journal.update(before, identified); pending = identified; sessionId = identified.sessionId
                }
            })
        val session = reply.getJSONObject("data"); validateSession(session, intent)
        check(session.optString("status") in setOf("requested", "open")); sessionOpen = session.optString("status") == "open"
    }
    private fun verifySystemDnsOffer(review: VpnSystemDnsReview): Long {
        val observation = op("observe_vpn_host_availability")
            .put("expected_account", owner.account).put("expected_device", review.localDevice)
            .put("account", exit.account).put("device", exit.device)
        val deadline = SystemClock.elapsedRealtime() + 1_000
        do {
            val started = SystemClock.elapsedRealtime()
            val data = request(observation, "vpn_host_availability").optJSONObject("data") ?: throw VpnDnsReviewChanged()
            if (data.opt("generation")?.toString() != review.connectionGeneration) throw VpnDnsReviewChanged()
            val lifetime = data.opt("valid_for_millis")?.toString()?.toLongOrNull() ?: throw VpnDnsReviewChanged()
            if (data.opt("availability") == "Accepting" && lifetime in 1..2_000 && SystemClock.elapsedRealtime() - started < lifetime) {
                val actual = data.optJSONObject("system_dns")?.let(VpnSystemDnsOffer::parse)
                if (actual == review.offer) return started + lifetime
                throw VpnDnsReviewChanged()
            }
            Thread.sleep(50)
        } while (SystemClock.elapsedRealtime() < deadline)
        throw VpnDnsReviewChanged()
    }
    fun verifyPeer() {
        val peer = request(op("get_session_peer").put("session_id", checkNotNull(sessionId)), "session_peer").getJSONObject("data")
        check(peer.getString("session_id") == sessionId && peer.getBoolean("initiated_by_local") &&
            peer.getString("account_public_key").equals(exit.account, true) && peer.getString("device_id") == exit.device)
        exit.systemDns?.let { review ->
            val metrics = request(op("get_connection_metrics"), "connection_metrics").getJSONArray("data")
            require(metrics.length() <= 4_096)
            val matches = (0 until metrics.length()).map(metrics::getJSONObject).filter {
                it.optString("account_public_key").equals(exit.account, true) && it.optString("device_id") == exit.device
            }
            if (matches.singleOrNull()?.opt("generation")?.toString() != review.connectionGeneration) throw VpnDnsReviewChanged()
        }
        lastPeerVerification = System.nanoTime()
    }
    private fun poll(): List<ByteArray> {
        check(!readerTransferred) { "The binary lane owns the event cursor" }
        if (sessionOpen && System.nanoTime() - lastPeerVerification >= 1_000_000_000L) verifyPeer()
        val records = request(op("poll_events").put("after_sequence", afterEventSequence).put("limit", 256), "events").getJSONArray("data")
        require(records.length() <= 256); val packets = ArrayList<ByteArray>()
        for (index in 0 until records.length()) {
            val record = records.getJSONObject(index); val next = record.getLong("sequence"); require(next > afterEventSequence); afterEventSequence = next
            val event = record.getJSONObject("event")
            when (event.optString("type")) {
                "session_requested", "session_changed" -> if (
                    observesVpnSessionOpen(sessionId, event.optString("id")) { event.getString("status") }
                ) sessionOpen = true
                "session_datagram" -> if (event.optString("session_id") == sessionId) {
                    val data = event.getJSONArray("payload"); require(data.length() <= 9008)
                    packets.add(ByteArray(data.length()) { at -> data.getInt(at).also { require(it in 0..255) }.toByte() })
                }
            }
        }
        return packets
    }
    private fun sendControl(bytes: ByteArray, before: () -> Unit = {}) {
        require(bytes.size <= VpnWire.MAX_CONTROL)
        request(op("session_send_datagram").put("session_id", checkNotNull(sessionId))
            .put("payload", JSONArray().also { values -> bytes.forEach { values.put(it.toInt() and 255) } }), "applied", before = before)
    }
    private fun control(bytes: ByteArray): JSONObject? {
        val value = VpnWire.parseControl(bytes) ?: return null
        require(value.getString("nonce") == nonce)
        if (value.getString("kind") == "rejected") error("Exit rejected VPN permission or startup")
        require(value.getString("kind") in setOf("configured", "established")); return value
    }
    private fun network(value: JSONObject): VpnNetwork {
        require(value.keys().asSequence().toSet() == setOf("kind", "nonce", "access", "network"))
        require(value.getString("access") == exit.access.wire); verifyPeer()
        return try {
            VpnNetwork.parse(value.getJSONObject("network"), exit.access, exit.requireIpv6, exit.systemDns?.offer)
        } catch (failure: VpnLeaseFailure) {
            throw failure
        } catch (failure: Exception) {
            if (!exit.requireIpv6) throw failure
            throw VpnLeaseFailure("The exit device sent invalid network settings. Choose another device or ask its owner to check the setup.")
        }
    }
    fun awaitNetwork(): VpnNetwork {
        val started = System.nanoTime()
        val reviewedSystemDns = exit.systemDns != null
        val hello = exit.hello(nonce)
        val network = awaitVpnConfiguration(
            reviewedSystemDns = reviewedSystemDns,
            stopped = stopped::get,
            nowNanos = System::nanoTime,
            startedAtNanos = started,
            pause = { Thread.sleep(20) },
            sessionOpen = { sessionOpen },
            verifyPeer = ::verifyPeer,
            sendHello = { before -> sendControl(hello, before) },
            pollConfiguration = { helloDispatched ->
                var offered: VpnNetwork? = null
                for (bytes in poll()) {
                    val value = control(bytes) ?: continue
                    if (value.getString("kind") == "configured") {
                        check(sessionOpen && (!reviewedSystemDns || helloDispatched))
                        val candidate = network(value)
                        if (!reviewedSystemDns) {
                            offered = candidate
                            break
                        }
                        check(offered == null || offered == candidate)
                        offered = candidate
                    } else if (reviewedSystemDns) error("VPN readiness arrived before configuration")
                }
                offered
            },
        )
        configured = network
        return network
    }
    fun awaitEstablished() {
        checkNotNull(configured); val deadline = System.nanoTime() + 20_000_000_000L; var sent = 0L
        while (!stopped.get() && System.nanoTime() < deadline) {
            if (System.nanoTime() - sent >= 300_000_000L) { verifyPeer(); sendControl(VpnWire.control("ready", nonce)); sent = System.nanoTime() }
            var established = false
            for (bytes in poll()) { val value = control(bytes) ?: continue
                when (value.getString("kind")) {
                    "configured" -> require(network(value) == configured)
                    "established" -> {
                        require(value.keys().asSequence().toSet() == setOf("kind", "nonce")); verifyPeer()
                        if (exit.systemDns == null) return
                        check(sent != 0L); established = true
                    }
                }
            }
            if (established) return
            Thread.sleep(20)
        }
        error("Exit did not acknowledge VPN readiness")
    }
    /** Call only once after Established, just before native attach; never resume Kotlin polling. */
    fun transferEventReader() { check(!readerTransferred && configured != null && sessionOpen); verifyPeer(); readerTransferred = true }
    fun close(): Boolean {
        val saved = journal.load() ?: return true
        if (saved.owner != owner || saved.exit != exit || saved.nonce != nonce) return false
        return cleanup(application)
    }

    companion object {
        private fun op(name: String) = JSONObject().put("operation", name)
        private fun target(owner: VpnOwner, exit: VpnExit) = if (owner.account.equals(exit.account, true))
            JSONObject().put("type", "device").put("device_id", exit.device) else
            JSONObject().put("type", "account_device").put("public_key", exit.account).put("device_id", exit.device)
        private fun validateSession(record: JSONObject, pending: VpnPending) {
            require(record.getString("id").isNotBlank() && record.getString("owner_app") == VpnWire.APP_ID &&
                record.getString("protocol") == VpnWire.PROTOCOL && record.getString("transport") == "datagram" &&
                record.getJSONObject("target").sameJson(target(pending.owner, pending.exit)) &&
                record.getJSONObject("metadata").optString("vpn_nonce") == pending.nonce)
            if (pending.exit.systemDns != null) require(record.getJSONObject("metadata").sameJson(pending.exit.metadata(pending.nonce)))
        }
        private fun owned(pending: VpnPending, value: JSONObject): JSONObject {
            val reply = JSONObject(RustBridge.nativeRequestForOwner(VpnWire.APP_ID, value.toString(), pending.owner.account, pending.owner.providerGeneration))
            check(reply.optString("provider_generation") == pending.owner.providerGeneration); return reply
        }
        /** Never repeats Open. A null GetOperation is not closure: retirement is the late-open barrier. */
        fun cleanup(context: Context): Boolean {
            check(Looper.myLooper() != Looper.getMainLooper())
            val journal = VpnJournal(context); var pending = journal.load() ?: return true
            if (!pending.dispatched) { journal.retire(pending, false); return true }
            return runCatching {
                RustBridge.initialize(context.applicationContext)
                val operation = pending.operation
                var alreadyRetired = false
                val session = if (operation == null) { if (pending.sessionId == null) recoverLegacy(pending) else null } else {
                    val reply = owned(pending, op("get_session_operation").put("operation_id", operation.json()))
                    when (reply.optString("result")) {
                        "session_operation" -> reply.optJSONObject("data")?.also { validateSession(it, pending) }
                        "error" -> { check(reply.getJSONObject("data").optString("code") == "operation_retired"); alreadyRetired = true; null }
                        else -> error("Original operation lookup failed")
                    }
                }
                val id = session?.getString("id") ?: pending.sessionId
                if (id != null && !alreadyRetired) {
                    check(pending.sessionId == null || pending.sessionId == id)
                    if (operation != null && pending.sessionId == null) {
                        val identified = pending.copy(sessionId = id); journal.update(pending, identified); pending = identified
                    }
                    val closed = owned(pending, op("close_session").put("session_id", id)); check(closed.optString("result") == "applied")
                } else check(operation != null) { "Legacy open remains unresolved" }
                if (operation != null) {
                    val retired = owned(pending, op("retire_session_operations_through").put("namespace", operation.namespace).put("through", operation.sequence))
                    check(retired.optString("result") == "applied")
                }
                journal.retire(pending, true); true
            }.getOrDefault(false)
        }
        private fun recoverLegacy(pending: VpnPending): JSONObject? {
            var cursor = 0L; val found = linkedMapOf<String, JSONObject>()
            repeat(32) {
                val reply = owned(pending, op("poll_events").put("after_sequence", cursor).put("limit", 256))
                check(reply.optString("result") == "events"); val events = reply.getJSONArray("data"); require(events.length() <= 256)
                for (index in 0 until events.length()) { val item = events.getJSONObject(index); val next = item.getLong("sequence"); require(next > cursor); cursor = next
                    val event = item.getJSONObject("event")
                    if (event.optString("type") !in setOf("session_requested", "session_changed") || event.optString("owner_app") != VpnWire.APP_ID ||
                        event.optJSONObject("metadata")?.optString("vpn_nonce") != pending.nonce) continue
                    validateSession(event, pending); found[event.getString("id")] = event
                }
                check(found.size <= 1)
                if (events.length() == 0) return found.values.singleOrNull()
            }
            return null
        }
    }
}
