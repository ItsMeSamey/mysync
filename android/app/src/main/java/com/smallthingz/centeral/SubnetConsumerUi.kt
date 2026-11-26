package com.smallthingz.centeral

import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.network.SubnetPacketExpectation
import com.smallthingz.centeral.network.SubnetRoutePrefix
import com.smallthingz.centeral.network.VpnStatus
import org.json.JSONObject
import smallthingz.ui.text.NativeTypographyRole.*

internal data class SubnetReviewUi(val token: String, val kind: String, val device: String, val data: String) {
    fun value() = JSONObject(data)
    fun expectation(account: String): SubnetPacketExpectation {
        check(kind == "subnet_connect")
        val value = value(); require(value.getString("account") == account.lowercase())
        return SubnetPacketExpectation(value.getString("account"), value.getString("local_device"), device,
            value.getString("provider_instance"), value.getString("prefix"), value.getLong("grant_revision"),
            value.getLong("publication_revision"), value.getLong("expires_at_ms"))
    }
    companion object {
        fun parse(value: JSONObject, device: String): SubnetReviewUi {
            require(!value.getBoolean("native_ready") && value.getString("device") == device)
            val kind = value.getString("kind")
            require(kind in setOf("subnet_setup", "subnet_addresses", "subnet_prefix", "subnet_connect"))
            val token = value.getString("review"); require(token.matches(Regex("[0-9a-f]{32}")))
            if (kind in setOf("subnet_prefix", "subnet_connect")) require(SubnetRoutePrefix.parse(value.getString("prefix")).bits > 0)
            return SubnetReviewUi(token, kind, device, value.toString())
        }
    }
}
internal data class SubnetConnectionUi(val id: String, val device: String, val prefix: String, val phase: String,
    val grantRevision: Long, val publicationRevision: Long, val expiresAtMillis: Long,
    val wholeJoined: Boolean, val confirmationUncertain: Boolean, val error: String?) {
    companion object {
        fun parse(value: JSONObject, device: String): SubnetConnectionUi {
            require(!value.getBoolean("native_ready") && value.getString("device") == device)
            val id = value.getString("connection"); require(id.matches(Regex("[0-9a-f]{32}")))
            val prefix = value.getString("prefix"); require(SubnetRoutePrefix.parse(prefix).bits > 0)
            val phase = value.getString("phase")
            require(phase in setOf("waiting_session", "negotiating", "awaiting_consent", "enabled_receipt", "stopping", "cleanup_pending", "closed"))
            val grant = value.getLong("grant_revision"); val publication = value.getLong("publication_revision"); val expiry = value.getLong("expires_at_ms")
            require(grant > 0 && publication > 0 && expiry > 0)
            fun error(key: String) = value.optString(key).takeUnless { it.isBlank() || it == "null" }
            return SubnetConnectionUi(id, device, prefix, phase, grant, publication, expiry,
                value.getBoolean("whole_joined"), value.getBoolean("confirmation_uncertain"), error("cleanup_error") ?: error("operation_error"))
        }
    }
}
internal data class SubnetGrantUi(val revision: Long, val prefix: String, val expiresAtMillis: Long, val revoked: Boolean)
internal data class SubnetStatusUi(val setup: String, val checkpoint: Long?, val addresses: String?,
    val prefixes: List<String>, val grants: List<SubnetGrantUi>, val connection: SubnetConnectionUi?, val error: String?) {
    companion object {
        fun parse(value: JSONObject, device: String): SubnetStatusUi {
            require(!value.getBoolean("native_ready") && value.getString("device") == device)
            val setup = value.getString("setup_phase"); require(setup in setOf("unavailable", "not_configured", "configured", "recovery_required"))
            val checkpoint = if (value.isNull("checkpoint_revision")) null else value.getLong("checkpoint_revision").also { require(it > 0) }
            val advertisements = value.getJSONArray("advertisements"); require(advertisements.length() <= 256)
            val prefixes = mutableListOf<String>()
            for (i in 0 until advertisements.length()) {
                val row = advertisements.getJSONObject(i)
                if (!row.getBoolean("withdrawn")) {
                    val list = row.getJSONArray("prefixes"); require(list.length() <= 256)
                    for (j in 0 until list.length()) prefixes += list.getString(j).also { require(SubnetRoutePrefix.parse(it).bits > 0) }
                }
            }
            require(prefixes.size <= 256)
            val grants = value.getJSONArray("grants"); require(grants.length() <= 256)
            val parsed = List(grants.length()) { i ->
                val row = grants.getJSONObject(i); val prefix = row.getString("prefix")
                require(SubnetRoutePrefix.parse(prefix).bits > 0)
                SubnetGrantUi(row.getLong("revision").also { require(it > 0) }, prefix,
                    row.getLong("expires_at_ms").also { require(it > 0) }, row.getBoolean("revoked"))
            }
            require(parsed.map { it.revision }.distinct().size == parsed.size)
            return SubnetStatusUi(setup, checkpoint, value.optJSONObject("addresses")?.toString(), prefixes.distinct(), parsed,
                value.optJSONObject("connection")?.let { SubnetConnectionUi.parse(it, device) },
                value.optString("error").takeUnless { it.isBlank() || it == "null" })
        }
    }
}
internal data class SubnetUiState(val device: MeshDeviceUi, val status: SubnetStatusUi? = null,
    val review: SubnetReviewUi? = null, val expectation: SubnetPacketExpectation? = null,
    val connection: SubnetConnectionUi? = null, val selectedGrant: Long? = null)


internal fun NetworkRows.subnetConsumerCard(model: DeviceMeshModel, state: DeviceMeshUiState, native: VpnStatus?) {
    val subnet = state.subnet ?: return
    val status = subnet.status
    val connection = subnet.connection
    val editable = state.binding != null && !state.busy && !state.selectionLocked && !state.cleanupRequired &&
        state.review == null && subnet.review == null && state.consent == null && connection?.wholeJoined != false &&
        state.phase !in setOf("closed", "pending")
    section("subnet-card", card = true) {
        text("Network access", TITLE_MEDIUM)
        text(subnet.device.name, TITLE_SMALL)
        selectable(subnet.device.id)
        text("Experimental IPv4 network access. This device does not share a network. Each prefix needs review; Internet routing and DNS stay unchanged.")
        connection?.let {
            text(it.prefix, TITLE_SMALL)
            text(when {
                native is VpnStatus.SubnetConnected && native.prefix == it.prefix -> "Approved network route active"
                native is VpnStatus.CleanupPending -> "Cleanup needs attention"
                native is VpnStatus.Failed -> "Network access stopped"
                it.wholeJoined -> "Original connection closed"
                state.consent != null -> "Android authorization needed"
                it.confirmationUncertain -> "Original confirmation needs reconciliation"
                it.phase == "awaiting_consent" -> "Original connection prepared"
                it.phase == "enabled_receipt" -> "Original route owner retained"
                it.phase in setOf("stopping", "cleanup_pending") -> "Cleanup needs attention"
                else -> "Waiting for the approved device"
            }, live = true)
            it.error?.let { error(it) }
        }
        if (native is VpnStatus.Failed) error(native.reason)
        if (native is VpnStatus.CleanupPending) error(native.reason)
        status?.error?.let { error(it) }
        state.error?.let { error(it) }
        button(if (state.phase == "closed") "Review networks again" else "Refresh network access",
            !state.busy && state.consent == null && subnet.review == null, key = "refresh-subnet") {
            if (state.phase == "closed") model.openSubnet(subnet.device.id) else model.refresh()
        }
        if (connection?.wholeJoined == false || state.cleanupRequired || state.selectionLocked || status?.setup == "recovery_required")
            button("Stop and finish cleanup", !state.busy, action = model::stop)
        if (editable && status?.setup == "not_configured")
            button("Review setup", tier = CenteralButtonTier.FILLED) { model.subnetReview("subnet_review_setup") }
        if (editable && status?.setup == "configured")
            button("Review addresses") { model.subnetReview("subnet_review_addresses") }
        if (status?.setup == "configured" && status.prefixes.isEmpty())
            text("No network prefixes are currently published by this device.")
        status?.prefixes?.forEach { prefix ->
            section("prefix:" + prefix) {
                text(prefix, BODY_MEDIUM)
                button("Review prefix", editable, CenteralButtonTier.TEXT) { model.subnetReview("subnet_review_prefix", prefix) }
            }
        }
        status?.grants?.forEach { grant ->
            section("grant:" + grant.revision) {
                text(grant.prefix + " - " + if (grant.revoked) "revoked" else "saved allowance")
                hint("A fresh review checks expiry and the current publication before connecting.")
                button(if (subnet.selectedGrant == grant.revision) "Selected prefix" else "Select prefix",
                    editable && !grant.revoked && status.checkpoint != null, CenteralButtonTier.TEXT, key = "select-prefix") {
                    model.subnetSelect(grant.revision)
                }
                if (subnet.selectedGrant == grant.revision)
                    button("Review connection", editable && !grant.revoked, CenteralButtonTier.FILLED) {
                        model.subnetReviewConnect(grant.revision)
                    }
            }
        }
    }
}

internal fun bindSubnetReviewDialog(
    sheet: NetworkSheet,
    review: SubnetReviewUi,
    busy: Boolean,
    onCancel: () -> Unit,
    onConfirm: () -> Unit,
) {
    val value = review.value()
    val title = when (review.kind) {
        "subnet_setup" -> "Set up network access"
        "subnet_addresses" -> "Assign device addresses"
        "subnet_prefix" -> "Allow this network prefix"
        else -> "Connect to this network"
    }
    sheet.bind(review.token, title, !busy, onCancel, content = {
        text("Device ID", LABEL_SMALL)
        selectable(review.device)
        when (review.kind) {
            "subnet_setup" -> {
                if (value.getBoolean("creates_registration")) text("Creates the built-in network application registration.")
                if (value.getBoolean("initializes_mesh_store")) text("Initializes this account's saved device-network settings.")
                text("No route or connection starts with this setup.")
            }
            "subnet_addresses" -> {
                text("This device: " + value.getString("local_address"))
                text("Other device: " + value.getString("peer_address"))
                text("Saves these stable addresses. It does not approve a network prefix or start a connection.")
            }
            else -> {
                text(value.getString("prefix"), TITLE_MEDIUM)
                text("Publication revision " + value.getLong("publication_revision"))
                hint("Expires " + java.text.DateFormat.getDateTimeInstance().format(java.util.Date(value.getLong("expires_at_ms"))))
                if (review.kind == "subnet_prefix") text("Saves an allowance for this exact prefix. Selecting and connecting require separate actions.")
                else {
                    text("Only this approved IPv4 prefix will use the VPN. Internet routing and DNS remain unchanged; other IPv6 traffic bypasses it.")
                    text("Android will ask for VPN authorization if needed. Stop the current VPN role first. This device will not act as a router.")
                    text("Apps still need their own Centeral access permissions.")
                    if (value.getBoolean("creates_packet_registration")) text("Creates the built-in packet application registration for this connection.")
                }
            }
        }
    }, buttons = {
        button("Confirm", !busy, CenteralButtonTier.FILLED, action = onConfirm)
        button("Cancel", !busy, CenteralButtonTier.TEXT, action = onCancel)
    })
}
