package com.smallthingz.centeralssh

import android.content.Context
import android.content.pm.PackageManager
import android.os.Handler
import android.os.Looper

internal object CenteralAccess {
    const val PERMISSION = BuildConfig.CENTERAL_PROVIDER_PACKAGE + ".permission.USE_PROVIDER"
    private const val AUTHORITY = BuildConfig.CENTERAL_PROVIDER_PACKAGE + ".ipc"

    fun isGranted(context: Context): Boolean =
        context.checkSelfPermission(PERMISSION) == PackageManager.PERMISSION_GRANTED

    fun isAvailable(context: Context): Boolean =
        context.packageManager.resolveContentProvider(AUTHORITY, 0) != null

    fun isReady(context: Context): Boolean = isGranted(context) && isAvailable(context)
}

internal object ShellPublication {
    private var controller: ShellPublicationController? = null

    @Synchronized
    fun accessLost() { controller?.accessUnavailable() }

    fun hasEnabledIntent(context: Context): Boolean {
        val preferences = context.applicationContext.getSharedPreferences("services", Context.MODE_PRIVATE)
        return preferences.contains("id") && preferences.getBoolean("enabled", true)
    }

    @Synchronized
    fun get(context: Context): ShellPublicationController {
        controller?.let { return it }
        val application = context.applicationContext
        val preferences = application.getSharedPreferences("services", Context.MODE_PRIVATE)
        val client = CenteralClient(application.contentResolver)
        val handler = Handler(Looper.getMainLooper())
        // Accessed only by the controller's serialized worker, never saved or captured by an Activity.
        var runtimePublication: Pair<Long, ControlledPublication>? = null
        fun read(): SavedShell? {
            val id = preferences.getString("id", null) ?: return null
            val name = preferences.getString("name", "Android Shell").orEmpty()
                .let { if (it == "Android SSH") "Android Shell" else it }
            val account = preferences.getString("owner_account_id", null)
            val device = preferences.getString("owner_device_id", null)
            val owner = if (account == null && device == null) null else {
                check(!account.isNullOrBlank() && !device.isNullOrBlank()) { "The saved shell account identity is incomplete" }
                ShellOwner(account, device)
            }
            return SavedShell(id, name, preferences.getBoolean("enabled", true), owner)
        }
        fun save(value: SavedShell?) {
            val previous = read()
            fun editor(saved: SavedShell?) = preferences.edit().clear().apply {
                saved?.let {
                    putString("id", it.id); putString("name", it.name); putBoolean("enabled", it.enabled)
                    it.owner?.let { owner ->
                        putString("owner_account_id", owner.accountId)
                        putString("owner_device_id", owner.deviceId)
                    }
                }
            }
            if (!editor(value).commit()) {
                val failure = IllegalStateException("Could not save the shell configuration")
                if (!editor(previous).commit()) failure.addSuppressed(IllegalStateException("Could not restore the previous shell configuration"))
                throw failure
            }
        }
        fun stopOwned(service: SavedShell, generation: Long?) {
            val publication = runtimePublication?.takeIf {
                it.second.service.id == service.id && (generation == null || it.first == generation)
            }
            // Local child/pump cleanup must run even when the Provider or its account is unavailable.
            val local = runCatching { LocalShellServer.stop(generation) }
            val remote = runCatching {
                if (publication != null) client.retire(publication.second)
                else if (generation == null) service.owner?.let { client.unpublish(service.id, it) }
            }
            if (local.isSuccess && remote.isSuccess && runtimePublication === publication) runtimePublication = null
            val failure = local.exceptionOrNull() ?: remote.exceptionOrNull()
            if (failure != null) {
                if (failure !== remote.exceptionOrNull()) remote.exceptionOrNull()?.let(failure::addSuppressed)
                throw failure
            }
        }
        return ShellPublicationController(
            read = ::read,
            save = ::save,
            publish = { service, generation ->
                // Retire the previous generation before any new admission can fail.
                runtimePublication?.takeIf { it.first != generation }?.let { prior ->
                    stopOwned(SavedShell(prior.second.service.id, prior.second.service.name, owner = prior.second.owner), prior.first)
                }
                check(CenteralAccess.isReady(application)) { "Grant ${BuildConfig.CENTERAL_PROVIDER_NAME} access before exposing a shell" }
                val owner = checkNotNull(service.owner) { "Confirm the saved shell account before exposing it" }
                client.validateOwner(owner)
                val endpoint = LocalShellServer.start(application.filesDir.absolutePath, generation) { exited, message ->
                    controller?.listenerExited(exited, message)
                }
                val publication = client.preparePublication(
                    PublishedService(service.id, service.name, "127.0.0.1", endpoint.port), owner, endpoint)
                runtimePublication = generation to publication
                client.publish(publication)
            },
            reconcile = { service, generation, stillCurrent ->
                check(CenteralAccess.isReady(application)) { "Grant ${BuildConfig.CENTERAL_PROVIDER_NAME} access before exposing a shell" }
                val publication = checkNotNull(runtimePublication?.takeIf {
                    it.first == generation && it.second.service.id == service.id && it.second.owner == service.owner
                }) { "The running shell no longer matches its saved publication" }.second
                client.reconcile(publication, stillCurrent)
            },
            stop = ::stopOwned,
            captureOwner = client::captureOwner,
            resolveLegacyOwner = client::resolveLegacyOwner,
            validateOwner = client::validateOwner,
            dispatch = { action -> handler.post { action() } },
            acquireHost = { ShellHostService.acquire(application) },
            releaseHost = { ShellHostService.release(application) },
        ).also { controller = it }
    }
}
