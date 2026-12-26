package com.smallthingz.centeral

import org.json.JSONObject

internal fun isTypedEnrollmentOperation(operation: String): Boolean =
    operation == "enrollment_control_v1" || operation == "owned_record_v1"

private const val CONTROL_PROTOCOL = "centeral.enrollment-control.v1"
private const val RECORD_PROTOCOL = "centeral.owned-record.v1"
private enum class EnrollmentRole { Initiator, Responder }
private fun role(value: String): EnrollmentRole = when (value) {
    "initiator" -> EnrollmentRole.Initiator
    "responder" -> EnrollmentRole.Responder
    else -> error("Unknown enrollment role")
}
private fun JSONObject.exact(vararg fields: String): JSONObject = apply {
    require(keys().asSequence().toSet() == fields.toSet())
}
private fun JSONObject.text(field: String): String = get(field) as? String ?: error("Invalid typed enrollment field")
private fun JSONObject.id(field: String): String = text(field).also { require(localPermissionHex(it, 64)) }
private fun JSONObject.generation(field: String): String = text(field).also { require(localPermissionHex(it, 32)) }
private fun JSONObject.positiveNumber(field: String): Number {
    val value = get(field) as? Number ?: error("Invalid typed enrollment number")
    val approx = value.toDouble()
    require(approx.isFinite() && approx >= 1 && approx % 1.0 == 0.0)
    return value // Native retains exact u64 decoding/range authority.
}
private fun JSONObject.revision(field: String): Long {
    val value = get(field)
    require(value is Int || value is Long)
    return (value as Number).toLong().also { require(it > 0) }
}
private fun JSONObject.flow(): String = text("direction").also {
    require(it == "initiator_sends" || it == "initiator_receives")
}
private fun JSONObject.operationIdentity(): Pair<String, Any> {
    exact("namespace", "sequence")
    return generation("namespace") to positiveNumber("sequence")
}
private data class Admission(val peer: String, val local: String, val role: EnrollmentRole, val revision: Long)
private fun admission(row: JSONObject, principal: LocalPackagePrincipal, account: String): Admission {
    row.exact("account", "local_device", "owner_epoch", "provider_instance", "app_id", "registration_revision",
        "peer_device", "peer_transport_generation", "local_policy_revision", "role")
    require(row.text("account") == account && row.text("app_id") == principal.packageName)
    val epoch = row.text("owner_epoch")
    require(epoch.isEmpty() || localPermissionHex(epoch, 32))
    row.generation("provider_instance")
    row.positiveNumber("peer_transport_generation")
    require(row.text("registration_revision").length in 1..256)
    val local = row.id("local_device")
    val peer = row.id("peer_device")
    require(local != peer)
    return Admission(peer, local, role(row.text("role")), row.revision("local_policy_revision"))
}
private data class Proposal(val initiator: String, val responder: String, val flow: String, val id: String,
    val operation: Pair<String, Any>)
private fun proposal(row: JSONObject, principal: LocalPackagePrincipal): Proposal {
    row.exact("id", "app_id", "initiator_device", "responder_device", "operation", "direction")
    require(row.text("app_id") == principal.packageName)
    val initiator = row.id("initiator_device")
    val responder = row.id("responder_device")
    require(initiator != responder)
    return Proposal(initiator, responder, row.flow(), row.generation("id"), row.getJSONObject("operation").operationIdentity())
}
private fun Proposal.matches(a: Admission): Boolean = when (a.role) {
    EnrollmentRole.Initiator -> initiator == a.local && responder == a.peer
    EnrollmentRole.Responder -> initiator == a.peer && responder == a.local
}
private data class Receipt(val admission: Admission, val proposal: Proposal, val phase: String,
    val localReview: String, val peerReview: String?)
private fun receipt(row: JSONObject, principal: LocalPackagePrincipal, account: String): Receipt {
    row.exact("admission", "proposal", "local_review_revision", "peer_review_revision", "phase")
    val a = admission(row.getJSONObject("admission"), principal, account)
    val p = proposal(row.getJSONObject("proposal"), principal)
    require(p.matches(a))
    val phase = row.text("phase")
    require(phase == "retired" || when (a.role) {
        EnrollmentRole.Initiator -> phase == "offered" || phase == "peer_accepted"
        EnrollmentRole.Responder -> phase == "local_accepted"
    })
    val peerReview = if (row.isNull("peer_review_revision")) null else row.generation("peer_review_revision")
    require(if (a.role == EnrollmentRole.Responder || phase == "offered") peerReview == null
        else phase != "peer_accepted" || peerReview != null)
    return Receipt(a, p, phase, row.generation("local_review_revision"), peerReview)
}

/** A Binder preflight/hint only. Native still rechecks exact original policy,
 * provider/transport generations, row, operation, channel, and queue commit. */
internal data class TypedEnrollmentRoute(val hint: LocalConnectionRule, val scope: LocalIntegrationScope,
    val originalRevision: Long?) {
    fun allowed(grant: LocalIntegrationGrant): Boolean =
        scope in grant.scopes && (originalRevision == null || originalRevision == grant.revision) &&
            grant.connectionRules.any { rule -> rule.target == hint.target && rule.protocols.containsAll(hint.protocols) &&
                (!hint.allowIncoming || rule.allowIncoming) && (!hint.allowOutgoing || rule.allowOutgoing) }
}
private fun route(peer: String, role: EnrollmentRole, records: Boolean, revision: Long? = null): TypedEnrollmentRoute {
    val incoming = role == EnrollmentRole.Responder
    val protocol = if (records) setOf(CONTROL_PROTOCOL, RECORD_PROTOCOL) else setOf(CONTROL_PROTOCOL)
    return TypedEnrollmentRoute(LocalConnectionRule(LocalConnectionTarget("device", deviceId = peer), protocol,
        emptySet(), allowIncoming = incoming, allowOutgoing = !incoming),
        if (incoming) LocalIntegrationScope.PublishServices else LocalIntegrationScope.UseConnections, revision)
}
private fun Admission.route(records: Boolean = false, currentRevision: Boolean = true) =
    route(peer, role, records, if (currentRevision) revision else null)

internal fun typedEnrollmentRoutes(principal: LocalPackagePrincipal, account: String, request: JSONObject): List<TypedEnrollmentRoute> =
    runCatching {
        when (LocalIntegrationPolicy.operation(request)) {
            "enrollment_control_v1" -> controlRoutes(principal, account, request.exact("operation", "control").getJSONObject("control"))
            "owned_record_v1" -> recordRoutes(principal, account, request.exact("operation", "receipt", "action"))
            else -> emptyList()
        }
    }.getOrElse { emptyList() }

private fun controlRoutes(principal: LocalPackagePrincipal, account: String, cmd: JSONObject): List<TypedEnrollmentRoute> {
    val command = cmd.text("command")
    if (command == "capture") {
        cmd.exact("command", "peer_device", "role")
        return listOf(route(cmd.id("peer_device"), role(cmd.text("role")), false))
    }
    if (command == "retire_recovered") {
        val r = cmd.exact("command", "receipt").getJSONObject("receipt").exact("account", "owner_epoch",
            "original_provider_instance", "registration_revision", "original_local_policy_revision", "proposal",
            "local_review_revision", "peer_review_revision", "observed_phase")
        require(r.text("account") == account)
        r.generation("owner_epoch");r.generation("original_provider_instance");r.generation("local_review_revision")
        if (!r.isNull("peer_review_revision")) r.generation("peer_review_revision")
        require(r.text("registration_revision").length in 1..256)
        val p = proposal(r.getJSONObject("proposal"), principal)
        val revision = r.revision("original_local_policy_revision")
        // The dormant receipt intentionally has no role/local device field.
        // A Retired receipt can have either original role; do not invent a
        // review hint. Native still identifies the exact local durable row.
        val outgoing = route(p.responder, EnrollmentRole.Initiator, false, revision)
        val incoming = route(p.initiator, EnrollmentRole.Responder, false, revision)
        return when (r.text("observed_phase")) {
            "offered", "peer_accepted" -> listOf(outgoing)
            "local_accepted" -> listOf(incoming)
            "retired" -> listOf(outgoing, incoming)
            else -> emptyList()
        }
    }
    if (command == "retire") {
        val r = receipt(cmd.exact("command", "receipt").getJSONObject("receipt"), principal, account)
        // Native Retire deliberately identifies the *original* receipt, even
        // after a policy revision change. Binder still requires an active,
        // current same-package authorization to its exact peer and role.
        return listOf(r.admission.route(currentRevision = false))
    }
    val expected = when (command) {
        "prepare_owner", "pending" -> cmd.exact("command", "expected").getJSONObject("expected")
        "offer" -> cmd.exact("command", "expected", "operation", "direction").getJSONObject("expected")
        "accept" -> cmd.exact("command", "expected", "proposal").getJSONObject("expected")
        "status" -> cmd.exact("command", "expected", "id").getJSONObject("expected")
        "recover_operation" -> cmd.exact("command", "original", "operation").getJSONObject("original")
        "lookup_operation" -> cmd.exact("command", "original", "operation", "direction").getJSONObject("original")
        "lookup_review", "recover_review" -> cmd.exact("command", "original", "proposal").getJSONObject("original")
        else -> return emptyList()
    }
    val a = admission(expected, principal, account)
    when (command) {
        "offer", "lookup_operation", "recover_operation" -> {
            require(a.role == EnrollmentRole.Initiator)
            cmd.getJSONObject("operation").operationIdentity()
            if (command != "recover_operation") cmd.flow()
        }
        "pending" -> require(a.role == EnrollmentRole.Responder)
        "status" -> cmd.generation("id")
        "accept", "lookup_review", "recover_review" ->
            require(a.role == EnrollmentRole.Responder && proposal(cmd.getJSONObject("proposal"), principal).matches(a))
    }
    return listOf(a.route())
}

private fun recordRoutes(principal: LocalPackagePrincipal, account: String, request: JSONObject): List<TypedEnrollmentRoute> {
    val r = receipt(request.getJSONObject("receipt"), principal, account)
    val a = r.admission
    val initiator = a.role == EnrollmentRole.Initiator
    require(r.phase == if (initiator) "peer_accepted" else "local_accepted")
    val sender = initiator == (r.proposal.flow == "initiator_sends")
    val action = request.getJSONObject("action")
    when (action.text("action")) {
        "open" -> {
            require(initiator)
            require(action.exact("action", "operation").getJSONObject("operation").operationIdentity().first != r.proposal.operation.first)
        }
        "inspect" -> action.exact("action")
        "accept" -> { require(!initiator); action.exact("action", "channel") }
        "write" -> {
            require(sender); action.exact("action", "channel", "sequence", "sealed").positiveNumber("sequence")
            require(action.getJSONArray("sealed").length() in 1..65536)
        }
        "acknowledge" -> { require(!sender); action.exact("action", "channel", "sequence").positiveNumber("sequence") }
        else -> return emptyList()
    }
    // Only compare typed channel metadata, never inspect or retain sealed
    // record bytes. Native owns u64, opaque revision and full envelope checks.
    if (action.has("channel")) {
        val c = action.getJSONObject("channel").exact("proposal", "initiator_review", "responder_review", "operation")
        require(proposal(c.getJSONObject("proposal"), principal) == r.proposal)
        val initiatingReview = c.generation("initiator_review")
        val responseReview = c.generation("responder_review")
        require((if (initiator) initiatingReview else responseReview) == r.localReview)
        if (initiator) require(responseReview == r.peerReview)
        require(c.getJSONObject("operation").operationIdentity().first != r.proposal.operation.first)
    }
    return listOf(a.route(records = true))
}
