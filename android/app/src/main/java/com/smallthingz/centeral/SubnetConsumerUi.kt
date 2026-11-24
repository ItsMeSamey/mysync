package com.smallthingz.centeral

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import com.smallthingz.centeral.network.SubnetPacketExpectation
import com.smallthingz.centeral.network.SubnetRoutePrefix
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnStatus
import org.json.JSONObject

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

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun SubnetConsumerCard(model: DeviceMeshModel) {
    val state by model.state.collectAsState()
    val vpn by CenteralVpnController.status.collectAsState()
    val subnet = state.subnet ?: return
    val status = subnet.status
    val connection = subnet.connection
    val native = remember(state.owner, vpn) { state.owner?.let(CenteralVpnController::meshOutcome) }
    val editable = state.binding != null && !state.busy && !state.selectionLocked && !state.cleanupRequired &&
        state.review == null && subnet.review == null && state.consent == null && connection?.wholeJoined != false && state.phase !in setOf("closed", "pending")
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text("Network access", style = MaterialTheme.typography.titleMedium)
            Text(subnet.device.name, style = MaterialTheme.typography.titleSmall)
            SelectionContainer { Text(subnet.device.id, style = MaterialTheme.typography.bodySmall) }
            Text("Experimental IPv4 network access. This device does not share a network. Each prefix needs review; Internet routing and DNS stay unchanged.")
            connection?.let {
                Text(it.prefix, style = MaterialTheme.typography.titleSmall)
                Text(when {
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
                })
                it.error?.let { error -> Text(error, color = MaterialTheme.colorScheme.error) }
            }
            if (native is VpnStatus.Failed) Text(native.reason, color = MaterialTheme.colorScheme.error)
            if (native is VpnStatus.CleanupPending) Text(native.reason, color = MaterialTheme.colorScheme.error)
            status?.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            state.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                OutlinedButton(enabled = !state.busy && state.consent == null && subnet.review == null,
                    onClick = { if (state.phase == "closed") model.openSubnet(subnet.device.id) else model.refresh() }) {
                    Text(if (state.phase == "closed") "Review networks again" else "Refresh network access") }
                if (connection?.wholeJoined == false || state.cleanupRequired || state.selectionLocked || status?.setup == "recovery_required")
                    OutlinedButton(enabled = !state.busy, onClick = model::stop) { Text("Stop and finish cleanup") }
                if (editable && status?.setup == "not_configured")
                    Button(onClick = { model.subnetReview("subnet_review_setup") }) { Text("Review setup") }
                if (editable && status?.setup == "configured")
                    OutlinedButton(onClick = { model.subnetReview("subnet_review_addresses") }) { Text("Review addresses") }
            }
            if (status?.setup == "configured" && status.prefixes.isEmpty()) Text("No network prefixes are currently published by this device.")
            status?.prefixes?.forEach { prefix ->
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(prefix, style = MaterialTheme.typography.bodyMedium)
                    TextButton(enabled = editable, onClick = { model.subnetReview("subnet_review_prefix", prefix) }) { Text("Review prefix") }
                }
            }
            status?.grants?.forEach { grant ->
                Column {
                    Text("${grant.prefix} - ${if (grant.revoked) "revoked" else "saved allowance"}")
                    Text("A fresh review checks expiry and the current publication before connecting.", style = MaterialTheme.typography.bodySmall)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        TextButton(enabled = editable && !grant.revoked && subnet.status?.checkpoint != null,
                            onClick = { model.subnetSelect(grant.revision) }) { Text(if (subnet.selectedGrant == grant.revision) "Selected prefix" else "Select prefix") }
                        if (subnet.selectedGrant == grant.revision)
                            Button(enabled = editable && !grant.revoked, onClick = { model.subnetReviewConnect(grant.revision) }) { Text("Review connection") }
                    }
                }
            }
        }
    }
}

@Composable
internal fun SubnetReviewDialog(review: SubnetReviewUi, busy: Boolean, onCancel: () -> Unit, onConfirm: () -> Unit) {
    val value = review.value()
    val title = when (review.kind) {
        "subnet_setup" -> "Set up network access"
        "subnet_addresses" -> "Assign device addresses"
        "subnet_prefix" -> "Allow this network prefix"
        else -> "Connect to this network"
    }
    AlertDialog(onDismissRequest = { if (!busy) onCancel() }, title = { Text(title) }, text = {
        Column(Modifier.heightIn(max = 320.dp).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text("Device ID", style = MaterialTheme.typography.labelSmall)
            SelectionContainer { Text(review.device, style = MaterialTheme.typography.bodySmall) }
            when (review.kind) {
                "subnet_setup" -> {
                    if (value.getBoolean("creates_registration")) Text("Creates the built-in network application registration.")
                    if (value.getBoolean("initializes_mesh_store")) Text("Initializes this account's saved device-network settings.")
                    Text("No route or connection starts with this setup.")
                }
                "subnet_addresses" -> {
                    Text("This device: ${value.getString("local_address")}")
                    Text("Other device: ${value.getString("peer_address")}")
                    Text("Saves these stable addresses. It does not approve a network prefix or start a connection.")
                }
                else -> {
                    Text(value.getString("prefix"), style = MaterialTheme.typography.titleMedium)
                    Text("Publication revision ${value.getLong("publication_revision")}")
                    Text("Expires ${java.text.DateFormat.getDateTimeInstance().format(java.util.Date(value.getLong("expires_at_ms")))}", style = MaterialTheme.typography.bodySmall)
                    if (review.kind == "subnet_prefix") Text("Saves an allowance for this exact prefix. Selecting and connecting require separate actions.")
                    else {
                        Text("Only this approved IPv4 prefix will use the VPN. Internet routing and DNS remain unchanged; other IPv6 traffic bypasses it.")
                        Text("Android will ask for VPN authorization if needed. Stop the current VPN role first. This device will not act as a router.")
                        Text("Apps still need their own Centeral access permissions.")
                        if (value.getBoolean("creates_packet_registration")) Text("Creates the built-in packet application registration for this connection.")
                    }
                }
            }
        }
    }, confirmButton = { Button(enabled = !busy, onClick = onConfirm) { Text("Confirm") } },
        dismissButton = { TextButton(enabled = !busy, onClick = onCancel) { Text("Cancel") } })
}
