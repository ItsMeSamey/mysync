package com.smallthingz.centeralsync

import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** A discovered folder, bound to the calling app, account, Provider and complete resource bundle. */
class ApplicationAvailableFolder internal constructor(
    internal val appId: String,
    val accountId: String,
    internal val providerGeneration: String,
    internal val available: AvailableSet,
    internal val bundle: List<SyncResourceIdentity>,
) {
    val id: String get() = available.id
    val name: String get() = available.name
    val canWrite: Boolean get() = available.canWrite == true
    /** Public identities from this discovery; attach still revalidates the opaque selection. */
    val resources: List<ApplicationSyncResource> get() = bundle.map { ApplicationSyncResource(it.id, it.publicKey, it.kind) }
}

data class ApplicationSyncDiscovery internal constructor(
    val accountId: String,
    val groups: List<Group>,
    val available: List<ApplicationAvailableFolder>,
)

class ApplicationSharingRequired internal constructor(val groupId: String, cause: Throwable) :
    IllegalStateException("Review and confirm this folder's sharing with group $groupId before syncing.", cause)

data class ApplicationSyncAccess(val providerInstalled: Boolean, val permissionGranted: Boolean)

data class ApplicationSyncResource(val id: String, val publicKey: String, val kind: String)

/** Immutable configuration snapshot. Refresh it after sync, mode changes or other configuration edits. */
class ApplicationSyncFolder internal constructor(internal val appId: String, internal val saved: SyncSet) {
    val id: String get() = saved.id
    val name: String get() = saved.name
    val treeUri: Uri get() = Uri.parse(saved.treeUri)
    val accountId: String get() = checkNotNull(saved.accountId)
    val mode: SyncMode get() = saved.mode
    val groupIds: Set<String> get() = saved.groupIds.toSet()
    val lastSyncActivityMs: Long get() = saved.lastSyncMs
    val lastConflictCount: Int get() = saved.lastConflictCount
}

class ApplicationSharingReview internal constructor(internal val value: SyncSharingReview) {
    private var consumed = false
    val groupId: String get() = value.groupId
    val groupName: String get() = value.groupName
    val members: List<Pair<String, String>> get() = value.members.map { it.accountId to it.role }
    val existingResources: List<Pair<String, String>> get() = value.existingResources.map { it.appId to it.resourceId }
    val addedResources: List<ApplicationSyncResource> get() = value.bundle.map {
        ApplicationSyncResource(it.id, it.publicKey, it.kind)
    }
    val addedResourceIds: List<String> get() = value.bundle.map { it.id }
    @Synchronized internal fun consume(): SyncSharingReview {
        check(!consumed) { "This sharing review was already used. Review current access again." }
        consumed = true
        return value
    }
}

/**
 * Folder sync for an application's own package and storage. This is not a background scheduler.
 * The caller owns its coroutine and Android foreground lifecycle, and must await cancellation/join
 * before retiring the account. Each engine operation pins the native Provider owner before mutation.
 *
 * Obtain a tree through the caller's ordinary SAF picker and persist its read/write grant first.
 * The library neither imports another app's grants nor revokes grants when configuration is removed.
 * Suspend methods perform disk/Provider work off the main thread. Local edits in ReceiveOnly pause
 * reconciliation; they are not discarded. File sending is a separate API.
 */
class ApplicationFolderSync private constructor(
    private val store: ApplicationSyncStore,
    private val repository: SyncRepository,
) {
    val appId: String get() = store.appId

    companion object {
        const val PROVIDER_PACKAGE = BuildConfig.CENTERAL_PROVIDER_PACKAGE
        const val PROVIDER_PERMISSION = "$PROVIDER_PACKAGE.permission.USE_PROVIDER"
        const val PROVIDER_AUTHORITY = "$PROVIDER_PACKAGE.ipc"

        fun access(context: Context): ApplicationSyncAccess {
            val application = checkNotNull(context.applicationContext)
            return ApplicationSyncAccess(
                application.packageManager.resolveContentProvider(PROVIDER_AUTHORITY, 0) != null,
                application.checkSelfPermission(PROVIDER_PERMISSION) == PackageManager.PERMISSION_GRANTED,
            )
        }

        suspend fun open(context: Context, displayName: String): ApplicationFolderSync = withContext(Dispatchers.IO) {
            val store = ApplicationSyncStore.open(context)
            val client = CenteralClient.forApplication(store.context, displayName)
            ApplicationFolderSync(store, SyncRepository(
                store.context,
                folderGrants = CallerRetainedFolderGrants(store.context),
                accountClient = client,
                requireStoreBinding = store::requireCurrentBinding,
            ))
        }
    }

    suspend fun folders(): List<ApplicationSyncFolder> = withContext(Dispatchers.IO) {
        store.requireCurrentBinding()
        repository.sets().map { ApplicationSyncFolder(appId, it.copy(groupIds = it.groupIds.toSet())) }
    }

    suspend fun discover(): ApplicationSyncDiscovery = discover(includeGroups = true)

    /** Omit group enumeration when the caller only needs its readable folders. */
    suspend fun discover(includeGroups: Boolean): ApplicationSyncDiscovery =
        providerOperation { repository.discoverApplication(includeGroups) }

    suspend fun create(
        accountId: String,
        treeUri: Uri,
        name: String,
        groupIds: Set<String> = emptySet(),
        mode: SyncMode = SyncMode.SendReceive,
    ): ApplicationSyncFolder = providerOperation {
        val account = checkedAccountId(accountId)
        val set = repository.addApplication(treeUri, name, groupIds.toSet(), account, mode, null)
        ApplicationSyncFolder(appId, set.copy(groupIds = set.groupIds.toSet()))
    }

    suspend fun attach(
        selection: ApplicationAvailableFolder,
        treeUri: Uri,
        name: String = selection.name,
        mode: SyncMode = SyncMode.SendReceive,
    ): ApplicationSyncFolder = providerOperation {
        check(selection.appId == appId) { "The selected folder belongs to another application." }
        val set = repository.addApplication(treeUri, name, emptySet(), selection.accountId, mode, selection)
        ApplicationSyncFolder(appId, set.copy(groupIds = set.groupIds.toSet()))
    }

    suspend fun sync(folder: ApplicationSyncFolder): SyncReport = providerOperation {
        repository.syncChecked(checked(folder), true)
    }

    suspend fun setMode(folder: ApplicationSyncFolder, mode: SyncMode): ApplicationSyncFolder =
        providerOperation { ApplicationSyncFolder(appId, repository.setMode(checked(folder), mode)) }

    /** Removes this app's configuration/retry records, never the selected documents or caller grant. */
    suspend fun remove(folder: ApplicationSyncFolder) {
        val saved = checked(folder)
        repository.removeChecked(saved.id, saved)
    }

    /** Present members and the existing resource scope before explicitly confirming this grant. */
    suspend fun reviewSharing(folder: ApplicationSyncFolder, groupId: String): ApplicationSharingReview =
        providerOperation { ApplicationSharingReview(repository.reviewSharing(checked(folder), groupId)) }

    suspend fun confirmSharing(review: ApplicationSharingReview) = providerOperation {
        check(review.value.appId == appId) { "The review belongs to another application." }
        repository.applySharing(review.consume())
    }

    private suspend fun <T> providerOperation(block: suspend () -> T): T = withContext(Dispatchers.IO) {
        store.requireCurrentBinding()
        ProviderAccess.requireAllowed(store.context)
        // Capture before the shared engine queue: old queued work must not adopt a replacement Provider.
        try {
            repository.withAccountOperation(captureBeforeQueue = true, block = block)
        } catch (required: SyncSharingReviewRequired) {
            throw ApplicationSharingRequired(required.groupId, required)
        }
    }

    private fun checked(folder: ApplicationSyncFolder): SyncSet {
        check(folder.appId == appId) { "The folder belongs to another application." }
        return folder.saved
    }
}

/** Grants remain the caller's responsibility, including after sync configuration removal. */
internal class CallerRetainedFolderGrants(context: Context) : FolderGrantAccess {
    private val resolver = context.contentResolver
    override fun persisted(): List<Pair<Uri, Int>> = resolver.persistedUriPermissions.map {
        it.uri to ((if (it.isReadPermission) Intent.FLAG_GRANT_READ_URI_PERMISSION else 0) or
            (if (it.isWritePermission) Intent.FLAG_GRANT_WRITE_URI_PERMISSION else 0))
    }
    override fun take(uri: Uri, modes: Int) {
        require(modes != 0 && modes and (Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION).inv() == 0)
        check(persisted().any { (granted, flags) -> granted == uri && flags and modes == modes }) {
            "Choose the folder in this app and retain read/write access before creating or attaching a sync point."
        }
    }
    override fun release(uri: Uri, modes: Int) = Unit
}
