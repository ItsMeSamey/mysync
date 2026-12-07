package com.smallthingz.centeral.network

import android.widget.FrameLayout
import androidx.core.view.ViewCompat
import com.smallthingz.centeral.NetworkRows
import com.smallthingz.centeral.dp
import com.smallthingz.centeral.nativeui.CenteralButtonTier
import com.smallthingz.centeral.nativeui.CenteralNativeUi
import smallthingz.ui.text.NativeTypographyRole.TITLE_MEDIUM

/** The foreground owner supplies observed state and receives the exact selected action. */
internal class AndroidExitHostControls(ui: CenteralNativeUi) : FrameLayout(ui.context) {
    private val rows = NetworkRows(ui)
    private var approvedIdentity: Triple<String, String, String>? = null
    private var expanded = false

    init {
        val padding = ui.dp(16)
        rows.root.setPadding(padding, padding, padding, padding)
        addView(ui.group(rows.root), LayoutParams(-1, -2))
    }

    fun bind(
        state: AndroidExitHostLifecycle.State?,
        available: Boolean,
        problem: String?,
        enable: () -> Unit,
        acceptTransport: (AndroidExitHostLifecycle.TransportRequest) -> Unit,
        review: (AndroidExitHostLifecycle.Offer) -> Unit,
        confirm: (AndroidExitHostLifecycle.Offer) -> Unit,
        dismiss: () -> Unit,
        stop: () -> Unit,
        retryCleanup: () -> Unit,
    ) {
        val approved = when (state) {
            is AndroidExitHostLifecycle.State.Connecting -> state.offer
            is AndroidExitHostLifecycle.State.Serving -> state.offer
            else -> null
        }
        val identity = approved?.let { Triple(it.id, it.account, it.device) }
        if (approvedIdentity != identity) {
            expanded = false
            approvedIdentity = identity
        }
        fun render() = rows.render {
            text("Share this device’s Internet connection", TITLE_MEDIUM)
            when (state) {
                null, AndroidExitHostLifecycle.State.Stopped, is AndroidExitHostLifecycle.State.Unavailable -> {
                    text("IPv4 Internet access only. Each device needs your approval.")
                    ((state as? AndroidExitHostLifecycle.State.Unavailable)?.reason ?: problem)?.let { text(it) }
                    button("Start accepting requests", available, CenteralButtonTier.FILLED, action = enable)
                }
                AndroidExitHostLifecycle.State.Inactive -> {
                    text("Checking this device’s Internet connection…", live = true)
                    button("Stop", action = stop)
                }
                is AndroidExitHostLifecycle.State.Accepting -> {
                    if (state.incoming.isEmpty() && state.offers.isEmpty())
                        text("Waiting for a device to request Internet access.")
                    state.incoming.forEach { request ->
                        button("Open request from " + request.peerName, key = request) { acceptTransport(request) }
                    }
                    state.offers.forEach { offer ->
                        button("Review " + offer.peerName, key = offer) { review(offer) }
                    }
                    button("Stop accepting requests", action = stop)
                }
                is AndroidExitHostLifecycle.State.Review -> {
                    val offer = state.offer
                    text(if (offer.peerName == "Device " + offer.device) {
                        "Share this phone’s IPv4 Internet connection with the device below?"
                    } else {
                        "Allow " + offer.peerName + " to use this device for IPv4 Internet access?"
                    })
                    text("Account " + offer.account)
                    text("Device " + offer.device)
                    if (offer.usesAndroidSystemDns) {
                        text("DNS requests use this phone’s Android DNS settings.")
                        text("DNS address inside the tunnel: " + offer.resolvers.single())
                    } else text("DNS servers: " + offer.resolvers.joinToString())
                    button("Cancel and stop accepting", action = dismiss)
                    button("Allow Internet access", tier = CenteralButtonTier.FILLED) { confirm(offer) }
                }
                is AndroidExitHostLifecycle.State.Connecting -> {
                    text("Waiting for " + state.offer.peerName + " to connect…", live = true)
                    button("Stop", action = stop)
                }
                is AndroidExitHostLifecycle.State.Serving -> {
                    text("Sharing IPv4 Internet with " + state.offer.peerName + ".", live = true)
                    button("Stop sharing", action = stop)
                }
                AndroidExitHostLifecycle.State.Stopping -> text("Stopping Internet sharing…", live = true)
                AndroidExitHostLifecycle.State.CleanupPending -> {
                    text("Internet sharing is paused while the previous connection closes.", live = true)
                    button("Finish closing", action = retryCleanup)
                }
            }
            if (approved != null) {
                val disclosure = button(if (expanded) "Hide approved device identity" else "Approved device identity",
                    tier = CenteralButtonTier.TEXT, key = "approved-identity") {
                    expanded = !expanded
                    bind(state, available, problem, enable, acceptTransport, review, confirm, dismiss, stop, retryCleanup)
                }
                ViewCompat.setStateDescription(disclosure, if (expanded) "Expanded" else "Collapsed")
                if (expanded) {
                    text("Account " + approved.account)
                    text("Device " + approved.device)
                }
            }
        }
        render()
    }
}
