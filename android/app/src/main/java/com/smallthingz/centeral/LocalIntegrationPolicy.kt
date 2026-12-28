package com.smallthingz.centeral

import org.json.JSONObject

internal data class LocalPackagePrincipal(
    val packageName: String,
    val uid: Int,
    val signerSha256: Set<String>,
) {
    init {
        require(packageName.isNotBlank() && packageName.length <= 255 && packageName.none(Char::isISOControl))
        require(uid >= 0 && signerSha256.isNotEmpty() && signerSha256.size <= 8)
        require(signerSha256.all { localPermissionHex(it, 64) })
    }
}

internal data class LocalProviderOwner(val accountId: String, val providerGeneration: String) {
    init { require(localPermissionHex(accountId, 64) && localPermissionHex(providerGeneration, 64)) }
}

internal enum class LocalIntegrationScope(val wire: String, val title: String) {
    ResourceRegistration("resource_registration", "Create/manage this app's resources"),
    ResourceDiscovery("resource_discovery", "See this app's resources"),
    ManagedSyncRequests("managed_sync_requests", "Request managed folder sync"),
    AccountAdmin("account_admin", "Manage connections"),
    GroupAdmin("group_admin", "Manage groups and membership"),
    DeviceAdmin("device_admin", "Manage linked devices"),
    UseConnections("use_connections", "Use connections"),
    PublishServices("publish_services", "Publish services"),
    KeyboardSync("keyboard_sync", "Selected keyboard sync"),
    PasswordsSync("passwords_sync", "MyPass login synchronization"),
    PasswordsLocalResume("passwords_local_resume", "MyPass local unlock session"),
}

internal data class LocalResourceGrant(
    val resourceId: String,
    val expectedPublicKey: String,
    val read: Boolean,
    val write: Boolean,
    val share: Boolean,
) {
    init {
        require(resourceId.isNotEmpty() && resourceId.toByteArray(Charsets.UTF_8).size <= 1024)
        require(localPermissionHex(expectedPublicKey, 64))
        require(read || write || share)
    }
}

internal data class LocalIntegrationGrant(
    val principal: LocalPackagePrincipal,
    val accountId: String,
    val revision: Long,
    val revoked: Boolean,
    val scopes: Set<LocalIntegrationScope>,
    val resources: List<LocalResourceGrant>,
    val connectionRules: List<LocalConnectionRule> = emptyList(),
    val publicationRules: List<LocalPublicationRule> = emptyList(),
    val schemaVersion: Int = 3,
    val sharingApprovals: List<LocalSharingApproval> = emptyList(),
) {
    init {
        require(localPermissionHex(accountId, 64) && revision > 0)
        require(resources.size <= 4096 && resources.map { it.resourceId }.distinct().size == resources.size)
        require(schemaVersion in 1..3)
        require(sharingApprovals.sumOf { it.resources.size.toLong() } <= 4096)
        require(sharingApprovals.map { it.normalized() }.distinct().size == sharingApprovals.size)
        require(schemaVersion == 3 || sharingApprovals.isEmpty())
        require(connectionRules.size <= 128 && publicationRules.size <= 128)
        require(connectionRules.distinct().size == connectionRules.size)
        require(publicationRules.map { it.tunnelId }.distinct().size == publicationRules.size)
        require(schemaVersion != 1 || (connectionRules.isEmpty() && publicationRules.isEmpty() &&
            LocalIntegrationScope.UseConnections !in scopes && LocalIntegrationScope.PublishServices !in scopes))
        require(!revoked || (scopes.isEmpty() && resources.isEmpty() && connectionRules.isEmpty() && publicationRules.isEmpty() && sharingApprovals.isEmpty()))
        // A previous generic MyPass grant remains readable for explicit
        // revocation/re-review; it never authorizes the new typed broker.
        if (!revoked && (LocalIntegrationScope.PasswordsSync in scopes ||
            LocalIntegrationScope.PasswordsLocalResume in scopes)) {
            require(isExactPasswordsGrant(this))
        }
        if (LocalIntegrationScope.KeyboardSync in scopes) {
            require(schemaVersion == 3 && principal.packageName == KEYBOARD_PACKAGE &&
                scopes == setOf(LocalIntegrationScope.KeyboardSync) && resources.isEmpty() &&
                publicationRules.isEmpty() && sharingApprovals.isEmpty() &&
                connectionRules.singleOrNull()?.let(::isExactKeyboardRule) == true)
        }
    }
}

internal sealed interface LocalRequestAdmission {
    data object Bootstrap : LocalRequestAdmission
    /** Native verifies that the exact ID already belongs to this package/account. */
    data object OwnedCleanup : LocalRequestAdmission
    data class Scoped(val grant: LocalIntegrationGrant) : LocalRequestAdmission
    data class Denied(val reason: String) : LocalRequestAdmission
}

/** A conservative UI/Binder preflight; the typed native dispatcher enforces the same policy. */
internal object LocalIntegrationPolicy {
    private val reads = setOf("get_resource_access", "open_app_data", "kv_get", "kv_get_range", "kv_get_snapshot_range", "log_read", "file_get", "file_get_range", "file_list")
    private val writes = setOf("seal_app_data", "kv_put", "kv_delete", "log_append", "file_put", "file_delete")
    private val shares = setOf("share_resource", "unshare_resource", "share_resource_if_current", "unshare_resource_if_current")
    private val bundleShares = setOf("share_resources_if_current", "unshare_resources_if_current")
    private val cleanup = setOf("get_session_operation", "retire_session_operations_through", "get_session_peer", "reject_session", "close_session", "close_local_forward", "close_persistent_tcp_forward", "list_persistent_tcp_forwards", "get_persistent_tcp_forward_operation", "close_persistent_tcp_forward_operation", "retire_persistent_tcp_forward_operations_through", "get_persistent_forward_operation", "close_persistent_forward_operation", "retire_persistent_forward_operations_through", "retire_tunnel_publication", "remove_controlled_tunnel", "get_managed_folder_sync", "cancel_managed_folder_sync", "retire_managed_folder_sync_through")
    private val sessionOpen = setOf("send_message", "open_session", "open_session_idempotent")
    private val tunnelOpen = setOf("open_tunnel", "open_local_tcp_forward", "open_persistent_tcp_forward", "open_persistent_tcp_forward_operation", "open_persistent_forward_operation", "prepare_controlled_local_forward")
    private val publication = setOf("register_tunnel", "prepare_controlled_tunnel_publication")
    private val nativeSessionChecks = setOf("accept_session", "get_session", "get_session_write_context",
        "session_write", "session_write_if_current", "session_send_datagram", "poll_events", "wait_events")
    private val filteredDiscovery = setOf("list_people", "list_devices", "list_groups", "list_tunnels", "get_stream_control_version")
    private val scopeOperations = mapOf(
        LocalIntegrationScope.ResourceRegistration to setOf("register_app", "register_resource"),
        LocalIntegrationScope.ResourceDiscovery to setOf("list_resources"),
        LocalIntegrationScope.ManagedSyncRequests to setOf("request_managed_folder_sync", "list_managed_folder_sync"),
        LocalIntegrationScope.AccountAdmin to setOf("get_connection_policy", "set_connection_policy", "list_people", "list_connection_requests", "connect", "respond_to_connection", "disconnect"),
        LocalIntegrationScope.GroupAdmin to setOf("list_groups", "get_group_access_snapshot", "create_group", "delete_group", "add_group_member", "remove_group_member", "set_group_role"),
        LocalIntegrationScope.DeviceAdmin to setOf("list_devices", "create_device_invite", "respond_to_device_pairing", "list_device_pairing_reviews", "create_device_invite_exact", "respond_to_device_pairing_exact", "rename_device", "revoke_device"),
    )

    /** Presentation only: titles do not establish or broaden permission admission. */
    fun requestTitle(operation: String): String {
        val action = when (operation) {
            "list_people" -> "View people"
            "list_groups" -> "View groups"
            "list_devices" -> "View linked devices"
            "list_tunnels" -> "View tunnels"
            "get_stream_control_version" -> "Check desktop control version"
            "register_app" -> "Register this app"
            "get_group_access_snapshot" -> "View group access"
            "get_resource_access" -> "Check resource access"
            "get_session" -> "View session"
            "get_session_write_context" -> "Review session write destination"
            "session_write_if_current" -> "Send to reviewed session"
            "enrollment_control_v1" -> "Review linked-device enrollment"
            "owned_record_v1" -> "Use reviewed linked-device records"
            "keyboard_sync" -> "Selected keyboard sync"
            "passwords_sync" -> "MyPass login synchronization"
            else -> null
        }
        if (action != null) return action
        val scope = scopeOperations.entries.firstOrNull { operation in it.value }?.key ?: when {
            operation in sessionOpen || operation in tunnelOpen -> LocalIntegrationScope.UseConnections
            operation in publication || operation == "set_tunnel_access" -> LocalIntegrationScope.PublishServices
            else -> null
        }
        return scope?.title ?: "Operation: $operation"
    }

    fun operation(request: JSONObject): String = request.opt("operation") as? String
        ?: throw IllegalArgumentException("Missing request operation")

    fun isOwnedCleanup(request: JSONObject): Boolean = operation(request) in cleanup || operation(request) == "remove_tunnel"

    private fun accountPrivateBootstrap(request: JSONObject): Boolean {
        val operation = operation(request)
        if (operation == "register_app") {
            val name = request.opt("display_name") as? String
            val protocols = request.optJSONArray("protocols")
            return !name.isNullOrBlank() && protocols != null
        }
        val resource = request.opt("resource_id") as? String ?: request.opt("id") as? String ?: return false
        if (!resource.startsWith("account-only-v1:") || resource.length <= "account-only-v1:".length) return false
        if (operation == "register_resource") {
            return request.opt("kind") == "key_value" &&
                request.optJSONObject("metadata")?.opt("centeral.access_scope") == "account_only_v1"
        }
        return operation in setOf("seal_app_data", "open_app_data", "kv_get", "kv_put", "kv_delete")
    }

    fun decide(
        principal: LocalPackagePrincipal,
        owner: LocalProviderOwner?,
        request: JSONObject,
        grant: LocalIntegrationGrant?,
        pendingTransition: Boolean,
    ): LocalRequestAdmission {
        if (principal.packageName == KEYBOARD_PACKAGE) return LocalRequestAdmission.Denied("Keyboard requires its dedicated broker.")
        if (requiresTypedPasswords(principal.packageName)) return LocalRequestAdmission.Denied("Passwords require the dedicated broker.")
        val operation = operation(request)
        if (operation == "ping" || operation == "get_identity" || operation == "list_app_data_devices") return LocalRequestAdmission.Bootstrap
        if (operation == "list_devices" && (owner == null || pendingTransition || grant == null || grant.revoked || grant.principal != principal || grant.accountId != owner.accountId)) {
            return LocalRequestAdmission.Bootstrap
        }
        if (owner == null) return LocalRequestAdmission.Denied("Reopen this integration with the current account and Provider generation.")
        // The Binder boundary has already verified the calling package and the
        // user-granted dangerous Provider permission. Account-only resources
        // remain in that package namespace and never grant remote/group access.
        if (accountPrivateBootstrap(request)) return LocalRequestAdmission.Bootstrap
        if (isOwnedCleanup(request)) return LocalRequestAdmission.OwnedCleanup
        if (pendingTransition) return LocalRequestAdmission.Denied("A permission change is still being reconciled. Review it in Centeral.")
        if (grant == null || grant.revoked || grant.principal != principal || grant.accountId != owner.accountId) {
            return LocalRequestAdmission.Denied("This app needs permission review in Centeral.")
        }
        if (LocalIntegrationScope.KeyboardSync in grant.scopes) {
            return LocalRequestAdmission.Denied("Keyboard synchronization uses its dedicated permission.")
        }
        val permitted = when {
            isTypedEnrollmentOperation(operation) -> typedEnrollmentRoutes(principal, owner.accountId, request).any { it.allowed(grant) }
            operation == "register_app" || operation == "get_stream_control_version" ->
                (operation == "register_app" && LocalIntegrationScope.ResourceRegistration in grant.scopes) ||
                    LocalIntegrationScope.UseConnections in grant.scopes || LocalIntegrationScope.PublishServices in grant.scopes
            operation in sessionOpen -> LocalIntegrationScope.UseConnections in grant.scopes && connectionAllows(grant, request, protocol = true)
            operation in tunnelOpen -> LocalIntegrationScope.UseConnections in grant.scopes && connectionAllows(grant, request, protocol = false)
            operation in publication -> LocalIntegrationScope.PublishServices in grant.scopes && publicationAllows(grant, request)
            operation == "set_tunnel_access" -> LocalIntegrationScope.PublishServices in grant.scopes && grant.publicationRules.any { rule ->
                rule.tunnelId == request.opt("tunnel_id") && runCatching { LocalConnectionTarget.parse(request.getJSONObject("target")) }.getOrNull() in rule.allowedTargets
            }
            operation == "accept_session" -> LocalIntegrationScope.PublishServices in grant.scopes &&
                (grant.connectionRules.any { it.allowIncoming } || grant.publicationRules.isNotEmpty())
            operation in setOf("poll_events", "wait_events") -> grant.resources.any { it.read } ||
                grant.scopes.any { it in setOf(LocalIntegrationScope.ResourceDiscovery, LocalIntegrationScope.AccountAdmin, LocalIntegrationScope.GroupAdmin, LocalIntegrationScope.DeviceAdmin) } ||
                (LocalIntegrationScope.UseConnections in grant.scopes && grant.connectionRules.any { it.allowOutgoing }) ||
                (LocalIntegrationScope.PublishServices in grant.scopes && (grant.connectionRules.any { it.allowIncoming } || grant.publicationRules.isNotEmpty()))
            operation in nativeSessionChecks ->
                (LocalIntegrationScope.UseConnections in grant.scopes && grant.connectionRules.any { it.allowOutgoing }) ||
                    (LocalIntegrationScope.PublishServices in grant.scopes && (grant.connectionRules.any { it.allowIncoming } || grant.publicationRules.isNotEmpty()))
            operation in filteredDiscovery -> scopeOperations.any { (scope, operations) -> scope in grant.scopes && operation in operations } ||
                (LocalIntegrationScope.UseConnections in grant.scopes && grant.connectionRules.any { it.allowOutgoing }) ||
                (LocalIntegrationScope.PublishServices in grant.scopes && (grant.connectionRules.any { it.allowIncoming } || grant.publicationRules.isNotEmpty()))
            operation in reads -> hasResource(grant, request, LocalResourceGrant::read)
            operation in writes -> hasResource(grant, request, LocalResourceGrant::write)
            operation == "get_group_access_snapshot" -> LocalIntegrationScope.GroupAdmin in grant.scopes ||
                grant.sharingApprovals.any { it.groupId == request.opt("group_id") }
            operation in shares -> LocalIntegrationScope.GroupAdmin in grant.scopes && hasResource(grant, request, LocalResourceGrant::share)
            operation in bundleShares -> {
                val members = request.optJSONArray("resources")
                grant.sharingApprovals.any { it.matches(request) } ||
                (LocalIntegrationScope.GroupAdmin in grant.scopes && members != null && members.length() in 1..4096 &&
                    (0 until members.length()).map { members.getJSONObject(it) }.let { rows ->
                        rows.map { it.opt("resource_id") }.distinct().size == rows.size &&
                            rows.all { hasResource(grant, it, LocalResourceGrant::share) }
                    })
            }
            else -> scopeOperations.any { (scope, operations) -> scope in grant.scopes && operation in operations }
        }
        return if (permitted) LocalRequestAdmission.Scoped(grant)
        else if (operation == "list_devices") LocalRequestAdmission.Bootstrap
        else LocalRequestAdmission.Denied("This operation is outside the app's approved permissions.")
    }

    /** Generic UDP opens address one device. This preflight does not replace native owner checks. */
    fun validForwardTransportTarget(request: JSONObject, target: LocalConnectionTarget): Boolean {
        if (operation(request) != "open_persistent_forward_operation") return true
        return when (request.opt("transport")) {
            "tcp" -> true
            "udp" -> target.type == "device" || target.type == "account_device"
            else -> false
        }
    }

    private fun connectionAllows(grant: LocalIntegrationGrant, request: JSONObject, protocol: Boolean): Boolean {
        val target = runCatching { LocalConnectionTarget.parse(request.getJSONObject("target")) }.getOrNull() ?: return false
        if (!protocol && !validForwardTransportTarget(request, target)) return false
        val requested = request.opt(if (protocol) "protocol" else "tunnel_id") as? String ?: return false
        return grant.connectionRules.any { rule -> rule.target == target && rule.allowOutgoing &&
            if (protocol) requested in rule.protocols else requested in rule.tunnelIds }
    }

    private fun publicationAllows(grant: LocalIntegrationGrant, request: JSONObject): Boolean = grant.publicationRules.any { rule ->
        val port = request.opt("port")
        rule.tunnelId == request.opt("id") && rule.transport == request.opt("transport") && rule.host == request.opt("host") &&
            (port is Int || port is Long) && (port as Number).toLong() == rule.port.toLong()
    }

    private fun hasResource(grant: LocalIntegrationGrant, request: JSONObject, allowed: (LocalResourceGrant) -> Boolean): Boolean {
        val id = request.opt("resource_id") as? String ?: return false
        val resource = grant.resources.singleOrNull { it.resourceId == id } ?: return false
        val expected = request.opt("expected_public_key")
        return (expected == null || expected == resource.expectedPublicKey) && allowed(resource)
    }
}

internal fun localPermissionHex(value: String, length: Int): Boolean =
    value.length == length && value.all { it in '0'..'9' || it in 'a'..'f' }
