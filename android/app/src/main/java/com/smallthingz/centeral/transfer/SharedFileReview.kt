package com.smallthingz.centeral.transfer

import android.app.Activity
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResult
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.Process
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.layout.onPlaced
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.compose.LocalLifecycleOwner
import org.json.JSONObject
import java.util.concurrent.CompletableFuture
import java.util.concurrent.RejectedExecutionException

/** UI dependency seam; production delegates the existing owner-bound runtime unchanged. */
internal interface SharedFileActions {
    fun snapshot(): TransferRuntimeSnapshot
    fun recipients(owner: TransferOwner): CompletableFuture<List<TransferRecipient>>
    fun send(owner: TransferOwner, uri: Uri, flags: Int, recipient: TransferRecipient): CompletableFuture<String>
    fun chooseDestination(owner: TransferOwner, session: String): CompletableFuture<TransferDestinationRequest>
    fun destinationResult(owner: TransferOwner, token: String, uri: Uri?, flags: Int): CompletableFuture<Unit>
    fun abandonDestination(owner: TransferOwner, token: String): CompletableFuture<Unit>
}
private class RuntimeSharedFileActions(context: android.content.Context) : SharedFileActions {
    private val delegate = FileTransferRuntime.get(context)
    override fun snapshot() = delegate.snapshot()
    override fun recipients(owner: TransferOwner) = delegate.connectedRecipients(owner)
    override fun send(owner: TransferOwner, uri: Uri, flags: Int, recipient: TransferRecipient) = delegate.send(owner, uri, flags, recipient)
    override fun chooseDestination(owner: TransferOwner, session: String) = delegate.chooseDestination(owner, session)
    override fun destinationResult(owner: TransferOwner, token: String, uri: Uri?, flags: Int) = delegate.destinationResult(owner, token, uri, flags)
    override fun abandonDestination(owner: TransferOwner, token: String) = delegate.abandonDestination(owner, token)
}

/** Activity identity is retained only inside this process and trusted instance state. */
internal class SharedFileActivity internal constructor(
    private val activity: ComponentActivity,
    val owner: ShareComposerOwner,
    initialNotice: String?,
    private val runtime: SharedFileActions = RuntimeSharedFileActions(activity),
    val inbox: SharedFileInbox = ProcessSharedFileInbox.instance,
) {
    private val main = Handler(Looper.getMainLooper())
    private var destroyed = false
    private data class RouteValidator(val key: Any, val validate: (DeviceSendSelection) -> Boolean)
    private var routeValidator by mutableStateOf<RouteValidator?>(null)
    private var routedClaim: Pair<String, Any>? = null
    var notice by mutableStateOf(initialNotice)
        private set
    var submittedTransfer by mutableStateOf<SubmittedSharedTransfer?>(null)
        private set
    var requestedSubmittedTransfer by mutableStateOf<SubmittedSharedTransfer?>(null)
        private set
    private val pickers = SharedFilePickers(activity, owner, ::sourceResult, ::destinationResult)
    private var previewedFile: Pair<String, Int>? = null
    private var reviewOnResume: String? = null
    var freshReviewId by mutableStateOf<String?>(null)
        private set
    private val reviewLifecycle = object : DefaultLifecycleObserver {
        override fun onResume(owner: LifecycleOwner) { publishFreshReview() }
        override fun onPause(owner: LifecycleOwner) { clearFreshReview() }
        override fun onStop(owner: LifecycleOwner) { clearFreshReview() }
    }

    init { activity.lifecycle.addObserver(reviewLifecycle) }

    private fun publishFreshReview() {
        freshReviewId = reviewOnResume
        reviewOnResume = null
    }

    fun clearFreshReview() {
        reviewOnResume = null
        freshReviewId = null
    }

    /** One foreground presentation per fresh original claim. Readiness changes never re-arm it. */
    fun takeFreshReview(id: String, expectedOwner: TransferOwner?, enabled: Boolean): Boolean {
        if (freshReviewId != id) return false
        freshReviewId = null
        if (!enabled || expectedOwner == null || activity.lifecycle.currentState != Lifecycle.State.RESUMED ||
            destroyed || activity.isFinishing || activity.isChangingConfigurations) return false
        val pending = inbox.snapshot(owner).slot ?: return false
        val live = runtime.snapshot()
        val transfer = live.transfer ?: return false
        return pending.id == id && pending.kind == SharedFileKind.Share && pending.phase == SharedFilePhase.Pending &&
            !pending.invalidated && pending.originalOwner == expectedOwner &&
            (pending.recipient == null || pending.pickedOrigin != null) && pickedRouteCurrent(pending) &&
            pending.fileIndex == 0 && transfer.owner == expectedOwner && transfer.canStartTransfer &&
            !live.retiring && !live.attaching && pending.source?.let { canRead(it.uri) } == true
    }

    fun notePreviewStarted(claimId: String, index: Int) {
        previewedFile = claimId to index
    }

    /** Read the current file once in a restored open review, never arm a new review ticket. */
    fun takeRestoredPreview(claim: SharedFileSlot, expectedOwner: TransferOwner, enabled: Boolean): Boolean {
        val key = claim.id to claim.fileIndex
        if (!enabled || previewedFile == key || destroyed || activity.isFinishing || activity.isChangingConfigurations ||
            activity.lifecycle.currentState != Lifecycle.State.RESUMED) return false
        val source = claim.source ?: return false
        if (claim.originalOwner != expectedOwner || !previewIsCurrent(claim, expectedOwner, claim.fileIndex, source)) return false
        previewedFile = key
        return true
    }

    fun previewIsCurrent(claim: SharedFileSlot, expectedOwner: TransferOwner, index: Int, source: SharedFileSource): Boolean {
        val pending = inbox.snapshot(owner).slot ?: return false
        val live = runtime.snapshot()
        return !destroyed && pending.id == claim.id && pending.kind == SharedFileKind.Share &&
            pending.phase == SharedFilePhase.Pending && !pending.invalidated && pending.fileIndex == claim.fileIndex &&
            pending.originalOwner == claim.originalOwner && pending.sources.getOrNull(index) == source && pickedRouteCurrent(pending) &&
            live.transfer?.owner == expectedOwner && !live.attaching && !live.retiring && canRead(source.uri)
    }

    fun clearNotice() { notice = null }
    fun requestSubmittedTransfer(transfer: SubmittedSharedTransfer): Boolean {
        val live = runtime.snapshot()
        if (destroyed || submittedTransfer != transfer || live.retiring || live.attaching ||
            live.transfer?.owner != transfer.owner) return false
        requestedSubmittedTransfer = transfer
        return true
    }

    fun dismissSubmittedTransfer(transfer: SubmittedSharedTransfer) {
        if (submittedTransfer == transfer) {
            submittedTransfer = null
            requestedSubmittedTransfer = null
        }
    }

    fun observeSubmittedTransferRow(transfer: SubmittedSharedTransfer) {
        val live = runtime.snapshot()
        if (!destroyed && !live.retiring && !live.attaching && transfer.matches(live.transfer)) {
            dismissSubmittedTransfer(transfer)
        }
    }

    private fun requestFreshReview(id: String) {
        reviewOnResume = id
        if (activity.lifecycle.currentState == Lifecycle.State.RESUMED) publishFreshReview()
    }
    fun report(message: String) { notice = message }
    fun save(state: Bundle) {
        state.putString(STATE_OWNER, owner.token)
        state.putBoolean(STATE_HAD_SELECTION, inbox.snapshot(owner).slot != null)
    }
    fun canRead(uri: Uri): Boolean = runCatching {
        activity.checkUriPermission(uri, Process.myPid(), Process.myUid(),
            Intent.FLAG_GRANT_READ_URI_PERMISSION) == PackageManager.PERMISSION_GRANTED
    }.getOrDefault(false)

    fun receive(intent: Intent) {
        if (intent.action != Intent.ACTION_SEND && intent.action != Intent.ACTION_SEND_MULTIPLE) return
        clearFreshReview()
        val multiple = intent.action == Intent.ACTION_SEND_MULTIPLE
        val sources = try {
            if (multiple) SharedFileIntentParser.parseMultiple(intent)
            else listOf(SharedFileIntentParser.parse(intent, ::canRead))
        } catch (failure: IllegalArgumentException) {
            report(if (multiple) checkNotNull(failure.message) else
                "This share does not include a readable file. Share a single file from its app.")
            return
        }
        val current = runtime.snapshot()
        if (current.retiring || current.attaching || current.transfer?.canStartTransfer == false) {
            report("Finish the current transfer or its cleanup before adding another file.")
            return
        }
        try {
            val id = inbox.receiveMultiple(owner, sources, current.transfer?.owner)
            notice = null
            if (current.transfer?.let { it.owner != null && it.canStartTransfer } == true) {
                requestFreshReview(id)
            }
        } catch (_: Exception) {
            report("Finish or cancel the existing file selection before adding another file.")
        }
    }

    fun sendShared(id: String): CompletableFuture<Unit> {
        val outcome = CompletableFuture<Unit>()
        try {
            val original = exact(id, SharedFileKind.Share)
            val selected = checkNotNull(original.originalOwner)
            val recipient = checkNotNull(original.recipient)
            checkCurrent(selected)
            check(pickedRouteCurrent(original))
            submitted { runtime.recipients(selected) }.whenComplete { eligible, failure -> main.post {
                try {
                    check(failure == null)
                    checkCurrent(selected)
                    check(runtime.snapshot().transfer?.canStartTransfer == true)
                    val current = exact(id, SharedFileKind.Share)
                    check(current.recipient == recipient)
                    check(pickedRouteCurrent(current))
                    check(current.previousTransferBlock(runtime.snapshot().transfer) == null)
                    val send = inbox.consumeShare(owner, id, selected, eligible.orEmpty().toSet(), ::canRead)
                    try {
                        val flags = current.pickedOrigin?.readFlags ?: send.source.flags
                        submitted { runtime.send(send.owner, send.source.uri, flags, send.recipient) }
                            .whenComplete { transferId, sendFailure -> main.post {
                                val nextAfter = if (sendFailure == null && original.hasNextFile &&
                                    runCatching { checkCurrent(selected) }.isSuccess) transferId else null
                                val completed = inbox.complete(owner, id, nextAfter)
                                if (sendFailure == null) {
                                    if (completed && !destroyed) {
                                        if (inbox.snapshot(owner).slot?.previousTransferId == transferId && nextAfter != null) {
                                            clearNotice()
                                        } else if (transferId != null) {
                                            requestedSubmittedTransfer = null
                                            submittedTransfer = SubmittedSharedTransfer(selected, recipient, transferId)
                                        }
                                    }
                                    outcome.complete(Unit)
                                } else {
                                    report("Send did not finish. Check the existing transfer in Files; it was not sent again.")
                                    outcome.completeExceptionally(sendFailure)
                                }
                            } }
                    } catch (failure: Exception) {
                        // No returned future means delivery is unconfirmed. Keep the consumed claim.
                        report("Send could not be confirmed. Check the existing transfer in Files; do not resend this draft.")
                        outcome.completeExceptionally(failure)
                    }
                } catch (failure: Exception) { outcome.completeExceptionally(failure) }
            } }
        } catch (failure: Exception) { outcome.completeExceptionally(failure) }
        return outcome
    }

    /** A selected-device route remains usable only while its original workspace validator is attached. */
    fun registerSourceRouteValidator(validate: (DeviceSendSelection) -> Boolean): AutoCloseable {
        val registration = RouteValidator(Any(), validate)
        routeValidator = registration
        return AutoCloseable { if (routeValidator === registration) routeValidator = null }
    }
    private fun routeCurrent(id: String, route: DeviceSendSelection): Boolean {
        val registration = routeValidator ?: return false
        return routedClaim?.let { it.first == id && it.second === registration.key } == true && registration.validate(route)
    }
    fun pickedRouteCurrent(slot: SharedFileSlot): Boolean {
        val origin = slot.pickedOrigin ?: return true
        val route = origin.route ?: return true
        return route.owner == slot.originalOwner && route.recipient == slot.recipient && routeCurrent(origin.claimId, route)
    }
    /** The runtime's synchronous executor rejection is known not to have admitted its action. */
    private fun <T> submitted(action: () -> CompletableFuture<T>): CompletableFuture<T> = try { action() }
        catch (failure: RejectedExecutionException) { CompletableFuture<T>().also { it.completeExceptionally(failure) } }

    fun chooseSource(selected: TransferOwner, recipient: TransferRecipient, route: DeviceSendSelection?) {
        checkCurrent(selected)
        val value = binding(selected).put("peer_account", recipient.accountId).put("peer_device", recipient.deviceId)
        route?.let {
            check(it.owner == selected && it.recipient == recipient && routeValidator?.validate?.invoke(it) == true)
            value.put("device_route", it.toJson())
        }
        val id = inbox.claimPicker(owner, SharePickerKind.Source, value.toString(), selected)
        routedClaim = route?.let { id to checkNotNull(routeValidator).key }
        try {
            pickers.launchSource(Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                type = "*/*"
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
            }, id)
        } catch (_: Exception) {
            // The registry retains a possibly delivered launch ID; a later result cannot select another claim.
            inbox.cancel(owner, id)
            report("The file picker could not open. Return from any open picker before trying again.")
        }
    }

    fun chooseDestination(selected: TransferOwner, session: String) {
        checkCurrent(selected)
        val id = inbox.claimPicker(owner, SharePickerKind.Destination, binding(selected).put("session", session).toString(), selected, preparing = true)
        try {
            submitted { runtime.chooseDestination(selected, session) }.whenComplete { request, failure -> main.post {
                if (inbox.snapshot(owner).slot?.id != id) return@post // Original retirement already settled this claim.
                try {
                    val held = exact(id, SharedFileKind.Destination)
                    if (failure != null) {
                        // chooseDestination assigns its token only in its successful return expression.
                        // An exceptional preparation has no issued picker token; this is not session cleanup.
                        inbox.consumePicker(owner, id, forCleanup = true)
                        inbox.complete(owner, id)
                        report("The destination could not be prepared. Check the existing transfer before trying again.")
                    } else {
                        val saved = JSONObject(checkNotNull(held.binding)).put("token", request.token).toString()
                        inbox.updatePicker(owner, id, saved) // Original account/provider/session binding is unchanged.
                        if (request.existingDestination) {
                            inbox.consumePicker(owner, id, forCleanup = true)
                            inbox.complete(owner, id)
                        } else if (destroyed || activity.isFinishing || activity.isChangingConfigurations ||
                            inbox.snapshot(owner).finishing || runtime.snapshot().transfer?.owner != selected ||
                            runtime.snapshot().retiring || exact(id, SharedFileKind.Destination).invalidated) {
                            abandonDestination(id)
                        } else {
                            try {
                                pickers.launchDestination(Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
                                    addCategory(Intent.CATEGORY_OPENABLE)
                                    type = "application/octet-stream"
                                    putExtra(Intent.EXTRA_TITLE, request.fileName)
                                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                                        Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
                                }, id)
                            } catch (_: Exception) {
                                abandonDestination(id)
                                report("The destination picker could not open. Finishing the original selection cleanup.")
                            }
                        }
                    }
                } catch (_: Exception) { report("The original destination selection still needs cleanup.") }
            } }
        } catch (_: Exception) {
            // A synchronous unknown submission is retained; never invent a returned token or repeat it.
            report("Destination preparation could not be confirmed. Check the existing transfer before continuing.")
        }
    }

    private fun sourceResult(id: String, result: ActivityResult) {
        if (inbox.snapshot(owner).slot?.let { it.id == id && it.kind == SharedFileKind.Source } != true) return
        try {
            val held = exact(id, SharedFileKind.Source)
            check(held.phase == SharedFilePhase.Pending)
            if (result.resultCode != Activity.RESULT_OK) { inbox.cancel(owner, id); return }
            val selected = checkNotNull(held.originalOwner)
            checkCurrent(selected)
            val value = JSONObject(checkNotNull(held.binding))
            val recipient = TransferRecipient(value.transferString("peer_account"), value.transferString("peer_device"))
            val route = value.optJSONObject("device_route")?.let { DeviceSendSelection.fromJson(it) }
            check(route == null || (route.owner == selected && route.recipient == recipient && routeCurrent(id, route)))
            val data = checkNotNull(result.data)
            inbox.reviewPickedSources(owner, id, selected, recipient, route, SharedFileIntentParser.pickedDocuments(data), data.flags)
            clearNotice()
            if (runtime.snapshot().transfer?.canStartTransfer == true) requestFreshReview(id)
        } catch (_: Exception) {
            inbox.cancel(owner, id)
            report("The original file selection could not be used. No replacement selection was sent.")
        }
    }

    private fun destinationResult(id: String, result: ActivityResult) {
        if (inbox.snapshot(owner).slot?.let { it.id == id && it.kind == SharedFileKind.Destination } != true) return
        try {
            val held = exact(id, SharedFileKind.Destination)
            check(held.phase == SharedFilePhase.Pending)
            val selected = checkNotNull(held.originalOwner)
            val uri = result.data?.data
            if (result.resultCode != Activity.RESULT_OK || uri == null) { abandonDestination(id); return }
            checkCurrent(selected)
            val saved = JSONObject(inbox.consumePicker(owner, id))
            submitted { runtime.destinationResult(selected, saved.transferString("token"), uri, result.data?.flags ?: 0) }
                .whenComplete { _, failure -> main.post {
                    if (failure == null) inbox.complete(owner, id)
                    else abandonDestination(id) // Existing promotion/accept failure does not replay Accept.
                } }
        } catch (_: Exception) { abandonDestination(id) }
    }

    fun retryDestinationCleanup(): Boolean = inbox.retryDestinationCleanup { original, token ->
        submitted { runtime.abandonDestination(original, token) }
    }

    private fun abandonDestination(id: String) {
        if (inbox.snapshot(owner).slot?.let { it.id == id && it.kind == SharedFileKind.Destination } != true) return
        try {
            val held = exact(id, SharedFileKind.Destination)
            val saved = JSONObject(checkNotNull(held.binding))
            if (held.phase != SharedFilePhase.Dispatching) inbox.consumePicker(owner, id, forCleanup = true)
            if (!inbox.beginDestinationCleanup(owner, id)) return
            submitted { runtime.abandonDestination(checkNotNull(held.originalOwner), saved.transferString("token")) }
                .whenComplete { _, failure -> main.post {
                    if (failure == null) inbox.complete(owner, id)
                    else {
                        inbox.destinationCleanupFailed(owner, id, knownFailure = true)
                        if (inbox.snapshot(owner).slot?.id == id) report("The original destination selection still needs cleanup.")
                    }
                } }
        } catch (_: Exception) {
            inbox.destinationCleanupFailed(owner, id, knownFailure = false)
            report("The original destination selection still needs cleanup.")
        }
    }

    private fun exact(id: String, kind: SharedFileKind): SharedFileSlot = checkNotNull(inbox.snapshot(owner).slot).also {
        check(it.id == id && it.kind == kind)
    }
    private fun checkCurrent(selected: TransferOwner) {
        val current = runtime.snapshot()
        check(current.transfer?.owner == selected && !current.retiring && !current.attaching)
    }
    private fun binding(selected: TransferOwner) = JSONObject().put("account", selected.accountId)
        .put("generation", selected.accountGeneration).put("provider", selected.providerGeneration)

    /** Pending destination cleanup belongs to its original returned token even after Activity.finish. */
    fun finish() {
        val saved = inbox.snapshot(owner).slot
        inbox.finalDestroy(owner)
        if (saved?.kind == SharedFileKind.Destination && saved.phase == SharedFilePhase.Pending) abandonDestination(saved.id)
    }
    fun destroy() {
        destroyed = true
        activity.lifecycle.removeObserver(reviewLifecycle)
        clearFreshReview()
        routeValidator = null
        routedClaim = null
        pickers.close(finalDestroy = activity.isFinishing && !activity.isChangingConfigurations)
    }

    companion object {
        private const val STATE_OWNER = "centeral.shared-file.activity-owner"
        private const val STATE_HAD_SELECTION = "centeral.shared-file.had-selection"

        fun attach(
            activity: ComponentActivity, state: Bundle?,
            runtime: SharedFileActions = RuntimeSharedFileActions(activity),
            inbox: SharedFileInbox = ProcessSharedFileInbox.instance,
        ): SharedFileActivity {
            val old = state?.getString(STATE_OWNER)
            val restored = old?.let { inbox.restoreOwner(it, activity.taskId) }
            val owner = restored ?: inbox.createOwner(activity.taskId)
            // Bundles from older versions contain only the owner token.
            val lostSelection = restored == null && state != null && state.getBoolean(STATE_HAD_SELECTION, true) &&
                (old != null || activity.intent.action == Intent.ACTION_SEND || activity.intent.action == Intent.ACTION_SEND_MULTIPLE)
            val notice = if (lostSelection)
                "The previous shared file is no longer available. Share it again; nothing was resent." else null
            return SharedFileActivity(activity, owner, notice, runtime, inbox)
        }
    }
}

internal data class SubmittedSharedTransfer(val owner: TransferOwner, val recipient: TransferRecipient, val id: String) {
    fun matches(snapshot: TransferSnapshot?): Boolean = snapshot != null && snapshot.owner == owner && !snapshot.retiring &&
        snapshot.entries.singleOrNull { it.id == id }?.let { !it.incoming && it.recipient == recipient } == true
}

internal val LocalSharedFileActivity = staticCompositionLocalOf<SharedFileActivity?> { null }

@Composable
internal fun sharedFileSnapshot(ui: SharedFileActivity): SharedFileSnapshot {
    var state by remember(ui) { mutableStateOf(ui.inbox.snapshot(ui.owner)) }
    DisposableEffect(ui) {
        val handler = Handler(Looper.getMainLooper())
        var alive = true
        val subscription = ui.inbox.subscribe(ui.owner) { next -> handler.post {
            if (alive && next.revision >= state.revision) state = next
        } }
        onDispose { alive = false; subscription.close() }
    }
    return state
}

@Composable
internal fun SharedFileLoggedOutNotice() {
    val ui = LocalSharedFileActivity.current ?: return
    SideEffect { ui.clearFreshReview() }
    val state = sharedFileSnapshot(ui)
    val slot = state.slot?.takeIf { it.kind == SharedFileKind.Share }
    if (slot == null && ui.notice == null && !state.cleanupPending) return
    Column(Modifier.fillMaxWidth().heightIn(max = 168.dp).verticalScroll(rememberScrollState()).padding(16.dp)) {
        SharedFileCleanupNotice(state, ui::retryDestinationCleanup)
        if (slot != null || ui.notice != null) Text(ui.notice ?: if ((slot?.sources?.size ?: 0) > 1)
            "Shared files are waiting. Sign in to review them and choose a recipient."
        else "A file is waiting. Sign in to review it and choose a recipient.")
        if (slot != null || ui.notice != null) TextButton(onClick = { slot?.let { ui.inbox.cancel(ui.owner, it.id) }; ui.clearNotice() }) { Text("Dismiss") }
    }
}

@Composable
internal fun SharedFileCleanupNotice(state: SharedFileSnapshot, retry: () -> Boolean) {
    if (!state.cleanupPending) return
    Text(if (state.cleanupRunning) "Finishing file selection cleanup…" else "File selection cleanup needs attention.")
    if (state.canRetryCleanup) TextButton(onClick = { retry() }) { Text("Retry file selection cleanup") }
    else if (!state.cleanupRunning) Text("The earlier cleanup could not be confirmed. Finish the existing transfer cleanup before choosing another file.")
}

private fun SharedFileSlot.previousTransferBlock(transfer: TransferSnapshot?): String? {
    val original = previousTransferId ?: return null
    val row = transfer?.entries?.singleOrNull { it.id == original && !it.incoming }
    return when (row?.phase) {
        TransferPhase.Completed -> null
        TransferPhase.Preparing, TransferPhase.AwaitingAcceptance, TransferPhase.Sending ->
            "Wait for the previous file to finish. You can check its progress in Send."
        null -> "Check the previous file in Send before sending another."
        else -> "The previous file did not finish. Check Send for recovery options, or dismiss to discard the unsent files."
    }
}

internal class SharedFileReviewFeedback {
    var recipientsResolved by mutableStateOf(false)
    var recipients by mutableStateOf(emptyList<TransferRecipient>())
        private set
    var actionError by mutableStateOf<String?>(null)
    private var lookupError by mutableStateOf<String?>(null)

    val error: String? get() = actionError ?: lookupError

    fun recordRecipientResult(found: List<TransferRecipient>?, failure: Throwable?) {
        recipientsResolved = failure == null
        if (failure == null) {
            recipients = found.orEmpty().distinct()
            lookupError = null
        } else {
            lookupError = "Couldn't load recipients."
        }
    }

    fun clearErrors() {
        actionError = null
        lookupError = null
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun SharedFileReviewHost(
    accountId: String,
    accountGeneration: Long,
    enabled: Boolean,
    accountName: (String) -> String,
    deviceName: (TransferRecipient) -> String,
    onOpenSend: () -> Unit,
) {
    val ui = LocalSharedFileActivity.current ?: return
    val state = sharedFileSnapshot(ui)
    val context = androidx.compose.ui.platform.LocalContext.current
    val applicationContext = context.applicationContext
    val runtime = remember(applicationContext) { FileTransferRuntime.get(applicationContext) }
    var live by remember(runtime) { mutableStateOf(runtime.snapshot()) }
    val handler = remember { Handler(Looper.getMainLooper()) }
    var attached by remember { mutableStateOf(true) }
    DisposableEffect(runtime) {
        attached = true
        val subscription = runtime.subscribe { live = it }
        onDispose { attached = false; subscription.close() }
    }
    val current = live.transfer?.owner?.takeIf {
        it.accountId == accountId && it.accountGeneration == accountGeneration && !live.retiring && !live.attaching
    }
    SideEffect { ui.inbox.observeTransferOwner(live.transfer?.owner.takeUnless { live.retiring || live.attaching }) }
    val slot = state.slot?.takeIf { it.kind == SharedFileKind.Share }
    var open by rememberSaveable(ui.owner.token, slot?.id) { mutableStateOf(false) }
    var keptDraft by rememberSaveable(ui.owner.token, slot?.id) { mutableStateOf(false) }
    val reviewFocus = remember(ui) { FocusRequester() }
    val hostWindowInfo = LocalWindowInfo.current
    val dismissFocus = remember(ui) { FocusRequester() }
    val progressFocus = remember(ui) { FocusRequester() }
    val acknowledgement = ui.submittedTransfer?.takeIf { slot == null && ui.notice == null && it.owner == current }
    var restoreHostFocus by remember(ui) { mutableStateOf(false) }
    LaunchedEffect(restoreHostFocus, open, slot?.phase, ui.notice, acknowledgement, hostWindowInfo.isWindowFocused) {
        if (restoreHostFocus && !open && hostWindowInfo.isWindowFocused && (slot != null || ui.notice != null || acknowledgement != null)) {
            withFrameNanos { }
            when {
                slot?.phase == SharedFilePhase.Dispatching -> progressFocus.requestFocus()
                keptDraft && slot?.phase == SharedFilePhase.Pending -> reviewFocus.requestFocus()
                else -> dismissFocus.requestFocus()
            }
            restoreHostFocus = false
        }
    }
    val feedback = remember(ui, slot?.id, current) { SharedFileReviewFeedback() }
    var loading by remember(ui, slot?.id, current) { mutableStateOf(false) }
    var requestGeneration by remember { mutableStateOf(0L) }
    var sendPending by remember(ui, slot?.id, current) { mutableStateOf(false) }
    var previewIndex by remember(ui, slot?.id, current) { mutableIntStateOf(slot?.fileIndex ?: 0) }
    var details by remember(ui, slot?.id, current) { mutableStateOf<SharedFileDetails?>(null) }
    var detailsLoading by remember(ui, slot?.id, current) { mutableStateOf(false) }
    var detailsError by remember(ui, slot?.id, current) { mutableStateOf<String?>(null) }
    val metadataRequest = remember(ui, slot?.id, current) { arrayOfNulls<SharedFileMetadata.Request>(1) }
    val metadataActive = remember(ui, slot?.id, current) { java.util.concurrent.atomic.AtomicBoolean(true) }
    DisposableEffect(metadataActive) {
        onDispose { metadataActive.set(false); metadataRequest[0]?.cancel() }
    }
    fun preview(index: Int) {
        val claim = slot ?: return
        val bound = current ?: return
        if (detailsLoading || claim.invalidated || claim.phase != SharedFilePhase.Pending || !ui.pickedRouteCurrent(claim)) return
        if (index !in claim.fileIndex..claim.sources.lastIndex) return
        ui.notePreviewStarted(claim.id, claim.fileIndex)
        previewIndex = index
        val source = claim.sources[index]
        metadataRequest[0]?.cancel()
        details = null
        detailsError = null
        if (!ui.canRead(source.uri)) {
            detailsError = if (claim.pickedOrigin != null) "Access to this file expired. Choose the file again."
                else "Access to this file expired. Share it again."
            return
        }
        detailsLoading = true
        try {
            metadataRequest[0] = SharedFileMetadata.query(applicationContext.contentResolver, source.uri,
                canRead = { uri -> applicationContext.checkUriPermission(uri, Process.myPid(), Process.myUid(),
                    Intent.FLAG_GRANT_READ_URI_PERMISSION) == PackageManager.PERMISSION_GRANTED }) { result ->
                if (metadataActive.get()) {
                    detailsLoading = false
                    if (ui.previewIsCurrent(claim, bound, index, source)) {
                        result.onSuccess { details = it }.onFailure {
                            detailsError = if (claim.pickedOrigin != null) "File details are unavailable. Choose the file again."
                                else "File details are unavailable. You can share the file again."
                        }
                    }
                }
            }
        } catch (_: Exception) {
            detailsLoading = false
            detailsError = "File details are unavailable. Another file preview is still closing."
        }
    }
    fun openReview() {
        val claim = slot ?: return
        feedback.recipientsResolved = false
        open = true
        preview(claim.fileIndex)
    }
    val freshReviewId = ui.freshReviewId
    LaunchedEffect(freshReviewId, slot?.id) {
        if (freshReviewId != null && freshReviewId == slot?.id &&
            ui.takeFreshReview(freshReviewId, current, enabled && !open)) openReview()
    }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val foreground by lifecycle.currentStateFlow.collectAsState()
    val restoreRouteCurrent = slot?.let(ui::pickedRouteCurrent) == true
    LaunchedEffect(ui, open, slot?.id, slot?.fileIndex, current, enabled, foreground, restoreRouteCurrent) {
        val claim = slot ?: return@LaunchedEffect
        val bound = current ?: return@LaunchedEffect
        if (open && foreground == Lifecycle.State.RESUMED && restoreRouteCurrent && ui.takeRestoredPreview(claim, bound, enabled)) {
            preview(claim.fileIndex)
        }
    }
    val reviewOpen by rememberUpdatedState(open)
    val sendingNow by rememberUpdatedState(sendPending)
    val recipientRefresh = remember(ui, slot?.id, current, open, sendPending, requestGeneration, slot?.phase, slot?.invalidated) {
        val bound = current
        val claim = slot
        if (!open || sendPending || bound == null || claim == null || claim.invalidated ||
            claim.phase != SharedFilePhase.Pending) null else TransferRecipientRefresh(
            isCurrent = { attached && reviewOpen && !sendingNow && runtime.snapshot().let {
                it.transfer?.owner == bound && !it.retiring && !it.attaching
            } && ui.inbox.snapshot(ui.owner).slot?.let {
                it.id == claim.id && !it.invalidated && it.phase == SharedFilePhase.Pending
            } == true },
            fetch = { observed -> runtime.connectedRecipients(bound, observed) },
            post = { action -> handler.post { action() } },
            loading = { loading = it },
            result = feedback::recordRecipientResult,
        )
    }
    DisposableEffect(recipientRefresh) { onDispose { recipientRefresh?.close() } }
    LaunchedEffect(recipientRefresh, live.transfer?.recipientRevision) { recipientRefresh?.refresh() }
    fun refresh() {
        if (recipientRefresh == null || sendPending) return
        feedback.clearErrors()
        recipientRefresh.refresh()
    }
    if (slot == null && ui.notice == null && acknowledgement == null && !state.cleanupPending) return
    val previousBlock = slot?.previousTransferBlock(live.transfer)
    Column(Modifier.fillMaxWidth().heightIn(max = 168.dp).verticalScroll(rememberScrollState()).padding(horizontal = 16.dp, vertical = 8.dp)) {
        SharedFileCleanupNotice(state, ui::retryDestinationCleanup)
        if (slot != null || ui.notice != null || acknowledgement != null) Text(ui.notice ?: if (acknowledgement != null) "File submitted for transfer."
            else if (slot?.phase == SharedFilePhase.Dispatching) "Sending the shared file. See Send for its progress."
            else if (slot != null && slot.invalidated) "The account changed. Dismiss the remaining file selection."
            else if (slot != null && previousBlock != null) "${slot.sources.size - slot.fileIndex} unsent. $previousBlock"
            else if (keptDraft) "Draft kept. Connect a device or person, then choose Review file."
            else if (slot != null && slot.sources.size > 1) "Shared file ${slot.fileIndex + 1} of ${slot.sources.size} is ready to review."
            else "A shared file is ready to review.", style = MaterialTheme.typography.bodyMedium)
        if (slot != null || ui.notice != null || acknowledgement != null) FlowRow {
            if (acknowledgement != null) TextButton(onClick = {
                if (ui.requestSubmittedTransfer(acknowledgement)) onOpenSend()
            }) { Text("View transfer") }
            if (slot?.phase == SharedFilePhase.Pending) TextButton(modifier = Modifier.focusRequester(reviewFocus),
                onClick = ::openReview) { Text("Review file") }
            if (slot?.phase == SharedFilePhase.Dispatching || slot?.previousTransferId != null) {
                TextButton(modifier = Modifier.focusRequester(progressFocus), onClick = onOpenSend) { Text("View progress") }
            }
            if (slot?.phase != SharedFilePhase.Dispatching) TextButton(modifier = Modifier.focusRequester(dismissFocus), onClick = {
                if (acknowledgement != null) ui.dismissSubmittedTransfer(acknowledgement)
                else {
                    slot?.let { ui.inbox.cancel(ui.owner, it.id) }
                    ui.clearNotice()
                }
                open = false
            }) { Text("Dismiss") }
        }
    }
    if (!open || slot == null) return
    val routeCurrent = ui.pickedRouteCurrent(slot)
    val selectionRecovery = if (slot.pickedOrigin != null) "choose the files again" else "share the file again"
    val recipients = feedback.recipients
    val reviewRecipients = if (slot.pickedOrigin == null) recipients else recipients.filter { it == slot.recipient }
    val recipientListResolved = feedback.recipientsResolved && !loading && current != null && enabled && !slot.invalidated && routeCurrent
    val blocked = when {
        slot.phase == SharedFilePhase.Dispatching -> feedback.error
        slot.invalidated -> "The account changed. Dismiss this draft and $selectionRecovery."
        !routeCurrent -> "The original device selection changed. Dismiss these files and choose the device again."
        slot.pickedOrigin != null && recipientListResolved && reviewRecipients.isEmpty() ->
            "The selected recipient is unavailable. Refresh recipients or dismiss this selection."
        current == null || !enabled -> "Wait for the current account to be ready before sending."
        previewIndex == slot.fileIndex && !ui.canRead(checkNotNull(slot.source).uri) ->
            "Access to this file expired. Dismiss this draft and $selectionRecovery."
        else -> previousBlock
            ?: if (live.transfer?.canStartTransfer != true) "Finish the current transfer or its cleanup before sending this file."
            else feedback.error
    }
    SharedFileReviewDialog(
        recipients = reviewRecipients.map { recipient ->
            val name = deviceName(recipient)
            TransferRecipientLabel(recipient, accountName(recipient.accountId),
                if (slot.pickedOrigin != null) name else name.ifBlank { "Device ${recipient.deviceId.take(12)}" })
        },
        selected = slot.recipient,
        fixedRecipient = slot.pickedOrigin != null,
        fileProgress = if (slot.sources.size > 1) "File ${previewIndex + 1} of ${slot.sources.size}" else null,
        previewingLaterFile = previewIndex != slot.fileIndex,
        onPreviewPrevious = if (previewIndex > slot.fileIndex && !slot.invalidated && routeCurrent) ({ preview(previewIndex - 1) }) else null,
        onPreviewNext = if (previewIndex < slot.sources.lastIndex && !slot.invalidated && routeCurrent) ({ preview(previewIndex + 1) }) else null,
        details = details.takeIf { routeCurrent && !slot.invalidated },
        detailsLoading = detailsLoading && routeCurrent && !slot.invalidated,
        detailsError = detailsError.takeIf { routeCurrent && !slot.invalidated },
        loading = loading,
        recipientsResolved = recipientListResolved,
        error = blocked,
        sending = slot.phase == SharedFilePhase.Dispatching,
        onRefresh = ::refresh,
        onRefreshDetails = { preview(previewIndex) },
        onSelect = { recipient ->
            runCatching { ui.inbox.selectRecipient(ui.owner, slot.id, checkNotNull(current), recipient, feedback.recipients.toSet()) }
                .onFailure { feedback.actionError = "The account or recipient changed. Refresh the recipient list." }
        },
        onSend = send@{
            if (loading || !enabled || previewIndex != slot.fileIndex) return@send
            val bound = current ?: return@send
            val claimId = slot.id
            val generation = ++requestGeneration
            recipientRefresh?.close()
            sendPending = true
            loading = true
            feedback.clearErrors()
            ui.sendShared(claimId).whenComplete { _, failure -> handler.post {
                val remaining = ui.inbox.snapshot(ui.owner).slot
                // Successful submission removes its own claim; a replacement draft owns new UI state.
                if (!attached || generation != requestGeneration || runtime.snapshot().transfer?.owner != bound ||
                    (remaining != null && remaining.id != claimId)) return@post
                sendPending = false
                loading = false
                if (failure == null) open = false
                else feedback.actionError = "Send did not complete. Check the existing transfer before trying again."
            } }
        },
        onCancel = { if (ui.inbox.cancel(ui.owner, slot.id)) {
            recipientRefresh?.close()
            requestGeneration++
            metadataRequest[0]?.cancel()
            ui.report(if (slot.sources.size > 1) "Remaining shared files dismissed." else "Shared file dismissed.")
            open = false
            restoreHostFocus = true
        } },
        onCloseReview = { recipientRefresh?.close(); metadataRequest[0]?.cancel(); open = false; restoreHostFocus = true },
        onKeepDraft = if (recipientListResolved && recipients.isEmpty() && !sendPending &&
            slot.phase == SharedFilePhase.Pending && blocked == null && !slot.invalidated) ({
            recipientRefresh?.close()
            requestGeneration++
            metadataRequest[0]?.cancel()
            detailsLoading = false
            keptDraft = true
            open = false
            restoreHostFocus = true
        }) else null,
    )
}

/** Hint only. The exact selected account/device pair is kept independently of visible labels. */
internal fun sharedFileRecipientHints(
    recipient: TransferRecipient,
    matchingLabels: List<TransferRecipient>,
): Pair<String?, String?> {
    if (matchingLabels.size < 2) return null to null
    fun shortIdentity(identity: String, peers: List<String>): String {
        fun compact(value: String): String {
            val prefix = distinguishingTransferIdentityPrefix(value, peers.asSequence())
            return if (prefix.length <= 16) prefix else "${value.take(8)}…${value.takeLast(8)}"
        }
        val hint = compact(identity)
        val collisions = peers.distinct().filter { compact(it) == hint }.sorted()
        return if (collisions.size < 2) hint else "$hint (${collisions.indexOf(identity) + 1})"
    }
    val device = recipient.deviceId
    val deviceHint = "Device ${shortIdentity(device, matchingLabels.map { it.deviceId })}"
    val matchingDevice = matchingLabels.filter { it.deviceId == device }
    val accountHint = if (matchingDevice.size < 2) null else "Account ${shortIdentity(
        recipient.accountId, matchingDevice.map { it.accountId })}"
    return deviceHint to accountHint
}

/** Pure presentation: selection and Send are distinct user actions. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun SharedFileReviewDialog(
    recipients: List<TransferRecipientLabel>,
    selected: TransferRecipient?,
    details: SharedFileDetails?,
    detailsLoading: Boolean,
    detailsError: String?,
    loading: Boolean,
    recipientsResolved: Boolean,
    error: String?,
    sending: Boolean,
    onRefresh: () -> Unit,
    onRefreshDetails: () -> Unit,
    onSelect: (TransferRecipient) -> Unit,
    onSend: () -> Unit,
    onCancel: () -> Unit,
    onCloseReview: () -> Unit,
    fileProgress: String? = null,
    previewingLaterFile: Boolean = false,
    onPreviewPrevious: (() -> Unit)? = null,
    onPreviewNext: (() -> Unit)? = null,
    onKeepDraft: (() -> Unit)? = null,
    fixedRecipient: Boolean = false,
) {
    val cancelFocus = remember { FocusRequester() }
    Dialog(onDismissRequest = { if (sending) onCloseReview() else (onKeepDraft ?: onCancel)() }) {
        val windowInfo = LocalWindowInfo.current
        var cancelPlaced by remember { mutableStateOf(false) }
        var initialFocusAttempted by remember { mutableStateOf(false) }
        // Dialog composition precedes window admission; later window returns keep the user's focus.
        LaunchedEffect(windowInfo.isWindowFocused, cancelPlaced) {
            if (windowInfo.isWindowFocused && cancelPlaced && !initialFocusAttempted) {
                initialFocusAttempted = true
                cancelFocus.requestFocus()
            }
        }
        Surface(shape = MaterialTheme.shapes.extraLarge, tonalElevation = 6.dp) {
            Column(Modifier.fillMaxWidth().heightIn(max = 600.dp).padding(20.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("Send file", style = MaterialTheme.typography.headlineSmall)
                Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState()).selectableGroup(),
                    verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    fileProgress?.let { Text(it, style = MaterialTheme.typography.labelMedium) }
                    if (detailsLoading) {
                        LinearProgressIndicator(Modifier.fillMaxWidth())
                        Text("Reading file details…")
                    } else {
                        Text(details?.displayName ?: "Filename unavailable", style = MaterialTheme.typography.titleMedium)
                        details?.sizeBytes?.let { Text(formatTransferBytes(it), style = MaterialTheme.typography.bodySmall) }
                        detailsError?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                        if (details == null || detailsError != null) TextButton(onClick = onRefreshDetails, enabled = !sending) {
                            Text("Read file details")
                        }
                    }
                    if (fileProgress != null) FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        TextButton(enabled = onPreviewPrevious != null && !sending && !detailsLoading,
                            onClick = { onPreviewPrevious?.invoke() }) { Text("Previous file") }
                        TextButton(enabled = onPreviewNext != null && !sending && !detailsLoading,
                            onClick = { onPreviewNext?.invoke() }) { Text("Next file") }
                    }
                    if (previewingLaterFile) Text("Preview only. Return to the first unsent file to send it.")
                    else if (!fixedRecipient && recipients.isNotEmpty() && error == null) {
                        Text("Choose a recipient, then press Send.")
                    }
                    if (sending && loading) {
                        LinearProgressIndicator(Modifier.fillMaxWidth())
                        Text("Starting file transfer…")
                    } else if (sending) {
                        Text("Check the transfer status in Files.")
                    } else if (loading) {
                        LinearProgressIndicator(Modifier.fillMaxWidth())
                        Text("Loading recipients…")
                    }
                    error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                    if (!fixedRecipient && !loading && !sending && recipientsResolved && error == null && recipients.isEmpty()) {
                        if (onKeepDraft != null) {
                            Text("No recipients yet. Connect a device or person.")
                        } else Text("No recipients are available. Connect a device or person, then refresh.")
                    }
                    TextButton(onClick = onRefresh, enabled = !loading && !sending) { Text("Refresh recipients") }
                    if (fixedRecipient) {
                        recipients.singleOrNull { it.recipient == selected }?.let { item ->
                            val recipient = item.recipient
                            val deviceId = "Device ${recipient.deviceId.take(12)}"
                            val deviceName = item.deviceName.trim().takeUnless {
                                it.isBlank() || it.replace("\u200B", "") == recipient.deviceId ||
                                    it == "Connected device" || it == "Unnamed device"
                            }
                            val accountName = item.accountName.trim().takeUnless {
                                it.isBlank() || it.replace("\u200B", "") == recipient.accountId || it == "Connected account"
                            }
                            Column(Modifier.fillMaxWidth()) {
                                Text("To", style = MaterialTheme.typography.labelMedium)
                                Text(deviceName?.let { "$it · $deviceId" } ?: deviceId,
                                    style = MaterialTheme.typography.titleSmall)
                                val accountLabel = if (accountName == "Your account") accountName
                                    else "Account · ${accountName ?: recipient.accountId.take(12)}"
                                Text(accountLabel, style = MaterialTheme.typography.bodySmall)
                                TransferIdentityDetails(recipient)
                            }
                        }
                    } else {
                        val selectionEnabled = !sending && error == null
                        val byLabel = recipients.groupBy { it.deviceName.trim() to it.accountName.trim() }
                        recipients.forEach { item ->
                            key(item.recipient) {
                                val matches = byLabel.getValue(item.deviceName.trim() to item.accountName.trim())
                                val (deviceLabel, accountLabel) = sharedFileRecipientHints(item.recipient, matches.map { it.recipient })
                                Column(Modifier.fillMaxWidth()) {
                                    Row(Modifier.fillMaxWidth().selectable(selected == item.recipient, enabled = selectionEnabled,
                                        role = Role.RadioButton, onClick = { onSelect(item.recipient) }).padding(vertical = 8.dp)) {
                                        RadioButton(selected == item.recipient, onClick = null, enabled = selectionEnabled)
                                        Column(Modifier.weight(1f).padding(start = 8.dp)) {
                                            Text(item.deviceName, style = MaterialTheme.typography.titleSmall)
                                            Text(item.accountName, style = MaterialTheme.typography.bodySmall)
                                            if (deviceLabel != null) Text(deviceLabel, style = MaterialTheme.typography.bodySmall)
                                            if (accountLabel != null) Text(accountLabel, style = MaterialTheme.typography.bodySmall)
                                        }
                                    }
                                    if (deviceLabel != null && selected == item.recipient) TransferIdentityDetails(item.recipient)
                                }
                            }
                        }
                    }
                }
                FlowRow(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(modifier = Modifier.focusRequester(cancelFocus).onPlaced {
                        cancelPlaced = it.isAttached && it.size.width > 0 && it.size.height > 0
                    }, onClick = if (sending) onCloseReview else onKeepDraft ?: onCancel) {
                        Text(when {
                            sending -> "Close review"
                            onKeepDraft != null -> "Keep draft"
                            else -> "Cancel"
                        })
                    }
                    if (onKeepDraft != null) TextButton(onClick = onCancel) { Text("Discard") }
                    Button(onClick = onSend, enabled = !previewingLaterFile && !sending && !loading && !detailsLoading && error == null && selected != null &&
                        recipients.any { it.recipient == selected }) { Text(if (sending) "Sending…" else "Send") }
                }
            }
        }
    }
}
