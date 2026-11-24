package com.smallthingz.centeral

import android.app.Application
import android.os.Looper
import com.smallthingz.centeral.network.MeshVpnEnrollment
import com.smallthingz.centeral.network.SubnetVpnEnrollment
import com.smallthingz.centeral.network.SubnetPacketExpectation
import com.smallthingz.centeral.network.VpnOwner
import org.json.JSONArray
import org.json.JSONObject

/** A retained UI command identity, separate from the durable core session operation. */
internal data class MeshUiIntent(val sequence: Long, val action: String)
internal data class MeshDeviceUi(val id: String, val name: String, val platform: String = "")
internal data class MeshReviewUi(val token: String, val devices: List<MeshDeviceUi>, val stops: List<MeshDeviceUi>)
internal data class MeshPeerUi(val device: String, val phase: String, val error: String?)

internal fun meshDeviceIds(devices: List<MeshDeviceUi>): List<String> = devices.map { it.id }.also { ids ->
    require(ids.size in 1..32 && ids.all { it.matches(Regex("[0-9a-f]{64}")) } && ids == ids.distinct().sorted())
}
internal fun meshReview(value: JSONObject, selected: List<MeshDeviceUi>, known: List<MeshDeviceUi>): MeshReviewUi {
    val ids = meshDeviceIds(selected)
    val echoed = value.getJSONArray("devices")
    require((0 until echoed.length()).map(echoed::getString) == ids) { "The reviewed device selection changed" }
    val stops = value.getJSONArray("stops_devices")
    require(stops.length() <= 32)
    val stopped = (0 until stops.length()).map(stops::getString)
    require(stopped == stopped.distinct().sorted() && stopped.all { it.matches(Regex("[0-9a-f]{64}")) })
    return MeshReviewUi(value.getString("review"), selected.toList(), stopped.map { id ->
        known.singleOrNull { it.id == id } ?: MeshDeviceUi(id, "Device unavailable")
    })
}
internal fun meshPeerObservations(value: JSONObject, selected: List<MeshDeviceUi>): List<MeshPeerUi> {
    require(!value.getBoolean("observations_atomic") && !value.getBoolean("native_ready"))
    val rows = value.getJSONArray("devices")
    require(rows.length() == selected.size)
    val observed = (0 until rows.length()).map { index ->
        val row = rows.getJSONObject(index)
        require(!row.getBoolean("native_ready"))
        MeshPeerUi(row.getString("device"), row.getString("phase"),
            row.optString("error").takeUnless { it.isBlank() || it == "null" })
    }
    require(observed.map { it.device } == meshDeviceIds(selected)) { "The observed device selection changed" }
    return observed
}

/** Used only on the model's one retained executor. An unknown JNI reply keeps
 * its exact intent; it cannot silently allocate a replacement sequence. */
internal class DeviceMeshControl private constructor(
    private val application: Application,
    val accountBinding: BuiltInTunnelBinding,
    val owner: VpnOwner,
    private val ownerJson: String,
    private var sequence: Long,
    private var foreignPending: Boolean,
) {
    companion object {
        fun open(application: Application, binding: BuiltInTunnelBinding): DeviceMeshControl {
            check(Looper.myLooper() != Looper.getMainLooper())
            val accounts = ProcessAccountOperations.get(application)
            val raw = accounts.executeBuiltin(
                eligible = { it.accountGeneration == binding.accountGeneration && it.operation == null &&
                    it.dashboard.operation == null && it.identity?.let { identity -> identity.authenticated && identity.publicId.equals(binding.accountId, true) } == true },
                action = { RustBridge.nativeRequestForAccount("com.centeral.device-mesh", "{\"operation\":\"get_identity\"}", binding.accountId) },
            )
            val identity = JSONObject(raw)
            check(identity.getString("result") == "identity" && identity.getJSONObject("data").getString("public_key").equals(binding.accountId, true))
            val generation = identity.getString("provider_generation")
            val summary = JSONObject(RustBridge.nativeDeviceMeshOpen(JSONObject().put("account", binding.accountId.lowercase())
                .put("provider_generation", generation).toString()))
            val owner = summary.getJSONObject("binding")
            check(owner.getString("account").equals(binding.accountId, true) && owner.getString("provider_generation") == generation)
            require(owner.getString("owner").matches(Regex("[0-9a-f]{32}")))
            return DeviceMeshControl(application, binding, VpnOwner(binding.accountId, binding.accountGeneration, generation),
                owner.toString(), summary.getLong("sequence"), !summary.isNull("pending_sequence"))
        }
    }
    var closedConfirmed: Boolean = false; private set
    private var pending: MeshUiIntent? = null
    val hasPending: Boolean get() = pending != null || foreignPending
    fun current(): Boolean {
        val value = ProcessAccountOperations.get(application).snapshot()
        return value.accountGeneration == accountBinding.accountGeneration && value.operation == null && value.dashboard.operation == null &&
            value.identity?.let { it.authenticated && it.publicId.equals(accountBinding.accountId, true) } == true
    }
    private fun next(action: JSONObject): MeshUiIntent {
        check(current()) { "The original account changed. Finish its connection cleanup first." }
        check(!foreignPending) { "An earlier device operation is unresolved. Reconcile or stop the original owner first." }
        val encoded = action.toString()
        pending?.let { check(it.action == encoded) { "The original device command is still pending" }; return it }
        check(sequence in 0 until Long.MAX_VALUE)
        return MeshUiIntent(sequence + 1, encoded).also { pending = it }
    }
    private fun validateBinding(value: JSONObject) {
        val expected = JSONObject(ownerJson)
        val actual = value.getJSONObject("binding")
        for (key in listOf("account", "provider_generation", "owner")) check(actual.getString(key) == expected.getString(key)) {
            "The original device connection owner changed"
        }
    }
    private fun receipt(value: JSONObject): JSONObject? {
        validateBinding(value)
        val intent = checkNotNull(pending) { "No original command is being awaited" }
        check(value.getLong("sequence") == intent.sequence) { "The original command receipt changed; cleanup is required" }
        if (value.optBoolean("pending")) return null
        val ok = value.getBoolean("ok")
        sequence = intent.sequence; pending = null
        check(ok) { value.optString("error", "The device operation failed") }
        return value.getJSONObject("value")
    }
    fun command(action: JSONObject): JSONObject? {
        check(Looper.myLooper() != Looper.getMainLooper())
        val intent = next(action)
        val request = JSONObject().put("binding", JSONObject(ownerJson)).put("sequence", intent.sequence)
            .put("action", JSONObject(intent.action))
        // An exception preserves pending. Only a matching terminal receipt advances it.
        return receipt(JSONObject(RustBridge.nativeDeviceMeshInvoke(request.toString())))
    }
    fun reconcile(): JSONObject? {
        check(Looper.myLooper() != Looper.getMainLooper())
        val value = JSONObject(RustBridge.nativeDeviceMeshReconcile(ownerJson))
        validateBinding(value)
        if (value.optBoolean("closed") && value.optBoolean("cleanup_complete")) {
            closedConfirmed = true; pending = null; foreignPending = false
            return value
        }
        if (pending != null) {
            if (value.has("ok") || value.optBoolean("pending")) return receipt(value)
            val last = value.optJSONObject("last_receipt")
            if (last != null && last.getLong("sequence") == pending!!.sequence) return receipt(last)
            error("Original command outcome is unresolved; stop and reconcile its cleanup")
        }
        if (value.optBoolean("pending")) { foreignPending = true; return null }
        if (value.has("ok")) {
            sequence = value.getLong("sequence"); foreignPending = false
            // A command restored from another UI owner is not fresh authorization.
            return null
        }
        foreignPending = !value.isNull("pending_sequence")
        if (!foreignPending) sequence = value.getLong("sequence")
        return null
    }
    fun review(devices: List<MeshDeviceUi>, known: List<MeshDeviceUi>): MeshReviewUi? {
        val value = command(JSONObject().put("command", "review_set").put("devices", JSONArray(meshDeviceIds(devices)))) ?: return null
        return meshReview(value, devices, known)
    }
    fun confirm(review: MeshReviewUi): JSONObject? = command(JSONObject().put("command", "confirm_set")
        .put("review", review.token).put("devices", JSONArray(meshDeviceIds(review.devices)))
        .put("stops_devices", JSONArray(review.stops.map { it.id })))
    fun cancel(review: MeshReviewUi): JSONObject? = command(JSONObject().put("command", "cancel_review").put("review", review.token))
    fun snapshots(devices: List<MeshDeviceUi>): JSONObject? = command(JSONObject().put("command", "snapshots")
        .put("devices", JSONArray(meshDeviceIds(devices))))
    fun enrollment(devices: List<String>): MeshVpnEnrollment {
        check(pending == null) { "Finish the original command before requesting Android routing" }
        val intent = next(JSONObject().put("command", "packet_open").put("devices", JSONArray(devices)))
        return MeshVpnEnrollment(owner, JSONObject(ownerJson), intent.sequence, devices)
    }
    fun requestStop() { RustBridge.nativeDeviceMeshRequestStop(ownerJson) }
    fun subnetEnrollment(connection: String, expected: SubnetPacketExpectation): SubnetVpnEnrollment {
        check(pending == null && !foreignPending) { "Finish the original command before requesting Android routing" }
        val intent = next(JSONObject().put("command", "subnet_packet_open").put("connection", connection))
        return SubnetVpnEnrollment(owner, JSONObject(ownerJson), intent.sequence, connection, expected)
    }
    fun cancelSubnet(review: SubnetReviewUi): JSONObject? = command(JSONObject()
        .put("command", "cancel_review").put("review", review.token))
    /** Caller must first join the exact VpnRun mesh writer for this owner. */
    fun cleanupAfterWriterJoined(): Long {
        val receipt = JSONObject(RustBridge.nativeMeshPacketCleanup(ownerJson))
        check(receipt.getBoolean("cleanup_complete") && receipt.getBoolean("writer_joined"))
        pending = null; foreignPending = false
        reconcile()
        return receipt.getLong("unknown_delivery")
    }
}
