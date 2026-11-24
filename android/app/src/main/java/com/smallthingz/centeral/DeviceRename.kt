package com.smallthingz.centeral

import org.json.JSONObject

internal data class DeviceRenameTarget(val accountId: String, val deviceId: String, val name: String)

internal fun JSONObject.activeDeviceRenameTarget(accountId: String, deviceId: String): DeviceRenameTarget? {
    if (accountId.isBlank() || deviceId.isBlank() ||
        !optString("local_public_key").equals(accountId, ignoreCase = true)) return null
    val devices = optJSONArray("devices") ?: return null
    val device = (0 until devices.length()).mapNotNull { devices.optJSONObject(it) }
        .singleOrNull { it.opt("id") == deviceId }
        ?.takeIf { it.opt("revoked") == false } ?: return null
    return DeviceRenameTarget(accountId, deviceId, (device.opt("name") as? String).orEmpty())
}

// Rust str::trim uses Unicode White_Space, which differs from Char.isWhitespace().
internal fun normalizedDeviceName(draft: String): String = draft.trim {
    it in '\u0009'..'\u000d' || it == ' ' || it == '\u0085' || it == '\u00a0' ||
        it == '\u1680' || it in '\u2000'..'\u200a' || it in '\u2028'..'\u2029' ||
        it == '\u202f' || it == '\u205f' || it == '\u3000'
}

internal fun deviceNameError(name: String): String? = when {
    name.isEmpty() -> "Enter a device name."
    name.toByteArray(Charsets.UTF_8).size > 256 -> "Use 256 bytes or fewer for the device name."
    else -> null
}

internal sealed interface DeviceRenameOutcome {
    data object Applied : DeviceRenameOutcome
    data class Rejected(val message: String) : DeviceRenameOutcome
    data object Unknown : DeviceRenameOutcome
}

internal fun renameLinkedDevice(
    target: DeviceRenameTarget,
    draft: String,
    readInventory: () -> JSONObject,
    requestForAccount: (request: String, accountId: String) -> String,
): DeviceRenameOutcome {
    val name = normalizedDeviceName(draft)
    deviceNameError(name)?.let { return DeviceRenameOutcome.Rejected(it) }
    val current = try {
        readInventory().activeDeviceRenameTarget(target.accountId, target.deviceId)
    } catch (_: Exception) {
        return DeviceRenameOutcome.Rejected("Could not check this device. Refresh Devices and try again.")
    }
    if (current == null) return DeviceRenameOutcome.Rejected("This device is no longer linked to the selected account.")
    if (current.name == name) return DeviceRenameOutcome.Applied
    if (current.name != target.name) {
        return DeviceRenameOutcome.Rejected("The device name changed. Reopen Details to see the current name.")
    }
    val request = JSONObject().apply {
        put("operation", "rename_device")
        put("device_id", target.deviceId)
        put("name", name)
    }
    return try {
        val response = JSONObject(requestForAccount(request.toString(), target.accountId))
        when (response.optString("result")) {
            "applied" -> DeviceRenameOutcome.Applied
            "error" -> DeviceRenameOutcome.Rejected(
                response.optJSONObject("data")?.optString("message").orEmpty()
                    .ifBlank { "Centeral rejected the device name." },
            )
            else -> DeviceRenameOutcome.Unknown
        }
    } catch (_: Exception) {
        DeviceRenameOutcome.Unknown
    }
}
