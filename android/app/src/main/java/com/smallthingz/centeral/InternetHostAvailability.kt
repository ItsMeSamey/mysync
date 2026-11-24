package com.smallthingz.centeral

import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnSystemDnsOffer
import com.smallthingz.centeral.network.VpnSystemDnsReview
import org.json.JSONArray
import org.json.JSONObject

/** Advisory only: none of these values grants access or changes Request eligibility. */
internal enum class InternetHostAvailability(val label: String) {
    Unknown("Internet sharing status unavailable"),
    Accepting("Accepting internet access requests"),
    NotAccepting("Not accepting internet access requests right now"),
}

internal data class InternetHostObservation(
    val owner: VpnOwner,
    val device: InternetDevice,
    val connectionGeneration: String,
    val availability: InternetHostAvailability,
    val requestStartedMillis: Long,
    val expiresAtMillis: Long,
    val systemDns: VpnSystemDnsOffer? = null,
) {
    fun current(nowMillis: Long): InternetHostAvailability =
        if (nowMillis >= requestStartedMillis && nowMillis < expiresAtMillis) availability
        else InternetHostAvailability.Unknown

    fun review(localDevice: String?, nowMillis: Long): VpnSystemDnsReview? =
        if (localDevice != null && current(nowMillis) == InternetHostAvailability.Accepting) {
            systemDns?.let { VpnSystemDnsReview(localDevice, connectionGeneration, it) }
        } else null
}

internal object InternetHostAvailabilityWire {
    fun request(choices: InternetChoices, device: InternetDevice): JSONObject? {
        val localDevice = choices.localDevice ?: return null
        if (device !in choices.devices) return null
        return JSONObject().put("operation", "observe_vpn_host_availability")
            .put("expected_account", choices.owner.account).put("expected_device", localDevice)
            .put("account", device.account).put("device", device.device)
    }

    /** The original Provider's current, nonrevoked device; no inferred identity for older peers. */
    fun localDevice(devices: JSONArray): String? = (0 until devices.length()).map(devices::getJSONObject)
        .filter { it.opt("current") == true && it.opt("revoked") == false }
        .singleOrNull()?.let { it.opt("id") as? String }?.takeIf { it.isNotBlank() && it.length <= 256 }

    /** Picker-order intersection of the original own-account choices and a fresh linked-route snapshot. */
    fun sweepScope(choices: InternetChoices, devices: JSONArray, metrics: JSONArray): InternetDeviceSweepScope? {
        if (devices.length() > 4096 || metrics.length() > 4096) return null
        val linked = (0 until devices.length()).map { index ->
            val device = devices.getJSONObject(index)
            InternetSweepLinkedDevice(device.optString("id"), device.opt("current") as? Boolean, device.opt("revoked") as? Boolean)
        }
        val connections = (0 until metrics.length()).map { index ->
            val metric = metrics.getJSONObject(index)
            InternetSweepConnection(metric.optString("account_public_key"), metric.optString("device_id"), generation(metric))
        }
        return internetDeviceSweepScope(choices, linked, connections)
    }

    private fun generation(value: JSONObject): String? = value.opt("generation")?.toString()
        ?.takeIf { it.toULongOrNull()?.let { number -> number > 0uL } == true }

    /** Validate against a later owner-bound connection read. IPC time consumes, never renews, the lease. */
    fun decode(response: JSONObject, metrics: JSONArray, choices: InternetChoices, device: InternetDevice,
        requestStartedMillis: Long, nowMillis: Long): InternetHostObservation? {
        if (response.optString("provider_generation") != choices.owner.providerGeneration ||
            response.optString("result") != "vpn_host_availability" || requestStartedMillis < 0 ||
            nowMillis < requestStartedMillis || metrics.length() > 4096) return null
        val data = response.optJSONObject("data") ?: return null
        val connection = (0 until metrics.length()).map(metrics::getJSONObject).filter {
            it.optString("account_public_key") == device.account && it.optString("device_id") == device.device
        }.singleOrNull() ?: return null
        val observedGeneration = generation(data) ?: return null
        if (generation(connection) != observedGeneration) return null
        val lifetime = data.opt("valid_for_millis")?.toString()?.toLongOrNull() ?: return null
        if (lifetime !in 1..2000 || requestStartedMillis > Long.MAX_VALUE - lifetime) return null
        val expires = requestStartedMillis + lifetime
        if (nowMillis >= expires) return null
        val availability = when (data.optString("availability")) {
            "Accepting" -> InternetHostAvailability.Accepting
            "NotAccepting" -> InternetHostAvailability.NotAccepting
            else -> InternetHostAvailability.Unknown
        }
        val systemDns = if (data.has("system_dns")) {
            if (availability != InternetHostAvailability.Accepting) return null
            val value = data.optJSONObject("system_dns") ?: return null
            runCatching { VpnSystemDnsOffer.parse(value) }.getOrNull() ?: return null
        } else null
        return InternetHostObservation(choices.owner, device, observedGeneration, availability,
            requestStartedMillis, expires, systemDns)
    }
}
