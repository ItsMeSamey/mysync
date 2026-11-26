package com.smallthingz.centeral

import android.graphics.Rect
import android.graphics.Typeface
import android.os.Bundle
import android.text.InputType
import android.view.Choreographer
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import androidx.core.view.ViewCompat
import androidx.core.view.doOnLayout
import androidx.core.view.isVisible
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeDialog
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import com.smallthingz.centeral.nativeui.CenteralTextTone
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch
import smallthingz.ui.components.NativeChip
import smallthingz.ui.components.NativeChoiceSemantics
import smallthingz.ui.components.NativeForeground
import smallthingz.ui.components.NativeIndeterminateLinearProgress
import smallthingz.ui.components.NativeMaterialButtonView
import smallthingz.ui.interaction.view.readCachedAnimatorDurationScale
import smallthingz.ui.platform.AndroidUiFrameClock
import smallthingz.ui.scroll.NativeVerticalViewport
import smallthingz.ui.text.NativeTypographyRole
import smallthingz.ui.text.NativeTypographyRole.BODY_SMALL
import smallthingz.ui.text.NativeTypographyRole.HEADLINE_SMALL
import smallthingz.ui.text.NativeTypographyRole.LABEL_MEDIUM
import smallthingz.ui.text.NativeTypographyRole.TITLE_MEDIUM
import smallthingz.ui.text.NativeTypographyRole.TITLE_SMALL
import smallthingz.ui.text.font.FontFamily
import smallthingz.ui.text.view.ParagraphView

/** The activity retains and binds the model independently of this view and its polling. */
internal class BuiltInTunnels(
    private val ui: CenteralNativeUi,
    private val model: BuiltInTunnelModel,
    savedState: Bundle? = null,
) : FrameLayout(ui.context), AutoCloseable {
    private val binding = MutableStateFlow<BuiltInTunnelBinding?>(null)
    private var enabled = false
    private var closed = false
    private var observation: Job? = null
    private var started: Any? = null

    private var ownerAccount = savedState?.getString("account")
    private var ownerGeneration = savedState?.getLong("accountGeneration")
    private var draft = savedState?.getBundle("publication")?.let(::PublicationDraft)
    private var accessId = savedState?.getString("accessId")
    private var accessScroll = savedState?.getInt("accessScroll") ?: 0
    private var removeId = savedState?.getString("removeId")
    private var restoreScroll = savedState?.getInt("scroll")?.takeIf { it > 0 }
    private val dialogs = mutableListOf<OpenDialog>()

    private val publish = ui.button("Publish service", enabled = false) {}
    private val refresh = ui.button("Refresh", enabled = false, tier = CenteralButtonTier.OUTLINED) {}
    private val progressHost = FrameLayout(context).apply { isVisible = false }
    private val progress = ui.environment.let { env ->
        NativeIndeterminateLinearProgress(
            context, env.palette.primary, env.palette.secondaryContainer, env.textDensity.density,
            AndroidUiFrameClock(Choreographer.getInstance()), ui.scope,
            { readCachedAnimatorDurationScale(context) },
        )
    }
    private val errorText = liveText(CenteralTextTone.ERROR)
    private val retry = textButton("Retry cleanup / refresh")
    private val dismissError = textButton("Dismiss")
    private val error = ui.column(errorText, ui.column(retry, dismissError, gapDp = 4), gapDp = 4)
    private val notice = liveText()
    private val unloaded = ui.text("Open Tunnels to load your services.")
    private val persistent = TunnelRows(PersistentTunnelView::id, ::persistentCard)
    private val persistentSection = ui.column(heading("Local ports"), persistent.view)
    private val connections = TunnelRows(BuiltInForward::id, ::connectionCard)
    private val connectionsSection = ui.column(heading("Local connections"), connections.view)
    private val remoteEmpty = ui.text(
        "No shared services yet. Publish a service on another linked device, or ask a group admin to share one.",
        tone = CenteralTextTone.MUTED,
    )
    private val remote = TunnelRows({ descriptor: TunnelDescriptor -> descriptor }, ::remoteCard)
    private val localEmpty = ui.text("No services published from this device.")
    private val local = TunnelRows(LocalBuiltInTunnel::id, ::localCard)
    private val content = ui.column(
        heading("Connect your services", HEADLINE_SMALL),
        ui.text("Share a service from this device or open a service shared with you.", tone = CenteralTextTone.MUTED),
        ui.column(publish, refresh), progressHost, error, notice, unloaded, persistentSection, connectionsSection,
        heading("Shared with you"), remoteEmpty, remote.view, ui.divider(), heading("On this device"),
        ui.text("Your linked devices have access automatically. Sharing with a group is explicit.", tone = CenteralTextTone.MUTED),
        localEmpty, local.view, gapDp = 16,
    ).apply { setPaddingRelative(0, dp(12), 0, dp(12)) }
    private val scroll = ui.scroll(content)
    private val paletteLease = ui.observePalette {
        bindProgressPalette()
        dialogs.forEach { it.bindPalette() }
        remote.forEachRow { it.bindPalette() }
    }

    private val startObserving = Runnable {
        if (closed || !isAttachedToWindow) return@Runnable
        observation = ui.scope.launch {
            ui.activity.repeatOnLifecycle(Lifecycle.State.STARTED) {
                val session = Any()
                started = session
                try {
                    launch {
                        binding.collectLatest { bound ->
                            if (bound == null) return@collectLatest
                            while (true) {
                                delay(1_000)
                                if (started === session && binding.value == bound) model.poll()
                            }
                        }
                    }
                    model.uiState.collect {
                        if (started === session) render()
                    }
                } finally {
                    if (started === session) stopPresentation()
                }
            }
        }
    }

    init {
        bindProgressPalette()
        addView(scroll, LayoutParams(MATCH_PARENT, MATCH_PARENT))
    }

    fun bind(binding: BuiltInTunnelBinding, enabled: Boolean) {
        if (closed) return
        if (ownerAccount != binding.accountId || ownerGeneration != binding.accountGeneration) {
            draft = null
            accessId = null
            accessScroll = 0
            removeId = null
            ownerAccount = binding.accountId
            ownerGeneration = binding.accountGeneration
            closeDialogsFrom(0)
        }
        if (this.binding.value != null && this.binding.value != binding) remote.clear()
        this.enabled = enabled
        this.binding.value = binding
        render()
    }

    fun saveState(): Bundle {
        saveDialogPositions()
        return Bundle().apply {
            putString("account", ownerAccount)
            ownerGeneration?.let { putLong("accountGeneration", it) }
            putInt("scroll", restoreScroll ?: scroll.saveScrollPosition())
            putString("accessId", accessId)
            putInt("accessScroll", accessScroll)
            putString("removeId", removeId)
            draft?.let { putBundle("publication", it.save()) }
        }
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        if (!closed) post(startObserving)
    }

    override fun onDetachedFromWindow() {
        endObservation()
        super.onDetachedFromWindow()
    }

    override fun close() {
        if (closed) return
        closed = true
        endObservation()
        paletteLease.close()
        ui.release(this)
    }

    private fun endObservation() {
        removeCallbacks(startObserving)
        val job = observation
        observation = null
        try {
            stopPresentation()
        } finally {
            job?.cancel()
        }
    }

    private fun stopPresentation() {
        started = null
        saveDialogPositions()
        closeDialogsFrom(0)
        showProgress(false)
    }

    private fun render() {
        val bound = binding.value ?: return
        if (started == null || !isAttachedToWindow || closed) return
        var state = model.state
        draft?.let {
            if (it.submitted && !state.busy) {
                it.submitted = false
                if (state.publicationRevision > it.submittedRevision) {
                    draft = null
                    model.dismissPublicationValidationError()
                    state = model.state
                }
            }
        }
        val active = enabled && !state.busy

        bindAction(publish, "Publish service", active, bound) {
            model.dismissPublicationValidationError()
            draft = PublicationDraft()
            render()
        }
        bindAction(refresh, "Refresh", active, bound, model::refresh)
        showProgress(state.busy)
        error.isVisible = state.error != null
        errorText.showText(state.error)
        bindAction(retry, "Retry cleanup / refresh", active, bound, model::refresh)
        ui.bindButton(dismissError, "Dismiss") {
            if (isCurrent(bound)) model.dismissError()
        }
        notice.showText(state.notice)
        unloaded.isVisible = !state.loaded && !state.busy && state.error == null

        persistentSection.isVisible = state.persistentForwards.isNotEmpty()
        persistent.bind(state.persistentForwards, state, bound, active)
        connectionsSection.isVisible = state.forwards.isNotEmpty()
        connections.bind(state.forwards, state, bound, active)
        remoteEmpty.isVisible = state.loaded && state.catalog.remote.isEmpty()
        remote.bind(state.catalog.remote, state, bound, active)
        localEmpty.isVisible = state.loaded && state.catalog.local.isEmpty()
        local.bind(state.catalog.local, state, bound, active)
        if (state.loaded) restoreScroll?.let {
            scroll.viewport.requestLayout()
            scroll.scrollToPosition(it)
            restoreScroll = null
        }
        bindDialogs(state, bound, active)
    }

    private fun bindProgressPalette() {
        val env = ui.environment
        NativeForeground.bindProgress(progress, env.palette.pageControls)
        progress.bindColors(env.palette.primary, env.palette.secondaryContainer, env.textDensity.density)
    }

    private fun showProgress(visible: Boolean) {
        progressHost.isVisible = visible
        if (visible && progress.parent == null) {
            progressHost.addView(progress, LayoutParams(MATCH_PARENT, WRAP_CONTENT))
        } else if (!visible && progress.parent != null) {
            progressHost.removeView(progress)
        }
    }

    private fun isCurrent(bound: BuiltInTunnelBinding): Boolean =
        !closed && started != null && isAttachedToWindow && binding.value == bound

    private fun canAct(bound: BuiltInTunnelBinding): Boolean = isCurrent(bound) && enabled && !model.state.busy

    private fun bindAction(
        button: NativeMaterialButtonView,
        label: String,
        active: Boolean,
        bound: BuiltInTunnelBinding,
        action: () -> Unit,
    ) {
        ui.bindButton(button, label, active) { if (canAct(bound)) action() }
    }

    private fun persistentCard(): TunnelRow<PersistentTunnelView> {
        val title = heading("")
        val transport = ui.text("", LABEL_MEDIUM)
        val status = ui.text("", tone = CenteralTextTone.MUTED)
        val address = selectable("")
        val addressHint = ui.text("", BODY_SMALL)
        val counts = ui.text("", BODY_SMALL)
        val cleanup = ui.text("", BODY_SMALL)
        val udpHint = ui.text("Stop closes this local port. It does not stop the service on the other device.", BODY_SMALL)
        val close = textButton("")
        val issue = ui.text("", BODY_SMALL, CenteralTextTone.MUTED)
        val view = card(title, transport, status, address, addressHint, counts, cleanup, udpHint, close, issue)
        return TunnelRow(view) { forward, _, bound, active ->
            val udp = forward.transport == "udp"
            title.setText(forward.name)
            transport.setText(if (udp) "UDP · Local port" else "TCP · Local listener")
            status.setText(when (forward.phase) {
                "open" -> if (udp) "Ready for local UDP clients" else "Listening for local connections"
                "pending" -> if (udp) "Opening UDP port" else "Opening listener"
                "closing" -> if (udp) "Finishing local UDP cleanup" else "Finishing connection cleanup"
                "interrupted" -> if (udp) "Original UDP cleanup is unresolved" else "Original listener cleanup is unresolved"
                else -> if (udp) "UDP port outcome needs recovery" else "Listener outcome needs recovery"
            })
            val endpoint = if (forward.host != null && forward.port != null) "${forward.host}:${forward.port}" else null
            address.showValue(endpoint)
            addressHint.showText(endpoint?.let {
                if (udp) "Use this loopback address in a local UDP client. Other apps on this device can also send to it."
                else "This address accepts repeated TCP connections. Each connection checks access to the remote service."
            })
            counts.setText(if (udp) "${forward.activeConnections} active clients · ${forward.acceptedConnections} clients admitted"
                else "${forward.activeConnections} active · ${forward.acceptedConnections} accepted")
            cleanup.showText(if (forward.cleanupConnections <= 0) null
                else if (udp) "${forward.cleanupConnections} UDP client(s) still need cleanup."
                else "${forward.cleanupConnections} connection(s) still need cleanup.")
            udpHint.isVisible = udp
            val label = if (forward.phase != "open") "Retry cleanup" else if (udp) "Stop local UDP port" else "Close listener"
            bindAction(close, label, active, bound) { model.closePersistent(forward) }
            issue.showText(forward.recordedError?.trim()?.takeIf { it.isNotEmpty() }?.let {
                val detail = if (it == "TCP admission cancelled") "Connection setup was cancelled" else it
                "Recorded connection issue · $detail"
            })
        }
    }

    private fun connectionCard(): TunnelRow<BuiltInForward> {
        val title = heading("")
        val status = ui.text("", tone = CenteralTextTone.MUTED)
        val address = selectable("")
        val hint = ui.text("One-use TCP address. It accepts one local connection; opening another service creates a new address.", BODY_SMALL)
        val close = textButton("")
        return TunnelRow(card(title, status, address, hint, close)) { forward, _, bound, active ->
            title.setText(forward.name)
            status.setText(when (forward.status) {
                "open" -> "Remote admitted"
                "requested" -> "Waiting for remote admission"
                "rejected" -> "Remote rejected the connection"
                "closed" -> "Connection closed"
                else -> "Connection status unavailable"
            })
            address.showValue(if (forward.status == "open") "${forward.host}:${forward.port}" else null)
            hint.isVisible = forward.status == "open"
            val label = if (forward.status == "closed" || forward.status == "rejected") "Dismiss" else "Close connection"
            bindAction(close, label, active, bound) { model.close(forward) }
        }
    }

    private fun remoteCard(): TunnelRow<TunnelDescriptor> {
        val title = heading("")
        val transport = ui.text("", tone = CenteralTextTone.MUTED)
        val hint = ui.text("Publishing does not guarantee this device is online.", BODY_SMALL)
        val account = ui.text("", BODY_SMALL)
        val device = ui.text("", BODY_SMALL)
        val fullAccount = selectable("")
        val fullDevice = selectable("")
        val identities = ui.column(fullAccount, fullDevice)
        val open = ui.button("", enabled = false) {}
        val details = textButton("Details")
        val detailsArea = ui.column(identities, open, details)
        val view = card(title, transport, hint, ui.column(account, device, gapDp = 4), detailsArea)
        var expanded = false
        var detailsEnabled = false
        val reveal = Runnable {
            if (details.hasFocus() && detailsArea.isAttachedToWindow && detailsArea.isLaidOut) {
                detailsArea.requestRectangleOnScreen(Rect(0, 0, detailsArea.width, detailsArea.height), false)
            }
        }
        details.setOnFocusChangeListener { _, focused -> if (focused) detailsArea.post(reveal) }
        detailsArea.addOnLayoutChangeListener { _, l, t, r, b, oldL, oldT, oldR, oldB ->
            if (details.hasFocus() && (r - l != oldR - oldL || b - t != oldB - oldT)) detailsArea.post(reveal)
        }
        val bindDetailsEnabled = {
            details.isEnabled = detailsEnabled
            details.label.alpha = if (detailsEnabled) 1f else .38f
        }
        val bindPreviewTypography = {
            val env = ui.environment
            val style = env.appearance.typography[BODY_SMALL].copy(fontFamily = FontFamily.Monospace)
            account.setTypography(style, env.textDensity, env.sharedFontResolver)
            device.setTypography(style, env.textDensity, env.sharedFontResolver)
        }
        bindPreviewTypography()
        return TunnelRow(view, bindPalette = {
            bindPreviewTypography()
            bindDetailsEnabled()
        }) { descriptor, state, bound, active ->
            view.tag = "shared-service:${descriptor.accountId}:${descriptor.deviceId}:${descriptor.serviceId}:${descriptor.tunnelId}:${descriptor.transport}"
            title.setText(descriptor.name)
            transport.setText(descriptor.transport.uppercase() + " · Published")
            val accountLabel = "Account " + descriptor.accountId
            val deviceLabel = "Device " + descriptor.deviceId
            account.setText("Account " + tunnelIdentityPreview(descriptor.accountId))
            account.contentDescription = accountLabel
            device.setText("Device " + tunnelIdentityPreview(descriptor.deviceId))
            device.contentDescription = deviceLabel
            fullAccount.showValue(accountLabel)
            fullDevice.showValue(deviceLabel)
            identities.isVisible = expanded
            val openLabel = when (descriptor.transport) {
                "tcp" -> "Open TCP listener"
                "udp" -> "Open UDP port"
                else -> null
            }
            open.isVisible = openLabel != null
            bindAction(open, openLabel.orEmpty(), active && openLabel != null, bound) { model.open(descriptor) }

            details.contentDescription = "Identity details for " + descriptor.name
            ViewCompat.setStateDescription(details, if (expanded) "Expanded" else "Collapsed")
            // Keep keyboard focus on the same control during Refresh while suppressing activation.
            ui.bindButton(details, if (expanded) "Hide details" else "Details", enabled = true) {
                if (canAct(bound) && model.state === state && descriptor in model.state.catalog.remote) {
                    expanded = !expanded
                    render()
                    detailsArea.post(reveal)
                }
            }
            detailsEnabled = active
            bindDetailsEnabled()
        }
    }

    private fun localCard(): TunnelRow<LocalBuiltInTunnel> {
        val title = heading("")
        val address = selectable("")
        val sharing = ui.text("", tone = CenteralTextTone.MUTED)
        val incomplete = ui.text(
            "A group access update is incomplete. Open Sharing to retry or remove it.", tone = CenteralTextTone.ERROR,
        )
        val access = ui.button("Sharing", enabled = false, tier = CenteralButtonTier.OUTLINED) {}
        val stop = textButton("Stop")
        return TunnelRow(card(title, address, sharing, incomplete, ui.column(access, stop, gapDp = 4))) { item, _, bound, active ->
            title.setText(item.name)
            address.showValue(item.transport.uppercase() + " · " + item.host + ":" + item.port)
            val complete = item.allowedGroups.intersect(item.sharedGroups).size
            sharing.setText(if (complete == 0) "Linked devices only" else "Shared with $complete group(s)")
            incomplete.isVisible = item.allowedGroups != item.sharedGroups
            bindAction(access, "Sharing", active, bound) {
                if (accessId != item.id) accessScroll = 0
                accessId = item.id
                render()
            }
            bindAction(stop, "Stop", active, bound) {
                removeId = item.id
                render()
            }
        }
    }

    private fun bindDialogs(state: BuiltInTunnelUiState, bound: BuiltInTunnelBinding, active: Boolean) {
        val publication = draft
        val access = state.catalog.local.firstOrNull { it.id == accessId }
        val removal = state.catalog.local.firstOrNull { it.id == removeId }
        val wanted = listOfNotNull(
            publication?.let { DialogKey(DialogKind.PUBLICATION) },
            access?.let { DialogKey(DialogKind.ACCESS, it.id) },
            removal?.let { DialogKey(DialogKind.REMOVAL, it.id) },
        )
        val retained = dialogs.map { it.key }.zip(wanted).takeWhile { (open, next) -> open == next }.size
        if (retained < dialogs.size) {
            saveDialogPositions()
            closeDialogsFrom(retained)
        }
        wanted.forEachIndexed { index, key ->
            val existing = dialogs.getOrNull(index)
            val dialog = existing ?: when (key.kind) {
                DialogKind.PUBLICATION -> publishDialog(key, checkNotNull(publication))
                DialogKind.ACCESS -> accessDialog(key, checkNotNull(access))
                DialogKind.REMOVAL -> removalDialog(key, checkNotNull(removal))
            }.also { dialogs += it }
            dialog.handle.setDismissalAllowed(!state.busy)
            dialog.bind(state, bound, active)
            if (existing == null) {
                when (key.kind) {
                    DialogKind.PUBLICATION -> dialog.restorePosition(checkNotNull(publication).scroll)
                    DialogKind.ACCESS -> dialog.restorePosition(accessScroll)
                    DialogKind.REMOVAL -> Unit
                }
            }
        }
    }

    private fun publishDialog(key: DialogKey, draft: PublicationDraft): OpenDialog {
        val name = ui.field("Service name", draft.name) {}.apply { editor.setRawInputType(InputType.TYPE_CLASS_TEXT) }
        val host = ui.field("Host or IP address", draft.host) {}.apply { editor.setRawInputType(InputType.TYPE_CLASS_TEXT) }
        val port = ui.field("Port", draft.port) {}.apply {
            editor.setRawInputType(InputType.TYPE_CLASS_NUMBER)
        }
        val tcp = NativeChip(context, ui.environment.palette.pageControls, semantics = NativeChoiceSemantics.RADIO)
        val udp = NativeChip(context, ui.environment.palette.pageControls, semantics = NativeChoiceSemantics.RADIO)
        val udpHint = ui.text(
            "Linked devices with UDP forwarding support can open a local UDP port for this service.", BODY_SMALL,
        )
        val form = ui.column(
            ui.text("Use the host and port of a service already running on this device. It will be published for this app session."),
            name, host, port, ui.row(tcp, udp),
            ui.text("Only linked devices can access a new service. Use Sharing afterward to grant group access.", BODY_SMALL),
            udpHint, gapDp = 12,
        )
        val feedback = liveText(CenteralTextTone.ERROR)
        val feedbackScroll = ui.scroll(feedback)
        val feedbackBox = object : FrameLayout(context) {
            override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
                val maximum = if (MeasureSpec.getMode(heightMeasureSpec) == MeasureSpec.UNSPECIFIED) dp(96)
                else minOf(dp(96), MeasureSpec.getSize(heightMeasureSpec))
                super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(maximum, MeasureSpec.AT_MOST))
            }
        }.apply {
            addView(feedbackScroll, LayoutParams(MATCH_PARENT, WRAP_CONTENT))
            isVisible = false
        }
        var feedbackMessage: String? = null
        val confirm = ui.button("Publish", enabled = false) {}
        val cancel = textButton("Cancel")
        val handle = openDialog(key, "Publish a service", form, feedbackBox, confirm, cancel)
        return OpenDialog(key, handle, bindPalette = {
            tcp.applyPalette(ui.environment.palette.pageControls)
            udp.applyPalette(ui.environment.palette.pageControls)
        }, onClose = {
            tcp.close()
            udp.close()
        }) { state, bound, active ->
            ui.bindField(name, draft.name) { if (canAct(bound)) draft.name = it }
            ui.bindField(host, draft.host) { if (canAct(bound)) draft.host = it }
            ui.bindField(port, draft.port) {
                if (canAct(bound)) {
                    draft.port = it
                    model.dismissPublicationValidationError()
                }
            }
            name.isEnabled = active
            host.isEnabled = active
            port.isEnabled = active
            tcp.bind("TCP", draft.transport == "tcp", active)
            udp.bind("UDP", draft.transport == "udp", active)
            tcp.onActivationRequest = {
                if (canAct(bound)) {
                    draft.transport = "tcp"
                    render()
                    true
                } else false
            }
            udp.onActivationRequest = {
                if (canAct(bound)) {
                    draft.transport = "udp"
                    render()
                    true
                } else false
            }
            udpHint.isVisible = draft.transport == "udp"
            val message = listOfNotNull(state.publicationValidationError, state.error)
                .distinct().joinToString("\n").takeIf { it.isNotEmpty() }
            if (message != feedbackMessage) {
                feedbackMessage = message
                feedbackBox.isVisible = message != null
                feedback.showText(message)
                feedbackScroll.scrollToPosition(0)
            }
            bindAction(confirm, "Publish", active, bound) {
                draft.submittedRevision = state.publicationRevision
                draft.submitted = true
                model.publish(draft.name, draft.host, draft.port, draft.transport)
                render()
            }
            ui.bindButton(cancel, "Cancel", !state.busy) { requestDismiss(handle, bound) }
        }
    }

    private fun accessDialog(key: DialogKey, initial: LocalBuiltInTunnel): OpenDialog {
        val noGroups = ui.text("Create a group in People before sharing this service.")
        val error = liveText(CenteralTextTone.ERROR)
        val groups = TunnelRows({ item: GroupAccess -> item.group.id }, ::groupRow)
        val done = textButton("Done")
        val body = ui.column(ui.text("Linked devices already have access."), noGroups, error, groups.view, gapDp = 12)
        val handle = openDialog(key, "Share " + initial.name, body, done)
        return OpenDialog(key, handle) { state, bound, active ->
            val item = state.catalog.local.firstOrNull { it.id == key.id } ?: return@OpenDialog
            handle.setTitle("Share " + item.name)
            noGroups.isVisible = state.catalog.groups.isEmpty()
            error.showText(state.error)
            groups.bind(state.catalog.groups.map { GroupAccess(item, it) }, state, bound, active)
            ui.bindButton(done, "Done", !state.busy) { requestDismiss(handle, bound) }
        }
    }

    private fun groupRow(): TunnelRow<GroupAccess> {
        val title = heading("", TITLE_SMALL)
        val status = ui.text("", BODY_SMALL)
        val admin = ui.text("Only group admins can change sharing.", BODY_SMALL)
        val share = textButton("Share")
        val remove = textButton("Remove access")
        val view = ui.column(title, status, admin, share, remove, gapDp = 4)
        return TunnelRow(view) { (item, group), _, bound, active ->
            val granted = group.id in item.allowedGroups
            val shared = group.id in item.sharedGroups
            title.setText(group.name)
            status.setText(when {
                granted && shared -> "Shared"
                !granted && !shared -> "Not shared"
                granted -> "Access granted; catalog sharing is incomplete"
                else -> "Access removed; catalog removal is incomplete"
            })
            admin.isVisible = !group.canShare
            share.isVisible = !granted || !shared
            remove.isVisible = granted || shared
            bindAction(share, if (granted != shared) "Retry sharing" else "Share",
                active && group.canShare, bound) { model.setGroup(item, group, true) }
            bindAction(remove, "Remove access", active && group.canShare, bound) { model.setGroup(item, group, false) }
        }
    }

    private fun removalDialog(key: DialogKey, initial: LocalBuiltInTunnel): OpenDialog {
        val confirm = textButton("Stop tunnel")
        val cancel = textButton("Cancel")
        val body = ui.text("This closes the published tunnel and removes its availability from linked devices and shared groups. The local service itself keeps running.")
        val handle = openDialog(key, "Stop " + initial.name + "?", body, confirm, cancel)
        return OpenDialog(key, handle) { state, bound, active ->
            val item = state.catalog.local.firstOrNull { it.id == key.id } ?: return@OpenDialog
            handle.setTitle("Stop " + item.name + "?")
            bindAction(confirm, "Stop tunnel", active, bound) {
                removeId = null
                render()
                model.remove(item)
            }
            ui.bindButton(cancel, "Cancel", !state.busy) { requestDismiss(handle, bound) }
        }
    }

    private fun openDialog(key: DialogKey, title: String, content: View, vararg buttons: View): CenteralNativeDialog =
        ui.dialog(title, onDismiss = {
            if (dialogs.lastOrNull()?.key == key) {
                when (key.kind) {
                    DialogKind.PUBLICATION -> {
                        draft = null
                        model.dismissPublicationValidationError()
                    }
                    DialogKind.ACCESS -> {
                        accessId = null
                        accessScroll = 0
                    }
                    DialogKind.REMOVAL -> removeId = null
                }
                render()
            }
        }, anchor = dialogs.lastOrNull()?.handle?.body ?: this) {
            body.addView(content)
            buttons.forEach { actions.addView(it) }
        }

    private fun requestDismiss(dialog: CenteralNativeDialog, bound: BuiltInTunnelBinding) {
        if (isCurrent(bound) && !model.state.busy) dialog.requestDismiss()
    }

    private fun saveDialogPositions() {
        dialogs.forEach { dialog ->
            val position = dialog.savePosition() ?: return@forEach
            when (dialog.key.kind) {
                DialogKind.PUBLICATION -> draft?.scroll = position
                DialogKind.ACCESS -> if (accessId == dialog.key.id) accessScroll = position
                DialogKind.REMOVAL -> Unit
            }
        }
    }

    private fun closeDialogsFrom(index: Int) {
        for (i in dialogs.lastIndex downTo index) {
            val dialog = dialogs.removeAt(i)
            try {
                dialog.handle.close()
            } finally {
                dialog.onClose()
            }
        }
    }

    private fun card(vararg children: View): View = ui.group(ui.column(*children).apply {
        val inset = dp(16)
        setPaddingRelative(inset, inset, inset, inset)
    })

    private fun heading(value: String, role: NativeTypographyRole = TITLE_MEDIUM) =
        ui.text(value, role).apply { ViewCompat.setAccessibilityHeading(this, true) }

    private fun liveText(tone: CenteralTextTone = CenteralTextTone.DEFAULT) =
        ui.text("", tone = tone).apply { accessibilityLiveRegion = ACCESSIBILITY_LIVE_REGION_POLITE }

    private fun textButton(label: String) = ui.button(label, enabled = false, tier = CenteralButtonTier.TEXT) {}

    private fun selectable(value: String) = ui.selectableText(value).apply { typeface = Typeface.MONOSPACE }

    private fun ParagraphView.showText(value: String?) {
        isVisible = value != null
        setText(value.orEmpty())
    }

    private fun TextView.showValue(value: String?) {
        if (value != null && text.toString() != value) text = value
        isVisible = value != null
    }

    private fun dp(value: Int): Int = (resources.displayMetrics.density * value + .5f).toInt()

    private inner class TunnelRows<K, T>(
        private val key: (T) -> K,
        private val create: () -> TunnelRow<T>,
    ) {
        val view = ui.column()
        private val rows = mutableMapOf<K, TunnelRow<T>>()

        fun bind(items: List<T>, state: BuiltInTunnelUiState, bound: BuiltInTunnelBinding, active: Boolean) {
            val keys = items.map(key).toSet()
            (rows.keys - keys).forEach { remove(it) }
            items.forEachIndexed { index, item ->
                val row = rows.getOrPut(key(item), create)
                if (view.getChildAt(index) !== row.view) {
                    if (row.view.parent === view) view.removeView(row.view)
                    val params = LinearLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT)
                    params.topMargin = if (index == 0) 0 else dp(8)
                    view.addView(row.view, index, params)
                } else {
                    val params = row.view.layoutParams as LinearLayout.LayoutParams
                    val margin = if (index == 0) 0 else dp(8)
                    if (params.topMargin != margin) {
                        params.topMargin = margin
                        row.view.layoutParams = params
                    }
                }
                row.bind(item, state, bound, active)
            }
            view.isVisible = items.isNotEmpty()
        }

        fun forEachRow(block: (TunnelRow<T>) -> Unit) = rows.values.forEach(block)

        fun clear() = rows.keys.toList().forEach(::remove)

        private fun remove(key: K) {
            val row = rows.remove(key) ?: return
            view.removeView(row.view)
            ui.release(row.view)
        }
    }

    private class TunnelRow<T>(
        val view: View,
        val bindPalette: () -> Unit = {},
        val bind: (T, BuiltInTunnelUiState, BuiltInTunnelBinding, Boolean) -> Unit,
    )

    private enum class DialogKind { PUBLICATION, ACCESS, REMOVAL }

    private data class DialogKey(val kind: DialogKind, val id: String? = null)

    private class OpenDialog(
        val key: DialogKey,
        val handle: CenteralNativeDialog,
        val bindPalette: () -> Unit = {},
        val onClose: () -> Unit = {},
        val bind: (BuiltInTunnelUiState, BuiltInTunnelBinding, Boolean) -> Unit,
    ) {
        // The shared sheet owns the viewport, including its focus and gesture handling.
        private val viewport = generateSequence<View>(handle.body) { it.parent as? View }
            .filterIsInstance<NativeVerticalViewport>().firstOrNull()

        fun savePosition(): Int? = viewport?.takeIf { it.isLaidOut }?.saveScrollPosition()

        fun restorePosition(position: Int) {
            if (position <= 0) return
            val target = viewport ?: return
            target.doOnLayout {
                val state = target.state
                state.scrollBy((position - state.value).toFloat())
            }
        }
    }

    private data class GroupAccess(val local: LocalBuiltInTunnel, val group: BuiltInTunnelGroup)

    private class PublicationDraft(saved: Bundle? = null) {
        var name = saved?.getString("name").orEmpty()
        var host = saved?.getString("host") ?: "127.0.0.1"
        var port = saved?.getString("port").orEmpty()
        var transport = saved?.getString("transport") ?: "tcp"
        var submitted = saved?.getBoolean("submitted") ?: false
        var submittedRevision = saved?.getLong("submittedRevision") ?: 0
        var scroll = saved?.getInt("scroll") ?: 0

        fun save() = Bundle().apply {
            putString("name", name)
            putString("host", host)
            putString("port", port)
            putString("transport", transport)
            putBoolean("submitted", submitted)
            putLong("submittedRevision", submittedRevision)
            putInt("scroll", scroll)
        }
    }
}

// Descriptor validation restricts both identifiers to ASCII.
private fun tunnelIdentityPreview(value: String): String =
    if (value.length <= 16) value else value.take(8) + "…" + value.takeLast(4)
