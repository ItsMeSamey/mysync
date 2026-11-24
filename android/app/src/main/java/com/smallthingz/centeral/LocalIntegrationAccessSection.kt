package com.smallthingz.centeral

import android.content.pm.PackageManager
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject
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

/** Main passes its existing account-operation owner; accepted mutations outlive this composition. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun LocalIntegrationAccessSection(
    snapshot: JSONObject,
    accountGeneration: Long,
    enabled: Boolean,
    onPermissionWork: (() -> Unit) -> Boolean,
    readSavedAppFolderCount: suspend (LocalProviderOwner, String) -> Int?,
    onManageAppFolders: (String) -> Unit,
) {
    val app = LocalContext.current.applicationContext
    val account = snapshot.getString("local_public_key")
    val registeredApps = snapshot.getJSONArray("apps").let { array ->
        (0 until array.length()).map { array.getJSONObject(it) }
    }
    val registeredIds = registeredApps.map { it.getString("id") }.distinct().sorted()
    val catalogBinding = LocalAccessCatalogBinding(account, accountGeneration, registeredIds)
    val catalogRefresh = remember { LocalAccessCatalogRefresh() }
    var catalog by remember(account, accountGeneration) { mutableStateOf<LocalAccessCatalog?>(null) }
    var refreshRequest by remember(account, accountGeneration) { mutableStateOf(0L) }
    val lifetime = remember(account, accountGeneration) { AtomicBoolean(true) }
    DisposableEffect(lifetime) { onDispose { lifetime.set(false) } }
    val access = remember(app) { LocalIntegrationRuntime.access(app) }
    val providerRequests = remember(app) { BuiltinProviderRequests(app) }
    val sharingReader = remember(app) { LocalSharingReader(
        currentOwner = LocalIntegrationRuntime::owner,
        currentPrincipal = { installedLocalPackage(app, it) },
        snapshot = { JSONObject(RustBridge.nativeSnapshot()) },
        requestGroup = { permission, groupId -> JSONObject(RustBridge.nativeRequestForOwner(permission.principal.packageName,
            JSONObject().put("operation", "get_group_access_snapshot").put("group_id", groupId).toString(),
            permission.owner.accountId, permission.owner.providerGeneration)) },
    ) }
    val uiScope = rememberCoroutineScope()
    var state by remember(account, accountGeneration) { mutableStateOf<LocalPermissionState?>(null) }
    var prepared by remember(account, accountGeneration) { mutableStateOf<PreparedLocalPermissions?>(null) }
    var error by remember(account, accountGeneration) { mutableStateOf<String?>(null) }
    var busy by remember(account, accountGeneration) { mutableStateOf(false) }
    var loading by remember(account, accountGeneration) { mutableStateOf(false) }
    var refreshing by remember(account, accountGeneration) { mutableStateOf(false) }
    var refreshError by remember(account, accountGeneration) { mutableStateOf<String?>(null) }

    fun refresh() {
        if (loading || refreshing || busy) return
        error = null
        refreshRequest++
    }

    LaunchedEffect(catalogBinding, refreshRequest, busy) {
        if (busy) return@LaunchedEffect
        val ticket = catalogRefresh.begin(catalogBinding)
        refreshing = true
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
            if (!lifetime.get()) return@LaunchedEffect
            val update = catalogRefresh.complete(ticket, result) ?: return@LaunchedEffect
            if (update.error == null) {
                catalog = update.catalog
                state = update.catalog?.permissions
            }
            refreshError = update.error
            refreshing = false
        } finally {
            catalogRefresh.cancel(ticket)
        }
    }

    fun open(packageName: String, sharingOnly: Boolean = false) {
        if (loading || refreshing || busy || !enabled) return
        loading = true
        error = null
        uiScope.launch {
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
                error = when (val failure = result.exceptionOrNull()) {
                    is PackageManager.NameNotFoundException -> LocalPackageVerificationIssue.AppUnavailable.message
                    is LocalPackageVerificationException -> failure.issue.message
                    else -> failure?.message
                }
            } finally {
                if (lifetime.get()) loading = false
            }
        }
    }

    fun readSharingOwned(selected: PreparedLocalPermissions, choice: LocalResourceChoice, groupId: String,
        action: LocalSharingAction): LocalSharingReview {
        check(selected.allowGrant && selected.entry?.pending != true) { "Open a current installed-app permission review." }
        return sharingReader.readOwned(selected.review, choice, groupId, action)
    }

    fun readSharing(selected: PreparedLocalPermissions, choice: LocalResourceChoice, groupId: String,
        action: LocalSharingAction): LocalSharingReview =
        providerRequests.desktop(selected.review.owner.accountId, accountGeneration) {
            readSharingOwned(selected, choice, groupId, action)
        }

    fun perform(action: (PreparedLocalPermissions) -> Unit) {
        val selected = prepared ?: return
        if (busy || !enabled) return
        if (!selected.gate.begin()) return
        busy = true
        error = null
        val admission = runCatching { onPermissionWork {
            val result = runCatching { action(selected) }
            val refreshed = runCatching { access.snapshot() }
            selected.gate.complete()
            uiScope.launch {
                if (!lifetime.get()) return@launch
                busy = false
                refreshed.onSuccess { state = it }
                error = result.exceptionOrNull()?.message ?: refreshed.exceptionOrNull()?.message
                // Never rebase an old resource/target snapshot onto a newer permission revision.
                prepared = null
            }
            result.getOrThrow()
        } }
        if (admission.isFailure) {
            selected.gate.complete()
            prepared = null; busy = false
            error = "Permission submission was not confirmed. Refresh its status before another action."
        } else if (!admission.getOrThrow()) {
            selected.gate.notAdmitted()
            busy = false; error = "Another account operation is finishing. Try again when it completes."
        }
    }

    FlowRow(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween,
        verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text("Local app permissions", style = MaterialTheme.typography.titleLarge,
            modifier = Modifier.align(Alignment.CenterVertically))
        TextButton(enabled = !loading && !refreshing && !busy, onClick = ::refresh) {
            Text(if (loading || refreshing) "Loading permissions..." else "Refresh")
        }
    }
    error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
    refreshError?.takeUnless { it == error }?.let { Text(it, color = MaterialTheme.colorScheme.error) }
    val saved = state
    if (saved != null) {
        val entries = saved.entries.filter { it.policy.accountId == account }
        val requests = saved.requests.filter { it.accountId == account }
        val packages = catalog?.copy(permissions = saved)?.packageNames(registeredIds).orEmpty()
        val installedPackages = catalog?.installedPackages.orEmpty()
        if (packages.isEmpty()) Text("No app access to review on this device.",
            style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        for (packageName in packages) {
            val displayName = registeredApps.singleOrNull { it.getString("id") == packageName }
                ?.let { it.opt("display_name") as? String }?.takeIf { it.isNotBlank() }
                ?: catalog?.installedLabels?.get(packageName)?.takeIf { packageName in installedPackages }?.text
            val entry = entries.singleOrNull { it.policy.principal.packageName == packageName }
            val request = requests.singleOrNull { it.principal.packageName == packageName }
            LocalIntegrationAccessCard(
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
    prepared?.let { selected ->
        if (selected.sharingOnly) LocalIntegrationSharingDialog(
            permission = selected.review, snapshot = selected.snapshot, existing = selected.entry,
            enabled = enabled, busy = busy, error = error,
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
            onDismiss = { if (!busy) prepared = null },
        ) else LocalIntegrationPermissionDialog(
            displayName = catalog?.installedLabels?.get(selected.review.principal.packageName)
                ?.takeIf { selected.allowGrant && it.principal == selected.review.principal }?.text,
            review = selected.review, snapshot = selected.snapshot, choices = selected.choices,
            requestedConnections = selected.requestedConnections, requestedPublications = selected.requestedPublications,
            existing = selected.entry, allowGrant = selected.allowGrant,
            verificationIssue = selected.verificationIssue,
            savedAppFolderCount = selected.savedAppFolderCount, appFolderCountError = selected.appFolderCountError,
            busy = busy, error = error,
            onConfirm = { scopes, resources, connections, publications, sharing -> perform {
                if (it.allowGrant) access.confirm(it.review, scopes, resources, connectionRules = connections,
                    publicationRules = publications, sharingApprovals = sharing)
                else access.reduceSavedConnections(it.review, connections)
            } },
            onRevoke = { perform { access.confirm(it.review, emptySet(), emptyList(), revoke = true) } },
            onReconcile = { perform { access.reconcile(it.review.owner, it.review.principal, checkNotNull(it.entry).policy.revision) } },
            onManageAppFolders = { if (!busy) { prepared = null; onManageAppFolders(selected.review.principal.packageName) } },
            onDismiss = { if (!busy) prepared = null },
        )
    }
}
/** Presentation only; the enclosing section still owns fresh review and admission. */
@Composable
internal fun LocalIntegrationAccessCard(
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
    Card(Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(displayName ?: "Application", style = MaterialTheme.typography.titleSmall)
            Text("Application ID: $packageName", style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
            if (capabilitySummary != null) LocalSavedCapabilities(capabilitySummary)
            else Text(when {
                entry?.pending == true -> "Permission change needs reconciliation"
                entry?.policy?.revoked == true -> "App access revoked"
                entry == null && request == null -> "No local permissions saved"
                entry == null -> "Local access request needs review"
                (installedPrincipal != null && installedPrincipal != entry.policy.principal) ||
                    (request != null && request.principal != entry.policy.principal) -> "Installed package identity needs review"
                else -> "Local permissions saved"
            }, style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
            request?.let { Text("Requested: ${LocalIntegrationPolicy.requestTitle(it.operation)}", style = MaterialTheme.typography.bodySmall) }
            if (entry == null && !installed && request != null) {
                Text("This app is unavailable on this device. Refresh after it becomes available.",
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            if (entry != null && !installed) {
                val savedServices = if (installedPrincipal == null && !entry.pending && !entry.policy.revoked &&
                    (request == null || request.principal == entry.policy.principal)) {
                    entry.policy.connectionRules.savedOutgoingTunnels().size
                } else 0
                Text(when (savedServices) {
                    0 -> "Centeral could not verify this app at the last refresh. Use Refresh to check again. Saved permissions can still be reviewed."
                    1 -> "App unverified at last refresh. Review access to 1 saved remote service."
                    else -> "App unverified at last refresh. Review access to $savedServices saved remote services."
                },
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            OutlinedButton(enabled = reviewEnabled, onClick = onReview,
                colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.primary),
            ) { Text("Review permissions") }
            // Keep transient loading/busy states in place; unavailable apps need review first.
            if (installed && entry?.pending != true) {
                TextButton(enabled = sharingEnabled, onClick = onSharing) { Text("Approve one sharing change") }
            }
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

@Composable
internal fun LocalSavedCapabilities(summary: LocalSavedCapabilitySummary) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text("Saved capabilities", style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant)
        if (summary.visibleItems.isEmpty()) Text("No capabilities saved", style = MaterialTheme.typography.bodySmall)
        else summary.visibleItems.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
        if (summary.remainingItems > 0) Text(
            "${summary.remainingItems} more saved ${if (summary.remainingItems == 1) "item" else "items"} · Review permissions",
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}
