package com.smallthingz.centeral.sharedfolders

import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResult
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import com.smallthingz.centeral.livefolder.SafCopyPickerRequest
import com.smallthingz.centeral.livefolder.SafFolderPickerClaim
import com.smallthingz.centeral.livefolder.SafUploadPickerRequest
import java.util.UUID

/** The original process owns the request; the Activity owns only its registered result route. */
internal data class SharedFoldersDestinationClaim(val operationId: String, val request: SafCopyPickerRequest)
internal data class SharedFoldersSourceClaim(val operationId: String, val request: SafUploadPickerRequest)

/** Multiple standard-launch Activities may coexist. Only the last resumed attachment can launch a
 * new request; existing result registrations remain with their original Activity and claim. */
internal class SharedFoldersPickerAttachments(private val changed: () -> Unit) {
    private val active = linkedSetOf<SharedFoldersPickerAttachment>()
    private val retained = mutableSetOf<SharedFoldersPickerAttachment>()
    val current: SharedFoldersPickerAttachment? get() = active.lastOrNull()
    fun attach(launch: (SharedFoldersDestinationClaim) -> Unit, treeLaunch: ((SafFolderPickerClaim, Intent) -> Unit)? = null,
        sourceLaunch: ((SharedFoldersSourceClaim) -> Unit)? = null): SharedFoldersPickerAttachment {
        checkMain()
        return SharedFoldersPickerAttachment(this, launch, treeLaunch, sourceLaunch).also { retained += it; changed() }
    }
    internal fun resume(value: SharedFoldersPickerAttachment) {
        checkMain(); check(value in retained)
        active.remove(value); active.add(value); changed()
    }
    internal fun pause(value: SharedFoldersPickerAttachment) {
        checkMain(); if (active.remove(value)) changed()
    }
    internal fun remove(value: SharedFoldersPickerAttachment) {
        checkMain(); active.remove(value)
        if (retained.remove(value)) changed()
    }
    private fun checkMain() = check(Looper.myLooper() == Looper.getMainLooper())
}

internal class SharedFoldersPickerAttachment internal constructor(
    private val registry: SharedFoldersPickerAttachments,
    val launch: (SharedFoldersDestinationClaim) -> Unit,
    val treeLaunch: ((SafFolderPickerClaim, Intent) -> Unit)?,
    val sourceLaunch: ((SharedFoldersSourceClaim) -> Unit)?,
) : AutoCloseable {
    fun resume() = registry.resume(this)
    fun pause() = registry.pause(this)
    override fun close() = registry.remove(this)
}

internal class SharedFoldersActivity private constructor(
    private val activity: ComponentActivity,
    private val token: String,
    private val pending: Pending,
    private val result: (SharedFoldersDestinationClaim, ActivityResult) -> Unit,
    private val abandoned: (SharedFoldersDestinationClaim) -> Unit,
    private val treeResult: (SafFolderPickerClaim, ActivityResult) -> Unit,
    private val treeAbandoned: (SafFolderPickerClaim) -> Unit,
    private val sourceResult: (SharedFoldersSourceClaim, ActivityResult) -> Unit,
    private val sourceAbandoned: (SharedFoldersSourceClaim) -> Unit,
) {
    private class Pending(val taskId: Int) {
        var attachment: Any? = null
        var claim: SharedFoldersDestinationClaim? = null
        var treeClaim: SafFolderPickerClaim? = null
        var sourceClaim: SharedFoldersSourceClaim? = null
    }
    private val attachment = Any()
    private val main = Handler(Looper.getMainLooper())
    private var launcher: ActivityResultLauncher<Intent>? = null
    private var treeLauncher: ActivityResultLauncher<Intent>? = null
    private var sourceLauncher: ActivityResultLauncher<Intent>? = null
    private var closed = false

    init {
        checkMain()
        check(pending.attachment == null)
        pending.attachment = attachment
        try { pending.claim?.let(::register); pending.treeClaim?.let(::registerTree); pending.sourceClaim?.let(::registerSource) }
        catch (failure: Exception) {
            launcher?.unregister(); launcher = null
            treeLauncher?.unregister(); treeLauncher = null
            sourceLauncher?.unregister(); sourceLauncher = null
            pending.attachment = null
            throw failure
        }
    }

    fun save(out: Bundle) { checkMain(); out.putString(STATE, token) }

    fun launch(claim: SharedFoldersDestinationClaim) {
        checkMain()
        check(!closed && pending.attachment === attachment && pending.claim == null && pending.treeClaim == null && pending.sourceClaim == null)
        check(claim.operationId.isNotBlank())
        pending.claim = claim
        val registered = register(claim)
        // A throwing launch may already have dispatched. Its original claim remains retained.
        registered.launch(claim.request.intent())
    }

    private fun register(claim: SharedFoldersDestinationClaim): ActivityResultLauncher<Intent> {
        val key = "centeral.shared-folders.destination.$token.${claim.request.binding.operation}"
        val registered = activity.activityResultRegistry.register(key, ActivityResultContracts.StartActivityForResult()) { value ->
            if (!closed && pending.attachment === attachment && pending.claim == claim) {
                pending.claim = null
                launcher?.let { old -> main.post { old.unregister() } }
                launcher = null
                // Pass the immutable original request, not a new account/session lookup.
                result(claim, value)
            }
        }
        if (!closed && pending.claim == claim) launcher = registered
        else main.post { registered.unregister() }
        return registered
    }

    fun launchTree(claim: SafFolderPickerClaim, intent: Intent) {
        checkMain()
        check(!closed && pending.attachment === attachment && pending.claim == null && pending.treeClaim == null && pending.sourceClaim == null)
        // This Intent came from the completed durable claim; the Activity does not create authority.
        check(intent.action == Intent.ACTION_OPEN_DOCUMENT_TREE &&
            intent.flags and Intent.FLAG_GRANT_WRITE_URI_PERMISSION == 0)
        pending.treeClaim = claim
        registerTree(claim).launch(intent)
    }
    private fun registerTree(claim: SafFolderPickerClaim): ActivityResultLauncher<Intent> {
        val registered = activity.activityResultRegistry.register("centeral.shared-folders.tree.$token.${claim.id}",
            ActivityResultContracts.StartActivityForResult()) { value ->
            if (!closed && pending.attachment === attachment && pending.treeClaim === claim) {
                pending.treeClaim = null
                treeLauncher?.let { old -> main.post { old.unregister() } }; treeLauncher = null
                treeResult(claim, value)
            }
        }
        if (!closed && pending.treeClaim === claim) treeLauncher = registered else main.post { registered.unregister() }
        return registered
    }

    fun launchSource(claim: SharedFoldersSourceClaim) {
        checkMain()
        check(!closed && pending.attachment === attachment && pending.claim == null &&
            pending.treeClaim == null && pending.sourceClaim == null)
        check(claim.operationId.isNotBlank())
        val intent = claim.request.intent()
        check(intent.action == Intent.ACTION_OPEN_DOCUMENT &&
            intent.categories?.contains(Intent.CATEGORY_OPENABLE) == true &&
            intent.flags == Intent.FLAG_GRANT_READ_URI_PERMISSION &&
            !intent.getBooleanExtra(Intent.EXTRA_ALLOW_MULTIPLE, false))
        pending.sourceClaim = claim
        // A throwing launch can already have dispatched: retain the original source claim.
        registerSource(claim).launch(intent)
    }

    private fun registerSource(claim: SharedFoldersSourceClaim): ActivityResultLauncher<Intent> {
        val key = "centeral.shared-folders.source.$token.${claim.request.claim.pickerId}"
        val registered = activity.activityResultRegistry.register(key,
            ActivityResultContracts.StartActivityForResult()) { value ->
            if (!closed && pending.attachment === attachment && pending.sourceClaim === claim) {
                pending.sourceClaim = null
                sourceLauncher?.let { old -> main.post { old.unregister() } }; sourceLauncher = null
                sourceResult(claim, value)
            }
        }
        if (!closed && pending.sourceClaim === claim) sourceLauncher = registered
        else main.post { registered.unregister() }
        return registered
    }

    fun destroy(finalDestroy: Boolean) {
        checkMain()
        if (closed) return
        closed = true
        treeLauncher?.unregister(); treeLauncher = null
        sourceLauncher?.unregister(); sourceLauncher = null
        launcher?.unregister(); launcher = null
        if (pending.attachment === attachment) pending.attachment = null
        if (finalDestroy && retained[token] === pending) {
            retained.remove(token)
            pending.claim?.let(abandoned)
            pending.claim = null
            pending.treeClaim?.let(treeAbandoned); pending.treeClaim = null
            pending.sourceClaim?.let(sourceAbandoned); pending.sourceClaim = null
        }
    }

    companion object {
        private const val STATE = "centeral.shared-folders.activity-owner"
        private val retained = mutableMapOf<String, Pending>()
        private fun checkMain() = check(Looper.myLooper() == Looper.getMainLooper())
        fun attach(activity: ComponentActivity, state: Bundle?,
            result: (SharedFoldersDestinationClaim, ActivityResult) -> Unit,
            abandoned: (SharedFoldersDestinationClaim) -> Unit,
            treeResult: (SafFolderPickerClaim, ActivityResult) -> Unit = { _, _ -> },
            treeAbandoned: (SafFolderPickerClaim) -> Unit = {},
            sourceResult: (SharedFoldersSourceClaim, ActivityResult) -> Unit = { _, _ -> },
            sourceAbandoned: (SharedFoldersSourceClaim) -> Unit = {}): SharedFoldersActivity {
            checkMain()
            val old = state?.getString(STATE)
            val restored = old?.let { retained[it]?.takeIf { value -> value.taskId == activity.taskId } }
            // Process death never reconstructs a requester or replays CREATE_DOCUMENT.
            val token = if (restored != null) checkNotNull(old) else UUID.randomUUID().toString()
            val pending = restored ?: Pending(activity.taskId).also { retained[token] = it }
            return SharedFoldersActivity(activity, token, pending, result, abandoned, treeResult, treeAbandoned, sourceResult, sourceAbandoned)
        }
    }
}
