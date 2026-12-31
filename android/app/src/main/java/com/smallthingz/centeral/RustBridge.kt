package com.smallthingz.centeral

import android.annotation.SuppressLint
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import androidx.core.app.NotificationCompat

@SuppressLint("StaticFieldLeak") // Only the process-wide application context is retained.
object RustBridge {
    init { System.loadLibrary("centeral_android_bridge") }

    private lateinit var context: Context

    fun initialize(context: Context) {
        this.context = context.applicationContext
        context.getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel("centeral_apps", "MySync apps", NotificationManager.IMPORTANCE_DEFAULT)
        )
    }

    @JvmStatic
    fun showNotification(appId: String, title: String, body: String, critical: Boolean): Boolean {
        if (!::context.isInitialized) return false
        val manager = context.getSystemService(NotificationManager::class.java)
        if (!manager.areNotificationsEnabled()) return false
        if (manager.getNotificationChannel("centeral_apps")?.importance ==
            NotificationManager.IMPORTANCE_NONE
        ) return false
        val notification = NotificationCompat.Builder(context, "centeral_apps")
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle(title)
            .setContentText(body)
            .setSubText(appId)
            .setPriority(if (critical) NotificationCompat.PRIORITY_HIGH else NotificationCompat.PRIORITY_DEFAULT)
            .setAutoCancel(true)
            .build()
        manager.notify((appId + title).hashCode(), notification)
        return true
    }

    external fun nativeBootstrap(filesDir: String): String
    external fun nativeCreateAccount(): String
    external fun nativeRestoreAccount(seedHex: String): String
    external fun nativeJoinDeviceInvite(payload: String, deviceName: String, platform: String): String
    external fun nativeCancelAppUnregisterAfterJoin(appId: String, operationJson: String, expectedBindingJson: String, expectedAccount: String, expectedProviderGeneration: String): String
    // First-party enrollment control only; these do not create a VPN interface.
    external fun nativeDeviceMeshOpen(expectedProviderJson: String): String
    external fun nativeDeviceMeshInvoke(invocationJson: String): String
    external fun nativeDeviceMeshReconcile(bindingJson: String): String
    external fun nativeDeviceMeshRequestStop(bindingJson: String): String
    external fun nativeMeshPacketSend(leaseJson: String, packet: ByteArray): String
    external fun nativeMeshPacketPoll(leaseJson: String): ByteArray
    external fun nativeMeshPacketAnswerName(leaseJson: String, question: ByteArray): ByteArray
    external fun nativeMeshPacketDns(commandJson: String): String
    external fun nativeMeshPacketCleanup(bindingJson: String): String
    external fun nativeMeshPacketStatus(leaseJson: String): String
    external fun nativeMeshPacketSettle(writeJson: String): String
    external fun nativeLiveFolderOpen(bindingJson: String): String
    external fun nativeLiveFolderInvoke(invocationJson: String): String
    external fun nativeLiveFolderHostStop(bindingJson: String): String
    external fun nativeLiveFolderRequesterOpen(bindingJson: String): String
    external fun nativeLiveFolderRequesterIdentity(expectedAccount: String, accountGeneration: Long): String
    external fun nativeLiveFolderRequesterInvoke(invocationJson: String): String
    external fun nativeLiveFolderRequesterPoll(bindingJson: String, sequence: Long): String
    external fun nativeLiveFolderRequesterStop(bindingJson: String): String
    external fun nativeLiveFolderRequesterState(bindingJson: String): String
    external fun nativeLiveFolderUploadOpen(bindingJson: String): String
    external fun nativeLiveFolderUploadInvoke(invocationJson: String): String
    external fun nativeLiveFolderUploadChunk(invocationJson: String, payload: ByteArray): String
    external fun nativeLiveFolderUploadPoll(bindingJson: String, sequence: Long): String
    external fun nativeLiveFolderUploadStop(bindingJson: String): String
    external fun nativeLiveFolderUploadState(bindingJson: String): String
    external fun nativeLiveFolderUploadClose(bindingJson: String): String
    external fun nativeLiveFolderUploadRelease(releaseJson: String): String


    external fun nativeFolderSession(session: String, account: String, providerGeneration: String, authorizationJson: String?, invocationJson: String): String
    external fun nativeFolderSessionRetire(session: String, reservation: String): String
    external fun nativeManagedSyncOpen(bindingJson: String): String
    external fun nativeManagedSyncInvoke(invocationJson: String): String
    external fun nativeManagedSyncPeer(invocationJson: String): String
    external fun nativeSnapshot(): String
    // Trusted selected-IME bridge only. Never exposed through generic .ipc.
    external fun nativeKeyboardSelect(account: String, providerGeneration: String, authorization: String, attempt: Long): String
    external fun nativeKeyboardAbandon(account: String, providerGeneration: String, principal: String, revision: Long, attempt: Long): String
    external fun nativeKeyboardRetire(account: String, providerGeneration: String, principal: String, lease: Long): String
    external fun nativeKeyboardOfferHint(account: String, providerGeneration: String, principal: String, revision: Long, lease: Long, after: Long): String
    external fun nativeKeyboardWake(account: String, providerGeneration: String, principal: String, revision: Long, lease: Long): String
    external fun nativeKeyboardOpen(account: String, providerGeneration: String, principal: String, revision: Long, lease: Long): String
    external fun nativePasswordsReview(account: String, providerGeneration: String, principal: String): String
    external fun nativePasswordsDialogue(account: String, providerGeneration: String, authorization: String, socket: PasswordsSocket?, neutral: Boolean = false, ordinaryToken: String? = null): String
    external fun nativeResourceWakeLoop(account: String, providerGeneration: String, subscriptions: String, callback: ResourceWakeCallback, token: Long): String
    external fun nativeRetireResourceWake(token: Long): String
    external fun nativeRetireOwnedResource(token: String): String
    external fun nativeApplyPackagePolicy(expectedAccount: String, expectedProviderGeneration: String, policyJson: String): String
    external fun nativeRequestForPackage(requestJson: String, expectedAccount: String, expectedProviderGeneration: String, authorizationJson: String): String
    external fun nativePackageBootstrap(packageName: String, requestJson: String, expectedAccount: String?, expectedProviderGeneration: String?): String
    external fun nativeRequest(appId: String, requestJson: String): String
    external fun nativeRequestForAccount(appId: String, requestJson: String, expectedAccount: String): String
    external fun nativeRequestForOwner(
        appId: String,
        requestJson: String,
        expectedAccount: String,
        expectedProviderGeneration: String,
    ): String
    // One bounded file-frame write; account/provider ownership and the SDK path are unchanged.
    external fun nativeSessionWriteForOwner(
        appId: String,
        sessionId: String,
        payload: ByteArray,
        expectedAccount: String,
        expectedProviderGeneration: String,
    ): String
    external fun nativeSyncRequestForOwner(
        requestJson: String,
        expectedAccount: String,
        expectedProviderGeneration: String,
    ): String
    // Binary VPN payloads; these entry points are private to the in-process app.
    external fun nativeVpnHostControl(requestJson: String): String
    external fun nativeVpnHostRun(ownerJson: String, platform: Any): String
    external fun nativeVpnHostFence(ownerJson: String): String
    external fun nativeVpnHostFinish(ownerJson: String, platform: Any): String
    external fun nativeVpnPacketAttach(requestJson: String): String
    external fun nativeVpnPacketSend(handle: String, batch: ByteArray): String
    external fun nativeVpnPacketPoll(handle: String, maximumPackets: Int, timeoutMillis: Int): ByteArray
    external fun nativeVpnPacketStatus(handle: String): String
    external fun nativeVpnPacketRetire(bindingJson: String, timeoutMillis: Int): String
    external fun nativeVpnPacketRelease(bindingJson: String): String
    external fun nativeExportSecret(): String
    external fun nativeLogout(): String
}
