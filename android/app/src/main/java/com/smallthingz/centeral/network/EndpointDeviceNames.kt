package com.smallthingz.centeral.network

/** Display-only counterpart of centeral_sdk::device_names::device_hostname.
 * Formatting never creates a name lease, route or grant. */
internal fun endpointDeviceHostname(account: String, device: String): String? {
    fun identity(prefix: String, hex: String): String? {
        if (!hex.matches(Regex("[0-9a-fA-F]{64}"))) return null
        val alphabet = "abcdefghijklmnopqrstuvwxyz234567"
        var value = 0
        var bits = 0
        val output = StringBuilder(prefix)
        for (index in hex.indices step 2) {
            value = ((value shl 8) or hex.substring(index, index + 2).toInt(16)) and 0xffff
            bits += 8
            while (bits >= 5) { bits -= 5; output.append(alphabet[(value ushr bits) and 31]) }
        }
        if (bits != 0) output.append(alphabet[(value shl (5 - bits)) and 31])
        return output.toString()
    }
    val accountLabel = identity("a-", account) ?: return null
    val deviceLabel = identity("d-", device) ?: return null
    return "$deviceLabel.$accountLabel.centeral.internal"
}
