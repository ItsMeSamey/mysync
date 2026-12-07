package com.smallthingz.centeral.network

import android.content.Context
import android.os.Looper
import android.os.SystemClock
import com.smallthingz.centeral.ProcessAccountOperations
import com.smallthingz.centeral.RustBridge
import org.json.JSONArray
import org.json.JSONObject

/** Ordinary Provider session control. Transport acceptance never creates an incoming VPN grant. */
internal class ProviderAndroidExitOffer(
    context: Context,
    private val owner: VpnOwner,
    private val device: String,
    private val eligible: () -> Boolean,
) {
    data class Request(val sessionId: String, val account: String, val device: String)
    private val application = context.applicationContext
    private var cursor = 0L
    private val offered = linkedMapOf<String, Request>()
    private var opened: Request? = null
    private var openedAt = 0L

    private fun request(command: JSONObject, cleanup: Boolean = false): JSONObject {
        check(Looper.myLooper() != Looper.getMainLooper())
        fun exact() = RustBridge.nativeRequestForOwner(VpnWire.APP_ID, command.toString(), owner.account, owner.providerGeneration)
        val raw = if (cleanup) exact() else ProcessAccountOperations.get(application).executeBuiltin(
            eligible = { state -> eligible() && state.accountGeneration == owner.accountGeneration &&
                state.identity?.let { it.authenticated && it.publicId.equals(owner.account, true) } == true },
            action = ::exact,
        )
        return JSONObject(raw).also { check(it.optString("provider_generation") == owner.providerGeneration) }
    }

    private fun op(name: String) = JSONObject().put("operation", name)
    private fun sessionOp(name: String, id: String) = op(name).put("session_id", id)
    private fun applied(value: JSONObject) { check(value.optString("result") == "applied") }

    fun register() {
        val reply = request(op("register_app").put("display_name", "Centeral Network").put("protocols", JSONArray().put(VpnWire.PROTOCOL)))
        check(reply.optString("result") == "app")
        // Historical events may still be pending, but none is accepted from an event alone.
        // Exact current SDK session+peer is checked immediately before the user-initiated action.
    }

    fun publish(accepting: Boolean, issuedAtMillis: Long) = applied(request(op("set_vpn_host_availability")
        .put("expected_account", owner.account).put("expected_device", device)
        .put("accepting", accepting).put("issued_at_unix_millis", issuedAtMillis), cleanup = !accepting))

    private fun peer(id: String): Request? {
        val result = request(sessionOp("get_session_peer", id))
        if (result.optString("result") != "session_peer") return null
        val value = result.getJSONObject("data")
        if (value.optString("session_id") != id || value.getBoolean("initiated_by_local")) return null
        return Request(id, value.getString("account_public_key"), value.getString("device_id"))
    }

    private fun pending(value: JSONObject) = value.optString("owner_app") == VpnWire.APP_ID &&
        value.optString("protocol") == VpnWire.PROTOCOL && value.optString("transport") == "datagram" &&
        value.optString("status") == "requested"

    fun poll(): List<Request> {
        if (opened != null) return emptyList()
        val result = request(op("poll_events").put("after_sequence", cursor).put("limit", 32))
        check(result.optString("result") == "events")
        val rows = result.getJSONArray("data")
        check(rows.length() <= 32)
        for (index in 0 until rows.length()) {
            val row = rows.getJSONObject(index)
            val next = row.getLong("sequence")
            check(next > cursor)
            cursor = next
            val event = row.getJSONObject("event")
            when (event.optString("type")) {
                "session_requested", "session_changed" -> {
                    val id = event.getString("id")
                    if (!pending(event)) offered.remove(id)
                    else if (offered.size < 8 && id != opened?.sessionId) peer(id)?.let { offered[id] = it }
                }
            }
        }
        return offered.values.toList()
    }

    fun acceptTransport(selected: Request) {
        check(opened == null && offered[selected.sessionId] == selected)
        val current = request(sessionOp("get_session", selected.sessionId))
        check(current.optString("result") == "session" && pending(current.getJSONObject("data")))
        check(peer(selected.sessionId) == selected)
        // Preserve the sole accepted-or-unknown request before entering the mutation. No retry.
        opened = selected
        openedAt = SystemClock.elapsedRealtime()
        offered.remove(selected.sessionId)
        applied(request(sessionOp("accept_session", selected.sessionId)))
    }

    fun hasTransport(): Boolean = opened != null

    fun awaitingFirstHello(): Boolean = opened == null || SystemClock.elapsedRealtime() - openedAt < 20_000

    fun owns(peer: JSONObject): Boolean = opened?.let {
        !peer.getBoolean("initiated_by_local") && peer.optString("session_id") == it.sessionId &&
            peer.optString("account_public_key") == it.account && peer.optString("device_id") == it.device
    } == true

    fun closeTransport(): Boolean {
        val previous = opened ?: return true
        val result = request(sessionOp("get_session", previous.sessionId), cleanup = true)
        when (result.optString("result")) {
            "session" -> {
                val session = result.getJSONObject("data")
                check(session.optString("id") == previous.sessionId && session.optString("owner_app") == VpnWire.APP_ID &&
                    session.optString("protocol") == VpnWire.PROTOCOL && session.optString("transport") == "datagram")
                if (session.getString("status") !in setOf("closed", "rejected")) {
                    applied(request(sessionOp("close_session", previous.sessionId), cleanup = true))
                    val readback = request(sessionOp("get_session", previous.sessionId), cleanup = true)
                    if (readback.optString("result") == "session") {
                        val settled = readback.getJSONObject("data")
                        if (settled.optString("id") != previous.sessionId ||
                            settled.optString("status") !in setOf("closed", "rejected")) return false
                    } else if (readback.optJSONObject("data")?.optString("code") != "not_found") return false
                }
            }
            "error" -> check(result.optJSONObject("data")?.optString("code") == "not_found")
            else -> return false
        }
        opened = null
        return true
    }
}
