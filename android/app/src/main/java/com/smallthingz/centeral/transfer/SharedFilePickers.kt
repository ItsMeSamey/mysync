package com.smallthingz.centeral.transfer

import android.content.ActivityNotFoundException
import android.content.Intent
import android.os.Handler
import android.os.Looper
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResult
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts

/** Activity-owned registrations; no screen composition or external intent supplies their identity. */
internal class SharedFilePickers(
    private val activity: ComponentActivity,
    private val owner: ShareComposerOwner,
    private val sourceResult: (String, ActivityResult) -> Unit,
    private val destinationResult: (String, ActivityResult) -> Unit,
) {
    private class Pending {
        val claims = mutableMapOf<SharePickerKind, String>()
        var attached: Any? = null
    }

    private val attachment = Any()
    private val main = Handler(Looper.getMainLooper())
    private val registrations = mutableMapOf<SharePickerKind, ActivityResultLauncher<Intent>>()
    private val pending: Pending
    private var closed = false

    init {
        requireMainThread()
        pending = retained.getOrPut(owner) { Pending() }
        check(pending.attached == null) { "The file picker is still attached to another activity." }
        pending.attached = attachment
        try {
            // Register the original keys without relaunching; Registry restores any queued result.
            pending.claims.toMap().forEach { (kind, claim) -> register(kind, claim) }
        } catch (failure: Exception) {
            registrations.values.forEach { it.unregister() }
            registrations.clear()
            pending.attached = null
            throw failure
        }
    }

    fun launchSource(intent: Intent, claimId: String) = launch(SharePickerKind.Source, intent, claimId)
    fun launchDestination(intent: Intent, claimId: String) = launch(SharePickerKind.Destination, intent, claimId)

    private fun launch(kind: SharePickerKind, intent: Intent, claimId: String) {
        requireMainThread()
        check(!closed && pending.attached === attachment)
        require(claimId.matches(Regex("[0-9a-f]{32}")))
        check(kind !in pending.claims) { "The previous picker result has not returned." }
        pending.claims[kind] = claimId
        val launcher = try {
            register(kind, claimId)
        } catch (failure: Exception) {
            pending.claims.remove(kind)
            throw failure
        }
        try {
            launcher.launch(intent)
        } catch (failure: ActivityNotFoundException) {
            // No Activity accepted this intent, so no result can release the claim.
            pending.claims.remove(kind)
            registrations.remove(kind)?.unregister()
            throw failure
        }
    }

    private fun register(kind: SharePickerKind, claimId: String): ActivityResultLauncher<Intent> {
        val key = "centeral.file-picker.${owner.token}.${kind.name}.$claimId"
        val launcher = activity.activityResultRegistry.register(key, ActivityResultContracts.StartActivityForResult()) { result ->
            if (!closed && pending.attached === attachment && pending.claims[kind] == claimId) {
                pending.claims.remove(kind)
                registrations.remove(kind)?.let(::releaseAfterDispatch)
                when (kind) {
                    SharePickerKind.Source -> sourceResult(claimId, result)
                    SharePickerKind.Destination -> destinationResult(claimId, result)
                }
            }
        }
        // Registration can synchronously deliver a saved result before returning the launcher.
        if (pending.claims[kind] == claimId && !closed) registrations[kind] = launcher
        else releaseAfterDispatch(launcher)
        return launcher
    }

    private fun releaseAfterDispatch(launcher: ActivityResultLauncher<Intent>) {
        // Normal dispatch removes its launched key only after the callback returns.
        // AndroidX 1.13.0 queued register() delivery omits that removal; public unregister
        // drops the callback but cannot retire that restored bookkeeping entry.
        main.post { launcher.unregister() }
    }

    /** Call on every Activity destruction; only a genuine finish discards undelivered claims. */
    fun close(finalDestroy: Boolean) {
        requireMainThread()
        if (closed) return
        closed = true
        registrations.values.forEach { it.unregister() }
        registrations.clear()
        if (pending.attached === attachment) pending.attached = null
        if (finalDestroy && retained[owner] === pending) retained.remove(owner)
    }

    companion object {
        // At most one undelivered ID per picker/owner; no Activity, URI, intent or callback is retained.
        private val retained = mutableMapOf<ShareComposerOwner, Pending>()
        private fun requireMainThread() = check(Looper.myLooper() == Looper.getMainLooper())
    }
}
