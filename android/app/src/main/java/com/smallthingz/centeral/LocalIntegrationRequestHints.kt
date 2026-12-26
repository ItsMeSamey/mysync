package com.smallthingz.centeral

import org.json.JSONObject

/** Suggestions only. A denied call never selects or grants a rule; no raw request/payload is retained. */
internal fun localAccessRequest(principal: LocalPackagePrincipal, accountId: String, request: JSONObject): LocalAccessRequest {
    val operation = LocalIntegrationPolicy.operation(request)
    val connection = runCatching {
        val protocolOperations = setOf("send_message", "open_session", "open_session_idempotent")
        val tunnelOperations = setOf("open_tunnel", "open_local_tcp_forward", "open_persistent_tcp_forward", "open_persistent_tcp_forward_operation", "open_persistent_forward_operation", "prepare_controlled_local_forward")
        when (operation) {
            "enrollment_control_v1", "owned_record_v1" -> typedEnrollmentRoutes(principal, accountId, request).singleOrNull()?.hint
            in protocolOperations -> LocalConnectionRule(LocalConnectionTarget.parse(request.getJSONObject("target")),
                setOf(request.get("protocol") as String), emptySet(), allowIncoming = false, allowOutgoing = true)
            in tunnelOperations -> {
                val target = LocalConnectionTarget.parse(request.getJSONObject("target"))
                require(LocalIntegrationPolicy.validForwardTransportTarget(request, target))
                LocalConnectionRule(target, emptySet(), setOf(request.get("tunnel_id") as String),
                    allowIncoming = false, allowOutgoing = true)
            }
            else -> null
        }
    }.getOrNull()
    val publication = runCatching {
        if (operation !in setOf("register_tunnel", "prepare_controlled_tunnel_publication")) null else {
            val port = request.get("port"); require(port is Int || port is Long)
            val number = (port as Number).toLong(); require(number in 1..65535)
            LocalPublicationRule(request.get("id") as String, request.get("transport") as String,
                request.get("host") as String, number.toInt(), emptyList())
        }
    }.getOrNull()
    return LocalAccessRequest(principal, accountId, operation, listOfNotNull(connection), listOfNotNull(publication))
}
