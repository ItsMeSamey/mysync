package com.smallthingz.centeral

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.Checkbox
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import org.json.JSONArray
import org.json.JSONObject

internal data class LocalConnectionChoice(
    val rule: LocalConnectionRule,
    val available: Boolean,
    val requested: Boolean,
)

internal data class LocalPublicationChoice(
    val endpoint: LocalPublicationRule,
    val available: Boolean,
    val requested: Boolean,
    val targets: List<LocalConnectionTarget>,
)

internal data class LocalConnectionChoices(
    val connections: List<LocalConnectionChoice>,
    val publications: List<LocalPublicationChoice>,
    val incomingTargets: List<LocalConnectionTarget>,
    val registeredProtocols: List<String>,
    val publicationTargets: List<LocalConnectionTarget>,
)

private fun JSONArray.connectionObjects(): List<JSONObject> = (0 until length()).map(::getJSONObject)
private fun LocalPublicationRule.sameEndpoint(other: LocalPublicationRule): Boolean =
    tunnelId == other.tunnelId && transport == other.transport && host == other.host && port == other.port

/** Hints supply exact tuples, never a cross-product of known peers and registered protocols. */
internal fun localConnectionChoices(
    snapshot: JSONObject,
    packageName: String,
    requestedConnections: List<LocalConnectionRule>,
    requestedPublications: List<LocalPublicationRule>,
    connectionRules: List<LocalConnectionRule>,
    publicationRules: List<LocalPublicationRule>,
): LocalConnectionChoices {
    require(requestedConnections.size <= 128 && requestedPublications.size <= 128)
    require(connectionRules.size <= 128 && publicationRules.size <= 128)
    val account = snapshot.getString("local_public_key")
    check(localPermissionHex(account, 64)) { "Current account identity is unavailable." }
    val people = snapshot.getJSONArray("people").connectionObjects()
    val devices = snapshot.getJSONArray("devices").connectionObjects()
    val groups = snapshot.getJSONArray("groups").connectionObjects()
    val tunnels = snapshot.getJSONArray("tunnels").connectionObjects()
    val apps = snapshot.getJSONArray("apps").connectionObjects()
    check(apps.map { it.getString("id") }.distinct().size == apps.size)
    val protocols = apps.singleOrNull { it.getString("id") == packageName }?.getJSONArray("protocols")
        ?.let { values -> (0 until values.length()).map { values.getString(it) } }.orEmpty()
    check(protocols.size <= 64 && protocols.distinct().size == protocols.size && protocols.all(::localProtocol))
    check(people.map { it.getString("public_key") }.distinct().size == people.size)
    check(devices.map { it.getString("id") }.distinct().size == devices.size)
    check(groups.map { it.getString("id") }.distinct().size == groups.size)
    val connected = people.filter { it.getString("status") == "connected" }
        .map { it.getString("public_key") }.toSet()
    val linked = devices.filter { !it.getBoolean("revoked") && !it.getBoolean("current") }
        .map { it.getString("id") }.toSet()
    val groupIds = groups.map { it.getString("id") }.toSet()
    fun current(target: LocalConnectionTarget): Boolean = when (target.type) {
        "account" -> target.publicKey in connected
        "device" -> target.deviceId in linked
        "account_device" -> if (target.publicKey == account) target.deviceId in linked else target.publicKey in connected
        "group" -> target.groupId in groupIds
        else -> false
    }
    val requestedAtoms = requestedConnections.flatMap(::localConnectionAtoms).toSet()
    val atoms = (requestedAtoms + connectionRules.flatMap(::localConnectionAtoms)).toList()
    val connections = atoms.map { LocalConnectionChoice(it, current(it.target), it in requestedAtoms) }
    val own = tunnels.filter { it.getString("owner_app") == packageName }.map { row ->
        LocalPublicationRule(row.getString("id"), row.getString("transport"), row.getString("host"), row.getInt("port"),
            row.getJSONArray("allowed").connectionObjects().map(LocalConnectionTarget::parse).filter { it.type != "device" })
    }
    check(own.map { it.tunnelId }.distinct().size == own.size) { "Duplicate service identities in the current snapshot." }
    val proposed = own + requestedPublications
    val endpoints = (proposed + publicationRules).map { it.copy(allowedTargets = emptyList()) }.distinct()
    val publications = endpoints.map { endpoint ->
        // Only the reviewed tuple's existing/requested targets are choices. Another service's
        // targets and the complete group/account inventory do not imply an access request.
        val targets = (proposed + publicationRules).filter { it.sameEndpoint(endpoint) }
            .flatMap { it.allowedTargets }.distinct()
        LocalPublicationChoice(endpoint, proposed.any { it.sameEndpoint(endpoint) },
            requestedPublications.any { it.sameEndpoint(endpoint) }, targets.filter(::current))
    }
    val incomingTargets = connected.map { LocalConnectionTarget("account", publicKey = it) } +
        linked.map { LocalConnectionTarget("device", deviceId = it) } +
        groupIds.map { LocalConnectionTarget("group", groupId = it) } +
        requestedConnections.map { it.target }.filter { it.type == "account_device" && current(it) }
    val publicationTargets = connected.map { LocalConnectionTarget("account", publicKey = it) } +
        groupIds.map { LocalConnectionTarget("group", groupId = it) } +
        requestedPublications.flatMap { it.allowedTargets }.filter { it.type == "account_device" && current(it) }
    return LocalConnectionChoices(connections, publications, incomingTargets.distinct(), protocols.sorted(), publicationTargets.distinct())
}

internal fun localConnectionAtoms(rule: LocalConnectionRule): List<LocalConnectionRule> = buildList {
    if (rule.allowOutgoing) {
        rule.protocols.sorted().forEach { add(LocalConnectionRule(rule.target, setOf(it), emptySet(), false, true)) }
        rule.tunnelIds.sorted().forEach { add(LocalConnectionRule(rule.target, emptySet(), setOf(it), false, true)) }
    }
    if (rule.allowIncoming) rule.protocols.sorted().forEach {
        add(LocalConnectionRule(rule.target, setOf(it), emptySet(), true, false))
    }
}

internal fun localConnectionSelected(rules: List<LocalConnectionRule>, atom: LocalConnectionRule): Boolean = rules.any {
    it.target == atom.target && (!atom.allowIncoming || it.allowIncoming) && (!atom.allowOutgoing || it.allowOutgoing) &&
        it.protocols.containsAll(atom.protocols) && it.tunnelIds.containsAll(atom.tunnelIds)
}

/** Removing one direction must not remove the independently granted opposite direction. */
internal fun localChangeConnection(
    rules: List<LocalConnectionRule>, atom: LocalConnectionRule, selected: Boolean,
): List<LocalConnectionRule> {
    require(localConnectionAtoms(atom) == listOf(atom))
    val all = rules.flatMap(::localConnectionAtoms).toMutableSet()
    if (selected) all.add(atom) else all.remove(atom)
    val result = all.groupBy { it.target to it.allowIncoming }.map { (identity, entries) ->
        LocalConnectionRule(identity.first, entries.flatMap { it.protocols }.toSet(), entries.flatMap { it.tunnelIds }.toSet(),
            identity.second, !identity.second)
    }
    require(result.size <= 128) { "This change would exceed 128 rules. Remove an unused saved rule first." }
    return result
}

internal fun localConstructConnection(
    rules: List<LocalConnectionRule>, choices: LocalConnectionChoices, target: LocalConnectionTarget,
    protocol: String, incoming: Boolean,
): List<LocalConnectionRule> {
    require(target in choices.incomingTargets && protocol in choices.registeredProtocols) {
        "The target or registered protocol changed. Refresh the review."
    }
    return localChangeConnection(rules, LocalConnectionRule(target, setOf(protocol), emptySet(), incoming, !incoming), true)
}

internal fun localChangePublication(
    rules: List<LocalPublicationRule>, endpoint: LocalPublicationRule, selected: Boolean,
): List<LocalPublicationRule> {
    if (!selected) return rules.filterNot { it.sameEndpoint(endpoint) }
    require(rules.none { it.tunnelId == endpoint.tunnelId && !it.sameEndpoint(endpoint) }) {
        "Remove the saved endpoint for this service before approving its changed address."
    }
    if (rules.any { it.sameEndpoint(endpoint) }) return rules
    require(rules.size < 128) { "Remove an unused service rule before adding another." }
    return rules + endpoint.copy(allowedTargets = emptyList())
}

internal fun localAddPublicationTarget(
    rules: List<LocalPublicationRule>, endpoint: LocalPublicationRule, target: LocalConnectionTarget,
    choices: LocalConnectionChoices,
): List<LocalPublicationRule> {
    require(target in choices.publicationTargets) { "This target is no longer available. Refresh the review." }
    require(choices.publications.any { it.available && it.endpoint.sameEndpoint(endpoint) }) { "This endpoint is no longer current." }
    val current = rules.singleOrNull { it.sameEndpoint(endpoint) } ?: error("Select this local endpoint before adding a remote target.")
    val changed = current.copy(allowedTargets = (current.allowedTargets + target).distinct())
    return rules.map { if (it == current) changed else it }
}

internal fun localTargetLabel(target: LocalConnectionTarget): String = when (target.type) {
    "account" -> "Account: ${target.publicKey}"
    "account_device" -> "Account: ${target.publicKey}\nExact device: ${target.deviceId}"
    "device" -> "Linked device: ${target.deviceId}"
    "group" -> "Group: ${localPermissionDisplayId(checkNotNull(target.groupId))}"
    else -> "Unavailable target"
}

/** Cosmetic names from this review's exact snapshot; identifiers remain the callback keys. */
internal fun localConnectionTargetTitle(snapshot: JSONObject, target: LocalConnectionTarget, displayedTargets: List<LocalConnectionTarget> = listOf(target)): String {
    fun short(id: String): String {
        val display = localPermissionDisplayId(id).removeSurrounding("\"")
        return if (display.length <= 18) display else "${display.take(10)}...${display.takeLast(6)}"
    }
    fun named(array: String, key: String, id: String, field: String): String {
        val values = snapshot.optJSONArray(array)
        val rows = if (values == null) emptyList() else (0 until values.length()).mapNotNull { values.optJSONObject(it) }
        fun name(row: JSONObject): String? = (row.opt(field) as? String)?.trim()
            ?.takeIf { it.isNotEmpty() && it.none { c -> c.isISOControl() || Character.getType(c) == Character.FORMAT.toInt() } }?.take(120)
        val row = rows.singleOrNull { it.optString(key) == id }
        val label = row?.let(::name)
        val abbreviated = short(id)
        val displayedIds = displayedTargets.mapNotNull { candidate -> when (array) {
            "people" -> candidate.publicKey
            "devices" -> candidate.deviceId.takeIf { candidate.type == "device" }
            "groups" -> candidate.groupId
            else -> null
        } }
        val ids = rows.map { it.optString(key) } + displayedIds
        val identity = if (ids.any { it != id && short(it) == abbreviated }) localPermissionDisplayId(id).removeSurrounding("\"") else abbreviated
        return when {
            label == null -> identity
            rows.count { name(it) == label } > 1 -> "$label ($identity)"
            else -> label
        }
    }
    fun account(id: String) = named("people", "public_key", id, "display_name")
    fun exactDevice(): String {
        val id = checkNotNull(target.deviceId)
        val collides = displayedTargets.any { it.type == "account_device" && it.publicKey == target.publicKey &&
            it.deviceId != id && it.deviceId?.let(::short) == short(id) }
        return if (collides) localPermissionDisplayId(id).removeSurrounding("\"") else short(id)
    }
    return when (target.type) {
        "account" -> "Account: ${account(checkNotNull(target.publicKey))}"
        "device" -> "Linked device: ${named("devices", "id", checkNotNull(target.deviceId), "name")}"
        // An app-supplied remote device is never resolved against the local linked-device inventory.
        "account_device" -> "Account: ${account(checkNotNull(target.publicKey))}\nExact device: ${exactDevice()}"
        "group" -> "Group: ${named("groups", "id", checkNotNull(target.groupId), "name")}"
        else -> "Unavailable target"
    }
}

private fun localConnectionSummary(snapshot: JSONObject, rule: LocalConnectionRule, displayedTargets: List<LocalConnectionTarget>): String = buildString {
    append(localConnectionTargetTitle(snapshot, rule.target, displayedTargets))
    if (rule.protocols.isNotEmpty()) append("\nProtocol: ").append(rule.protocols.joinToString { localPermissionDisplayId(it) })
    if (rule.tunnelIds.isNotEmpty()) append("\nRemote service ID: ").append(rule.tunnelIds.joinToString { localPermissionDisplayId(it) })
}

private fun localConnectionLabel(rule: LocalConnectionRule): String = buildString {
    append(localTargetLabel(rule.target))
    if (rule.protocols.isNotEmpty()) append("\nProtocol: ").append(rule.protocols.joinToString { localPermissionDisplayId(it) })
    if (rule.tunnelIds.isNotEmpty()) append("\nRemote service ID: ").append(rule.tunnelIds.joinToString { localPermissionDisplayId(it) })
}

/** Stateless grants; the enclosing owner binds the snapshot/revision, scope choices and commit. */
@Composable
internal fun LocalIntegrationConnectionsEditor(
    snapshot: JSONObject,
    packageName: String,
    requestedConnections: List<LocalConnectionRule>,
    requestedPublications: List<LocalPublicationRule>,
    connectionRules: List<LocalConnectionRule>,
    publicationRules: List<LocalPublicationRule>,
    enabled: Boolean,
    onConnectionsChanged: (List<LocalConnectionRule>) -> Unit,
    onPublicationsChanged: (List<LocalPublicationRule>) -> Unit,
) {
    val identity = listOf(packageName, snapshot.toString())
    var error by remember(identity) { mutableStateOf<String?>(null) }
    var shown by remember(identity) { mutableStateOf(20) }
    var showSaved by remember(identity) { mutableStateOf(false) }
    var constructIncoming by remember(identity) { mutableStateOf(false) }
    var incomingTarget by remember(identity) { mutableStateOf<LocalConnectionTarget?>(null) }
    var incomingProtocol by remember(identity) { mutableStateOf<String?>(null) }
    var constructedIncoming by remember(identity) { mutableStateOf<Boolean?>(null) }
    var publicationEndpoint by remember(identity) { mutableStateOf<LocalPublicationRule?>(null) }
    var publicationTarget by remember(identity) { mutableStateOf<LocalConnectionTarget?>(null) }
    val choices = runCatching { localConnectionChoices(snapshot, packageName, requestedConnections, requestedPublications, connectionRules, publicationRules) }
    val displayedTargets = ((requestedConnections + connectionRules).map { it.target } +
        (requestedPublications + publicationRules).flatMap { it.allowedTargets } +
        choices.getOrNull()?.incomingTargets.orEmpty() + choices.getOrNull()?.publicationTargets.orEmpty() +
        choices.getOrNull()?.publications.orEmpty().flatMap { it.targets }).distinct()
    fun edit(action: () -> Unit) {
        runCatching(action).onSuccess { error = null }.onFailure { error = it.message ?: "The rule could not be changed." }
    }
    Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
        HorizontalDivider()
        Text("Connection rules", style = MaterialTheme.typography.titleSmall)
        Text("Only selected rules are allowed. The other device must also allow access.", style = MaterialTheme.typography.bodySmall)
        if (choices.isFailure) Text("Current connection choices could not be read. Refresh this review before adding access. Saved rules can still be removed.", color = MaterialTheme.colorScheme.error)
        error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        val all = choices.getOrNull()?.connections.orEmpty()
        for (incoming in listOf(false, true)) {
            Text(if (incoming) "Accept connections for this app" else "Connect to other devices", style = MaterialTheme.typography.titleSmall)
            val rows = all.filter { it.rule.allowIncoming == incoming }
            if (rows.isEmpty()) Text("No rules selected or requested.", style = MaterialTheme.typography.bodySmall)
            for (choice in rows.take(shown)) {
                val selected = localConnectionSelected(connectionRules, choice.rule)
                ConnectionTargetToggle(identity + choice.rule, localConnectionSummary(snapshot, choice.rule, displayedTargets), localConnectionLabel(choice.rule), selected, enabled && (selected || choice.available)) { checked ->
                    edit { onConnectionsChanged(localChangeConnection(connectionRules, choice.rule, checked)) }
                }
                if (!choice.available) Text("Target unavailable. Remove the saved rule or refresh after the connection is approved.", style = MaterialTheme.typography.bodySmall)
                else if (choice.requested) Text("Requested by this app. Approval here does not grant access on the other device.", style = MaterialTheme.typography.bodySmall)
                if (choice.rule.target.type == "account_device") Text("This device ID was supplied by the app, not selected from a verified device list.", style = MaterialTheme.typography.bodySmall)
            }
            if (rows.size > shown) TextButton(enabled = enabled, onClick = { shown += 20 }) { Text("Show 20 more rules (${rows.size - shown} remaining)") }
        }
        if (all.isEmpty() && choices.isSuccess) Text("No specific connection requests are available. Ask the app to request a target and protocol or remote service ID.")
        Text("New permissions are never selected for you. These rules apply on this device.", style = MaterialTheme.typography.bodySmall)
        Text("A device-specific rule allows only the chosen device. If Centeral cannot verify it, the rule cannot be used; it never expands to the whole account.", style = MaterialTheme.typography.bodySmall)
        Text("Group rules follow current membership. Adding or removing members changes who is covered. Access on the other device is still required.", style = MaterialTheme.typography.bodySmall)
        val construction = choices.getOrNull()
        if (construction != null) {
            TextButton(enabled = enabled, onClick = { constructIncoming = !constructIncoming }) {
                Text(if (constructIncoming) "Hide connection rule choices" else "Add a connection rule")
            }
            if (constructIncoming) {
                Text("Choose a direction, one target and one protocol registered by this app. Existing remote access checks still apply.", style = MaterialTheme.typography.bodySmall)
                ConnectionToggle("Use connections: outgoing", constructedIncoming == false, enabled) {
                    constructedIncoming = if (it) false else null
                }
                ConnectionToggle("Publish services: incoming", constructedIncoming == true, enabled) {
                    constructedIncoming = if (it) true else null
                }
                if (construction.incomingTargets.isEmpty()) Text("No connected account or linked device is available.")
                for (target in construction.incomingTargets.take(shown)) {
                    ConnectionTargetToggle(identity + listOf("construct", target), localConnectionTargetTitle(snapshot, target, displayedTargets), localTargetLabel(target), incomingTarget == target, enabled) {
                        incomingTarget = if (it) target else null
                    }
                }
                if (construction.incomingTargets.size > shown) TextButton(enabled = enabled, onClick = { shown += 20 }) { Text("Show 20 more targets") }
                if (construction.registeredProtocols.isEmpty()) Text("This app has not registered a protocol. For tunnel clients, approve the app's specific remote service request after discovery; a service ID is never guessed.")
                for (protocol in construction.registeredProtocols) {
                    ConnectionToggle("Protocol: ${localPermissionDisplayId(protocol)}", incomingProtocol == protocol, enabled) {
                        incomingProtocol = if (it) protocol else null
                    }
                }
                val target = incomingTarget?.takeIf { it in construction.incomingTargets }
                val protocol = incomingProtocol?.takeIf { it in construction.registeredProtocols }
                val incoming = constructedIncoming
                Button(enabled = enabled && target != null && protocol != null && incoming != null, onClick = {
                    if (target != null && protocol != null && incoming != null) edit {
                        onConnectionsChanged(localConstructConnection(connectionRules, construction, target, protocol, incoming))
                        incomingTarget = null
                        incomingProtocol = null
                        constructedIncoming = null
                    }
                }) { Text("Add this connection rule") }
            }
        }
        HorizontalDivider()
        Text("Publish services: local endpoints", style = MaterialTheme.typography.titleSmall)
        Text("Publishing exposes the exact local address below to linked devices. Additional accounts and groups need explicit selection and the existing remote access rules. Local permission alone does not publish or change remote grants.", style = MaterialTheme.typography.bodySmall)
        val publications = choices.getOrNull()?.publications.orEmpty()
        if (publications.isEmpty()) Text("No current or requested local endpoints.", style = MaterialTheme.typography.bodySmall)
        for (choice in publications.take(shown)) {
            val endpoint = choice.endpoint
            val current = publicationRules.singleOrNull { it.sameEndpoint(endpoint) }
            ConnectionToggle("Service ${localPermissionDisplayId(endpoint.tunnelId)}\n${endpoint.transport.uppercase()} ${localPermissionDisplayId(endpoint.host)}:${endpoint.port}\nAllow publication to linked devices", current != null,
                enabled && (current != null || choice.available)) { checked -> edit { onPublicationsChanged(localChangePublication(publicationRules, endpoint, checked)) } }
            if (choice.requested) Text("Requested local endpoint. Verify its address before approval.", style = MaterialTheme.typography.bodySmall)
            if (!choice.available) Text("This saved endpoint is no longer current. Remove it or refresh the review.", style = MaterialTheme.typography.bodySmall)
            val targets = (choice.targets + current?.allowedTargets.orEmpty()).distinct()
            for (target in targets) {
                val checked = current?.allowedTargets?.contains(target) == true
                ConnectionTargetToggle(identity + listOf("service", endpoint, target), "Additional access\n${localConnectionTargetTitle(snapshot, target, displayedTargets)}", localTargetLabel(target), checked,
                    enabled && current != null && (checked || (choice.available && target in choice.targets))) { selected ->
                    edit {
                        val exact = checkNotNull(current)
                        val changed = exact.copy(allowedTargets = if (selected) (exact.allowedTargets + target).distinct() else exact.allowedTargets - target)
                        onPublicationsChanged(publicationRules.map { if (it == exact) changed else it })
                    }
                }
            }
            TextButton(enabled = enabled && current != null && choice.available, onClick = {
                publicationEndpoint = endpoint
                publicationTarget = null
            }) { Text("Add an account or group to this service") }
        }
        if (publications.size > shown) TextButton(enabled = enabled, onClick = { shown += 20 }) { Text("Show 20 more services (${publications.size - shown} remaining)") }
        val endpoint = publicationEndpoint
        val publicationChoices = choices.getOrNull()
        if (endpoint != null && publicationChoices != null) {
            Text("Additional access for ${localPermissionDisplayId(endpoint.tunnelId)}\n${endpoint.transport.uppercase()} ${localPermissionDisplayId(endpoint.host)}:${endpoint.port}", style = MaterialTheme.typography.titleSmall)
            Text("Choose one existing account or group. This updates only this app's local permission draft; existing remote grants remain separate.", style = MaterialTheme.typography.bodySmall)
            if (publicationChoices.publicationTargets.isEmpty()) Text("No connected account or current group is available.")
            for (target in publicationChoices.publicationTargets.take(shown)) {
                ConnectionTargetToggle(identity + listOf("publication", endpoint, target), localConnectionTargetTitle(snapshot, target, displayedTargets), localTargetLabel(target), publicationTarget == target, enabled) { selected ->
                    publicationTarget = if (selected) target else null
                }
            }
            if (publicationChoices.publicationTargets.size > shown) TextButton(enabled = enabled, onClick = { shown += 20 }) { Text("Show 20 more targets") }
            val target = publicationTarget?.takeIf { it in publicationChoices.publicationTargets }
            val current = publicationRules.singleOrNull { it.sameEndpoint(endpoint) }
            val available = publicationChoices.publications.any { it.available && it.endpoint.sameEndpoint(endpoint) }
            Button(enabled = enabled && current != null && available && target != null, onClick = {
                if (target != null) edit {
                    onPublicationsChanged(localAddPublicationTarget(publicationRules, endpoint, target, publicationChoices))
                    publicationEndpoint = null
                    publicationTarget = null
                }
            }) { Text("Add this target to this service") }
            TextButton(onClick = { publicationEndpoint = null; publicationTarget = null }) { Text("Cancel target selection") }
        }
        if (connectionRules.isNotEmpty() || publicationRules.isNotEmpty()) {
            TextButton(onClick = { showSaved = !showSaved }) { Text(if (showSaved) "Hide saved rule removal" else "Remove saved rules") }
            if (showSaved) {
                Text("Removal changes this permission draft. Save permissions to apply it.", style = MaterialTheme.typography.bodySmall)
                connectionRules.forEach { rule ->
                    Text(localConnectionSummary(snapshot, rule, displayedTargets), style = MaterialTheme.typography.bodySmall)
                    ConnectionDetails(identity + listOf("remove", rule), localConnectionLabel(rule))
                    Text(if (rule.allowIncoming && rule.allowOutgoing) "Incoming and outgoing" else if (rule.allowIncoming) "Incoming" else "Outgoing", style = MaterialTheme.typography.bodySmall)
                    TextButton(enabled = enabled, onClick = { onConnectionsChanged(connectionRules - rule) }) { Text("Remove this connection rule") }
                }
                publicationRules.forEach { rule ->
                    Text("${localPermissionDisplayId(rule.tunnelId)}\n${rule.transport.uppercase()} ${localPermissionDisplayId(rule.host)}:${rule.port}", style = MaterialTheme.typography.bodySmall)
                    TextButton(enabled = enabled, onClick = { onPublicationsChanged(publicationRules - rule) }) { Text("Remove this service rule") }
                }
            }
        }
    }
}

@Composable
private fun ConnectionTargetToggle(identity: Any, label: String, details: String, checked: Boolean, enabled: Boolean, onChanged: (Boolean) -> Unit) {
    Column {
        ConnectionToggle(label, checked, enabled, onChanged)
        // A sibling action: expanding identity details must not toggle the permission.
        ConnectionDetails(identity, details)
    }
}

@Composable
private fun ConnectionDetails(identity: Any, details: String) {
    var expanded by remember(identity) { mutableStateOf(false) }
    TextButton(onClick = { expanded = !expanded }) { Text(if (expanded) "Hide target details" else "Target details") }
    if (expanded) Text(details, style = MaterialTheme.typography.bodySmall)
}

@Composable
private fun ConnectionToggle(label: String, checked: Boolean, enabled: Boolean, onChanged: (Boolean) -> Unit) {
    Row(Modifier.fillMaxWidth().toggleable(value = checked, enabled = enabled, role = Role.Checkbox, onValueChange = onChanged).padding(vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Checkbox(checked, onCheckedChange = null, enabled = enabled)
        Text(label, modifier = Modifier.weight(1f))
    }
}
