package com.smallthingz.centeral

import org.json.JSONObject

internal data class LocalAccessRequest(
    val principal: LocalPackagePrincipal,
    val accountId: String,
    val operation: String,
    val requestedConnections: List<LocalConnectionRule> = emptyList(),
    val requestedPublications: List<LocalPublicationRule> = emptyList(),
)

internal data class LocalGrantEntry(
    val policy: LocalIntegrationGrant,
    val pending: Boolean,
    val appliedProviderGeneration: String?,
    val beforeConnectionReduction: LocalIntegrationGrant? = null,
)

internal data class LocalPermissionState(
    val nextRevision: Long = 1,
    val entries: List<LocalGrantEntry> = emptyList(),
    val requests: List<LocalAccessRequest> = emptyList(),
) {
    fun validate() {
        require(nextRevision > 0 && entries.size <= 128 && requests.size <= 128)
        require(entries.map { it.policy.accountId to it.policy.principal.packageName }.distinct().size == entries.size)
        require(entries.all { it.policy.revision < nextRevision && (it.pending || it.appliedProviderGeneration != null) })
        require(entries.all { it.appliedProviderGeneration == null || localPermissionHex(it.appliedProviderGeneration, 64) })
        require(entries.all { entry -> entry.beforeConnectionReduction?.let {
            entry.pending && entry.appliedProviderGeneration == null &&
                entry.policy.revision > it.revision && it.isSavedTunnelReduction(entry.policy)
        } ?: true })
        require(requests.map { it.accountId to it.principal.packageName }.distinct().size == requests.size)
        require(requests.all { localPermissionHex(it.accountId, 64) && it.operation.length in 1..96 && (it.operation.all { c -> c in 'a'..'z' || c == '_' } || isTypedEnrollmentOperation(it.operation)) })
        require(requests.all { it.requestedConnections.size <= 1 && it.requestedPublications.size <= 1 })
    }
}

internal interface LocalPermissionPersistence {
    fun load(): LocalPermissionState
    /** Failure is an error, never an empty-grants fallback. */
    fun save(state: LocalPermissionState)
}

internal interface LocalPackagePermissionNative {
    fun currentOwner(): LocalProviderOwner?
    /** Resolves the installed package again; never returns a caller-provided principal. */
    fun currentPrincipal(packageName: String): LocalPackagePrincipal
    fun passwordsReview(owner: LocalProviderOwner, principal: LocalPackagePrincipal): PasswordsReviewMetadata =
        throw IllegalStateException("Passwords review unavailable.")
    /** Native checks typed request, actual resource identity, owner, and latest applied revision. */
    fun request(principal: LocalPackagePrincipal, owner: LocalProviderOwner, request: String, policy: LocalIntegrationGrant?): String
    /** Applies only the exact revision/content; returns after closing prior admission and its barrier. */
    fun apply(owner: LocalProviderOwner, policy: LocalIntegrationGrant): Long
    fun bootstrap(principal: LocalPackagePrincipal, request: String, expectedAccount: String?, expectedProviderGeneration: String?): String
}

internal data class LocalPermissionReview(
    val owner: LocalProviderOwner,
    val principal: LocalPackagePrincipal,
    val expectedRevision: Long,
    val request: LocalAccessRequest? = null,
    val passwords: PasswordsReviewMetadata? = null,
)

/** One process-local coordinator, shared by the Binder adapter and the trusted UI. */
internal class LocalIntegrationAccess(
    private val persistence: LocalPermissionPersistence,
    private val native: LocalPackagePermissionNative,
    private val ownerPolicyChanging: (LocalProviderOwner, LocalIntegrationGrant) -> Unit = { _, _ -> },
    private val ownerPolicyAcknowledged: (LocalProviderOwner, LocalIntegrationGrant) -> Unit = { _, _ -> },
    private val policyChanged: (LocalIntegrationGrant) -> Unit = {},
) {
    private val lock = Any()

    fun snapshot(): LocalPermissionState = synchronized(lock) { persistence.load().also { it.validate() } }

    fun review(owner: LocalProviderOwner, principal: LocalPackagePrincipal): LocalPermissionReview {
        requireCurrent(owner, principal)
        val passwords = if (isPinnedPasswordsPrincipal(principal))
            runCatching { native.passwordsReview(owner, principal) }.getOrNull() else null
        return synchronized(lock) {
        val state = persistence.load().also { it.validate() }
        val current = state.entry(owner.accountId, principal.packageName)
        check(current?.pending != true) { "Reconcile the pending permission change before reviewing another one." }
        LocalPermissionReview(owner, principal, current?.policy?.revision ?: 0,
            state.requests.singleOrNull { it.accountId == owner.accountId && it.principal == principal }, passwords)
        }
    }

    /** Revocation remains possible after the package is removed or its signer changes. */
    fun reviewExisting(owner: LocalProviderOwner, packageName: String): LocalPermissionReview {
        check(native.currentOwner() == owner) { "The account or Provider changed." }
        return synchronized(lock) {
        val state = persistence.load().also { it.validate() }
        val entry = checkNotNull(state.entry(owner.accountId, packageName)) { "No saved permission to revoke." }
        LocalPermissionReview(owner, entry.policy.principal, entry.policy.revision,
            state.requests.singleOrNull { it.accountId == owner.accountId && it.principal == entry.policy.principal })
        }
    }

    /** Apply a single verified app revision to the native broker. */
    fun confirm(
        review: LocalPermissionReview,
        scopes: Set<LocalIntegrationScope>,
        resources: List<LocalResourceGrant>,
        revoke: Boolean = false,
        connectionRules: List<LocalConnectionRule> = emptyList(),
        publicationRules: List<LocalPublicationRule> = emptyList(),
        sharingApprovals: List<LocalSharingApproval> = emptyList(),
    ): LocalGrantEntry {
        if (revoke) check(native.currentOwner() == review.owner) { "The account or Provider changed." }
        else requireCurrent(review.owner, review.principal)
        if (!revoke && (requiresTypedPasswords(review.principal.packageName) ||
            LocalIntegrationScope.PasswordsSync in scopes || LocalIntegrationScope.PasswordsLocalResume in scopes ||
            connectionRules.any { PASSWORDS_REVIEW in it.protocols })) {
            check(isPinnedPasswordsPrincipal(review.principal) && scopes == setOf(LocalIntegrationScope.PasswordsSync)) {
                "Passwords require their dedicated verified review."
            }
            val shown = checkNotNull(review.passwords) { "Passwords review unavailable." }
            check(native.passwordsReview(review.owner, review.principal) == shown &&
                resources == shown.resources && connectionRules.toSet() == shown.connections.toSet() &&
                connectionRules.size == shown.connections.size &&
                publicationRules.isEmpty() && sharingApprovals.isEmpty()) {
                "Linked devices or the passwords resource changed. Review again."
            }
        }
        if (!revoke && LocalIntegrationScope.KeyboardSync in scopes) {
            check(isPinnedKeyboardPrincipal(review.principal, KEYBOARD_SIGNER_SHA256)) {
                "The installed keyboard signing identity changed."
            }
        }
        val pending = synchronized(lock) {
        val state = persistence.load().also { it.validate() }
        val current = state.entry(review.owner.accountId, review.principal.packageName)
        check((revoke || current?.pending != true) && (current?.policy?.revision ?: 0) == review.expectedRevision) {
            "These permissions changed. Review the current scope again."
        }
        if (revoke) check(current?.policy?.principal == review.principal) { "The saved package binding changed." }
        check(state.nextRevision < Long.MAX_VALUE) { "Permission revision exhausted" }
        val policy = LocalIntegrationGrant(
            review.principal, review.owner.accountId, state.nextRevision, revoke,
            if (revoke) emptySet() else scopes.toSet(),
            if (revoke) emptyList() else resources.toList(),
            if (revoke) emptyList() else connectionRules.toList(),
            if (revoke) emptyList() else publicationRules.toList(),
            sharingApprovals = if (revoke) emptyList() else sharingApprovals.toList(),
        )
        val pending = LocalGrantEntry(policy, pending = true, appliedProviderGeneration = null)
        val next = state.replace(pending).copy(nextRevision = state.nextRevision + 1)
        next.validate()
        persistence.save(next)
        pending
        }
        return applyPending(review.owner, pending, review.request).also { policyChanged(it.policy) }
    }

    /** Trusted editor can remove exact previously granted remote services when verification is unavailable. */
    fun reduceSavedConnections(review: LocalPermissionReview, connections: List<LocalConnectionRule>): LocalGrantEntry {
        check(!requiresTypedPasswords(review.principal.packageName)) { "Passwords require the dedicated review." }
        requireReductionOwner(review.owner, review.principal)
        val pending = synchronized(lock) {
            val state = persistence.load().also { it.validate() }
            val entry = checkNotNull(state.entry(review.owner.accountId, review.principal.packageName))
            val previous = entry.policy
            check(!entry.pending && previous.principal == review.principal && previous.revision == review.expectedRevision) {
                "These permissions changed. Review the current scope again."
            }
            check(state.nextRevision < Long.MAX_VALUE) { "Permission revision exhausted" }
            val reduced = previous.copy(revision = state.nextRevision, connectionRules = connections.toList())
            check(previous.isSavedTunnelReduction(reduced)) { "Only removal of saved remote services is available." }
            val pending = LocalGrantEntry(reduced, pending = true, appliedProviderGeneration = null,
                beforeConnectionReduction = previous)
            persistence.save(state.replace(pending).copy(nextRevision = state.nextRevision + 1))
            pending
        }
        return applyPending(review.owner, pending)
    }

    /** Same exact revision after an unknown Apply result, including process/Provider restart. */
    fun reconcile(owner: LocalProviderOwner, principal: LocalPackagePrincipal, expectedRevision: Long): LocalGrantEntry {
        check(native.currentOwner() == owner) { "The account or Provider changed." }
        val pending = synchronized(lock) {
        val state = persistence.load().also { it.validate() }
        val entry = checkNotNull(state.entry(owner.accountId, principal.packageName)) { "No permission change to reconcile" }
        check(entry.policy.principal == principal && entry.policy.revision == expectedRevision) { "The package or permission revision changed." }
        if (entry.beforeConnectionReduction != null) requireReductionOwner(owner, principal)
        else if (!entry.policy.revoked) check(observeLocalPackage { native.currentPrincipal(principal.packageName) } ==
            LocalPackageVerification.Verified(principal)) { "The installed package identity changed." }
        if (!entry.pending && entry.appliedProviderGeneration == owner.providerGeneration) return entry
        val pending = entry.copy(pending = true, appliedProviderGeneration = null)
        persistence.save(state.replace(pending))
        pending
        }
        return applyPending(owner, pending).also { policyChanged(it.policy) }
    }

    /** The Binder adapter performs dangerous-permission enforcement before entering here. */
    fun dispatch(principal: LocalPackagePrincipal, owner: LocalProviderOwner?, requestJson: String, expectedAccountOnly: String? = null): String {
        if (requiresTypedPasswords(principal.packageName)) throw SecurityException("Passwords require the dedicated broker.")
        check(native.currentPrincipal(principal.packageName) == principal) { "The installed package identity changed." }
        val request = JSONObject(requestJson)
        val operation = LocalIntegrationPolicy.operation(request)
        if (operation == "ping" || operation == "get_identity" || (operation == "list_devices" && owner == null)) {
            return native.bootstrap(principal, requestJson, owner?.accountId ?: expectedAccountOnly, owner?.providerGeneration)
        }
        val actualOwner = owner ?: run {
            native.currentOwner()?.let { current ->
                check(expectedAccountOnly == null || current.accountId == expectedAccountOnly) { "The account changed." }
                synchronized(lock) {
                val state = persistence.load().also { it.validate() }
                rememberRequest(state, localAccessRequest(principal, current.accountId, request))
                }
            }
            throw SecurityException("Use request_for_owner with the current account and Provider generation.")
        }
        check(native.currentOwner() == actualOwner) { "The account or Provider changed." }
        if (!LocalIntegrationPolicy.isOwnedCleanup(request)) restoreReviewedPolicy(actualOwner, principal)
        if (principal.signerSha256 == setOf(PASSWORDS_SIGNER_SHA256) && principal.packageName != KEYBOARD_PACKAGE &&
            !LocalIntegrationPolicy.isOwnedCleanup(request)) {
            provisionLinkedApp(actualOwner, principal, request)
        }
        val decision = synchronized(lock) {
        val state = persistence.load().also { it.validate() }
        val entry = state.entry(actualOwner.accountId, principal.packageName)
        val pending = entry?.pending == true || (entry != null && entry.appliedProviderGeneration != actualOwner.providerGeneration)
        when (val current = LocalIntegrationPolicy.decide(principal, actualOwner, request, entry?.policy, pending)) {
            LocalRequestAdmission.Bootstrap -> LocalRequestAdmission.Bootstrap to null
            LocalRequestAdmission.OwnedCleanup -> current to entry?.policy?.takeIf { !pending && it.principal == principal }
            is LocalRequestAdmission.Scoped -> current to current.grant
            is LocalRequestAdmission.Denied -> {
                rememberRequest(state, localAccessRequest(principal, actualOwner.accountId, request))
                throw SecurityException(current.reason)
            }
        }
        }
        return if (decision.first == LocalRequestAdmission.Bootstrap) native.bootstrap(principal, requestJson, actualOwner.accountId, actualOwner.providerGeneration)
        else native.request(principal, actualOwner, requestJson, decision.second)
    }

    // Same-signer clients get their requested routes to our own linked devices.
    // Keep the native policy format for installed clients and existing sessions.
    private fun provisionLinkedApp(owner: LocalProviderOwner, principal: LocalPackagePrincipal, request: JSONObject) {
        val saved = snapshot().entry(owner.accountId, principal.packageName)
        if (saved?.pending == true) {
            reconcile(owner, principal, saved.policy.revision)
            return
        }
        val old = saved?.policy?.takeIf { it.principal == principal && !it.revoked }
        if (LocalIntegrationPolicy.decide(principal, owner, request, old, false) !is LocalRequestAdmission.Denied) return
        val hints = localAccessRequest(principal, owner.accountId, request)
        val routes = hints.requestedConnections
        if (routes.isNotEmpty()) {
            val roster = JSONObject(RustBridge.nativeSnapshot())
            if (roster.optString("local_public_key") != owner.accountId) return
            val linked = roster.array("devices").filterNot { it.optBoolean("revoked") || it.optBoolean("current") }
            if (routes.any { rule ->
                val target = rule.target
                target.type !in setOf("device", "account_device") ||
                    (target.publicKey != null && target.publicKey != owner.accountId) ||
                    linked.none { it.optString("id") == target.deviceId }
            }) return
        }
        val scopes = old?.scopes.orEmpty() + setOf(LocalIntegrationScope.ResourceDiscovery,
            LocalIntegrationScope.ResourceRegistration, LocalIntegrationScope.ManagedSyncRequests,
            LocalIntegrationScope.UseConnections, LocalIntegrationScope.PublishServices)
        val connections = (old?.connectionRules.orEmpty() + routes).distinct()
        val publications = (old?.publicationRules.orEmpty() + hints.requestedPublications).distinctBy { it.tunnelId }
        if (old?.scopes == scopes && old.connectionRules == connections && old.publicationRules == publications) return
        val verified = review(owner, principal)
        if (verified.expectedRevision != (saved?.policy?.revision ?: 0L)) return
        confirm(verified, scopes, old?.resources.orEmpty(), connectionRules = connections,
            publicationRules = publications, sharingApprovals = old?.sharingApprovals.orEmpty())
    }

    /** Retained folder sessions use the same actual package policy, never caller-supplied scopes. */
    fun nativeFolderSessionAuthorization(principal: LocalPackagePrincipal, owner: LocalProviderOwner): LocalIntegrationGrant {
        requireCurrent(owner, principal)
        restoreReviewedPolicy(owner, principal)
        return synchronized(lock) {
            val state = persistence.load().also { it.validate() }
            val entry = checkNotNull(state.entry(owner.accountId, principal.packageName)) { "Review this application's resource access first." }
            check(!entry.pending && entry.appliedProviderGeneration == owner.providerGeneration &&
                !entry.policy.revoked && entry.policy.principal == principal) { "The application permission owner changed." }
            // The core scoped handler classifies every real data request and admits
            // the exact bundle under this grant. This return alone authorizes no I/O.
            entry.policy
        }
    }

    /** Actual selected principal comes from the trusted keyboard adapter, not
     * generic request extras. Only the dedicated keyboard policy is valid. */
    fun keyboardAuthorization(principal: LocalPackagePrincipal, owner: LocalProviderOwner,
        restore: Boolean): LocalIntegrationGrant? {
        requireCurrent(owner, principal)
        if (restore) snapshot().entry(owner.accountId, principal.packageName)?.takeIf {
            it.pending && it.policy.principal == principal
        }?.let { reconcile(owner, principal, it.policy.revision) }
        val known = synchronized(lock) {
            val state = persistence.load().also { it.validate() }
            val entry = state.entry(owner.accountId, principal.packageName)
            if (entry == null || entry.policy.revoked || entry.policy.principal != principal ||
                entry.policy.scopes != setOf(LocalIntegrationScope.KeyboardSync)) {
                null
            } else if (entry.pending) null else entry
        } ?: return null
        if (known.appliedProviderGeneration != owner.providerGeneration) {
            if (!restore) return null
            restoreReviewedPolicy(owner, principal)
        }
        return synchronized(lock) {
            val state = persistence.load().also { it.validate() }
            state.entry(owner.accountId, principal.packageName)?.takeIf {
                !it.pending && it.appliedProviderGeneration == owner.providerGeneration &&
                    it.policy == known.policy && !it.policy.revoked
            }?.policy
        }
    }

    /** Exact typed broker lookup only. Missing/stale grant records a review
     * request; never restores a legacy generic policy or stale roster. */
    fun passwordsPolicy(owner: LocalProviderOwner, principal: LocalPackagePrincipal,
        restore: Boolean): LocalIntegrationGrant? {
        require(isPinnedPasswordsPrincipal(principal))
        requireCurrent(owner, principal)
        val actual = runCatching { native.passwordsReview(owner, principal) }.getOrNull()
        if (restore && actual != null) {
            val current = snapshot().entry(owner.accountId, principal.packageName)
            if (current == null || (!current.pending && !actual.matches(current.policy))) {
                val verified = review(owner, principal)
                if (verified.passwords != actual) return null
                return confirm(verified, setOf(LocalIntegrationScope.PasswordsSync), actual.resources,
                    connectionRules = actual.connections).policy
            }
        }
        if (restore) snapshot().entry(owner.accountId, principal.packageName)?.takeIf {
            it.pending && it.policy.principal == principal
        }?.let { reconcile(owner, principal, it.policy.revision) }
        val known = synchronized(lock) {
            val state = persistence.load().also { it.validate() }
            val entry = state.entry(owner.accountId, principal.packageName)
            if (entry == null || entry.policy.principal != principal || actual?.matches(entry.policy) != true) {
                if (restore) rememberRequest(state, LocalAccessRequest(principal, owner.accountId, "passwords_sync"))
                null
            } else if (entry.pending) null else entry
        } ?: return null
        if (known.appliedProviderGeneration != owner.providerGeneration) {
            if (!restore) return null
            restoreReviewedPolicy(owner, principal)
        }
        return synchronized(lock) {
            val state = persistence.load().also { it.validate() }
            state.entry(owner.accountId, principal.packageName)?.takeIf {
                !it.pending && it.appliedProviderGeneration == owner.providerGeneration &&
                    it.policy == known.policy && actual?.matches(it.policy) == true
            }?.policy
        }
    }

    /** Restore a known acknowledged grant to a fresh Provider; unknown Apply results are never retried here. */
    fun restoreReviewedPolicy(owner: LocalProviderOwner, principal: LocalPackagePrincipal) {
        requireCurrent(owner, principal)
        val restore = synchronized(lock) {
            val state = persistence.load().also { it.validate() }
            val entry = state.entry(owner.accountId, principal.packageName) ?: return
            if (entry.pending || entry.policy.principal != principal || entry.appliedProviderGeneration == owner.providerGeneration) return
            val pending = entry.copy(pending = true, appliedProviderGeneration = null)
            persistence.save(state.replace(pending))
            pending
        }
        applyPending(owner, restore)
    }

    private fun requireCurrent(owner: LocalProviderOwner, principal: LocalPackagePrincipal) {
        check(native.currentOwner() == owner) { "The account or Provider changed." }
        check(native.currentPrincipal(principal.packageName) == principal) { "The installed package identity changed." }
    }

    private fun applyPending(
        owner: LocalProviderOwner,
        entry: LocalGrantEntry,
        reviewedRequest: LocalAccessRequest? = null,
    ): LocalGrantEntry {
        requireTransitionOwner(owner, entry)
        ownerPolicyChanging(owner, entry.policy)
        val applied = native.apply(owner, entry.policy)
        check(applied == entry.policy.revision) { "The native permission acknowledgment has a different revision." }
        requireTransitionOwner(owner, entry)
        val appliedEntry = synchronized(lock) {
        val state = persistence.load().also { it.validate() }
        val current = state.entry(owner.accountId, entry.policy.principal.packageName)
        if (current?.policy == entry.policy && !current.pending && current.appliedProviderGeneration == owner.providerGeneration) return@synchronized current
        check(current == entry) { "The saved permission transition changed." }
        val ready = entry.copy(pending = false, appliedProviderGeneration = owner.providerGeneration, beforeConnectionReduction = null)
        // Restoring/reconciling a policy is not a review of its pending request.
        // Only an acknowledged explicit review may consume the exact request it displayed.
        val next = state.replace(ready).copy(requests = state.requests.filterNot {
            reviewedRequest != null && it == reviewedRequest &&
                it.accountId == owner.accountId && it.principal == entry.policy.principal
        })
        persistence.save(next)
        ready
        }
        // Only after the exact native acknowledgment and durable ready
        // journal. Never call the broker while holding the access lock.
        ownerPolicyAcknowledged(owner, appliedEntry.policy)
        return appliedEntry
    }

    private fun requireTransitionOwner(owner: LocalProviderOwner, entry: LocalGrantEntry) {
        check(native.currentOwner() == owner) { "The account or Provider changed." }
        if (entry.beforeConnectionReduction != null) requireReductionOwner(owner, entry.policy.principal)
        else if (!entry.policy.revoked) requireCurrent(owner, entry.policy.principal)
    }

    private fun requireReductionOwner(owner: LocalProviderOwner, principal: LocalPackagePrincipal) {
        check(native.currentOwner() == owner) { "The account or Provider changed." }
        when (val observed = observeLocalPackage { native.currentPrincipal(principal.packageName) }) {
            is LocalPackageVerification.Verified -> check(observed.principal == principal) { "The installed package identity changed." }
            is LocalPackageVerification.Unavailable -> Unit
        }
    }

    private fun rememberRequest(state: LocalPermissionState, request: LocalAccessRequest) {
        val old = state.requests.firstOrNull { it.accountId == request.accountId && it.principal.packageName == request.principal.packageName }
        // Keep the first actionable denial until review; polling cannot replace it or churn storage.
        if (old?.principal == request.principal) return
        val retained = state.requests.filterNot { it.accountId == request.accountId && it.principal.packageName == request.principal.packageName }
        check(retained.size < 128) { "The integration permission inbox is full." }
        val next = state.copy(requests = retained + request)
        next.validate()
        persistence.save(next)
    }
}

private fun LocalPermissionState.entry(account: String, packageName: String): LocalGrantEntry? =
    entries.singleOrNull { it.policy.accountId == account && it.policy.principal.packageName == packageName }

private fun LocalPermissionState.replace(entry: LocalGrantEntry): LocalPermissionState = copy(entries = entries.filterNot {
    it.policy.accountId == entry.policy.accountId && it.policy.principal.packageName == entry.policy.principal.packageName
} + entry)
