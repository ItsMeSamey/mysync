package com.smallthingz.centeral

import android.graphics.Typeface
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ProgressBar
import androidx.annotation.MainThread
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import com.smallthingz.centeral.desktop.DesktopChoiceRow
import com.smallthingz.centeral.desktop.DesktopRoute
import com.smallthingz.centeral.desktop.DesktopStreamOwner
import com.smallthingz.centeral.desktop.DesktopViewerController
import com.smallthingz.centeral.desktop.DesktopViewerPhase
import com.smallthingz.centeral.desktop.DesktopViewerRequest
import com.smallthingz.centeral.desktop.DesktopWorkspace
import com.smallthingz.centeral.desktop.NativeDesktopViewerController
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.yield
import kotlinx.coroutines.withContext
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.text.NativeTypographyRole
import kotlin.math.roundToInt
import kotlin.properties.ReadWriteProperty
import kotlin.reflect.KProperty
import java.util.UUID
import java.util.IdentityHashMap

internal data class RemoteDesktopTarget(
    val accountId: String,
    val displayName: String,
    val deviceId: String? = null,
)

internal data class DesktopCleanupState(
    val pending: Int = 0,
    val failed: Int = 0,
    val error: String? = null,
    val completionError: String? = null,
)

internal sealed interface DesktopCloseState {
    data object Closing : DesktopCloseState
    data class Closed(val failure: String?) : DesktopCloseState
    data class Failed(val message: String) : DesktopCloseState
}

internal class DesktopCloseTicket {
    val state = MutableStateFlow<DesktopCloseState>(DesktopCloseState.Closing)
}

/**
 * Closing work outlives a cleared Activity ViewModel. A failed join keeps its exact
 * controller here until an explicit retry closes it; a new session cannot pass it.
 */
internal class DesktopSessionClosureOwner(
    private val scope: CoroutineScope,
    private val joinDispatcher: CoroutineDispatcher = Dispatchers.IO,
) {
    private class Entry(
        val controller: DesktopViewerController,
        val ticket: DesktopCloseTicket,
        var job: Job? = null,
    )

    private val entries = IdentityHashMap<DesktopViewerController, Entry>()
    private var completionError: String? = null
    private val mutableState = MutableStateFlow(DesktopCleanupState())
    val state = mutableState.asStateFlow()

    @MainThread
    fun request(controller: DesktopViewerController): DesktopCloseTicket {
        entries[controller]?.let { return it.ticket }
        val entry = Entry(controller, DesktopCloseTicket())
        entries[controller] = entry
        controller.updateContext(null, visible = false, controlGranted = false)
        controller.stop(controller.owner)
        launchJoin(entry)
        return entry.ticket
    }

    @MainThread
    fun retryFailed() {
        entries.values.filter { it.job == null && it.ticket.state.value is DesktopCloseState.Failed }
            .toList().forEach(::launchJoin)
    }

    @MainThread
    fun dismissCompletionError() {
        completionError = null
        publish()
    }

    private fun publish() {
        val failures = entries.values.mapNotNull { it.ticket.state.value as? DesktopCloseState.Failed }
        mutableState.value = DesktopCleanupState(
            entries.size, failures.size, failures.firstOrNull()?.message, completionError,
        )
    }

    private fun launchJoin(entry: Entry) {
        if (entry.job != null) return
        entry.ticket.state.value = DesktopCloseState.Closing
        publish()
        entry.job = scope.launch(start = CoroutineStart.LAZY) {
            val result = withContext(joinDispatcher) {
                runCatching { entry.controller.awaitStopped(timeoutMillis = 10_000) }
            }
            val joined = result.getOrNull()
            entry.job = null
            if (joined?.nativeJoined == true && joined.decoderJoined && joined.workerJoined) {
                joined.failure?.let { completionError = it }
                entry.ticket.state.value = DesktopCloseState.Closed(joined.failure)
                entries.remove(entry.controller)
            } else {
                entry.ticket.state.value = DesktopCloseState.Failed(
                    joined?.failure ?: result.exceptionOrNull()?.message
                        ?: "The previous desktop session has not finished closing.",
                )
            }
            publish()
        }
        entry.job?.start()
    }
}

private val ProcessDesktopSessionClosures = DesktopSessionClosureOwner(
    CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate),
)

internal class BuiltInDesktopModel(
    private val openSession: suspend (DesktopStreamOwner, String) -> String,
    private val closures: DesktopSessionClosureOwner = ProcessDesktopSessionClosures,
    private val createController: (
        DesktopStreamOwner,
        RemoteDesktopTarget,
        DesktopRoute,
        suspend (DesktopStreamOwner, String) -> String,
    ) -> DesktopViewerController = { owner, target, route, request ->
        NativeDesktopViewerController(
            owner = owner,
            remoteName = target.displayName.ifBlank { target.accountId },
            request = DesktopViewerRequest(
                remoteAccount = target.accountId,
                remoteDeviceId = target.deviceId,
                wantControl = true,
                route = route,
            ),
            openSession = request,
        )
    },
) : ViewModel() {
    internal data class Attempt(
        val owner: DesktopStreamOwner,
        val controller: DesktopViewerController,
        val route: DesktopRoute,
        val joined: Boolean = false,
        val returnAfterClose: Boolean = false,
    )

    private val revision = MutableStateFlow(0L)
    val changes = revision.asStateFlow()

    private fun <T> observed(initial: T) = object : ReadWriteProperty<Any?, T> {
        private var value = initial
        override fun getValue(thisRef: Any?, property: KProperty<*>) = value
        override fun setValue(thisRef: Any?, property: KProperty<*>, value: T) {
            if (this.value == value) return
            this.value = value
            revision.value++
        }
    }

    var accountId: String? by observed<String?>(null)
        private set
    var accountGeneration: Long by observed(0L)
        private set
    var targets: List<RemoteDesktopTarget> by observed(emptyList<RemoteDesktopTarget>())
        private set
    var loading: Boolean by observed(true)
        private set
    var providerError: String? by observed<String?>(null)
        private set
    var requestError: String? by observed<String?>(null)
        private set
    var attempt: Attempt? by observed<Attempt?>(null)
        private set
    var selectedRoute: DesktopRoute by observed(DesktopRoute.Direct)
        private set
    var enabled: Boolean by observed(false)
        private set
    var visible: Boolean by observed(false)
        private set
    private var resumed by observed(false)
    private var windowFocused by observed(false)
    private var nextStreamGeneration = 0L
    private var cleared = false
    private var stateObserver: Job? = null
    private var closeObserver: Job? = null
    private var closeTicket: DesktopCloseTicket? = null
    private var cleanup by observed(closures.state.value)

    val cleanupPending: Boolean get() = cleanup.pending != 0
    val cleanupFailed: Boolean get() = cleanup.failed != 0
    val cleanupError: String? get() = cleanup.error
    val cleanupCompletionError: String? get() = cleanup.completionError
    val sceneVisible: Boolean get() = visible && resumed && windowFocused
    val canChooseRoute: Boolean get() = !cleared && accountId != null && enabled && sceneVisible &&
        closures.state.value.pending == 0 && attempt == null
    val canRequest: Boolean get() = canChooseRoute && !loading && providerError == null

    init {
        viewModelScope.launch {
            closures.state.collect { cleanup = it }
        }
    }

    @MainThread
    fun bind(accountId: String?, accountGeneration: Long, enabled: Boolean, visible: Boolean) {
        if (cleared) return
        require(accountGeneration >= 0)
        val nextAccount = accountId?.takeIf { it.isNotBlank() }
        if (this.accountId != nextAccount || this.accountGeneration != accountGeneration) {
            retireAttempt()
            this.accountId = nextAccount
            this.accountGeneration = accountGeneration
            targets = emptyList()
            loading = nextAccount != null
            providerError = null
            requestError = null
            selectedRoute = DesktopRoute.Direct
        }
        this.enabled = enabled
        this.visible = visible
        updateControllerContext()
    }

    @MainThread
    fun updateTargets(
        accountId: String,
        accountGeneration: Long,
        targets: List<RemoteDesktopTarget>,
        loading: Boolean,
        error: String?,
    ) {
        if (cleared || this.accountId != accountId || this.accountGeneration != accountGeneration) return
        this.targets = targets.filter {
            it.accountId.isNotBlank() && (it.accountId != accountId || !it.deviceId.isNullOrBlank())
        }.distinctBy { it.accountId to it.deviceId }
        this.loading = loading
        providerError = error
    }

    @MainThread
    fun setHostState(resumed: Boolean, windowFocused: Boolean) {
        if (cleared) return
        this.resumed = resumed
        this.windowFocused = windowFocused
        updateControllerContext()
    }

    private fun updateControllerContext() {
        attempt?.let { active ->
            val current = active.owner.takeIf {
                it.accountId == accountId && it.accountGeneration == accountGeneration && enabled
            }
            active.controller.updateContext(
                current,
                visible = sceneVisible && current != null,
                controlGranted = active.controller.state.value.controlGranted,
            )
        }
    }

    @MainThread
    fun selectRoute(
        route: DesktopRoute,
        expectedAccountId: String?,
        expectedAccountGeneration: Long,
    ) {
        if (accountId != expectedAccountId || accountGeneration != expectedAccountGeneration || !canChooseRoute) return
        selectedRoute = route
        requestError = null
    }

    @MainThread
    fun request(
        target: RemoteDesktopTarget,
        expectedAccountId: String?,
        expectedAccountGeneration: Long,
    ) {
        if (accountId != expectedAccountId || accountGeneration != expectedAccountGeneration ||
            !canRequest || targets.none { it == target }
        ) return
        val account = accountId ?: return
        if (nextStreamGeneration == Long.MAX_VALUE) {
            requestError = "Reopen Centeral before starting another desktop session."
            return
        }
        val owner = DesktopStreamOwner(
            account, accountGeneration, UUID.randomUUID().toString().replace("-", ""), ++nextStreamGeneration,
        )
        val route = selectedRoute
        val controller = try {
            createController(owner, target, route, openSession)
        } catch (failure: Exception) {
            requestError = failure.message ?: "The desktop request could not be prepared."
            return
        }
        requestError = null
        closeTicket = null
        attempt = Attempt(owner, controller, route)
        stateObserver = viewModelScope.launch {
            controller.state.collect { state ->
                if (attempt?.controller === controller &&
                    state.phase in setOf(DesktopViewerPhase.Stopping, DesktopViewerPhase.Stopped, DesktopViewerPhase.Failed)
                ) observeClose(controller)
            }
        }
        updateControllerContext()
        controller.start(owner)
    }

    private fun observeClose(controller: DesktopViewerController) {
        if (closeTicket != null) return
        val ticket = closures.request(controller)
        closeTicket = ticket
        closeObserver = viewModelScope.launch {
            ticket.state.first { it is DesktopCloseState.Closed }
            val current = attempt?.takeIf { it.controller === controller } ?: return@launch
            stateObserver?.cancel()
            stateObserver = null
            if (current.returnAfterClose) {
                attempt = null
                closeTicket = null
            } else {
                attempt = current.copy(joined = true)
            }
        }
    }

    @MainThread
    fun backToTargets() {
        val current = attempt ?: return
        if (current.joined) {
            stateObserver?.cancel()
            closeObserver?.cancel()
            stateObserver = null
            closeObserver = null
            attempt = null
            closeTicket = null
        } else {
            attempt = current.copy(returnAfterClose = true)
            observeClose(current.controller)
        }
    }

    @MainThread
    fun retryCleanup() = closures.retryFailed()

    @MainThread
    fun dismissCleanupCompletionError() = closures.dismissCompletionError()

    private fun retireAttempt() {
        stateObserver?.cancel()
        closeObserver?.cancel()
        stateObserver = null
        closeObserver = null
        attempt?.let { active ->
            if (!active.joined) closures.request(active.controller)
        }
        attempt = null
        closeTicket = null
    }

    override fun onCleared() {
        cleared = true
        retireAttempt()
        super.onCleared()
    }

    class Factory(
        private val openSession: suspend (DesktopStreamOwner, String) -> String,
    ) : ViewModelProvider.Factory {
        override fun <T : ViewModel> create(modelClass: Class<T>): T {
            require(modelClass.isAssignableFrom(BuiltInDesktopModel::class.java))
            @Suppress("UNCHECKED_CAST")
            return BuiltInDesktopModel(openSession) as T
        }
    }
}

private fun DesktopRoute.displayLabel(): String = when (this) {
    DesktopRoute.Direct -> "Direct"
    DesktopRoute.ProviderRelay -> "Centeral relay"
}

/** Targets are connected routes; the native request checks current desktop availability. */
internal class BuiltInDesktops(
    private val ui: CenteralNativeUi,
    private val model: BuiltInDesktopModel,
    private val onOpenPeople: () -> Unit,
) : LinearLayout(ui.context) {
    private val closing = ui.text("Closing the previous desktop session...").polite()
    private val cleanupProgress = ProgressBar(context, null, android.R.attr.progressBarStyleHorizontal).apply {
        isIndeterminate = true
    }
    private val cleanupError = ui.text("", tone = CenteralTextTone.ERROR).polite()
    private val dismiss = NativeButtonTouchTarget(
        ui.button("Dismiss", tier = CenteralButtonTier.TEXT, onClick = model::dismissCleanupCompletionError),
    )
    private val retry = NativeButtonTouchTarget(ui.button("Retry cleanup", onClick = model::retryCleanup))
    private var feedbackLimit = 0
    private val feedback = object : FrameLayout(context) {
        override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
            super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(feedbackLimit, MeasureSpec.AT_MOST))
        }
    }
    private val route = ui.text("", NativeTypographyRole.LABEL_LARGE, CenteralTextTone.MUTED).polite()
    private val content = FrameLayout(context)
    private val back = NativeButtonTouchTarget(
        ui.button("Close and choose another", tier = CenteralButtonTier.TEXT, onClick = model::backToTargets),
    )
    private var chooser: DesktopTargets? = null
    private var workspace: DesktopWorkspace? = null
    private var observation: Job? = null
    private var attachment: Any? = null

    init {
        orientation = VERTICAL
        feedback.addView(ui.scroll(ui.column(cleanupProgress, closing, cleanupError, dismiss, retry)))
        addView(feedback, LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        addView(route, LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        addView(content, LayoutParams(MATCH_PARENT, 0, 1f))
        addView(back, LayoutParams(WRAP_CONTENT, WRAP_CONTENT))
        dismiss.layoutParams.width = WRAP_CONTENT
        retry.layoutParams.width = WRAP_CONTENT
        feedback.show(false)
        route.show(false)
        back.show(false)
    }

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        val limit = MeasureSpec.getSize(heightMeasureSpec) / 3
        if (feedbackLimit != limit) {
            feedbackLimit = limit
            feedback.forceLayout()
        }
        super.onMeasure(widthMeasureSpec, heightMeasureSpec)
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        val currentAttachment = Any()
        attachment = currentAttachment
        observation = ui.scope.launch {
            ui.activity.repeatOnLifecycle(Lifecycle.State.STARTED) {
                var watched: DesktopViewerController? = null
                var viewerJob: Job? = null
                try {
                    model.changes.collect {
                        // Bind after all synchronous assignments in the model operation have completed.
                        yield()
                        if (attachment !== currentAttachment) return@collect
                        val active = model.attempt
                        if (watched !== active?.controller) {
                            viewerJob?.cancel()
                            watched = active?.controller
                            viewerJob = watched?.let { controller ->
                                launch {
                                    controller.state.collect {
                                        yield()
                                        val attempt = model.attempt
                                        if (attachment === currentAttachment && attempt != null &&
                                            attempt.controller === controller && workspace?.controller === controller) {
                                            bindViewer(attempt)
                                        }
                                    }
                                }
                            }
                        }
                        bind(active)
                    }
                } finally {
                    if (attachment === currentAttachment) workspace?.unmount()
                }
            }
        }
    }

    override fun onDetachedFromWindow() {
        attachment = null
        observation?.cancel()
        observation = null
        workspace?.unmount()
        super.onDetachedFromWindow()
    }

    private fun bind(active: BuiltInDesktopModel.Attempt?) {
        val pending = model.cleanupPending
        feedback.show(pending || model.cleanupCompletionError != null)
        cleanupProgress.show(pending && !model.cleanupFailed)
        closing.show(pending && !model.cleanupFailed)
        retry.show(pending && model.cleanupFailed)
        dismiss.show(!pending && model.cleanupCompletionError != null)
        val message = when {
            !pending -> model.cleanupCompletionError
            model.cleanupFailed -> model.cleanupError ?: "The previous session could not finish closing."
            else -> null
        }
        cleanupError.show(message != null)
        if (message != null) cleanupError.setText(message)

        route.show(active != null)
        back.show(active != null)
        if (active == null) {
            if (chooser == null) {
                retireContent()
                chooser = DesktopTargets(ui, model, onOpenPeople).also { content.addView(it) }
            }
            chooser?.bind()
        } else {
            if (workspace?.controller !== active.controller) {
                retireContent()
                workspace = DesktopWorkspace(ui, active.controller).also { content.addView(it) }
            }
            bindViewer(active)
            ui.bindButton(back.button, if (active.joined) "Choose another desktop" else "Close and choose another",
                !active.returnAfterClose, model::backToTargets)
        }
    }

    private fun bindViewer(active: BuiltInDesktopModel.Attempt) {
        val state = active.controller.state.value
        val actualRoute = state.activeRoute
        route.setText(if (actualRoute == null) "Requested: " + state.requestedRoute.displayLabel()
            else "Route: " + actualRoute.displayLabel())
        workspace?.bind(
            currentOwner = active.owner.takeIf {
                it.accountId == model.accountId && it.accountGeneration == model.accountGeneration && model.enabled
            },
            visible = model.sceneVisible,
            reportedError = model.cleanupCompletionError.takeIf { !model.cleanupPending },
        )
    }

    private fun retireContent() {
        val child = content.getChildAt(0) ?: return
        content.removeView(child)
        ui.release(child)
        workspace = null
        chooser = null
    }
}

private class DesktopTargets(
    private val ui: CenteralNativeUi,
    private val model: BuiltInDesktopModel,
    onOpenPeople: () -> Unit,
) : FrameLayout(ui.context) {
    private val routeChoices = DesktopChoiceRow(ui, DesktopRoute.entries) { it.displayLabel() }
    private val providerError = ui.text("", tone = CenteralTextTone.ERROR).polite()
    private val requestError = ui.text("", tone = CenteralTextTone.ERROR).polite()
    private val loading = ui.column(ProgressBar(context), ui.text("Loading accounts and linked devices..."))
    private val empty = ui.column(
        ui.text("No other accounts or devices", NativeTypographyRole.TITLE_MEDIUM),
        ui.text("Connect to an account in People or link another device from Account, then return here."),
        NativeButtonTouchTarget(ui.button("Open People", onClick = onOpenPeople)),
    )
    private val list = ui.column()
    private val rows = mutableMapOf<Pair<String, String?>, TargetRow>()

    init {
        val intro = ui.text(
            "Choose a connected account or linked device. Requests include keyboard and mouse control, subject to system support and permission. The sharing computer can choose Allow viewing to share without control.",
            tone = CenteralTextTone.MUTED,
        )
        val routes = ui.column(
            ui.text("Connection route", NativeTypographyRole.TITLE_SMALL), routeChoices,
            ui.text("Direct is the default. Centeral relay is a compatibility option. Switching routes requires a new request and sharing approval.",
                NativeTypographyRole.BODY_SMALL, CenteralTextTone.MUTED),
        )
        addView(ui.scroll(ui.column(intro, routes, providerError, requestError, loading, empty, list, gapDp = 12)))
    }

    fun bind() {
        val renderedAccountId = model.accountId
        val renderedAccountGeneration = model.accountGeneration
        routeChoices.bind(model.selectedRoute, model.canChooseRoute) { route ->
            model.selectRoute(route, renderedAccountId, renderedAccountGeneration)
        }
        providerError.show(model.providerError != null)
        model.providerError?.let(providerError::setText)
        requestError.show(model.requestError != null)
        model.requestError?.let(requestError::setText)
        loading.show(model.loading)
        empty.show(!model.loading && model.targets.isEmpty() && model.providerError == null)

        val targets = if (model.loading) emptyList() else model.targets
        val keys = targets.mapTo(mutableSetOf()) { it.accountId to it.deviceId }
        for (key in rows.keys - keys) {
            val row = rows.remove(key) ?: continue
            list.removeView(row.view)
            ui.release(row.view)
        }
        targets.forEachIndexed { index, target ->
            val row = rows.getOrPut(target.accountId to target.deviceId) { TargetRow(target) }
            if (list.getChildAt(index) !== row.view) {
                list.removeView(row.view)
                list.addView(row.view, index)
            }
            row.name.setText(target.displayName.takeUnless {
                it.isBlank() || it == target.accountId || it == target.deviceId
            } ?: if (target.deviceId == null) "Connected account" else "Linked device")
            ui.bindButton(row.request.button, "Check and request desktop", model.canRequest) {
                model.request(target, renderedAccountId, renderedAccountGeneration)
            }
        }
    }

    private inner class TargetRow(target: RemoteDesktopTarget) {
        val name = ui.text("", NativeTypographyRole.TITLE_MEDIUM)
        val request = NativeButtonTouchTarget(ui.button("Check and request desktop") {})
        val view = run {
            val children = mutableListOf<View>(name, identity(target.accountId))
            target.deviceId?.let {
                children += ui.text("Device", NativeTypographyRole.LABEL_SMALL)
                children += identity(it)
            }
            children += request
            children += ui.divider()
            ui.column(*children.toTypedArray()).apply {
                request.layoutParams.width = WRAP_CONTENT
                val inset = (4 * resources.displayMetrics.density).roundToInt()
                setPadding(0, inset, 0, inset)
            }
        }
    }

    private fun identity(value: String) = ui.selectableText(value).apply {
        typeface = Typeface.MONOSPACE
        textSize = NativeTypographyRole.BODY_SMALL.style.fontSizeSp
    }
}

private fun <T : View> T.polite(): T = apply { accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE }
private fun View.show(shown: Boolean) { visibility = if (shown) View.VISIBLE else View.GONE }
