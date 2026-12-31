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
                stopSelf(startId)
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
                        startupAttempt = null
                        closeAccountObserver()
                        transferForegroundEnded("Provider bootstrap failed")
                        android.util.Log.e("Centeral", "provider bootstrap failed")
                        stopForeground(STOP_FOREGROUND_REMOVE)
                        stopSelfResult(latestStartId)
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
                startupAttempt = null
                closeAccountObserver()
                transferForegroundEnded("Provider startup failed")
                android.util.Log.e("Centeral", "provider startup failed", failure)
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelfResult(latestStartId)
                return START_NOT_STICKY
            }
        }
        return START_STICKY
    }

    private fun closeAccountObserver() {
        val previous = accountObserver
        accountObserver = null
        listenIdentity = null
        val originalLan=lanOwner
        lanOwner = null
        try {originalLan?.close()} catch(_:RuntimeException){android.util.Log.w("MySync","Original LAN service close unavailable")}
        val keyboard = keyboardBroker
        keyboardBroker = null
        keyboard?.close()
        resourceWake?.close()
        resourceWake = null
        myFmDemandOwner?.close()
        myFmDemandOwner=null
        val typed = typedResourceOwners
        typedResourceOwners = emptyList()
        typed.asReversed().forEach { runCatching { it.close() } }
        val passwords = passwordsBroker
        passwordsBroker = null
        passwords?.close()
        val upload=myFmUploadOwner
        myFmUploadOwner=null
        upload?.close()
        previous?.close()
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
                if (transferForeground === session) transferForeground = null
                retireTransferForeground(session)
                android.util.Log.w("Centeral", reason)
                if (startupAttempt != null) {
                    startupAttempt = null
                    closeAccountObserver()
                    stopForeground(STOP_FOREGROUND_REMOVE)
                    stopSelf()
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
            startupAttempt = null
            closeAccountObserver()
            transferForegroundEnded("File transfer foreground time limit reached")
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
        } else {
            super.onTimeout(startId, fgsType)
        }
    }

    override fun onDestroy() {
        startupAttempt = null
        closeAccountObserver()
        transferForegroundEnded("Provider service ended")
        super.onDestroy()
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

        fun start(context: Context): Boolean = start(context, Intent(context, CenteralBackgroundService::class.java))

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
