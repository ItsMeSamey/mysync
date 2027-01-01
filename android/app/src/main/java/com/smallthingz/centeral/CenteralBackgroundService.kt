package com.smallthingz.centeral

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import androidx.core.content.ContextCompat
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import com.smallthingz.centeral.transfer.FileTransferRuntime
import com.smallthingz.centeral.transfer.TransferForegroundSession
import java.util.concurrent.CompletableFuture
import java.util.concurrent.atomic.AtomicReference

/** Account-scoped local integration owners are independent of the Service lifecycle. */
internal enum class ProviderLocalIntegrationKind { Keyboard, Passwords, ResourceWake, MyFmUpload, TypedResources, MyFmDemand }

internal class ProviderLocalIntegrationSession(
    private val publishAccount: (String?, Long) -> Unit,
    private val retireOwner: () -> Unit,
) : AutoCloseable {
    fun accountChanged(id: String?, generation: Long) = publishAccount(id, generation)
    override fun close() = retireOwner()
}

open class CenteralBackgroundService : Service() {
    // One actual Service lifetime owns ordinary start admission. The token
    // contains no Activity/Context and cannot be transferred to a successor.
    private val serviceOwnership = Any()
    private val mainHandler = Handler(Looper.getMainLooper())
    private var startupAttempt: Any? = null
    private var latestStartId = 0
    private var transferForeground: TransferForegroundSession? = null
    private var accountObserver: AutoCloseable? = null
    private var lanOwner: LanAccountSession? = null
    private var keyboardBroker: ProviderLocalIntegrationSession? = null
    private var passwordsBroker: ProviderLocalIntegrationSession? = null
    private var resourceWake: ProviderLocalIntegrationSession? = null
    private var myFmUploadOwner: ProviderLocalIntegrationSession? = null
    private var typedResourceOwners: List<ProviderLocalIntegrationSession> = emptyList()
    private var myFmDemandOwner: ProviderLocalIntegrationSession? = null
    private var listenIdentity: Pair<String, Long>? = null
    private val transfers by lazy { FileTransferRuntime.get(applicationContext) }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (!claimService(serviceOwnership)) return START_NOT_STICKY
        latestStartId = startId
        val readyRequest = intent?.getStringExtra(EXTRA_READY_REQUEST)
        val pendingRequest = pendingProviderReady.get()
        val providerReady = intent?.action == ACTION_PROVIDER_READY &&
            intent.getStringExtra(EXTRA_PROCESS_GENERATION) == processGeneration &&
            readyRequest != null && pendingRequest == readyRequest
        if (providerReady && startupAttempt != null) {
            try {lanOwner?.providerReady()} catch(_:RuntimeException){android.util.Log.w("MySync","LAN provider-ready observation unavailable")}
            pendingProviderReady.compareAndSet(pendingRequest, null)
            return START_STICKY
        }
        if (startupAttempt == null) {
            try {
                promoteProviderForeground(false)
            } catch (failure: RuntimeException) {
                android.util.Log.w("Centeral", "provider foreground promotion failed", failure)
                try { stopSelf(startId) } finally { releaseService(serviceOwnership) }
                return START_NOT_STICKY
            }
            val attempt = Any()
            startupAttempt = attempt
            try {
                initializeProvider()
                lanOwner = startLanDiscovery()
                keyboardBroker = startLocalIntegration(ProviderLocalIntegrationKind.Keyboard).singleOrNull()
                passwordsBroker = startLocalIntegration(ProviderLocalIntegrationKind.Passwords).single()
                resourceWake = startLocalIntegration(ProviderLocalIntegrationKind.ResourceWake).single()
                myFmUploadOwner = startLocalIntegration(ProviderLocalIntegrationKind.MyFmUpload).single()
                typedResourceOwners = startLocalIntegration(ProviderLocalIntegrationKind.TypedResources)
                myFmDemandOwner = startLocalIntegration(ProviderLocalIntegrationKind.MyFmDemand).single()
                transferForegroundReady()
                // subscribe() drives Bootstrap through the one account worker. Do not also run
                // the old independent nativeBootstrap thread, which would duplicate startup.
                accountObserver = observeTransferAccount(reconcile = !providerReady) { state ->
                    if (startupAttempt !== attempt) return@observeTransferAccount
                    // Account operations, lock/logout and bootstrap failure close
                    // keyboard admission synchronously; no JNI runs on UI thread.
                    val brokerAccount = state.identity?.takeIf {
                        it.authenticated && state.operation == null && state.bootstrapError == null
                    }?.publicId
                    try {lanOwner?.accountChanged(brokerAccount, state.accountGeneration)} catch(_:RuntimeException){android.util.Log.w("MySync","LAN account observation unavailable")}
                    keyboardBroker?.accountChanged(brokerAccount, state.accountGeneration)
                    passwordsBroker?.accountChanged(brokerAccount, state.accountGeneration)
                    resourceWake?.accountChanged(brokerAccount, state.accountGeneration)
                    myFmUploadOwner?.accountChanged(brokerAccount,state.accountGeneration)
                    typedResourceOwners.forEach { it.accountChanged(brokerAccount,state.accountGeneration) }
                    myFmDemandOwner?.accountChanged(brokerAccount,state.accountGeneration)
                    if (state.operation != null) return@observeTransferAccount
                    val identity = state.identity
                    if (state.bootstrapError != null) {
                        val cleanup = retireService("Provider bootstrap failed", stop = { stopSelfResult(latestStartId) })
                        if (cleanup == null) android.util.Log.e("Centeral", "provider bootstrap failed")
                        else android.util.Log.e("Centeral", "provider bootstrap failed", cleanup)
                    } else if (identity?.authenticated == true) {
                        // Separate from listenIdentity: capture an actual native Provider generation on this idle observation.
                        announceManagedAccount(identity.publicId, state.accountGeneration)
                        val key = identity.publicId to state.accountGeneration
                        if (listenIdentity != key) {
                            listenIdentity = key
                            listenForTransfers(key.first, key.second).whenComplete { _, failure ->
                                if (failure != null) mainHandler.post {
                                    if (startupAttempt === attempt && listenIdentity == key) {
                                        listenIdentity = null
                                        android.util.Log.w("Centeral", "file-transfer listener is not ready")
                                    }
                                }
                            }
                        }
                    } else {
                        listenIdentity = null
                    }
                }
                if (providerReady) pendingProviderReady.compareAndSet(pendingRequest, null)
            } catch (failure: RuntimeException) {
                val cleanup = retireService("Provider startup failed", stop = { stopSelfResult(latestStartId) })
                if (cleanup != null && cleanup !== failure) failure.addSuppressed(cleanup)
                android.util.Log.e("Centeral", "provider startup failed", failure)
                return START_NOT_STICKY
            }
        }
        return START_STICKY
    }

    // Detach every exact field before invoking any callback; an individual
    // close failure must neither strand the readiness token nor skip another
    // owner. Keep the first failure and attach later ones in actual order.
    private class RetirementFailures {
        var first: RuntimeException? = null
            private set
        fun attempt(action: () -> Unit) {
            try { action() } catch (failure: RuntimeException) {
                val prior = first
                if (prior == null) first = failure else if (prior !== failure) prior.addSuppressed(failure)
            }
        }
    }

    private fun closeAccountObserver() {
        val previous = accountObserver; accountObserver = null; listenIdentity = null
        val originalLan = lanOwner; lanOwner = null
        val keyboard = keyboardBroker; keyboardBroker = null
        val wake = resourceWake; resourceWake = null
        val demand = myFmDemandOwner; myFmDemandOwner = null
        val typed = typedResourceOwners; typedResourceOwners = emptyList()
        val passwords = passwordsBroker; passwordsBroker = null
        val upload = myFmUploadOwner; myFmUploadOwner = null
        val failures = RetirementFailures()
        failures.attempt { originalLan?.close() }
        failures.attempt { keyboard?.close() }
        failures.attempt { wake?.close() }
        failures.attempt { demand?.close() }
        typed.asReversed().forEach { failures.attempt { it.close() } }
        failures.attempt { passwords?.close() }
        failures.attempt { upload?.close() }
        failures.attempt { previous?.close() }
        failures.first?.let { throw it }
    }

    private fun retireService(reason: String, first: () -> Unit = {}, stop: () -> Unit): RuntimeException? {
        startupAttempt = null
        val failures = RetirementFailures()
        try {
            failures.attempt(first)
            failures.attempt { closeAccountObserver() }
            failures.attempt { transferForegroundEnded(reason) }
            failures.attempt { stopForeground(STOP_FOREGROUND_REMOVE) }
            failures.attempt(stop)
        } finally { releaseService(serviceOwnership) }
        return failures.first
    }

    internal open fun startLanDiscovery(): LanAccountSession? = try {
        AndroidLanDiscovery.start(applicationContext)
    } catch(_:RuntimeException){
        android.util.Log.w("MySync","Wi-Fi discovery startup unavailable")
        null // optional LAN never stops the existing Internet-capable provider
    }

    /** The ordinary production boundary starts each existing native-backed owner exactly once.
     * Account publication and retirement remain owned by this Service, including partial startup. */
    internal open fun startLocalIntegration(kind: ProviderLocalIntegrationKind): List<ProviderLocalIntegrationSession> {
        val app = applicationContext
        return when (kind) {
            ProviderLocalIntegrationKind.Keyboard -> listOfNotNull(KeyboardBrokerRuntime.start(app)?.let { owner ->
                ProviderLocalIntegrationSession({ id, generation -> owner.accountChanged(id, generation) }, owner::close)
            })
            ProviderLocalIntegrationKind.Passwords -> listOf(PasswordsBrokerRuntime.start(app).let { owner ->
                ProviderLocalIntegrationSession({ id, generation -> owner.accountChanged(id, generation) }, owner::close)
            })
            ProviderLocalIntegrationKind.ResourceWake -> listOf(ResourceWakeRuntime.start(app).let { owner ->
                ProviderLocalIntegrationSession({ id, generation -> owner.accountChanged(id, generation) }, owner::close)
            })
            ProviderLocalIntegrationKind.MyFmUpload -> listOf(MyFmUploadHostRuntime.start(app).let { owner ->
                ProviderLocalIntegrationSession({ id, generation -> owner.accountChanged(id, generation) }, owner::close)
            })
            ProviderLocalIntegrationKind.TypedResources -> ResourceTypedRuntime.startAll(app,
                listOf(MyFmFolderResourceRuntime.runtime, ControlPortableResourceRuntime.runtime,
                    MailOwnerResourceRuntime.runtime, KeyboardTypedResourceOwner.runtime)).map { owner ->
                ProviderLocalIntegrationSession({ id, generation -> owner.accountChanged(id, generation) }, owner::close)
            }
            ProviderLocalIntegrationKind.MyFmDemand -> listOf(MyFmDemandRuntime.start(app).let { owner ->
                ProviderLocalIntegrationSession({ id, generation -> owner.accountChanged(id, generation) }, owner::close)
            })
        }
    }

    internal open fun observeTransferAccount(reconcile: Boolean,
        listener: (AccountOperationState<Identity>) -> Unit): AutoCloseable {
        val owner = ProcessAccountOperations.get(applicationContext)
        return if (reconcile) owner.subscribe(listener) else owner.observe(listener)
    }

    internal open fun listenForTransfers(accountId: String, generation: Long): CompletableFuture<Unit> =
        transfers.listen(accountId, generation).thenApply { Unit }

    internal open fun announceTransferForeground(session: TransferForegroundSession) {
        transfers.foregroundStarted(session)
        (applicationContext as CenteralApplication).managedSync.foregroundStarted(session)
        (applicationContext as CenteralApplication).liveFolders.foregroundStarted(session)
        (applicationContext as CenteralApplication).sharedFolderCopies.foregroundStarted(session)
        (applicationContext as CenteralApplication).sharedFolderUploads.foregroundStarted(session)
        (applicationContext as CenteralApplication).liveFolderDrafts.foregroundStarted(session)
    }

    internal open fun retireTransferForeground(session: TransferForegroundSession) {
        // Close admission immediately. Process ownership retains the asynchronous actual join/release result.
        (applicationContext as CenteralApplication).liveFolderDrafts.foregroundLost(session)
        (applicationContext as CenteralApplication).sharedFolderUploads.foregroundLost(session)
        (applicationContext as CenteralApplication).sharedFolderCopies.foregroundLost(session)
        (applicationContext as CenteralApplication).liveFolders.foregroundLost(session)
        (applicationContext as CenteralApplication).managedSync.foregroundLost(session)
        transfers.foregroundLost(session)
    }

    internal open fun announceManagedAccount(accountId: String, generation: Long) {
        (applicationContext as CenteralApplication).managedSync.authenticated(accountId, generation)
            .whenComplete { _, failure ->
                if (failure != null) android.util.Log.w("Centeral", "Application folder owner is not ready")
            }
    }

    protected open fun initializeProvider() {
        RustBridge.initialize(this)
    }

    private fun promoteProviderForeground(dataSync: Boolean) {
        val messaging = if (Build.VERSION.SDK_INT >= 34) ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING else 0
        val data = if (dataSync) ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC else 0
        ServiceCompat.startForeground(this, NOTIFICATION_ID, providerNotification(), messaging or data)
    }

    private fun transferForegroundReady() {
        if (transferForeground != null) return
        val owner = TransferForegroundSession(
            promoteDataSync = { promoteProviderForeground(true) },
            returnToMessaging = { promoteProviderForeground(false) },
            invalidated = { session, reason ->
                val current = transferForeground === session
                if (current) transferForeground = null
                if (current && startupAttempt != null) {
                    val cleanup = retireService(reason, first = { retireTransferForeground(session) }, stop = { stopSelf() })
                    if (cleanup == null) android.util.Log.w("Centeral", reason)
                    else android.util.Log.w("Centeral", reason, cleanup)
                } else {
                    // This exact old transfer owner still needs retirement,
                    // but a delayed callback must not stop a replacement.
                    retireTransferForeground(session)
                    android.util.Log.w("Centeral", reason)
                }
            },
        )
        transferForeground = owner
        announceTransferForeground(owner)
    }

    private fun transferForegroundEnded(reason: String) {
        val previous = transferForeground
        transferForeground = null
        previous?.end(reason)
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        if (fgsType and ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC != 0) {
            val cleanup = retireService("File transfer foreground time limit reached", stop = { stopSelf() })
            if (cleanup != null) android.util.Log.w("Centeral", "File transfer foreground time limit cleanup failed", cleanup)
        } else {
            super.onTimeout(startId, fgsType)
        }
    }

    override fun onDestroy() {
        startupAttempt = null
        val failures = RetirementFailures()
        try {
            failures.attempt { closeAccountObserver() }
            failures.attempt { transferForegroundEnded("Provider service ended") }
            failures.attempt { super.onDestroy() }
        } finally { releaseService(serviceOwnership) }
        failures.first?.let { throw it }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun providerNotification(): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID,
                getString(R.string.provider_notification_channel, getString(R.string.app_name)),
                NotificationManager.IMPORTANCE_LOW),
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
            .setContentTitle(getString(R.string.provider_notification_title, getString(R.string.app_name)))
            .setContentText("Background service for sync and peer connections")
            .setOngoing(true)
            .setSilent(true)
            .build()
    }

    companion object {
        private const val CHANNEL_ID = "centeral_provider"
        private const val NOTIFICATION_ID = 41001
        private const val ACTION_PROVIDER_READY = "com.smallthingz.centeral.PROVIDER_READY"
        private const val EXTRA_PROCESS_GENERATION = "provider_process_generation"
        private const val EXTRA_READY_REQUEST = "provider_ready_request"
        private val processGeneration = java.util.UUID.randomUUID().toString()
        private val pendingProviderReady = AtomicReference<String?>(null)

        private sealed interface ServiceStartOwnership
        private class OrdinaryStartRequest : ServiceStartOwnership
        private class ActualServiceOwner(val token: Any) : ServiceStartOwnership
        private val serviceStartOwnership = AtomicReference<ServiceStartOwnership?>(null)

        // Accepted ordinary starts coalesce until actual Service ownership or
        // a definite rejected/retired original. No polling and no retry timer.
        fun start(context: Context): Boolean {
            val request = OrdinaryStartRequest()
            if (!serviceStartOwnership.compareAndSet(null, request)) return true
            val accepted = start(context, Intent(context, CenteralBackgroundService::class.java))
            if (!accepted) serviceStartOwnership.compareAndSet(request, null)
            return accepted
        }

        private fun claimService(token: Any): Boolean {
            while (true) {
                val prior = serviceStartOwnership.get()
                if (prior is ActualServiceOwner) return prior.token === token
                if (serviceStartOwnership.compareAndSet(prior, ActualServiceOwner(token))) return true
            }
        }

        private fun releaseService(token: Any) {
            while (true) {
                val prior = serviceStartOwnership.get() as? ActualServiceOwner ?: return
                if (prior.token !== token || serviceStartOwnership.compareAndSet(prior, null)) return
            }
        }

        // Existing provider-ready notification retains its own exact token and
        // redelivery behavior. Ordinary Activity re-entry also repairs a
        // service failure that occurred before any ready token was created.
        internal fun retryOnForeground(context: Context): Boolean {
            val request = pendingProviderReady.get()
            return if (request != null) requestProviderReady(context, request) else start(context)
        }

        // Permission return is an additional foreground opportunity only if
        // there is no retained ordinary request or actual Service owner.
        internal fun retryOnNotificationPermissionReturn(context: Context): Boolean =
            if (serviceStartOwnership.get() == null) retryOnForeground(context) else true

        internal fun providerReady(context: Context): Boolean {
            val request = java.util.UUID.randomUUID().toString()
            pendingProviderReady.set(request)
            return requestProviderReady(context, request)
        }

        internal fun retryPendingProviderReady(context: Context): Boolean {
            val request = pendingProviderReady.get() ?: return false
            return requestProviderReady(context, request)
        }

        private fun requestProviderReady(context: Context, request: String): Boolean = start(
            context,
            Intent(context, CenteralBackgroundService::class.java)
                .setAction(ACTION_PROVIDER_READY)
                .putExtra(EXTRA_PROCESS_GENERATION, processGeneration)
                .putExtra(EXTRA_READY_REQUEST, request),
        )

        private fun start(context: Context, intent: Intent): Boolean = try {
            ContextCompat.startForegroundService(context, intent)
            true
        } catch (failure: RuntimeException) {
            android.util.Log.w("Centeral", "provider foreground service start failed", failure)
            false
        }
    }
}
