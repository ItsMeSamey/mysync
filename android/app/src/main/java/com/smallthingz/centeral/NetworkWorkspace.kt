package com.smallthingz.centeral

import android.app.Activity
import android.graphics.Rect
import android.os.Bundle
import android.os.SystemClock
import android.view.View
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.view.ViewCompat
import androidx.core.view.doOnNextLayout
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import com.smallthingz.centeral.network.AndroidExitHostControls
import com.smallthingz.centeral.network.AndroidExitHostLifecycle
import com.smallthingz.centeral.network.CenteralVpnController
import com.smallthingz.centeral.network.VpnOwner
import com.smallthingz.centeral.network.VpnStatus
import com.smallthingz.centeral.network.VpnSystemDnsReview
import com.smallthingz.centeral.transfer.TransferAccountTransition
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import smallthingz.ui.components.NativeButtonTouchTarget
import smallthingz.ui.components.NativeChoice
import smallthingz.ui.components.NativeChoiceSemantics
import smallthingz.ui.components.NativeIndeterminateLinearProgress
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.components.NativeScreenSpacing
import smallthingz.ui.components.NativeSegmentedChoice
import smallthingz.ui.components.NativeToggleRow
import smallthingz.ui.interaction.view.readCachedAnimatorDurationScale
import smallthingz.ui.runtime.MonotonicFrameClock
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.text.NativeTypographyRole.*
import smallthingz.ui.text.view.ParagraphView
import kotlin.math.roundToInt

/** Retains row identity, focus and selectable text when upstream state is refreshed. */
internal class NetworkRows(
    private val ui: CenteralNativeUi,
    val root: LinearLayout = ui.column(),
    private val gap: Int = 8,
) {
    private val nodes = mutableMapOf<Any, View>()
    private val sections = mutableMapOf<Any, NetworkRows>()
    private val order = mutableListOf<View>()
    private val count: Int get() = order.size
    private val used = mutableSetOf<Any>()

    fun render(block: NetworkRows.() -> Unit) {
        order.clear()
        used.clear()
        block()
        val removed = nodes.keys.filterNot(used::contains)
        for (key in removed) {
            sections.remove(key)?.clear()
            val view = nodes.remove(key) ?: continue
            root.removeView(view)
            if (view is NativeSegmentedChoice) view.close()
            ui.release(view)
        }
        if (order.indices.any { root.getChildAt(it) !== order[it] }) {
            order.forEach(root::bringChildToFront)
        }
        for ((index, view) in order.withIndex()) {
            val params = view.layoutParams as LinearLayout.LayoutParams
            val margin = if (index == 0) 0 else ui.dp(gap)
            if (params.topMargin != margin) {
                params.topMargin = margin
                view.layoutParams = params
            }
        }
    }

    fun clear() = render {}

    fun mount(key: Any, view: View) = place(key) { view }

    fun choice(key: String, options: List<NativeChoice>, selectedId: String?, onChoose: (String) -> Unit):
        NativeSegmentedChoice = place(Pair("choice", key)) {
        object : NativeSegmentedChoice(ui.context, ui.environment.palette.settingsControls) {
            private var paletteObserver: AutoCloseable? = null
            override fun onAttachedToWindow() {
                super.onAttachedToWindow()
                applyPalette(ui.environment.palette.settingsControls)
                paletteObserver = ui.observePalette { applyPalette(ui.environment.palette.settingsControls) }
            }
            override fun onDetachedFromWindow() {
                paletteObserver?.close()
                paletteObserver = null
                super.onDetachedFromWindow()
            }
        }
    }.apply {
        onSelectionRequest = { id -> onChoose(id); true }
        bind(options, selectedId)
    }

    private fun <V : View> place(key: Any, width: Int = -1, create: () -> V): V {
        check(used.add(key)) { "Duplicate presentation row: $key" }
        @Suppress("UNCHECKED_CAST")
        val view = nodes.getOrPut(key, create) as V
        if (view.parent == null) root.addView(view, LinearLayout.LayoutParams(width, -2))
        order += view
        return view
    }

    fun section(key: Any, card: Boolean = false, block: NetworkRows.() -> Unit) {
        val rows = sections.getOrPut(key) {
            NetworkRows(ui).also {
                if (card) {
                    val padding = ui.dp(16)
                    it.root.setPadding(padding, padding, padding, padding)
                }
            }
        }
        place(key) { if (card) ui.group(rows.root) else rows.root }
        rows.render(block)
    }

    fun text(
        value: String,
        role: NativeTypographyRole = BODY_LARGE,
        tone: CenteralTextTone = CenteralTextTone.DEFAULT,
        live: Boolean = false,
    ): ParagraphView = place(Triple(count, role, tone)) { ui.text(value, role, tone) }.apply {
        setText(value)
        accessibilityLiveRegion = if (live) View.ACCESSIBILITY_LIVE_REGION_POLITE else View.ACCESSIBILITY_LIVE_REGION_NONE
        ViewCompat.setAccessibilityHeading(this, role == TITLE_MEDIUM || role == TITLE_SMALL || role == HEADLINE_SMALL)
    }

    fun hint(value: String) = text(value, BODY_SMALL, CenteralTextTone.MUTED)
    fun error(value: String) = text(value, BODY_MEDIUM, CenteralTextTone.ERROR, live = true)

    fun selectable(value: String): TextView = place(Pair("selectable", count)) { ui.selectableText(value) }.apply {
        if (text.toString() != value) text = value
    }

    fun button(
        label: String,
        enabled: Boolean = true,
        tier: CenteralButtonTier = CenteralButtonTier.OUTLINED,
        key: Any = label,
        action: () -> Unit,
    ): NativeMaterialButtonView = place(Triple("button", key, tier), width = -2) {
        NativeButtonTouchTarget(ui.button(label, enabled, tier, action))
    }.button.apply {
        ui.bindButton(this, label, enabled, action)
    }

    fun toggle(label: String, checked: Boolean, enabled: Boolean, action: (Boolean) -> Unit): NativeToggleRow =
        place(Pair("toggle", label)) { ui.toggle(label, checked, enabled, action) }.apply {
            ui.bindToggle(this, checked, enabled, action)
        }

    fun progress(key: String = "progress") {
        place(key) {
            val palette = ui.environment.palette
            val density = ui.context.resources.displayMetrics.density
            object : NativeIndeterminateLinearProgress(
                ui.context, palette.primary, palette.surfaceVariant, density,
                checkNotNull(ui.scope.coroutineContext[MonotonicFrameClock]), ui.scope,
                { readCachedAnimatorDurationScale(ui.context) },
            ) {
                private var observer: AutoCloseable? = null
                override fun onAttachedToWindow() {
                    super.onAttachedToWindow()
                    val rebind = {
                        val next = ui.environment.palette
                        bindColors(next.primary, next.surfaceVariant, resources.displayMetrics.density)
                    }
                    rebind()
                    observer = ui.observePalette(rebind)
                }
                override fun onDetachedFromWindow() {
                    observer?.close()
                    observer = null
                    super.onDetachedFromWindow()
                }
            }
        }
    }
}

internal fun CenteralNativeUi.dp(value: Int) = (context.resources.displayMetrics.density * value).roundToInt()

internal fun View.observeNetworkView(ui: CenteralNativeUi, block: suspend CoroutineScope.() -> Unit) {
    val listener = object : View.OnAttachStateChangeListener {
        private var job: Job? = null
        override fun onViewAttachedToWindow(view: View) {
            job = ui.scope.launch { ui.activity.repeatOnLifecycle(Lifecycle.State.STARTED, block) }
        }
        override fun onViewDetachedFromWindow(view: View) {
            job?.cancel()
            job = null
        }
    }
    addOnAttachStateChangeListener(listener)
    if (isAttachedToWindow) listener.onViewAttachedToWindow(this)
}

/** A single retained sheet for one owner, with silent teardown and independent accepted dismissal. */
internal class NetworkSheet(private val ui: CenteralNativeUi) : AutoCloseable {
    private var identity: Any? = null
    private var dialog: CenteralNativeDialog? = null
    private var body: NetworkRows? = null
    private var actions: NetworkRows? = null
    private var dismiss: (() -> Unit)? = null
    private var presentationState: Any? = null
    private var pending: (() -> Unit)? = null
    private var pendingAnchor: View? = null
    private val attachListener = object : View.OnAttachStateChangeListener {
        override fun onViewAttachedToWindow(view: View) {
            val show = pending
            cancelPending()
            show?.invoke()
        }
        override fun onViewDetachedFromWindow(view: View) = Unit
    }

    fun <T : Any> state(key: Any, create: () -> T): T {
        if (identity != key) close()
        identity = key
        @Suppress("UNCHECKED_CAST")
        return (presentationState ?: create().also { presentationState = it }) as T
    }

    fun bind(
        key: Any, title: String, dismissAllowed: Boolean, onDismiss: () -> Unit,
        content: NetworkRows.() -> Unit,
        buttons: NetworkRows.() -> Unit,
    ) {
        if (identity != key) close()
        dismiss = onDismiss
        if (dialog == null) {
            identity = key
            val anchor = ui.activity.window.decorView
            if (!anchor.isAttachedToWindow) {
                pending = { bind(key, title, dismissAllowed, onDismiss, content, buttons) }
                if (pendingAnchor == null) {
                    pendingAnchor = anchor
                    anchor.addOnAttachStateChangeListener(attachListener)
                }
                return
            }
            dialog = ui.dialog(title, anchor = anchor, onDismiss = {
                val action = dismiss
                close()
                action?.invoke()
            }) {
                this@NetworkSheet.body = NetworkRows(ui, body)
                this@NetworkSheet.actions = NetworkRows(ui, actions)
            }
        }
        dialog?.setTitle(title)
        dialog?.setDismissalAllowed(dismissAllowed)
        body?.render(content)
        actions?.render(buttons)
    }

    private fun cancelPending() {
        pendingAnchor?.removeOnAttachStateChangeListener(attachListener)
        pendingAnchor = null
        pending = null
    }

    override fun close() {
        cancelPending()
        dialog?.close()
        dialog = null
        body = null
        actions = null
        identity = null
        dismiss = null
        presentationState = null
    }
}

internal class ConnectionCleanupNotice(ui: CenteralNativeUi, private val onRetry: () -> Unit) :
    FrameLayout(ui.context) {
    private val rows = NetworkRows(ui)

    init {
        addView(ui.group(rows.root))
        rows.root.setPadding(ui.dp(12), ui.dp(12), ui.dp(12), ui.dp(12))
        visibility = GONE
    }

    fun bind(state: TransferAccountTransition) {
        visibility = if (state.cleanupPending) VISIBLE else GONE
        rows.render {
            if (!state.cleanupPending) return@render
            text(when {
                state.cleanupRunning -> "Finishing connection cleanup"
                state.operation != null -> "Applying account change"
                else -> "Connection cleanup needs attention"
            }, TITLE_SMALL, live = true)
            hint("Other account actions will be available when this finishes.")
            if (state.cleanupRunning || state.operation != null) progress()
            if (state.canRetryCleanup) button("Retry cleanup", action = onRetry)
        }
    }
}

internal class NetworkWorkspace(
    private val ui: CenteralNativeUi,
    private val tunnels: BuiltInTunnelModel,
    private val internet: InternetRoutingModel,
    private val onOpenDevices: () -> Unit,
    private val onOpenPeople: () -> Unit,
    savedState: Bundle? = null,
    private val vpnStatus: StateFlow<VpnStatus> = CenteralVpnController.status,
) : LinearLayout(ui.context), AutoCloseable {
    private var tunnelRestore = savedState?.getBundle("tunnels")
    private var internetRestore = savedState?.getBundle("internet")
    private var binding: BuiltInTunnelBinding? = null
    private var enabled = false
    private var showingInternet: Boolean? = null
    private var closed = false
    private var palette: AutoCloseable? = null
    private val tabs = NativeSegmentedChoice(
        ui.context, ui.environment.palette.settingsControls, semantics = NativeChoiceSemantics.TAB,
    ).apply {
        minimumHeight = ui.dp(48)
        onSelectionRequest = { id ->
            internet.selectInternet(id == "internet")
            true
        }
    }

    init {
        orientation = VERTICAL
        val horizontal = ui.dp(NativeScreenSpacing.HORIZONTAL_DP)
        setPaddingRelative(horizontal, ui.dp(NativeScreenSpacing.SECTION_VERTICAL_DP), horizontal, 0)
        addView(tabs, LayoutParams(-1, -2).apply { bottomMargin = ui.dp(8) })
        observeNetworkView(ui) { internet.internetSelected.collect { render(it) } }
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (closed) return
        palette = ui.observePalette { tabs.applyPalette(ui.environment.palette.settingsControls) }
        tabs.applyPalette(ui.environment.palette.settingsControls)
        render(internet.internetSelected.value)
    }

    override fun onDetachedFromWindow() {
        palette?.close()
        palette = null
        super.onDetachedFromWindow()
    }

    fun bind(binding: BuiltInTunnelBinding, enabled: Boolean) {
        this.binding = binding
        this.enabled = enabled
        if (isAttachedToWindow) render(internet.internetSelected.value)
    }

    private fun render(internetSelected: Boolean) {
        if (closed) return
        val account = binding ?: return
        tabs.bind(listOf(NativeChoice("tunnels", "Tunnels"), NativeChoice("internet", "Internet")),
            if (internetSelected) "internet" else "tunnels")
        if (showingInternet != internetSelected) {
            removePage()
            showingInternet = internetSelected
            val page = if (internetSelected) {
                InternetRoutingContent(ui, internet, enabled, onOpenDevices, onOpenPeople, vpnStatus, savedState = internetRestore)
                    .also { internetRestore = null }
            } else BuiltInTunnels(ui, tunnels, tunnelRestore).also { tunnelRestore = null }
            addView(page, LayoutParams(-1, 0, 1f))
        }
        when (val page = getChildAt(1)) {
            is BuiltInTunnels -> page.bind(account, enabled)
            is InternetRoutingContent -> page.setEnabledForAccount(enabled)
        }
    }

    fun saveState() = Bundle().apply {
        when (val page = getChildAt(1)) {
            is BuiltInTunnels -> putBundle("tunnels", page.saveState())
            is InternetRoutingContent -> putBundle("internet", page.saveState())
        }
    }

    private fun removePage() {
        val page = getChildAt(1) ?: return
        removeView(page)
        (page as? AutoCloseable)?.close()
        ui.release(page)
    }

    override fun close() {
        if (closed) return
        closed = true
        removePage()
        palette?.close()
        palette = null
        tabs.close()
    }
}

/** The result registration remains alive across navigation and is restored by its stable registry key. */
internal class InternetConsentHost(
    private val ui: CenteralNativeUi,
    private val model: InternetRoutingModel,
    savedState: Bundle? = null,
) : AutoCloseable {
    private var launchedId = savedState?.getString("launched")
    private val launcher = ui.activity.activityResultRegistry.register(
        "centeral.internet-consent", ui.activity, ActivityResultContracts.StartActivityForResult(),
    ) { result ->
        val id = launchedId
        launchedId = null
        if (id != null) model.consentResult(id, result.resultCode == Activity.RESULT_OK)
    }
    private val observer = ui.scope.launch {
        ui.activity.repeatOnLifecycle(Lifecycle.State.STARTED) {
            model.state.map { it.consent?.id to it.loading }.distinctUntilChanged().collect { (id, loading) ->
                if (id == null || loading) return@collect
                val request = model.claimConsent(id) ?: return@collect
                try {
                    val intent = CenteralVpnController.prepare(ui.context)
                    if (intent == null) model.consentResult(request.id, true)
                    else {
                        launchedId = request.id
                        launcher.launch(intent)
                    }
                } catch (_: Exception) {
                    launchedId = null
                    model.consentLaunchFailed(request.id)
                }
            }
        }
    }

    fun saveState() = Bundle().apply { putString("launched", launchedId) }

    override fun close() {
        observer.cancel()
        launcher.unregister()
    }
}

private data class InternetPickerReveal(
    val roster: InternetChoices,
    val target: InternetDevice,
    val report: InternetHostObservation?,
    val returnCheckFocus: Boolean = false,
)

private data class InternetConnectionReview(
    val owner: VpnOwner,
    val device: InternetDevice,
    val privateNetwork: Boolean,
    val requireIpv6: Boolean,
    val systemDns: VpnSystemDnsReview?,
)

private fun InternetDevice.pickerKey(): String = "$account:$device"
private data class HostObservationAdmission(val roster: InternetChoices?, val device: InternetDevice)

internal class InternetRoutingContent(
    private val ui: CenteralNativeUi,
    private val model: InternetRoutingModel,
    private var enabled: Boolean,
    private val onOpenDevices: () -> Unit,
    private val onOpenPeople: () -> Unit,
    private val vpnStatus: StateFlow<VpnStatus>,
    private val hostStatus: StateFlow<AndroidExitHostLifecycle.State?> = CenteralVpnController.exitHostStatus,
    private val hostError: StateFlow<AndroidExitHostEntryError?> = AndroidExitHostEntry.error,
    private val startHost: ((InternetChoices) -> Unit)? = null,
    savedState: Bundle? = null,
) : FrameLayout(ui.context), AutoCloseable {
    private val rows = NetworkRows(ui, gap = 16)
    private val scroll = ui.scroll(rows.root)
    private val reviewSheet = NetworkSheet(ui)
    private val dnsSheet = NetworkSheet(ui)
    private val hostControls = AndroidExitHostControls(ui)
    private val hostAdmission = kotlinx.coroutines.flow.MutableStateFlow<HostObservationAdmission?>(null)
    private var restoration = savedState
    private var pendingScrollPosition: Int? = null
    private var binding: BuiltInTunnelBinding? = null
    private var selectedAccount: String? = null
    private var selectedDevice: String? = null
    private var requireIpv6 = false
    private var privateNetwork = false
    private var connectionReview: InternetConnectionReview? = null
    private var expiredAtClick = false
    private var renderScope: CoroutineScope? = null
    private var expireJob: Job? = null
    private var expiry: Long? = null
    private var sweepVisible = false
    private var pendingReveal: InternetPickerReveal? = null
    private var lastLocated: InternetPickerReveal? = null
    private var locatedRoster: InternetChoices? = null
    private var checkButton: View? = null
    private var findButton: View? = null
    private var currentFind: InternetHostObservation? = null
    private var currentCandidate: InternetHostObservation? = null
    private val chooseViews = mutableMapOf<InternetDevice, View>()
    private var closed = false
    private val updateFindAfterLayout = Runnable(::updateFindVisibility)

    init {
        rows.root.setPadding(0, 0, 0, ui.dp(NativeScreenSpacing.BOTTOM_DP))
        addView(scroll, LayoutParams(-1, -1))
        scroll.viewport.setOnScrollChangeListener { _, _, _, _, _ -> scheduleFindUpdate() }
        scroll.viewport.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> scheduleFindUpdate() }
        rows.root.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> scheduleFindUpdate() }
        observeNetworkView(ui) {
            if (closed) return@observeNetworkView
            val ownerScope = this
            renderScope = ownerScope
            try {
                launch {
                    combine(model.state, vpnStatus, hostStatus, hostError) { _, _, _, _ -> Unit }.collect { render() }
                }
                launch {
                    model.state.map { it.binding to it.loading }.distinctUntilChanged().collect {
                        val state = model.state.value
                        if (!state.loading && state.autoLoad && state.choices == null && state.error == null) model.refresh()
                    }
                }
                launch {
                    vpnStatus.collect { status ->
                        if (status is VpnStatus.Stopped || status is VpnStatus.CleanupPending || status is VpnStatus.Failed) model.refresh()
                    }
                }
                launch {
                    hostAdmission.collectLatest { admission ->
                        if (renderScope !== ownerScope) return@collectLatest
                        if (admission == null) {
                            model.selectHostObservation(null)
                        } else {
                            model.selectHostObservation(admission.device)
                            try {
                                while (isActive) {
                                    model.refreshHostObservation()
                                    delay(1_000)
                                }
                            } finally {
                                if (renderScope === ownerScope) model.selectHostObservation(null)
                            }
                        }
                    }
                }
                kotlinx.coroutines.awaitCancellation()
            } finally {
                if (renderScope === ownerScope) stopPresentation()
            }
        }
    }

    fun setEnabledForAccount(value: Boolean) {
        if (enabled == value) return
        enabled = value
        render()
    }

    private fun syncBinding(state: InternetRoutingState) {
        if (binding == state.binding) return
        binding = state.binding
        selectedAccount = null
        selectedDevice = null
        requireIpv6 = false
        privateNetwork = false
        connectionReview = null
        expiredAtClick = false
        currentFind = null
        currentCandidate = null
        pendingReveal = null
        lastLocated = null
        pendingScrollPosition = null
        val restored = restoration
        val account = binding ?: return
        restoration = null
        if (restored != null && restored.getString("account") == account.accountId &&
            restored.getLong("generation") == account.accountGeneration &&
            restored.getString("provider-generation") == account.providerGeneration) {
            selectedAccount = restored.getString("selected-account")
            selectedDevice = restored.getString("selected-device")
            requireIpv6 = restored.getBoolean("require-ipv6")
            privateNetwork = restored.getBoolean("private-network")
            pendingScrollPosition = restored.getInt("scroll")
        } else scroll.scrollToPosition(0)
    }

    fun saveState(): Bundle = restoration ?: Bundle().apply {
        putString("account", binding?.accountId)
        putLong("generation", binding?.accountGeneration ?: -1)
        putString("provider-generation", binding?.providerGeneration)
        putString("selected-account", selectedAccount)
        putString("selected-device", selectedDevice)
        putBoolean("require-ipv6", requireIpv6)
        putBoolean("private-network", privateNetwork)
        putInt("scroll", pendingScrollPosition ?: scroll.saveScrollPosition())
    }

    private fun setSweepVisible(visible: Boolean) {
        if (sweepVisible == visible) return
        sweepVisible = visible
        model.setDeviceSweepVisible(visible)
    }

    private fun scheduleExpiry(vararg reports: InternetHostObservation?) {
        val now = SystemClock.elapsedRealtime()
        val next = reports.filterNotNull().map { it.expiresAtMillis }.filter { it > now }.minOrNull()
        if (expiry == next) return
        expiry = next
        expireJob?.cancel()
        expireJob = if (next != null) renderScope?.launch {
            delay((next - SystemClock.elapsedRealtime()).coerceAtLeast(1))
            expiry = null
            render()
        } else null
    }

    private fun fullyVisible(view: View): Boolean {
        if (!view.isAttachedToWindow || view.width <= 0 || view.height <= 0 || scroll.viewport.height <= 0) return false
        val whole = Rect()
        if (!view.getLocalVisibleRect(whole)) return false
        return whole.contains(0, 0, view.width, view.height)
    }

    private fun needsReveal(device: InternetDevice): Boolean {
        if (scroll.viewport.width <= 0 || scroll.viewport.height <= 0) return false
        return chooseViews[device]?.let { it.isLaidOut && !fullyVisible(it) } == true
    }

    private fun scheduleFindUpdate() {
        removeCallbacks(updateFindAfterLayout)
        post(updateFindAfterLayout)
    }

    private fun updateFindVisibility() {
        if (closed || pendingReveal != null || renderScope == null) return
        val next = currentCandidate?.takeIf { needsReveal(it.device) }
        if (next == currentFind) return
        val restore = findButton?.hasFocus() == true && next == null
        currentFind = next
        render()
        if (restore) restoreCheckFocus()
    }

    private fun restoreCheckFocus() {
        checkButton?.let { if (it.isEnabled && fullyVisible(it)) it.requestFocus() }
    }

    private fun revealCurrent(reveal: InternetPickerReveal): Boolean {
        val live = model.state.value
        val network = vpnStatus.value
        if (!enabled || connectionReview != null || renderScope == null || !isAttachedToWindow ||
            !ui.activity.lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED) ||
            live.choices != reveal.roster || live.loading || live.pendingCleanup || live.consent != null ||
            (network !is VpnStatus.Stopped && network !is VpnStatus.Failed)) return false
        val report = reveal.report ?: return true
        return !live.checkingDevices && live.deviceSweep?.accepting == report &&
            report.current(SystemClock.elapsedRealtime()) == InternetHostAvailability.Accepting
    }

    private fun reveal(reveal: InternetPickerReveal) {
        if (!revealCurrent(reveal)) return
        pendingReveal = reveal
        render()
        fun finish() {
            if (pendingReveal != reveal) return
            val view = chooseViews[reveal.target]
            var reached = false
            if (view != null && revealCurrent(reveal)) {
                view.requestRectangleOnScreen(Rect(0, 0, view.width, view.height), true)
                if (revealCurrent(reveal)) {
                    reached = view.requestFocus() || !reveal.returnCheckFocus
                    if (reveal.report != null) lastLocated = reveal
                }
            }
            pendingReveal = null
            updateFindVisibility()
            if (!reached && reveal.returnCheckFocus) restoreCheckFocus()
        }
        if (scroll.viewport.isLayoutRequested) scroll.viewport.doOnNextLayout { finish() }
        else scroll.viewport.post { finish() }
    }

    private fun select(device: InternetDevice) {
        if (selectedAccount != device.account || selectedDevice != device.device) requireIpv6 = false
        selectedAccount = device.account
        selectedDevice = device.device
        render()
    }

    private fun cancelReview(selected: InternetDevice?) {
        connectionReview = null
        expiredAtClick = false
        render()
        lastLocated?.takeIf { it.target == selected }?.let {
            reveal(it.copy(report = null, returnCheckFocus = false))
        }
    }

    private fun render() {
        if (!isAttachedToWindow || renderScope == null || closed) return
        val state = model.state.value
        val status = vpnStatus.value
        val exitHost = hostStatus.value
        val exitHostError = hostError.value
        syncBinding(state)
        if (locatedRoster != state.choices) {
            lastLocated = null
            locatedRoster = state.choices
        }

        val exitHostIdle = exitHost == null || exitHost == AndroidExitHostLifecycle.State.Stopped ||
            exitHost is AndroidExitHostLifecycle.State.Unavailable
        val exitHostProblem = exitHostError?.forChoices(state.choices)?.takeIf { exitHostIdle && it.isNotBlank() }
        val exitHostFirst = !exitHostIdle || exitHost is AndroidExitHostLifecycle.State.Unavailable || exitHostProblem != null
        val choices = state.choices?.devices.orEmpty()
        val selected = choices.singleOrNull { it.account == selectedAccount && it.device == selectedDevice }
        val hostObservation = state.hostObservation?.takeIf { it.device == selected && it.owner == state.choices?.owner }
        val stopped = status is VpnStatus.Stopped || status is VpnStatus.Failed
        val canRequest = enabled && !state.loading && !state.pendingCleanup && state.consent == null && stopped && exitHostIdle
        val localDevice = state.choices?.localDevice
        val now = SystemClock.elapsedRealtime()
        val systemDns = hostObservation?.review(localDevice, now)
            .takeIf { hostObservation?.current(now) == InternetHostAvailability.Accepting }
        val canCheckDevices = canRequest && connectionReview == null && localDevice != null && choices.any {
            it.device != localDevice && it.account.equals(state.choices?.owner?.account, true)
        }
        val sweepReport = state.deviceSweep?.accepting.takeIf { canCheckDevices && !state.checkingDevices }
        val candidate = sweepReport?.takeIf { report ->
            report.current(now) == InternetHostAvailability.Accepting && report.owner == state.choices?.owner &&
                choices.singleOrNull { it.account == report.device.account && it.device == report.device.device } == report.device
        }
        scheduleExpiry(hostObservation, sweepReport)
        val restoreFocus = findButton?.hasFocus() == true && currentFind != candidate
        currentFind = currentFind?.takeIf { it == candidate && pendingReveal == null }
        currentCandidate = candidate
        hostAdmission.value = selected?.takeIf { enabled && stopped && state.consent == null && !state.pendingCleanup }
            ?.let { HostObservationAdmission(state.choices, it) }
        setSweepVisible(canCheckDevices)

        val bindHost = {
            hostControls.bind(exitHost, canRequest && localDevice != null, exitHostProblem,
                enable = {
                    state.choices?.let { choice ->
                        val previousHost = hostStatus.value
                        if (startHost == null) AndroidExitHostEntry.enable(ui.context, choice) else startHost.invoke(choice)
                        if (!exitHostFirst &&
                            (hostStatus.value != previousHost || hostError.value?.forChoices(choice) != null)) {
                            pendingReveal = null
                            currentFind = null
                            currentCandidate = null
                            scroll.scrollToPosition(0)
                        }
                        render()
                    }
                },
                acceptTransport = CenteralVpnController::exitHostAccept,
                review = CenteralVpnController::exitHostReview,
                confirm = CenteralVpnController::exitHostConfirm,
                dismiss = CenteralVpnController::exitHostDismiss,
                stop = CenteralVpnController::stopExitHost,
                retryCleanup = CenteralVpnController::retryExitHostCleanup)
        }

        checkButton = null
        findButton = null
        chooseViews.clear()
        rows.render {
            if (exitHostFirst) mount("exit-host", hostControls)
            renderStatus(state, status, stopped)
            if (state.loading) progress("devices-loading")
            state.error?.let { message ->
                section("device-load-error", card = true) {
                    error(message)
                    button("Dismiss", tier = CenteralButtonTier.TEXT, action = model::dismissError)
                }
            }
            section("device-picker-intro") {
                text("Use another device's internet", TITLE_MEDIUM)
                hint("Choose a connected device with Internet sharing enabled. Its owner must approve your request.")
            }
            if (choices.isEmpty() && !state.loading) {
                section("no-connected-devices") {
                    text("No connected devices. Connect a device or person, then refresh.", tone = CenteralTextTone.MUTED)
                    button("Devices", enabled, action = onOpenDevices)
                    button("People", enabled, CenteralButtonTier.TEXT, action = onOpenPeople)
                }
            }
            if (canCheckDevices) section("device-sweep") { renderSweep(state, candidate) }
            for (device in choices) {
                section("device:" + device.pickerKey(), card = true) {
                    text(device.name, TITLE_MEDIUM)
                    text(device.accountName, tone = CenteralTextTone.MUTED)
                    hint("Device " + device.device.take(8) + "…")
                    val chosen = device == selected
                    if (chosen) hostLabel(hostObservation)
                    val label = if (chosen) "Selected" else "Choose device"
                    val description = if (chosen) "Selected device " else "Choose "
                    val choice = choice("choose", listOf(NativeChoice("device", label, enabled = canRequest,
                        contentDescription = description + device.name + ", " + device.accountName + ", device " + device.device)),
                        if (chosen) "device" else null) { select(device) }
                    chooseViews[device] = choice.getChildAt(0)
                }
            }
            if (choices.isNotEmpty()) section("connection-options") {
                if (systemDns == null) {
                    toggle("Also request its local network", privateNetwork, canRequest) { privateNetwork = it; render() }
                    hint("Requires separate approval. Internet-only is the default.")
                    toggle("Require IPv6 as well as IPv4", requireIpv6, canRequest && selected != null) { requireIpv6 = it; render() }
                } else text("The selected exit device offers IPv4 internet routing with Android system DNS.")
                button("Review connection", canRequest && selected != null, CenteralButtonTier.FILLED) review@ {
                    val roster = state.choices ?: return@review
                    val device = selected ?: return@review
                    val dns = hostObservation?.review(roster.localDevice, SystemClock.elapsedRealtime())
                    connectionReview = InternetConnectionReview(roster.owner, device,
                        privateNetwork = dns == null && privateNetwork, requireIpv6 = dns == null && requireIpv6, systemDns = dns)
                    expiredAtClick = false
                    render()
                }
            }
            if (!exitHostFirst) mount("exit-host", hostControls)
        }
        bindHost()
        if (state.choices != null || state.error != null) pendingScrollPosition?.let {
            pendingScrollPosition = null
            scroll.scrollToPosition(it)
        }
        if (restoreFocus) restoreCheckFocus()
        renderReviews(state, selected, hostObservation, systemDns, canRequest, status)
    }

    private fun NetworkRows.renderStatus(state: InternetRoutingState, status: VpnStatus, stopped: Boolean) {
        section("routing-status", card = true) {
            text(statusTitle(status), TITLE_MEDIUM, live = true)
            text(when (status) {
                is VpnStatus.MeshConnected -> if (status.deviceNames)
                    "Selected device routes and device-name DNS are active. Other DNS uses Android’s resolver on the current network. Internet routing is unchanged."
                    else "Only the selected device host routes use Centeral. Internet routing and DNS are unchanged."
                is VpnStatus.SubnetConnected -> "Only the approved IPv4 prefix " + status.prefix +
                    " uses Centeral. Internet routing and DNS are unchanged."
                is VpnStatus.Connected -> (if (status.dualStack) "IPv4 and IPv6" else "IPv4") +
                    " internet traffic is using the approved device. Centeral's own connections stay on the underlying network."
                is VpnStatus.Suspended -> "Traffic remains blocked by the VPN while its connection is unavailable. Stop explicitly to restore normal routing."
                is VpnStatus.Connecting -> "Waiting for the selected device and Android. A request is not a connected VPN."
                is VpnStatus.AwaitingDnsApproval -> "Review the selected device's DNS service before routing starts."
                is VpnStatus.CleanupPending -> status.reason
                is VpnStatus.Failed -> status.reason
                else -> "Your internet connection is using its normal route."
            })
            hint(when (status) {
                is VpnStatus.MeshConnected -> "IPv4 device connections only. Other IPv4 and IPv6 traffic keeps its normal routing."
                is VpnStatus.SubnetConnected -> "Only the approved IPv4 prefix uses Centeral. Other IPv4 and IPv6 traffic keeps its normal routing."
                else -> "While connected, IPv6 is blocked unless you require it and the exit device offers it. Always-on and lockdown are unavailable."
            })
            if (!stopped || state.consent != null || state.loading) {
                button(if (stopped && state.consent == null) "Cancel request" else "Stop", action = model::stop)
            }
            if ((status as? VpnStatus.Suspended)?.allowRetry == true)
                button("Retry connection", enabled && !state.loading, action = model::reconnect)
            if ((stopped && state.pendingCleanup) || status is VpnStatus.CleanupPending)
                button("Retry cleanup", enabled, action = model::retryCleanup)
            button("Refresh devices", enabled && !state.loading && state.consent == null, action = model::refresh)
        }
    }

    private fun NetworkRows.renderSweep(state: InternetRoutingState, candidate: InternetHostObservation?) {
        val result = state.deviceSweep
        val checking = state.checkingDevices
        val unavailable = state.deviceSweepUnavailable
        checkButton = button(if (result != null && result.checked > 0 && result.checked < result.total)
            "Check next devices" else "Check my devices", !checking && !unavailable,
            key = "check-devices", action = model::checkMyDevices)
        val progress = when {
            checking -> "Checking sharing status for your connected devices…"
            unavailable -> "Sharing status could not be checked. Refresh devices, then start a new check."
            result?.let { it.total > 0 && it.checked == 0 } == true -> "Sharing status checks could not start. Try again."
            result?.total == 0 -> "No connected linked devices to check."
            result != null -> "Device checks: " + result.checked + " of " + result.total
            else -> null
        }
        if (progress != null) text(progress, BODY_SMALL, CenteralTextTone.MUTED, live = true)
        if (!checking && result != null && result.checked > 0) {
            hint(candidate?.device?.let { "Accepting requests · " + it.name + " · Device " + it.device.take(8) + "…" }
                ?: "No device is currently confirmed to accept requests.")
            val find = currentFind?.takeIf { pendingReveal == null }
            if (find != null) {
                val device = find.device
                findButton = button("Find " + device.name + " in list", key = "find-device") {
                    val roster = state.choices
                    if (roster != null && needsReveal(device)) {
                        reveal(InternetPickerReveal(roster, device, find, findButton?.hasFocus() == true))
                    }
                }.apply { contentDescription = "Find " + device.name + ", " + device.accountName + ", device " + device.device + " in list" }
            }
        }
    }

    private fun renderReviews(
        state: InternetRoutingState,
        selected: InternetDevice?,
        observation: InternetHostObservation?,
        systemDns: VpnSystemDnsReview?,
        canRequest: Boolean,
        status: VpnStatus,
    ) {
        val review = connectionReview
        if (review == null) reviewSheet.close() else {
            val current = !expiredAtClick && review.owner == state.choices?.owner &&
                review.device == selected && review.systemDns == systemDns
            reviewSheet.bind(review, "Request internet access?", true, { cancelReview(selected) }, content = {
                text(review.device.name)
                text(review.device.accountName)
                hostLabel(observation)
                text(if (review.privateNetwork) "Request internet and local-network access." else "Request internet access only.")
                review.systemDns?.let {
                    text("Use the selected exit device's Android system DNS. Tunnel DNS address " + it.offer.endpoint + ".")
                }
                if (!current) text("The selected device or DNS offer changed. Cancel and review the connection again.")
                text("Android will ask for VPN permission if needed. The selected device's owner must approve your request.")
                text(if (review.requireIpv6) "Connect only if the exit offers both IPv4 and IPv6." else "Route IPv4 and block IPv6.")
                text("Centeral itself stays on the underlying network.")
                hint("Account " + review.device.account)
                hint("Device " + review.device.device)
            }, buttons = {
                button("Request access", canRequest && current, CenteralButtonTier.FILLED) {
                    val liveOffer = observation?.review(state.choices?.localDevice, SystemClock.elapsedRealtime())
                    if (liveOffer == review.systemDns) {
                        connectionReview = null
                        reviewSheet.close()
                        model.request(review.device, review.privateNetwork, review.requireIpv6, review.systemDns, review.owner)
                        render()
                    } else {
                        expiredAtClick = true
                        render()
                    }
                }
                button("Cancel", tier = CenteralButtonTier.TEXT) { cancelReview(selected) }
            })
        }

        val dns = status as? VpnStatus.AwaitingDnsApproval
        if (dns == null) dnsSheet.close() else dnsSheet.bind(
            dns.token, if (dns.systemProxy) "Use the selected exit device's Android system DNS?" else "Use this device's DNS service?",
            true, model::stop, content = {
                if (dns.systemProxy) {
                    text("The approved device will resolve requests with Android system DNS.")
                    text("Tunnel DNS address " + dns.resolvers.single() + ". TCP and UDP port 53 only.")
                } else {
                    text("The approved device offers these DNS resolvers:")
                    dns.resolvers.forEach { text(it) }
                    text("Allow DNS requests only, on TCP and UDP port 53. This does not grant other access to the device's private network.")
                }
            }, buttons = {
                button("Allow DNS", enabled, CenteralButtonTier.FILLED) { model.approveDns(dns.token) }
                button("Stop connection", tier = CenteralButtonTier.TEXT, action = model::stop)
            },
        )
    }

    override fun onDetachedFromWindow() {
        stopPresentation()
        reviewSheet.close()
        dnsSheet.close()
        super.onDetachedFromWindow()
    }

    override fun close() {
        if (closed) return
        closed = true
        stopPresentation()
        reviewSheet.close()
        dnsSheet.close()
    }

    private fun stopPresentation() {
        val observing = hostAdmission.value != null
        renderScope = null
        removeCallbacks(updateFindAfterLayout)
        expireJob?.cancel()
        expireJob = null
        expiry = null
        hostAdmission.value = null
        if (observing) model.selectHostObservation(null)
        setSweepVisible(false)
        pendingReveal = null
    }
}

private fun NetworkRows.hostLabel(report: InternetHostObservation?) {
    hint((report?.current(SystemClock.elapsedRealtime()) ?: InternetHostAvailability.Unknown).label)
    hint("Status received here expires quickly and may lag behind the device. Each request still needs approval.")
}
private fun statusTitle(status: VpnStatus): String = when (status) {
    is VpnStatus.Stopped -> "Not routing"
    is VpnStatus.Connecting -> "Connecting…"
    is VpnStatus.Connected -> "Routing through the approved device"
    is VpnStatus.MeshConnected -> "Selected device routes active"
    is VpnStatus.SubnetConnected -> "Approved network route active"
    is VpnStatus.Suspended -> "Connection interrupted — traffic blocked"
    is VpnStatus.AwaitingDnsApproval -> "DNS approval needed"
    is VpnStatus.CleanupPending -> "Cleanup needs attention"
    is VpnStatus.Failed -> "Connection unavailable"
}
