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
import android.view.View
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.RadioButton
import kotlin.properties.Delegates
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import androidx.core.view.ViewCompat
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import org.json.JSONObject
import smallthingz.ui.MotionDurationScale
import smallthingz.ui.components.NativeForeground
import smallthingz.ui.components.NativeIndeterminateLinearProgress
import smallthingz.ui.runtime.MonotonicFrameClock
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
    private val observers = mutableSetOf<() -> Unit>()
    private fun <T> observed(initial: T) = Delegates.observable(initial) { _, before, after ->
        if (before != after) observers.toList().forEach { it() }
    }

    fun observePresentation(listener: () -> Unit): AutoCloseable {
        val active = java.util.concurrent.atomic.AtomicBoolean(true)
        val notify = Runnable { if (active.get() && !destroyed) listener() }
        val callback = { main.post(notify); Unit }
        observers.add(callback)
        val subscription = inbox.subscribe(owner) { callback() }
        return AutoCloseable {
            active.set(false)
            observers.remove(callback)
            subscription.close()
            main.removeCallbacks(notify)
        }
    }
    private var routeValidator by observed<RouteValidator?>(null)
    private var routedClaim: Pair<String, Any>? = null
    var notice by observed(initialNotice)
        private set
    var submittedTransfer by observed<SubmittedSharedTransfer?>(null)
        private set
    var requestedSubmittedTransfer by observed<SubmittedSharedTransfer?>(null)
        private set
    private var previewedFile: Pair<String, Int>? = null
    private var reviewOnResume: String? = null
    var freshReviewId by observed<String?>(null)
        private set
    private val reviewLifecycle = object : DefaultLifecycleObserver {
        override fun onResume(owner: LifecycleOwner) { publishFreshReview() }
        override fun onPause(owner: LifecycleOwner) { clearFreshReview() }
        override fun onStop(owner: LifecycleOwner) { clearFreshReview() }
    }

    // Registering an original picker can synchronously deliver its restored result.
    private val pickers = SharedFilePickers(activity, owner, ::sourceResult, ::destinationResult)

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
            clearFreshReview()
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
    var recipientsResolved = false
    var recipients = emptyList<TransferRecipient>()
        private set
    var actionError: String? = null
    private var lookupError: String? = null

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

internal class NativeSharedFileReviewHost(
    private val ui: CenteralNativeUi,
    private val shared: SharedFileActivity,
    savedState: Bundle? = null,
) : AutoCloseable {
    private val activity = ui.activity
    private val applicationContext = activity.applicationContext
    private val runtime = FileTransferRuntime.get(applicationContext)
    private val handler = Handler(Looper.getMainLooper())
    private val cleanupNotice = NativeSharedFileCleanupNotice(ui)
    private val banner = ReviewRows(ui)
    val view: View = object : ScrollView(activity) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            val limit = (168 * resources.displayMetrics.density).toInt()
            super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(
                if (MeasureSpec.getMode(heightMeasureSpec) == MeasureSpec.UNSPECIFIED) limit
                else minOf(limit, MeasureSpec.getSize(heightMeasureSpec)), MeasureSpec.AT_MOST))
        }
        override fun onWindowFocusChanged(hasWindowFocus: Boolean) {
            super.onWindowFocusChanged(hasWindowFocus)
            if (hasWindowFocus) invalidateReview()
        }
        override fun onAttachedToWindow() { super.onAttachedToWindow(); invalidateReview() }
    }.apply { addView(ui.column(cleanupNotice.view, banner.layout, gapDp = 0)); visibility = View.GONE }
    private var accountId: String? = null
    private var accountGeneration = 0L
    private var configured = false
    private var enabled = false
    private var accountName: (String) -> String = { it }
    private var deviceName: (TransferRecipient) -> String = { it.deviceId }
    private var onOpenSend: () -> Unit = {}
    private var attached = true
    private var open = false
    private var keptDraft = false
    private var restoreHostFocus = false
    private var claimId: String? = null
    private var boundOwner: TransferOwner? = null
    private var feedback = SharedFileReviewFeedback()
    private var loading = false
    private var sendPending = false
    private var requestGeneration = 0L
    private var previewIndex = 0
    private var details: SharedFileDetails? = null
    private var detailsLoading = false
    private var detailsError: String? = null
    private var metadataRequest: SharedFileMetadata.Request? = null
    private var metadataGeneration = 0L
    private var recipientRefresh: TransferRecipientRefresh? = null
    private var revision: Long? = null
    private var dialog: NativeSharedFileReviewDialog? = null
    private val stateKey = "shared-file-review-" + shared.owner.token
    private var restored = savedState?.getBundle(stateKey)
    private var visible = false
    private val redraw = Runnable { if (attached && configured) render() }
    private fun invalidateReview() {
        handler.removeCallbacks(redraw)
        handler.post(redraw)
    }
    private val paletteSub = ui.observePalette(::invalidateReview)
    private val activitySub = shared.observePresentation(::invalidateReview)
    private val runtimeSub = runtime.subscribe { invalidateReview() }
    private val lifecycleObserver = object : DefaultLifecycleObserver {
        override fun onResume(owner: LifecycleOwner) = invalidateReview()
        override fun onDestroy(owner: LifecycleOwner) = close()
    }
    init {
        activity.lifecycle.addObserver(lifecycleObserver)
    }
    fun save(state: Bundle) {
        state.putBundle(stateKey, restored ?: Bundle().apply {
            putString("claim", claimId)
            putString("account", accountId)
            putLong("generation", accountGeneration)
            putString("provider", boundOwner?.providerGeneration)
            putBoolean("open", open)
            putBoolean("kept", keptDraft)
        })
    }

    fun onBack(): Boolean = dialog?.back() ?: false

    fun bind(visible: Boolean, accountId: String?, accountGeneration: Long, enabled: Boolean,
        accountName: (String) -> String, deviceName: (TransferRecipient) -> String, onOpenSend: () -> Unit) {
        if (this.accountId != null && (this.accountId != accountId || this.accountGeneration != accountGeneration)) {
            claimId = null
            open = false
            keptDraft = false
            restoreHostFocus = false
            dialog?.close()
            dialog = null
        }
        this.visible = visible
        this.accountId = accountId
        this.accountGeneration = accountGeneration
        this.enabled = enabled
        this.accountName = accountName
        this.deviceName = deviceName
        this.onOpenSend = onOpenSend
        configured = true
        render()
    }
    private fun stopReads() {
        metadataGeneration++
        metadataRequest?.cancel()
        metadataRequest = null
        detailsLoading = false
        recipientRefresh?.close()
        recipientRefresh = null
        revision = null
        loading = sendPending
    }
    override fun close() {
        if (!attached) return
        attached = false
        stopReads()
        dialog?.close()
        dialog = null
        paletteSub.close()
        activitySub.close()
        runtimeSub.close()
        activity.lifecycle.removeObserver(lifecycleObserver)
        ui.release(view)
        handler.removeCallbacks(redraw)
    }
    private fun render() {
        if (!attached) return
        if (!visible) {
            open = false
            stopReads()
            dialog?.close()
            dialog = null
            view.visibility = View.GONE
            shared.clearFreshReview()
            return
        }
        val live = runtime.snapshot()
        val current = live.transfer?.owner?.takeIf {
            it.accountId == accountId && it.accountGeneration == accountGeneration && !live.retiring && !live.attaching
        }
        if (accountId != null) shared.inbox.observeTransferOwner(live.transfer?.owner.takeUnless { live.retiring || live.attaching })
        val state = shared.inbox.snapshot(shared.owner)
        val slot = state.slot?.takeIf { it.kind == SharedFileKind.Share }
        if (claimId != slot?.id || boundOwner != current || accountId == null && open) {
            stopReads()
            requestGeneration++
            sendPending = false
            loading = false
            feedback = SharedFileReviewFeedback()
            details = null
            detailsError = null
            previewIndex = slot?.fileIndex ?: 0
            if (claimId != slot?.id || accountId == null) {
                open = false
                keptDraft = false
                dialog?.close()
                dialog = null
            }
            claimId = slot?.id
            boundOwner = current
        }
        restored?.let { saved ->
            val original = slot?.originalOwner
            // Older saved states can only be attributed when the original claim pins its owner.
            val account = saved.getString("account") ?: original?.accountId
            val generation = if (saved.containsKey("generation")) saved.getLong("generation") else original?.accountGeneration
            val provider = saved.getString("provider") ?: original?.providerGeneration
            when {
                slot == null || slot.id != saved.getString("claim") || slot.invalidated ||
                    !state.attached || state.finishing -> restored = null
                accountId == null -> Unit // Dashboard identity is still loading. save() carries this same bundle forward.
                accountId != account || accountGeneration != generation ||
                    (original != null && (original.accountId != account || original.accountGeneration != generation)) ||
                    (provider != null && (live.retiring || (current != null && current.providerGeneration != provider))) -> restored = null
                provider != null && current == null -> Unit
                else -> {
                    open = saved.getBoolean("open")
                    keptDraft = saved.getBoolean("kept")
                    restored = null
                }
            }
        }
        val acknowledgement = shared.submittedTransfer?.takeIf { slot == null && shared.notice == null && it.owner == current }
        fun preview(index: Int) {
            val claim = slot ?: return
            val bound = current ?: return
            if (detailsLoading || claim.invalidated || claim.phase != SharedFilePhase.Pending || !shared.pickedRouteCurrent(claim)) return
            if (index !in claim.fileIndex..claim.sources.lastIndex) return
            shared.notePreviewStarted(claim.id, claim.fileIndex)
            previewIndex = index
            val source = claim.sources[index]
            val ticket = ++metadataGeneration
            metadataRequest?.cancel()
            details = null
            detailsError = null
            if (!shared.canRead(source.uri)) {
                detailsError = if (claim.pickedOrigin != null) "Access to this file expired. Choose the file again."
                    else "Access to this file expired. Share it again."
                return
            }
            detailsLoading = true
            try {
                metadataRequest = SharedFileMetadata.query(applicationContext.contentResolver, source.uri,
                    canRead = { uri -> applicationContext.checkUriPermission(uri, Process.myPid(), Process.myUid(),
                        Intent.FLAG_GRANT_READ_URI_PERMISSION) == PackageManager.PERMISSION_GRANTED }) { result ->
                    if (attached && ticket == metadataGeneration) {
                        detailsLoading = false
                        invalidateReview()
                        if (shared.previewIsCurrent(claim, bound, index, source)) {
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
        if (slot != null && accountId != null && shared.takeFreshReview(slot.id, current, enabled && !open)) openReview()
        if (open && current != null && slot != null && shared.takeRestoredPreview(slot, current, enabled)) preview(slot.fileIndex)
        if (!open || sendPending || current == null || slot == null || slot.invalidated || slot.phase != SharedFilePhase.Pending) {
            recipientRefresh?.close()
            recipientRefresh = null
            revision = null
        } else {
            val bound = current
            val claim = slot
            val initial = recipientRefresh == null
            if (initial) recipientRefresh = TransferRecipientRefresh(
                isCurrent = { attached && open && !sendPending && runtime.snapshot().let {
                    it.transfer?.owner == bound && !it.retiring && !it.attaching
                } && shared.inbox.snapshot(shared.owner).slot?.let {
                    it.id == claim.id && !it.invalidated && it.phase == SharedFilePhase.Pending
                } == true },
                fetch = { observed -> runtime.connectedRecipients(bound, observed) },
                post = { action -> handler.post { action() } },
                loading = { loading = it; invalidateReview() },
                result = { found, failure -> feedback.recordRecipientResult(found, failure); invalidateReview() },
            )
            if (initial || revision != live.transfer?.recipientRevision) {
                revision = live.transfer?.recipientRevision
                recipientRefresh?.refresh()
            }
        }
        banner.begin()
        cleanupNotice.bind(state, shared::retryDestinationCleanup)
        val previousBlock = slot?.previousTransferBlock(live.transfer)
        if (accountId == null) {
            shared.clearFreshReview()
            if (slot != null || shared.notice != null) {
                banner.text("notice", shared.notice ?: if ((slot?.sources?.size ?: 0) > 1)
                    "Shared files are waiting. Sign in to review them and choose a recipient."
                    else "A file is waiting. Sign in to review it and choose a recipient.")
                banner.action("Dismiss") { slot?.let { shared.inbox.cancel(shared.owner, it.id) }; shared.clearNotice() }
            }
        } else if (slot != null || acknowledgement != null || shared.notice != null) {
            banner.text("notice", shared.notice ?: if (acknowledgement != null) "File submitted for transfer."
            else if (slot?.phase == SharedFilePhase.Dispatching) "Sending the shared file. See Send for its progress."
            else if (slot != null && slot.invalidated) "The account changed. Dismiss the remaining file selection."
            else if (slot != null && previousBlock != null) "${slot.sources.size - slot.fileIndex} unsent. $previousBlock"
            else if (keptDraft) "Draft kept. Connect a device or person, then choose Review file."
            else if (slot != null && slot.sources.size > 1) "Shared file ${slot.fileIndex + 1} of ${slot.sources.size} is ready to review."
            else "A shared file is ready to review.")
            if (acknowledgement != null) banner.action("View transfer") {
                if (shared.requestSubmittedTransfer(acknowledgement)) onOpenSend()
            }
            if (slot?.phase == SharedFilePhase.Pending) banner.action("Review file") { openReview(); render() }
            if (slot?.phase == SharedFilePhase.Dispatching || slot?.previousTransferId != null)
                banner.action("View progress", click = onOpenSend)
            if (slot?.phase != SharedFilePhase.Dispatching) banner.action("Dismiss") {
                if (acknowledgement != null) shared.dismissSubmittedTransfer(acknowledgement)
                else { slot?.let { shared.inbox.cancel(shared.owner, it.id) }; shared.clearNotice() }
                open = false
                render()
            }
        }
        banner.end()
        view.visibility = if (!state.cleanupPending && banner.layout.childCount == 0) View.GONE else View.VISIBLE
        if (!open || slot == null) {
            dialog?.close()
            dialog = null
            if (restoreHostFocus && view.hasWindowFocus()) {
                val target = when {
                    slot?.phase == SharedFilePhase.Dispatching -> "View progress"
                    keptDraft && slot?.phase == SharedFilePhase.Pending -> "Review file"
                    else -> "Dismiss"
                }
                if (banner.focus(target)) restoreHostFocus = false
            }
            return
        }
        if (!view.isAttachedToWindow) return
        val window = dialog ?: NativeSharedFileReviewDialog(ui, view, ::invalidateReview).also { dialog = it }
        val routeCurrent = shared.pickedRouteCurrent(slot)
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
            previewIndex == slot.fileIndex && !shared.canRead(checkNotNull(slot.source).uri) ->
                "Access to this file expired. Dismiss this draft and $selectionRecovery."
            else -> previousBlock
                ?: if (live.transfer?.canStartTransfer != true) "Finish the current transfer or its cleanup before sending this file."
                else feedback.error
        }
        window.bind(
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
            onRefresh = { feedback.clearErrors(); recipientRefresh?.refresh() },
            onRefreshDetails = { preview(previewIndex) },
            onSelect = { recipient ->
                runCatching { shared.inbox.selectRecipient(shared.owner, slot.id, checkNotNull(current), recipient, feedback.recipients.toSet()) }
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
                shared.sendShared(claimId).whenComplete { _, failure -> handler.post {
                    if (!attached || generation != requestGeneration) return@post
                    val remaining = shared.inbox.snapshot(shared.owner).slot
                    // Successful submission removes its own claim; a replacement draft owns new UI state.
                    if (runtime.snapshot().transfer?.owner != bound ||
                        (remaining != null && remaining.id != claimId)) return@post
                    sendPending = false
                    loading = false
                    invalidateReview()
                    if (failure == null) open = false
                    else feedback.actionError = "Send did not complete. Check the existing transfer before trying again."
                } }
            },
            onCancel = { if (shared.inbox.cancel(shared.owner, slot.id)) {
                recipientRefresh?.close()
                requestGeneration++
                stopReads()
                shared.report(if (slot.sources.size > 1) "Remaining shared files dismissed." else "Shared file dismissed.")
                open = false
                restoreHostFocus = true
            } },
            onCloseReview = { recipientRefresh?.close(); stopReads(); open = false; restoreHostFocus = true },
            onKeepDraft = if (recipientListResolved && recipients.isEmpty() && !sendPending &&
                slot.phase == SharedFilePhase.Pending && blocked == null && !slot.invalidated) ({
                recipientRefresh?.close()
                requestGeneration++
                stopReads()
                detailsLoading = false
                keptDraft = true
                open = false
                restoreHostFocus = true
            }) else null,
        )
    }
}

internal class NativeSharedFileReviewDialog(
    private val ui: CenteralNativeUi,
    anchor: View,
    private val changed: () -> Unit,
) {
    private lateinit var bodyRows: ReviewRows
    private lateinit var actionRows: ReviewRows
    private var dismissAction: () -> Unit = {}
    private var expanded: TransferRecipient? = null
    private var initialFocus = true
    private val sheet = ui.dialog("Send file", onDismiss = { dismissAction(); changed() }, anchor = anchor) {
        bodyRows = ReviewRows(ui, body)
        actionRows = ReviewRows(ui, actions)
        actions.viewTreeObserver.addOnWindowFocusChangeListener { focused ->
            if (focused && initialFocus && actionRows.focus("cancel")) initialFocus = false
        }
    }
    fun back(): Boolean { sheet.requestDismiss(); return true }
    fun close() = sheet.close()
    fun bind(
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
        val body = bodyRows
        body.begin()
        fileProgress?.let { body.text("progress", it) }
        if (detailsLoading) {
            body.progress("reading-progress")
            body.text("reading", "Reading file details…")
        } else {
            body.text("filename", details?.displayName ?: "Filename unavailable")
            details?.sizeBytes?.let { body.text("size", formatTransferBytes(it)) }
            detailsError?.let { body.text("details-error", it, CenteralTextTone.ERROR) }
            if (details == null || detailsError != null)
                body.action("Read file details", !sending) { onRefreshDetails(); changed() }
        }
        if (fileProgress != null) {
            body.action("Previous file", onPreviewPrevious != null && !sending && !detailsLoading) {
                onPreviewPrevious?.invoke(); changed()
            }
            body.action("Next file", onPreviewNext != null && !sending && !detailsLoading) {
                onPreviewNext?.invoke(); changed()
            }
        }
        if (previewingLaterFile) body.text("instruction", "Preview only. Return to the first unsent file to send it.")
        else if (!fixedRecipient && recipients.isNotEmpty() && error == null)
            body.text("instruction", "Choose a recipient, then press Send.")
        if (loading) body.progress("operation-progress")
        if (sending || loading) body.text("operation", when {
            sending && loading -> "Starting file transfer…"
            sending -> "Check the transfer status in Files."
            else -> "Loading recipients…"
        })
        error?.let { body.text("error", it, CenteralTextTone.ERROR) }
        if (!fixedRecipient && !loading && !sending && recipientsResolved && error == null && recipients.isEmpty())
            body.text("empty", if (onKeepDraft != null) "No recipients yet. Connect a device or person."
                else "No recipients are available. Connect a device or person, then refresh.")
        body.action("Refresh recipients", !loading && !sending) { onRefresh(); changed() }
        val byLabel = recipients.groupBy { it.deviceName.trim() to it.accountName.trim() }
        var identity: TransferRecipient? = null
        for (item in recipients) {
            val recipient = item.recipient
            if (fixedRecipient) {
                if (recipient != selected) continue
                val deviceId = "Device ${recipient.deviceId.take(12)}"
                val device = item.deviceName.trim().takeUnless {
                    it.isBlank() || it.replace("\u200B", "") == recipient.deviceId ||
                        it == "Connected device" || it == "Unnamed device"
                }
                val account = item.accountName.trim().takeUnless {
                    it.isBlank() || it.replace("\u200B", "") == recipient.accountId || it == "Connected account"
                }
                body.text("to", "To")
                body.text("device", device?.let { "$it · $deviceId" } ?: deviceId)
                body.text("account", if (account == "Your account") account else "Account · ${account ?: recipient.accountId.take(12)}")
                identity = recipient
            } else {
                val matches = byLabel.getValue(item.deviceName.trim() to item.accountName.trim())
                val (deviceHint, accountHint) = sharedFileRecipientHints(recipient, matches.map { it.recipient })
                val label = listOfNotNull(item.deviceName, item.accountName, deviceHint, accountHint).joinToString("\n")
                body.radio(recipient, label, selected == recipient, !sending && error == null) {
                    onSelect(recipient); changed()
                }
                if (deviceHint != null && selected == recipient) identity = recipient
            }
            if (identity == recipient) {
                val showing = expanded == recipient
                body.action(if (showing) "Hide identity" else "Identity details", key = "identity") {
                    expanded = if (showing) null else recipient
                    changed()
                }
                if (showing) body.text("ids", "Account\n${recipient.accountId}\nDevice\n${recipient.deviceId}")
            }
        }
        if (expanded != identity) expanded = null
        body.end()
        dismissAction = if (sending) onCloseReview else onKeepDraft ?: onCancel
        actionRows.begin()
        actionRows.action(if (sending) "Close review" else if (onKeepDraft != null) "Keep draft" else "Cancel",
            key = "cancel", tier = CenteralButtonTier.OUTLINED) { dismissAction(); changed() }
        if (onKeepDraft != null) actionRows.action("Discard") { onCancel(); changed() }
        actionRows.action(if (sending) "Sending…" else "Send", !previewingLaterFile && !sending && !loading &&
            !detailsLoading && error == null && selected != null && recipients.any { it.recipient == selected },
            key = "send", tier = CenteralButtonTier.FILLED) { onSend(); changed() }
        actionRows.end()
        if (initialFocus && actionRows.layout.hasWindowFocus() && actionRows.focus("cancel")) initialFocus = false
    }
}

internal class NativeSharedFileCleanupNotice(ui: CenteralNativeUi) {
    private val rows = ReviewRows(ui)
    val view: View get() = rows.layout

    fun bind(state: SharedFileSnapshot, retry: () -> Boolean) {
        rows.begin()
        if (state.cleanupPending) {
            rows.text("cleanup", if (state.cleanupRunning) "Finishing file selection cleanup…" else "File selection cleanup needs attention.")
            if (state.canRetryCleanup) rows.action("Retry file selection cleanup") { retry() }
            else if (!state.cleanupRunning) rows.text("cleanup-help", "The earlier cleanup could not be confirmed. Finish the existing transfer cleanup before choosing another file.")
        }
        rows.end()
        view.visibility = if (state.cleanupPending) View.VISIBLE else View.GONE
    }
}

/** Retain controls by action or recipient identity across inbox, metadata and runtime callbacks. */
private class ReviewRows(private val ui: CenteralNativeUi, val layout: LinearLayout = ui.column()) {
    private val views = mutableMapOf<Any, View>()
    private val used = mutableSetOf<Any>()
    fun begin() = used.clear()
    private fun <T : View> row(key: Any, create: () -> T): T {
        used.add(key)
        @Suppress("UNCHECKED_CAST")
        val view = views.getOrPut(key, create) as T
        return view
    }
    fun end() {
        for (key in views.keys - used) {
            val view = views.remove(key) ?: continue
            layout.removeView(view)
            ui.release(view)
        }
        used.forEachIndexed { index, key ->
            val view = views.getValue(key)
            if (layout.getChildAt(index) !== view) {
                layout.removeView(view)
                layout.addView(view, index)
            }
        }
    }
    fun progress(key: String) {
        val environment = ui.environment
        val palette = environment.palette
        val density = environment.textDensity.density
        val bar = row(key) {
            val scope = ui.scope
            val frames = requireNotNull(scope.coroutineContext[MonotonicFrameClock])
            val duration = requireNotNull(scope.coroutineContext[MotionDurationScale])
            NativeIndeterminateLinearProgress(layout.context, palette.primary, palette.secondaryContainer,
                density, frames, scope, { duration.scaleFactor }).apply {
                layoutParams = LinearLayout.LayoutParams(LinearLayout.LayoutParams.MATCH_PARENT, LinearLayout.LayoutParams.WRAP_CONTENT)
                ViewCompat.setScreenReaderFocusable(this, false)
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            }
        }
        NativeForeground.bindProgress(bar, palette.pageControls)
        bar.bindColors(palette.primary, palette.secondaryContainer, density)
    }
    fun text(key: String, label: String, tone: CenteralTextTone = CenteralTextTone.DEFAULT) {
        row(key) { ui.text(label, tone = tone) }.setText(label)
    }
    fun action(label: String, enabled: Boolean = true, key: String = label,
        tier: CenteralButtonTier = CenteralButtonTier.TEXT, click: () -> Unit) {
        val button = row(key) { ui.button(label, enabled, tier, click) }
        ui.bindButton(button, label, enabled, click)
    }
    fun radio(key: TransferRecipient, label: String, checked: Boolean, enabled: Boolean, click: () -> Unit) {
        row(key) { RadioButton(layout.context) }.apply {
            text = label
            setTextColor(if (enabled) ui.environment.palette.onSurface else ui.environment.palette.muted)
            buttonTintList = android.content.res.ColorStateList.valueOf(
                if (enabled && checked) ui.environment.palette.primary else ui.environment.palette.muted)
            isChecked = checked
            isEnabled = enabled
            setOnClickListener { click() }
        }
    }
    fun focus(key: String) = views[key]?.requestFocus() == true
}
