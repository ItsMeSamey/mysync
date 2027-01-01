package com.smallthingz.centeral

import android.content.ComponentName
import android.content.ContentProviderClient
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Bundle
import android.os.Looper
import android.os.Process
import android.os.UserHandle
import android.os.UserManager
import java.security.MessageDigest

internal const val MYFM_UPLOAD_PACKAGE = "app.itsmesamey.myfm"
internal const val MYFM_UPLOAD_AUTHORITY = "app.itsmesamey.myfm.linked-upload"
internal const val MYFM_UPLOAD_PERMISSION = "app.itsmesamey.mysync.permission.SYNC"
internal const val MYFM_UPLOAD_PROTOCOL = "centeral.live-folder.upload.v1"
// Exact public cert of retained signed MyFM11 (and prior10), not a permission
// to approve a root, a peer, an account, or a native operation automatically.
internal const val MYFM_UPLOAD_SIGNER_SHA256 =
    "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe"
private const val CENTERAL_UPLOAD_PACKAGE = "app.itsmesamey.mysync"
private const val MYFM_UPLOAD_CLASS = "dev.myfm.centeral.LinkedUploadProvider"
private val uploadUri = Uri.parse("content://$MYFM_UPLOAD_AUTHORITY")

/** Only a known per-original signed broker refusal/missing response.
 * Malformed reply, owner/package replacement, Binder death and arbitrary
 * exception are deliberately NOT classified as a scoped outcome. */
internal class MyFmUploadScopedOutcome internal constructor():IllegalStateException("Original folder operation unavailable")
internal data class MyFmUploadEndpointIdentity(
    val principal: LocalPackagePrincipal, val component: ComponentName,
    val installEpoch: String,
) {
    init { require(localPermissionHex(installEpoch, 64)) }
}

private fun installationEpoch(pm: PackageManager, provider: android.content.pm.ProviderInfo,
    principal: LocalPackagePrincipal): String? {
    val info = pm.getPackageInfo(MYFM_UPLOAD_PACKAGE, 0)
    val apk = info.applicationInfo?.sourceDir ?: return null
    if (info.applicationInfo?.uid != principal.uid || info.packageName != MYFM_UPLOAD_PACKAGE ||
        provider.applicationInfo?.sourceDir != apk || !apk.startsWith("/") ||
        info.firstInstallTime <= 0 || info.lastUpdateTime < info.firstInstallTime ||
        info.longVersionCode <= 0) return null
    // Actual OS installation metadata, never a path supplied by the remote
    // peer. Only the opaque digest leaves this local verifier.
    val facts = listOf(MYFM_UPLOAD_PACKAGE, principal.uid.toString(), info.firstInstallTime.toString(),
        info.lastUpdateTime.toString(), info.longVersionCode.toString(), apk, MYFM_UPLOAD_SIGNER_SHA256)
    if (facts.any { '\u0000' in it }) return null
    return MessageDigest.getInstance("SHA-256").digest(facts.joinToString("\u0000").encodeToByteArray())
        .joinToString("") { byte -> (byte.toInt() and 255).toString(16).padStart(2, '0') }
}

/** Exact outgoing OS boundary, never infer identity from a reply, URI grant,
 * or a caller-supplied package. The dedicated endpoint is not the old root
 * provider and the dangerous generic USE_PROVIDER permission is irrelevant. */
@Suppress("DEPRECATION")
internal fun verifiedMyFmUploadEndpoint(app: Context): MyFmUploadEndpointIdentity? = try {
    val pm = app.packageManager
    val provider = pm.resolveContentProvider(MYFM_UPLOAD_AUTHORITY, 0)
        ?: throw SecurityException("Typed folder provider unavailable")
    val uid = provider.applicationInfo?.uid ?: throw SecurityException("Typed folder identity unavailable")
    if (app.packageName != CENTERAL_UPLOAD_PACKAGE ||
        app.getSystemService(UserManager::class.java)?.isUserUnlocked != true ||
        provider.authority != MYFM_UPLOAD_AUTHORITY || provider.packageName != MYFM_UPLOAD_PACKAGE ||
        provider.applicationInfo?.packageName != MYFM_UPLOAD_PACKAGE ||
        provider.name != MYFM_UPLOAD_CLASS || !provider.exported || !provider.enabled ||
        provider.applicationInfo?.enabled != true || provider.grantUriPermissions ||
        !provider.pathPermissions.isNullOrEmpty() || !provider.uriPermissionPatterns.isNullOrEmpty() ||
        provider.readPermission != MYFM_UPLOAD_PERMISSION || provider.writePermission != MYFM_UPLOAD_PERMISSION ||
        uid < 0 || uid == Process.myUid() ||
        UserHandle.getUserHandleForUid(uid) != Process.myUserHandle() ||
        pm.getPackagesForUid(uid)?.toList() != listOf(MYFM_UPLOAD_PACKAGE) ||
        pm.checkPermission(MYFM_UPLOAD_PERMISSION, app.packageName) != PackageManager.PERMISSION_GRANTED ||
        pm.checkSignatures(app.packageName, MYFM_UPLOAD_PACKAGE) != PackageManager.SIGNATURE_MATCH
    ) null
    else {
        val principal = installedLocalPackage(app, MYFM_UPLOAD_PACKAGE, uid)
        if (principal.signerSha256 != setOf(MYFM_UPLOAD_SIGNER_SHA256)) null
        else installationEpoch(pm, provider, principal)?.let { installed ->
            MyFmUploadEndpointIdentity(principal, ComponentName(MYFM_UPLOAD_PACKAGE, MYFM_UPLOAD_CLASS), installed)
        }
    }
} catch (cancelled: java.util.concurrent.CancellationException) {
    throw cancelled
} catch (_: Exception) { null }

/** Stable original provider client for read-only capability/approval discovery.
 * A status or grant reply is not native authorization and never opens a Store.
 * Mutating methods below are an internal port for the native-admitted
 * original transport only; no generic method or FGS registration exists. */
internal class MyFmUploadEndpoint private constructor(
    private val context: Context,
    private val client: ContentProviderClient,
    val identity: MyFmUploadEndpointIdentity,
    private val capture: MyFmUploadHostSession.Capture,
) : AutoCloseable {
    private var closed = false

    companion object {
        fun acquire(app: Context, capture: MyFmUploadHostSession.Capture): MyFmUploadEndpoint {
            check(Looper.myLooper() != Looper.getMainLooper())
            // Binding to the real opaque FGS capture, not an arbitrary caller
            // callback that could omit the exact current native owner check.
            val requireOwner = { capture.session.requireOwner(capture) }
            requireOwner()
            val original = verifiedMyFmUploadEndpoint(app)
                ?: throw SecurityException("Typed folder provider unavailable")
            val client = app.contentResolver.acquireContentProviderClient(uploadUri)
                ?: throw SecurityException("Typed folder provider unavailable")
            try {
                requireOwner()
                check(verifiedMyFmUploadEndpoint(app) == original)
                return MyFmUploadEndpoint(app, client, original, capture)
            } catch (failure: Throwable) {
                client.close()
                throw failure
            }
        }
    }

    private fun requireOwner() = capture.session.requireOwner(capture)

    @Synchronized private fun call(method: String, extras: Bundle?): Bundle {
        check(!closed)
        check(Looper.myLooper() != Looper.getMainLooper())
        requireOwner()
        check(verifiedMyFmUploadEndpoint(context) == identity)
        val reply = client.call(method, null, extras)
            ?: error("Typed folder provider reply unavailable")
        requireOwner()
        check(verifiedMyFmUploadEndpoint(context) == identity)
        return reply
    }

    fun supportsReviewedUpload(): Boolean {
        val reply = call("status", null)
        return reply.keySet() == setOf("version", "protocol") &&
            reply.get("version") == 1 && reply.get("protocol") == MYFM_UPLOAD_PROTOCOL
    }

    /** A native review must compare these facts against its own exact local
     * resource/export/peer identity. This read-only method cannot issue grants. */
    fun reviewedGrantFacts(token: String): MyFmUploadGrantFacts {
        require(localPermissionHex(token, 64))
        val reply = call("grant", Bundle().apply { putString("grant", token) })
        return decodeGrantReply(reply,token)
    }
    private fun decodeGrantReply(reply:Bundle,token:String):MyFmUploadGrantFacts {
        check(reply.keySet()==setOf("approval"))
        val facts=MyFmUploadWire.grantFacts(reply.get("approval") as? ByteArray
            ?:error("Typed folder approval unavailable"))
        check(facts.rootIdentity!=token)
        return facts
    }

    /** Actual fresh original grant observation immediately before and after
     * a typed native effect. No arbitrary requested peer or path; native
     * independently binds these exact facts to the retained session. */
    @Synchronized internal fun observeOriginalGrant(original:MyFmUploadOpenAttempt):MyFmUploadObservedRoot {
        requireOriginal(original,true)
        val resource=original.binding.approval.resource
        val prefix="account-only-v1:android-upload:"
        check(resource.startsWith(prefix))
        val draft=resource.removePrefix(prefix)
        check(localPermissionHex(draft,64))
        val expected=MyFmUploadRootExpectation(draft,original.grantToken,original.binding.approval,original.binding.rootIdentity)
        val actual=decodeGrantReply(originalCall(original,OriginalBrokerMethod.Grant,
            Bundle().apply{putString("grant",original.grantToken)},true),original.grantToken)
        check(actual.approval==expected.approval && actual.rootIdentity==expected.rootIdentity)
        requireOriginal(original,true)
        return MyFmUploadObservedRoot(expected,actual,identity)
    }

    /** Registration-only original durable draft witness. Runtime grant lookup
     * cannot substitute a new local grant for a previous reviewed draft. */
    fun reviewedRegistrationGrant(draft: String, token: String): MyFmUploadGrantFacts {
        require(localPermissionHex(draft, 64) && localPermissionHex(token, 64) && draft != token)
        val reply = call("registration_grant", Bundle().apply {
            putString("draft", draft); putString("grant", token)
        })
        check(reply.keySet() == setOf("approval"))
        val facts = MyFmUploadWire.grantFacts(reply.get("approval") as? ByteArray
            ?: error("Original typed folder registration unavailable"))
        check(facts.rootIdentity != token && facts.rootIdentity != draft)
        return facts
    }

    private fun requireOriginal(original: MyFmUploadOpenAttempt, live: Boolean) {
        check(!closed && Looper.myLooper() != Looper.getMainLooper())
        check(original.owner === capture.session && original.epoch === capture.epoch &&
            original.packageEpoch === capture.packageEpoch && original.nativeOwner == capture.nativeOwner &&
            original.endpoint == identity)
        if (live) {
            check(original.admission.get())
            requireOwner()
        }
        // Cleanup may outlive the FGS account, but this stable client never
        // rebinds to a replacement installation or a different endpoint.
        check(verifiedMyFmUploadEndpoint(context) == identity)
    }

    private enum class OriginalBrokerMethod(val wire:String){
        Grant("grant"),Open("open"),Request("request"),Close("close"),Abandon("abandon"),
        CloseAck("close_ack"),AbandonAck("abandon_ack")
    }
    private fun originalCall(original:MyFmUploadOpenAttempt,method:OriginalBrokerMethod,
        extras:Bundle,live:Boolean):Bundle {
        requireOriginal(original,live)
        val reply=try{client.call(method.wire,null,extras)}
        catch(_:SecurityException){
            // The actual exact installed endpoint/owner is still current.
            // A revoked permission or package change fails requireOriginal
            // instead and is not allowed to masquerade as a scoped refusal.
            requireOriginal(original,live)
            throw MyFmUploadScopedOutcome()
        }
        if(reply==null){
            requireOriginal(original,live)
            throw MyFmUploadScopedOutcome()
        }
        // Positive replies are retained on the original before the caller
        // performs post-effect owner check. Do not discard a late lease/reply.
        return reply
    }

    private fun ownerAfterJoin(original: MyFmUploadOpenAttempt): MyFmUploadEndpointIdentity? = try {
        requireOriginal(original, true)
        identity
    } catch (_: Exception) {
        // We already retained the actual reply. A stale/failed observation
        // is cleanup debt, never a reason to discard the old result.
        original.retireAdmission()
        null
    }

    internal class JoinedOpen(val lease: String, val ownerAfter: MyFmUploadEndpointIdentity?)

    /** Actual Binder effect only after the native one-use admission called by
     * MyFmUploadOriginalTransport. Retain returned lease before post-join
     * observations; a lost reply keeps the durable original attempt. */
    @Synchronized internal fun openOriginal(original: MyFmUploadOpenAttempt, binding: ByteArray): JoinedOpen {
        requireOriginal(original, true)
        check(original.openWasAttempted() && original.originalLeaseForCleanup() == null &&
            MyFmUploadWire.binding(binding) == original.binding)
        val attempt = checkNotNull(original.originalAttemptForCleanup())
        try {
            val reply=originalCall(original,OriginalBrokerMethod.Open,
                MyFmUploadBrokerWire.openExtras(original.grantToken,attempt,binding,original.anchor),true)
            val lease = MyFmUploadBrokerWire.lease(reply)
            original.retainOpenReply(lease)
            return JoinedOpen(lease, ownerAfterJoin(original))
        } catch (failure: Throwable) {
            original.retireAdmission()
            throw failure
        }
    }

    @Synchronized internal fun requestOriginal(original: MyFmUploadOpenAttempt, binding: ByteArray,
        work: RetainedMyFmWork): MyFmUploadEndpointIdentity? {
        requireOriginal(original, true)
        check(MyFmUploadWire.binding(binding) == original.binding && original.originalWorkForCleanup() === work)
        val lease = checkNotNull(original.originalLeaseForCleanup())
        val command = work.command
        try {
            val reply=originalCall(original,OriginalBrokerMethod.Request,MyFmUploadBrokerWire.requestExtras(lease,binding,
                command.sequence,command.requestId,command.fingerprint,command.metadata(),command.chunk()),true)
            val raw = MyFmUploadBrokerWire.requestReply(reply, lease, command.sequence, command.requestId, command.fingerprint)
            original.retainOriginalReply(work, raw)
            return ownerAfterJoin(original)
        } catch (failure: Throwable) {
            original.retireAdmission()
            throw failure
        }
    }

    @Synchronized internal fun closeOriginal(original: MyFmUploadOpenAttempt, binding: ByteArray,
        lease: String): ByteArray {
        requireOriginal(original, false)
        check(!original.admission.get() && original.originalLeaseForCleanup() == lease &&
            MyFmUploadWire.binding(binding) == original.binding)
        val reply=originalCall(original,OriginalBrokerMethod.Close,MyFmUploadBrokerWire.closeExtras(lease,binding),false)
        val receipt=MyFmUploadBrokerWire.observedClose(reply, original.grantToken,
            checkNotNull(original.originalAttemptForCleanup()), original.binding, lease)
        requireOriginal(original,false)
        return receipt
    }

    @Synchronized internal fun abandonOriginal(original: MyFmUploadOpenAttempt, binding: ByteArray):
        MyFmUploadBrokerWire.AbandonObservation {
        requireOriginal(original, false)
        check(!original.admission.get() && original.originalLeaseForCleanup() == null &&
            MyFmUploadWire.binding(binding) == original.binding)
        val attempt = checkNotNull(original.originalAttemptForCleanup())
        val reply=originalCall(original,OriginalBrokerMethod.Abandon,
            MyFmUploadBrokerWire.abandonExtras(original.grantToken,attempt,binding,original.anchor),false)
        val observation = MyFmUploadBrokerWire.abandonObservation(reply, original.grantToken,
            attempt, original.binding, cold = false, originalBindingBytes=binding)
        if (observation is MyFmUploadBrokerWire.AbandonObservation.Retirement) {
            // Recover the exact original lease returned by cleanup only.
            original.retainOpenReply(MyFmUploadWire.retirement(observation.receiptForOriginalCleanup()).lease)
        }
        requireOriginal(original,false)
        return observation
    }

    @Synchronized internal fun ackOriginalRetirement(original: MyFmUploadOpenAttempt, binding: ByteArray, receipt: ByteArray) {
        requireOriginal(original, false)
        check(!original.admission.get() && MyFmUploadWire.binding(binding) == original.binding)
        val lease = checkNotNull(original.originalLeaseForCleanup())
        val reply=originalCall(original,OriginalBrokerMethod.CloseAck,MyFmUploadBrokerWire.closeAckExtras(lease,
            original.grantToken,checkNotNull(original.originalAttemptForCleanup()),binding,receipt),false)
        MyFmUploadBrokerWire.acknowledge(reply)
        requireOriginal(original,false)
    }

    @Synchronized internal fun ackOriginalNotAdmitted(original:MyFmUploadOpenAttempt,binding:ByteArray) {
        requireOriginal(original,false)
        check(!original.admission.get() && original.originalLeaseForCleanup()==null &&
            MyFmUploadWire.binding(binding)==original.binding)
        val reply=originalCall(original,OriginalBrokerMethod.AbandonAck,MyFmUploadBrokerWire.abandonExtras(original.grantToken,
            checkNotNull(original.originalAttemptForCleanup()),binding,original.anchor),false)
        MyFmUploadBrokerWire.acknowledge(reply)
        requireOriginal(original,false)
    }

    @Synchronized override fun close() {
        if (closed) return
        closed = true
        client.close()
    }
}
