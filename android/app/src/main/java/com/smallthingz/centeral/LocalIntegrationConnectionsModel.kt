package com.smallthingz.centeral

import org.json.JSONArray
import org.json.JSONObject

/** Exact SDK Target shape. No wildcard and no empty-list-means-all behavior. */
internal data class LocalConnectionTarget(
    val type: String,
    val publicKey: String? = null,
    val deviceId: String? = null,
    val groupId: String? = null,
) {
    init {
        when (type) {
            "account" -> require(publicKey != null && localPermissionHex(publicKey, 64) && deviceId == null && groupId == null)
            "account_device" -> require(publicKey != null && localPermissionHex(publicKey, 64) && deviceId != null && localPermissionHex(deviceId, 64) && groupId == null)
            "device" -> require(deviceId != null && localPermissionHex(deviceId, 64) && publicKey == null && groupId == null)
            "group" -> require(groupId != null && localOpaqueId(groupId) && publicKey == null && deviceId == null)
            else -> error("Unsupported connection target")
        }
    }

    fun json(): JSONObject = JSONObject().put("type", type).apply {
        publicKey?.let { put("public_key", it) }; deviceId?.let { put("device_id", it) }; groupId?.let { put("group_id", it) }
    }

    companion object {
        fun parse(row: JSONObject): LocalConnectionTarget {
            val type = row.get("type") as? String ?: error("Invalid target type")
            val expected = when (type) {
                "account" -> setOf("type", "public_key")
                "account_device" -> setOf("type", "public_key", "device_id")
                "device" -> setOf("type", "device_id")
                "group" -> setOf("type", "group_id")
                else -> error("Unsupported connection target")
            }
            check(row.keys().asSequence().toSet() == expected) { "Unexpected target fields" }
            fun id(key: String): String? = if (key in expected) row.get(key) as? String ?: error("Invalid target identity") else null
            return LocalConnectionTarget(type, id("public_key"), id("device_id"), id("group_id"))
        }
    }
}

internal data class LocalConnectionRule(
    val target: LocalConnectionTarget,
    val protocols: Set<String>,
    val tunnelIds: Set<String>,
    val allowIncoming: Boolean,
    val allowOutgoing: Boolean,
) {
    init {
        require(allowIncoming || allowOutgoing)
        require(protocols.size <= 64 && protocols.all(::localProtocol))
        require(tunnelIds.size <= 64 && tunnelIds.all(::localOpaqueId))
        require(protocols.isNotEmpty() || (allowOutgoing && tunnelIds.isNotEmpty()))
        require(!allowIncoming || protocols.isNotEmpty())
    }
    fun json(): JSONObject = JSONObject().put("target", target.json()).put("protocols", JSONArray(protocols.sorted()))
        .put("tunnel_ids", JSONArray(tunnelIds.sorted())).put("allow_incoming", allowIncoming).put("allow_outgoing", allowOutgoing)
    companion object {
        fun parse(row: JSONObject): LocalConnectionRule {
            require(row.keys().asSequence().toSet() == setOf("target", "protocols", "tunnel_ids", "allow_incoming", "allow_outgoing"))
            return LocalConnectionRule(LocalConnectionTarget.parse(row.getJSONObject("target")), row.getJSONArray("protocols").localStrings(),
                row.getJSONArray("tunnel_ids").localStrings(), row.get("allow_incoming") as? Boolean ?: error("Invalid incoming flag"),
                row.get("allow_outgoing") as? Boolean ?: error("Invalid outgoing flag"))
        }
    }
}

internal data class LocalSavedTunnel(val target: LocalConnectionTarget, val id: String)

internal fun List<LocalConnectionRule>.savedOutgoingTunnels(): Set<LocalSavedTunnel> =
    filter { it.allowOutgoing }.flatMap { rule -> rule.tunnelIds.map { LocalSavedTunnel(rule.target, it) } }.toSet()

internal fun List<LocalConnectionRule>.removeSavedTunnels(tunnels: Set<LocalSavedTunnel>): List<LocalConnectionRule> =
    mapNotNull { rule ->
        if (!rule.allowOutgoing) return@mapNotNull rule
        val retained = rule.tunnelIds.filterNot { LocalSavedTunnel(rule.target, it) in tunnels }.toSet()
        if (retained.isEmpty() && rule.protocols.isEmpty()) null else rule.copy(tunnelIds = retained)
    }.distinct()

internal fun LocalIntegrationGrant.isSavedTunnelReduction(reduced: LocalIntegrationGrant): Boolean {
    if (revoked || reduced.revoked) return false
    val removed = connectionRules.savedOutgoingTunnels() - reduced.connectionRules.savedOutgoingTunnels()
    return removed.isNotEmpty() && copy(revision = reduced.revision,
        connectionRules = connectionRules.removeSavedTunnels(removed)) == reduced
}

internal data class LocalPublicationRule(
    val tunnelId: String,
    val transport: String,
    val host: String,
    val port: Int,
    /** Additional remote accounts/groups. Own linked devices remain implicitly allowed by the service. */
    val allowedTargets: List<LocalConnectionTarget>,
) {
    init {
        require(localOpaqueId(tunnelId) && transport in setOf("tcp", "udp"))
        require(host.isNotBlank() && host.none(Char::isISOControl) && host.toByteArray(Charsets.UTF_8).size <= 255 && port in 1..65535)
        require(allowedTargets.size <= 128 && allowedTargets.distinct().size == allowedTargets.size)
        require(allowedTargets.none { it.type == "device" })
    }
    fun json(): JSONObject = JSONObject().put("tunnel_id", tunnelId).put("transport", transport).put("host", host).put("port", port)
        .put("allowed_targets", JSONArray(allowedTargets.map { it.json() }))
    companion object {
        fun parse(row: JSONObject): LocalPublicationRule {
            require(row.keys().asSequence().toSet() == setOf("tunnel_id", "transport", "host", "port", "allowed_targets"))
            val port = row.get("port")
            require(port is Int || port is Long)
            val number = (port as Number).toLong(); require(number in 1..65535)
            val targets = row.getJSONArray("allowed_targets")
            return LocalPublicationRule(row.get("tunnel_id") as String, row.get("transport") as String, row.get("host") as String, number.toInt(),
                (0 until targets.length()).map { LocalConnectionTarget.parse(targets.getJSONObject(it)) })
        }
    }
}

internal fun localOpaqueId(value: String): Boolean = value.isNotEmpty() && value.toByteArray(Charsets.UTF_8).size <= 1024
internal fun localProtocol(value: String): Boolean = value.isNotEmpty() && value.toByteArray(Charsets.UTF_8).size <= 255 && value.none(Char::isISOControl)
private fun JSONArray.localStrings(): Set<String> = (0 until length()).map { get(it) as? String ?: error("Invalid policy list") }
    .also { require(it.distinct().size == it.size) }.toSet()
