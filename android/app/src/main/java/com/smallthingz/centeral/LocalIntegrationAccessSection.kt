package com.smallthingz.centeral

import android.content.pm.PackageManager
import android.view.View
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject
import smallthingz.ui.text.NativeTypographyRole
import java.util.concurrent.atomic.AtomicBoolean

private data class PreparedLocalPermissions(
    val review: LocalPermissionReview,
    val snapshot: JSONObject,
    val choices: List<LocalResourceChoice>,
    val requestedConnections: List<LocalConnectionRule>,
    val requestedPublications: List<LocalPublicationRule>,
    val entry: LocalGrantEntry?,
    val allowGrant: Boolean,
    val savedAppFolderCount: Int?,
    val appFolderCountError: String?,
    val sharingOnly: Boolean = false,
    val verificationIssue: LocalPackageVerificationIssue? = null,
    val gate: LocalPermissionReviewGate = LocalPermissionReviewGate(review),
)

internal fun localPermissionReviewOpenError(failure: Throwable?): String? = when (failure) {
    null -> null
    is PackageManager.NameNotFoundException -> LocalPackageVerificationIssue.AppUnavailable.message
    is LocalPackageVerificationException -> failure.issue.message
    else -> failure.message?.takeIf { it.isNotBlank() } ?: "Could not open the permission review."
}

private const val UNCONFIRMED_PERMISSION_SUBMISSION =
    "Permission submission was not confirmed. Refresh its status before another action."

// A readable snapshot does not acknowledge the action, nor does a failed read undo it.
internal fun localPermissionWorkError(submission: Result<*>, statusRead: Result<*>): String? {
    submission.exceptionOrNull()?.let { failure ->
        return failure.message?.takeIf { it.isNotBlank() } ?: UNCONFIRMED_PERMISSION_SUBMISSION
    }
    return statusRead.exceptionOrNull()?.let { failure ->
        failure.message?.takeIf { it.isNotBlank() } ?: "Could not read the permission status after submission."
    }
}

/** Main's account owner admits mutations. Admitted work can finish after this page closes. */
internal class NativeLocalIntegrationAccessSection(private val ui: CenteralNativeUi) : AutoCloseable {
    private class Binding(
        val catalog: LocalAccessCatalogBinding,
        val registeredApps: List<JSONObject>,
        val enabled: Boolean,
        val onPermissionWork: (() -> Unit) -> Boolean,
        val readSavedAppFolderCount: suspend (LocalProviderOwner, String) -> Int?,
        val onManageAppFolders: (String) -> Unit,
    )

    private val app = ui.context.applicationContext
    private val access by lazy { LocalIntegrationRuntime.access(app) }
    private val providerRequests = BuiltinProviderRequests(app)
    private val sharingReader = LocalSharingReader(
        currentOwner = LocalIntegrationRuntime::owner,
        currentPrincipal = { installedLocalPackage(app, it) },
        snapshot = { JSONObject(RustBridge.nativeSnapshot()) },
        requestGroup = { permission, groupId -> JSONObject(RustBridge.nativeRequestForOwner(permission.principal.packageName,
            JSONObject().put("operation", "get_group_access_snapshot").put("group_id", groupId).toString(),
            permission.owner.accountId, permission.owner.providerGeneration)) },
    )
    private val content = NativeLocalContent(ui)
    val view: View get() = content.view
    private var session: Session? = null
    private var closed = false

    private val attachment = object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(view: View) = Unit

        override fun onViewDetachedFromWindow(view: View) {
            session?.close()
            session = null
        }
    }

    init { view.addOnAttachStateChangeListener(attachment) }

    fun bind(
        snapshot: JSONObject,
        accountGeneration: Long,
        enabled: Boolean,
        onPermissionWork: (() -> Unit) -> Boolean,
        readSavedAppFolderCount: suspend (LocalProviderOwner, String) -> Int?,
        onManageAppFolders: (String) -> Unit,
    ) {
        if (closed) return
        val account = snapshot.getString("local_public_key")
        val registeredApps = snapshot.getJSONArray("apps").let { array ->
            (0 until array.length()).map { array.getJSONObject(it) }
        }
        val registeredIds = registeredApps.map { it.getString("id") }.distinct().sorted()
        val binding = Binding(LocalAccessCatalogBinding(account, accountGeneration, registeredIds), registeredApps,
            enabled, onPermissionWork, readSavedAppFolderCount, onManageAppFolders)
        val previous = session
        if (previous != null && previous.account == account && previous.accountGeneration == accountGeneration) {
            previous.bind(binding)
        } else {
            previous?.close()
            content.render {}
            val fresh = Session(account, accountGeneration, binding)
            session = fresh
            fresh.loadCatalog()
        }
    }

    override fun close() {
        if (closed) return
        closed = true
        view.removeOnAttachStateChangeListener(attachment)
        session?.close()
        session = null
        content.close()
    }

    private inner class Session(
        val account: String,
        val accountGeneration: Long,
        private var binding: Binding,
    ) : AutoCloseable {
        private val lifetime = AtomicBoolean(true)
        private val catalogRefresh = LocalAccessCatalogRefresh()
        private var catalogJob: Job? = null
        private var prepareJob: Job? = null
        private var catalog: LocalAccessCatalog? = null
        private var state: LocalPermissionState? = null
        private var prepared: PreparedLocalPermissions? = null
        private var permissionDialog: NativeLocalPermissionDialog? = null
        private var sharingDialog: NativeLocalSharingDialog? = null
        private var error: String? = null
        private var busy = false
        private var loading = false
        private var refreshing = false
        private var refreshError: String? = null
        private val enabled get() = binding.enabled
        private val uiScope get() = ui.scope

        fun bind(next: Binding) {
            val catalogChanged = binding.catalog != next.catalog
            binding = next
            if (catalogChanged && !busy) loadCatalog() else render()
        }

        private fun refresh() {
            if (loading || refreshing || busy) return
            error = null
            loadCatalog()
        }

        fun loadCatalog() {
            if (!lifetime.get() || busy) return
            catalogJob?.cancel()
            val catalogBinding = binding.catalog
            val ticket = catalogRefresh.begin(catalogBinding)
            refreshing = true
            render()
            catalogJob = uiScope.launch {
                try {
                    val result = withContext(Dispatchers.IO) {
                        localPackageReviewResult {
                            val labels = mutableMapOf<String, LocalInstalledAppLabel>()
                            val loaded = loadLocalAccessCatalog(catalogBinding, access::snapshot) { packageName ->
                                val principal = try {
                                    installedLocalPackage(app, packageName)
                                } catch (_: PackageManager.NameNotFoundException) {
                                    null
                                }
                                if (principal != null) {
                                    // Label lookup is cosmetic; a missing label must not hide an installed app.
                                    val label = localPackageReviewResult {
                                        @Suppress("DEPRECATION")
                                        val info = app.packageManager.getApplicationInfo(packageName, 0)
                                        check(info.packageName == principal.packageName && info.uid == principal.uid)
                                        val text = info.loadLabel(app.packageManager).toString().trim()
                                        check(installedLocalPackage(app, packageName) == principal)
                                        text.takeIf { it.isNotEmpty() }
                                    }.getOrNull()
                                    if (label != null) labels[packageName] = LocalInstalledAppLabel(principal, label)
                                }
                                principal
                            }
                            loaded.copy(installedLabels = labels)
                        }
                    }
                    currentCoroutineContext().ensureActive()
                    if (!lifetime.get()) return@launch
                    val update = catalogRefresh.complete(ticket, result) ?: return@launch
                    if (update.error == null) {
                        catalog = update.catalog
                        state = update.catalog?.permissions
                    }
                    refreshError = update.error
                    refreshing = false
                    render()
                } finally {
                    catalogRefresh.cancel(ticket)
                }
            }
        }

        private fun open(packageName: String, sharingOnly: Boolean = false) {
            if (!lifetime.get() || loading || refreshing || busy || !enabled || prepared != null) return
            val readSavedAppFolderCount = binding.readSavedAppFolderCount
            loading = true
            error = null
            render()
            prepareJob = uiScope.launch {
                try {
                    val result = withContext(Dispatchers.IO) { localPackageReviewResult {
                        val owner = checkNotNull(LocalIntegrationRuntime.owner()) { "The Provider is unavailable." }
                        check(owner.accountId == account) { "The account changed." }
                        val saved = access.snapshot()
                        val entry = saved.entries.singleOrNull { it.policy.accountId == account && it.policy.principal.packageName == packageName }
                        val verification = observeLocalPackage { installedLocalPackage(app, packageName) }
                        val installed = (verification as? LocalPackageVerification.Verified)?.principal
                        if (sharingOnly) check(installed != null && entry?.pending != true) {
                            "Reconcile saved permissions and verify the installed app before approving a sharing action."
                        }
                        val review = if (installed != null && entry?.pending != true) access.review(owner, installed)
                            else access.reviewExisting(owner, packageName)
                        check(localPermissionEntryMatchesReview(entry, review)) {
                            "The saved permissions changed during review. Open them again to review the current choices."
                        }
                        if (requiresTypedPasswords(packageName)) {
                            check(!sharingOnly) { "Passwords use their dedicated review." }
                            // Dedicated review metadata is carried on the typed
                            // review, not manufactured from the generic snapshot.
                            check(LocalIntegrationRuntime.owner() == owner) { "The Provider changed during review." }
                            return@localPackageReviewResult PreparedLocalPermissions(
                                review, JSONObject(), emptyList(), emptyList(), emptyList(), entry,
                                installed == review.principal && isPinnedPasswordsPrincipal(review.principal),
                                null, null, false, (verification as? LocalPackageVerification.Unavailable)?.issue)
                        }
                        val fresh = JSONObject(RustBridge.nativeSnapshot())
                        check(fresh.getString("local_public_key") == account && LocalIntegrationRuntime.owner() == owner) { "The Provider changed during permission review." }
                        val impact = localPackageReviewResult { readSavedAppFolderCount(owner, packageName) }
                        check(LocalIntegrationRuntime.owner() == owner) { "The Provider changed during folder review." }
                        val request = review.request
                        PreparedLocalPermissions(review, fresh, localResourceChoices(fresh, packageName),
                            request?.requestedConnections.orEmpty(), request?.requestedPublications.orEmpty(), entry,
                            installed == review.principal, impact.getOrNull(), impact.exceptionOrNull()?.message, sharingOnly,
                            (verification as? LocalPackageVerification.Unavailable)?.issue)
                    } }
                    currentCoroutineContext().ensureActive()
                    if (!lifetime.get()) return@launch
                    prepared = result.getOrNull()
                    error = localPermissionReviewOpenError(result.exceptionOrNull())
                } finally {
                    if (lifetime.get()) {
                        loading = false
                        render()
                    }
                }
            }
        }

        private fun readSharingOwned(selected: PreparedLocalPermissions, choice: LocalResourceChoice, groupId: String,
            action: LocalSharingAction): LocalSharingReview {
            check(selected.allowGrant && selected.entry?.pending != true) { "Open a current installed-app permission review." }
            return sharingReader.readOwned(selected.review, choice, groupId, action)
        }

        private fun readSharing(selected: PreparedLocalPermissions, choice: LocalResourceChoice, groupId: String,
            action: LocalSharingAction): LocalSharingReview =
            providerRequests.desktop(selected.review.owner.accountId, accountGeneration) {
                readSharingOwned(selected, choice, groupId, action)
            }

        private fun perform(action: (PreparedLocalPermissions) -> Unit) {
            val selected = prepared ?: return
            if (!lifetime.get() || busy || !enabled || !selected.gate.begin()) return
            busy = true
            error = null
            render()
            val admission = runCatching { binding.onPermissionWork {
                val result = runCatching { action(selected) }
                val refreshed = runCatching { access.snapshot() }
                selected.gate.complete()
                uiScope.launch {
                    if (!lifetime.get()) return@launch
                    busy = false
                    refreshed.onSuccess { state = it }
                    error = localPermissionWorkError(result, refreshed)
                    // Never rebase an old resource/target snapshot onto a newer permission revision.
                    retireReview()
                    loadCatalog()
                }
                result.getOrThrow()
            } }
            if (admission.isFailure) {
                selected.gate.complete()
                retireReview()
                busy = false
                error = UNCONFIRMED_PERMISSION_SUBMISSION
                loadCatalog()
            } else if (!admission.getOrThrow()) {
                selected.gate.notAdmitted()
                busy = false
                error = "Another account operation is finishing. Try again when it completes."
                render()
            }
        }

        private fun dismissReview() {
            if (busy) return
            retireReview()
            render()
        }

        private fun retireReview() {
            prepared = null
            permissionDialog?.close()
            permissionDialog = null
            sharingDialog?.close()
            sharingDialog = null
        }

        private fun render() {
            if (!lifetime.get()) return
            val registeredApps = binding.registeredApps
            val registeredIds = registeredApps.map { it.getString("id") }.distinct().sorted()
            content.render {
                text("Local app permissions", NativeTypographyRole.TITLE_LARGE)
                action(if (loading || refreshing) "Loading permissions..." else "Refresh",
                    !loading && !refreshing && !busy, key = "refresh", onClick = ::refresh)
                error?.let { error(it) }
                refreshError?.takeUnless { it == error }?.let { error(it) }
                val saved = state
                if (saved != null) {
                    val entries = saved.entries.filter { it.policy.accountId == account }
                    val requests = saved.requests.filter { it.accountId == account }
                    val packages = catalog?.copy(permissions = saved)?.packageNames(registeredIds).orEmpty()
                    val installedPackages = catalog?.installedPackages.orEmpty()
                    if (packages.isEmpty()) text("No app access to review on this device.", muted = true)
                    for (packageName in packages) {
                        val displayName = registeredApps.singleOrNull { it.getString("id") == packageName }
                            ?.let { it.opt("display_name") as? String }?.takeIf { it.isNotBlank() }
                            ?: catalog?.installedLabels?.get(packageName)?.takeIf { packageName in installedPackages }?.text
                        val entry = entries.singleOrNull { it.policy.principal.packageName == packageName }
                        val request = requests.singleOrNull { it.principal.packageName == packageName }
                        nativeLocalAccessCard(
                            displayName = displayName, packageName = packageName, entry = entry, request = request,
                            installedPrincipal = catalog?.installedLabels?.get(packageName)?.principal
                                ?.takeIf { packageName in installedPackages },
                            installed = packageName in installedPackages,
                            reviewEnabled = enabled && !busy && !loading && !refreshing &&
                                (entry != null || packageName in installedPackages),
                            sharingEnabled = enabled && !busy && !loading && !refreshing && entry?.pending != true &&
                                packageName in installedPackages,
                            onReview = { open(packageName) }, onSharing = { open(packageName, sharingOnly = true) },
                        )
                    }
                }
            }
            val selected = prepared ?: return
            if (permissionDialog == null && sharingDialog == null) showReview(selected)
            permissionDialog?.bind(busy, error, displayName = reviewedDisplayName(selected))
            sharingDialog?.bind(enabled, busy, error)
        }

        private fun reviewedDisplayName(selected: PreparedLocalPermissions): String? =
            catalog?.installedLabels?.get(selected.review.principal.packageName)
                ?.takeIf { selected.allowGrant && it.principal == selected.review.principal }?.text

        private fun showReview(selected: PreparedLocalPermissions) {
            if (selected.sharingOnly) sharingDialog = NativeLocalSharingDialog(
                ui = ui,
                permission = selected.review, snapshot = selected.snapshot, existing = selected.entry,
                loadReview = { choice, groupId, action -> withContext(Dispatchers.IO) { readSharing(selected, choice, groupId, action) } },
                onConfirm = { approved, choice -> perform {
                    check(approved.permission == it.review) { "The permission review changed." }
                    approved.requireSameReview(readSharingOwned(it, choice, approved.approval.groupId, approved.approval.action))
                    val previous = it.entry?.policy?.takeUnless { policy -> policy.revoked }
                    // Sharing approval does not display or consume the connection/publication inbox.
                    access.confirm(it.review.copy(request = null), previous?.scopes.orEmpty(), previous?.resources.orEmpty(),
                        connectionRules = previous?.connectionRules.orEmpty(), publicationRules = previous?.publicationRules.orEmpty(),
                        sharingApprovals = localAppendSharingApproval(it.entry?.policy, approved))
                } },
                onDismiss = ::dismissReview,
            ) else permissionDialog = NativeLocalPermissionDialog(
                ui = ui,
                displayName = reviewedDisplayName(selected),
                review = selected.review, snapshot = selected.snapshot, choices = selected.choices,
                requestedConnections = selected.requestedConnections, requestedPublications = selected.requestedPublications,
                existing = selected.entry, allowGrant = selected.allowGrant,
                verificationIssue = selected.verificationIssue,
                savedAppFolderCount = selected.savedAppFolderCount, appFolderCountError = selected.appFolderCountError,
                onConfirm = { scopes, resources, connections, publications, sharing -> perform {
                    if (it.allowGrant) access.confirm(it.review, scopes, resources, connectionRules = connections,
                        publicationRules = publications, sharingApprovals = sharing)
                    else access.reduceSavedConnections(it.review, connections)
                } },
                onRevoke = { perform { access.confirm(it.review, emptySet(), emptyList(), revoke = true) } },
                onReconcile = { perform { access.reconcile(it.review.owner, it.review.principal, checkNotNull(it.entry).policy.revision) } },
                onManageAppFolders = {
                    if (!busy) {
                        dismissReview()
                        binding.onManageAppFolders(selected.review.principal.packageName)
                    }
                },
                onDismiss = ::dismissReview,
            )
        }

        override fun close() {
            lifetime.set(false)
            catalogJob?.cancel()
            prepareJob?.cancel()
            retireReview()
        }
    }
}

/** Presentation only. The enclosing section still owns fresh review and admission. */
internal fun NativeLocalContent.nativeLocalAccessCard(
    displayName: String?,
    packageName: String,
    entry: LocalGrantEntry?,
    request: LocalAccessRequest?,
    installedPrincipal: LocalPackagePrincipal?,
    installed: Boolean,
    reviewEnabled: Boolean,
    sharingEnabled: Boolean,
    onReview: () -> Unit,
    onSharing: () -> Unit,
) {
    val capabilitySummary = localSavedCapabilitySummary(entry, request, installedPrincipal)
    section(packageName, grouped = true) {
        title(displayName ?: "Application", key = "app name")
        small("Application ID: $packageName")
        if (capabilitySummary != null) nativeLocalSavedCapabilities(capabilitySummary)
        else text(when {
            entry?.pending == true -> "Permission change needs reconciliation"
            entry?.policy?.revoked == true -> "App access revoked"
            entry == null && request == null -> "No local permissions saved"
            entry == null -> "Local access request needs review"
            (installedPrincipal != null && installedPrincipal != entry.policy.principal) ||
                (request != null && request.principal != entry.policy.principal) -> "Installed package identity needs review"
            else -> "Local permissions saved"
        }, key = "review status", muted = true)
        request?.let { small("Requested: ${LocalIntegrationPolicy.requestTitle(it.operation)}") }
        if (entry == null && !installed && request != null) {
            small("This app is unavailable on this device. Refresh after it becomes available.")
        }
        if (entry != null && !installed) {
            val savedServices = if (installedPrincipal == null && !entry.pending && !entry.policy.revoked &&
                (request == null || request.principal == entry.policy.principal)) {
                entry.policy.connectionRules.savedOutgoingTunnels().size
            } else 0
            small(when (savedServices) {
                0 -> "Centeral could not verify this app at the last refresh. Use Refresh to check again. Saved permissions can still be reviewed."
                1 -> "App unverified at last refresh. Review access to 1 saved remote service."
                else -> "App unverified at last refresh. Review access to $savedServices saved remote services."
            }, key = "unverified warning")
        }
        action("Review permissions", reviewEnabled, tier = CenteralButtonTier.OUTLINED, onClick = onReview)
        // Keep transient loading/busy states in place; unavailable apps need review first.
        if (installed && entry?.pending != true) {
            action("Approve one sharing change", sharingEnabled, onClick = onSharing)
        }
    }
}


/** Saved-policy presentation only. This does not determine current native admission. */
internal data class LocalSavedCapabilitySummary(val visibleItems: List<String>, val remainingItems: Int)

internal fun localSavedCapabilitySummary(
    entry: LocalGrantEntry?,
    request: LocalAccessRequest?,
    installedPrincipal: LocalPackagePrincipal?,
): LocalSavedCapabilitySummary? {
    val policy = entry?.policy ?: return null
    if (entry.pending || policy.revoked || installedPrincipal != policy.principal ||
        (request != null && request.principal != policy.principal)) return null
    val items = buildList {
        if (policy.resources.isNotEmpty()) {
            val rights = listOf(
                policy.resources.count { it.read } to "read",
                policy.resources.count { it.write } to "write",
                policy.resources.count { it.share } to "share",
            ).filter { it.first > 0 }.joinToString(" · ") { (count, right) -> "$count $right" }
            add("Resources: $rights")
        }
        LocalIntegrationScope.entries.filter { it in policy.scopes }.forEach { add(it.title) }
        if (policy.connectionRules.isNotEmpty()) {
            val count = policy.connectionRules.size
            add("$count saved connection ${if (count == 1) "rule" else "rules"}")
        }
        if (policy.publicationRules.isNotEmpty()) {
            val count = policy.publicationRules.size
            add("$count saved publication ${if (count == 1) "rule" else "rules"}")
        }
        if (policy.sharingApprovals.isNotEmpty()) {
            val count = policy.sharingApprovals.size
            add("$count saved one-change sharing ${if (count == 1) "approval" else "approvals"}")
        }
    }
    return LocalSavedCapabilitySummary(items.take(3), (items.size - 3).coerceAtLeast(0))
}

internal fun NativeLocalContent.nativeLocalSavedCapabilities(summary: LocalSavedCapabilitySummary) {
    section("saved capabilities") {
        text("Saved capabilities", NativeTypographyRole.LABEL_MEDIUM, muted = true)
        if (summary.visibleItems.isEmpty()) small("No capabilities saved")
        else summary.visibleItems.forEach { small(it) }
        if (summary.remainingItems > 0) small(
            "${summary.remainingItems} more saved ${if (summary.remainingItems == 1) "item" else "items"} · Review permissions",
        )
    }
}
