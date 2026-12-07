package com.smallthingz.centeral

internal data class LocalAccessCatalogBinding(
    val accountId: String,
    val accountGeneration: Long,
    val registeredIds: List<String>,
) {
    init { require(registeredIds == registeredIds.distinct().sorted()) }
}

internal data class LocalInstalledAppLabel(val principal: LocalPackagePrincipal, val text: String)

internal data class LocalAccessCatalog(
    val binding: LocalAccessCatalogBinding,
    val permissions: LocalPermissionState,
    val installedPackages: Set<String>,
    /** Cosmetic labels from verified installed packages; never used for identity or admission. */
    val installedLabels: Map<String, LocalInstalledAppLabel> = emptyMap(),
) {
    fun packageNames(currentRegisteredIds: Collection<String>): List<String> = (
        permissions.entries.filter { it.policy.accountId == binding.accountId }
            .map { it.policy.principal.packageName } +
            permissions.requests.filter { it.accountId == binding.accountId }
                .map { it.principal.packageName } +
            installedPackages.intersect(currentRegisteredIds.toSet())
        ).distinct().sorted()
}

internal fun loadLocalAccessCatalog(
    binding: LocalAccessCatalogBinding,
    readPermissions: () -> LocalPermissionState,
    resolve: (String) -> LocalPackagePrincipal?,
): LocalAccessCatalog {
    val permissions = readPermissions().also { it.validate() }
    val candidates = LocalAccessCatalog(binding, permissions, emptySet())
        .packageNames(emptyList()).plus(binding.registeredIds).distinct().sorted()
    val installed = candidates.filterTo(mutableSetOf()) { packageName ->
        // Null means not resolvable through normal PackageManager lookup;
        // it does not prove the package is uninstalled. Other failures propagate.
        resolve(packageName)?.let { principal ->
            require(principal.packageName == packageName) { "Resolved package identity changed" }
            true
        } ?: false
    }
    return LocalAccessCatalog(binding, permissions, installed)
}

internal class LocalAccessCatalogRefresh {
    class Ticket internal constructor(val binding: LocalAccessCatalogBinding)
    data class Update(val catalog: LocalAccessCatalog?, val error: String?)

    private var current: Ticket? = null
    private var retained: LocalAccessCatalog? = null

    @Synchronized
    fun begin(binding: LocalAccessCatalogBinding): Ticket {
        if (retained?.binding?.let {
                it.accountId != binding.accountId || it.accountGeneration != binding.accountGeneration
            } == true
        ) retained = null
        return Ticket(binding).also { current = it }
    }

    @Synchronized
    fun complete(ticket: Ticket, result: Result<LocalAccessCatalog>): Update? {
        if (current !== ticket) return null
        val catalog = result.getOrNull()
        require(catalog == null || catalog.binding == ticket.binding) { "Catalog refresh binding changed" }
        current = null
        return if (catalog != null) {
            retained = catalog
            Update(catalog, null)
        } else {
            Update(retained, result.exceptionOrNull()?.message?.takeIf { it.isNotBlank() }
                ?: "Local app permissions could not be refreshed")
        }
    }

    @Synchronized
    fun cancel(ticket: Ticket) {
        if (current === ticket) current = null
    }
}
