package com.smallthingz.centeralsync

import android.os.Bundle
import androidx.activity.ComponentActivity
import android.view.View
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

/** Construct in Activity.onCreate. Route visibility never unregisters the outstanding picker. */
class EmbeddedFilesController(activity: ComponentActivity, savedState: Bundle? = null) : AutoCloseable {
    private val owner = ViewModelProvider(activity, SyncForegroundOwner.Factory(activity.applicationContext))
        .get("centeral.embedded.files", SyncForegroundOwner::class.java)
        .also { it.embeddedPresentationAttached() }
    private val screen = NativeSyncScreen(activity, owner, savedState?.getBundle(STATE_KEY), embedded = true)
    val view: View get() = screen.view

    fun bind(visible: Boolean, accountId: String?, accountGeneration: Long, enabled: Boolean = true) =
        screen.bind(visible, accountId, accountGeneration, enabled)

    /** Mount once in the Main Files header to share its row with the retained Files tabs. */
    fun takeToolbarActions(): View = screen.takeToolbarActions()

    fun setDark(dark: Boolean) = screen.setDark(dark)

    fun onResume() = screen.onResume()
    fun onPause() = screen.onPause()
    fun save(outState: Bundle) = outState.putBundle(STATE_KEY, screen.save())
    override fun close() = screen.close()

    private companion object { const val STATE_KEY = "centeral.embedded.files.editing" }
}
