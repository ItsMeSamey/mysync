package com.smallthingz.centeralsync

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.compose.runtime.Composable
import androidx.lifecycle.ViewModelProvider

/** The host owns this immutable application-scoped adapter, including worker restarts. */
fun interface SyncProviderTransport {
    fun request(requestJson: String, expectedAccount: String?): String?

    /** Immutable native owner token for a bound transport; absent before admission. */
    val providerGeneration: String? get() = null
    val nativeFolderExecutions: NativeFolderExecutionFactory? get() = null

    /**
     * Capture the current host account and native Provider generations once, before
     * an operation scans or changes a folder. The returned transport must reject
     * stale generations before every effect and must never silently rebind.
     * Standalone Binder admission retains its existing account-bound transport.
     */
    fun forAccount(
        accountId: String,
        expectedHostGeneration: Long? = null,
        expectedProviderGeneration: String? = null,
    ): SyncProviderTransport = this
}

/** A stale admitted owner; callers may refresh only after the failed operation has settled. */
class SyncOwnerChangedException(message: String) : IllegalStateException(message)

/** Implemented by the main app's Application, never installed by an Activity. */
interface SyncFeatureHost {
    val syncProviderTransport: SyncProviderTransport
    /** Install an unavailable/bootstrapping backend immediately; never temporarily return null in a managed host. */
    val syncRootReservations: SyncRootReservationBackend? get() = null
    /** Optional trusted native engine control; standalone Binder never publishes reports. */
    val nativeFolderExecutions: NativeFolderExecutionFactory? get() = null
}

class EmbeddedFilesController(activity: ComponentActivity, savedState: Bundle? = null) {
    private val owner = ViewModelProvider(activity, SyncForegroundOwner.Factory(activity.applicationContext))
        .get("centeral.embedded.files", SyncForegroundOwner::class.java)
    private val nameEditing = NameEditingRestoration().apply { restore(savedState?.getBundle(STATE_KEY)) }

    init { owner.embeddedPresentationAttached() }

    fun onResume() {
        nameEditing.resume()
        owner.embeddedLifecycleChanged(true)
    }
    fun onPause() {
        nameEditing.captureBeforePause()
        owner.embeddedLifecycleChanged(false)
    }
    fun save(outState: Bundle) {
        outState.putBundle(STATE_KEY, Bundle().also(nameEditing::save))
    }

    @Composable
    internal fun Content(
        visible: Boolean,
        accountId: String?,
        accountGeneration: Long,
        enabled: Boolean = true,
        hostContent: (@Composable (@Composable ((@Composable () -> Unit)?) -> Unit) -> Unit)? = null,
    ) {
        SyncRoot(owner, nameEditing, embedded = true, visible = visible, enabled = enabled,
            expectedAccount = accountId, accountGeneration = accountGeneration, hostContent = hostContent)
    }

    private companion object { const val STATE_KEY = "centeral.embedded.files.editing" }
}

/** Keep this call mounted even when hidden so returning document-picker results are received. */
@Composable
fun EmbeddedFiles(
    controller: EmbeddedFilesController,
    visible: Boolean,
    accountId: String?,
    accountGeneration: Long,
    enabled: Boolean = true,
) {
    controller.Content(visible, accountId, accountGeneration, enabled)
}

/** Keep the host outside account/navigation transitions and render filesContent once in the Files route. */
@Composable
fun EmbeddedFilesHost(
    controller: EmbeddedFilesController,
    accountId: String?,
    accountGeneration: Long,
    visible: Boolean,
    enabled: Boolean = true,
    content: @Composable (filesContent: @Composable (leadingControls: (@Composable () -> Unit)?) -> Unit) -> Unit,
) {
    controller.Content(visible, accountId, accountGeneration, enabled, content)
}
