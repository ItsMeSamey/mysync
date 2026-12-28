package com.smallthingz.centeral

import org.json.JSONObject

/** Immutable exact trusted metadata only. No storage values/credentials or
 * caller-selected resource, and no partial or generic authority. */
internal data class PasswordsReviewDevice(val id: String, val name: String, val platform: String)
internal data class PasswordsReviewMetadata(
    val account: String,
    val localDevice: String,
    val resourceKey: String,
    val registrationRevision: String,
    val providerInstance: String,
    val devices: List<PasswordsReviewDevice>,
) {
    init {
        require(localPermissionHex(account, 64) && localPermissionHex(localDevice, 64) &&
            localPermissionHex(resourceKey, 64) && localPermissionHex(providerInstance, 32))
        require(registrationRevision.isNotBlank() && registrationRevision.length <= 1024)
        require(devices.size < 128 && devices.map { it.id }.distinct().size == devices.size &&
            devices.all { localPermissionHex(it.id, 64) && it.id != localDevice })
    }

    val resources: List<LocalResourceGrant> get() =
        listOf(LocalResourceGrant(PASSWORDS_RESOURCE, resourceKey, read = true, write = true, share = false))
    val connections: List<LocalConnectionRule> get() =
        devices.map { LocalConnectionRule(LocalConnectionTarget("device", deviceId = it.id),
            setOf(PASSWORDS_REVIEW), emptySet(), allowIncoming = false, allowOutgoing = true) }

    fun matches(grant: LocalIntegrationGrant): Boolean = isExactPasswordsGrant(grant) &&
        grant.accountId == account && grant.resources == resources &&
        grant.connectionRules.toSet() == connections.toSet()

    companion object {
        fun parse(raw: String, owner: LocalProviderOwner): PasswordsReviewMetadata {
            require(raw.toByteArray(Charsets.UTF_8).size <= 256 * 1024)
            val json = JSONObject(raw)
            require(json.keys().asSequence().toSet() == setOf("account", "local_device", "resource_key",
                "registration_revision", "provider_instance", "devices"))
            val devices = json.getJSONArray("devices")
            require(devices.length() < 128)
            return PasswordsReviewMetadata(
                json.getString("account"), json.getString("local_device"), json.getString("resource_key"),
                json.getString("registration_revision"), json.getString("provider_instance"),
                (0 until devices.length()).map { index ->
                    val row = devices.getJSONObject(index)
                    require(row.keys().asSequence().toSet() == setOf("id", "name", "platform"))
                    PasswordsReviewDevice(row.getString("id"), row.getString("name"), row.getString("platform"))
                }.sortedBy { it.id },
            ).also { require(it.account == owner.accountId) }
        }
    }
}

internal fun requiresTypedPasswords(packageName: String): Boolean =
    packageName == PASSWORDS_PACKAGE || packageName == "org.smallthingz.mypass"
