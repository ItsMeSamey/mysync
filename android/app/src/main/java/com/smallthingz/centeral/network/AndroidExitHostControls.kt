package com.smallthingz.centeral.network

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.material3.Button
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.unit.dp

/** The foreground owner supplies observed state and receives the exact selected action. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun AndroidExitHostControls(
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
    modifier: Modifier = Modifier,
) {
    Column(modifier, verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text("Share this device’s Internet connection")
        when (state) {
            null, AndroidExitHostLifecycle.State.Stopped, is AndroidExitHostLifecycle.State.Unavailable -> {
                Text("IPv4 Internet access only. Each device needs your approval.")
                ((state as? AndroidExitHostLifecycle.State.Unavailable)?.reason ?: problem)?.let { Text(it) }
                Button(onClick = enable, enabled = available) { Text("Start accepting requests") }
            }
            AndroidExitHostLifecycle.State.Inactive -> {
                Text("Checking this device’s Internet connection…")
                OutlinedButton(onClick = stop) { Text("Stop") }
            }
            is AndroidExitHostLifecycle.State.Accepting -> {
                if (state.incoming.isEmpty() && state.offers.isEmpty()) Text("Waiting for a device to request Internet access.")
                state.incoming.forEach { request ->
                    OutlinedButton(onClick = { acceptTransport(request) }) { Text("Open request from ${request.peerName}") }
                }
                state.offers.forEach { offer ->
                    OutlinedButton(onClick = { review(offer) }) { Text("Review ${offer.peerName}") }
                }
                OutlinedButton(onClick = stop) { Text("Stop accepting requests") }
            }
            is AndroidExitHostLifecycle.State.Review -> {
                val offer = state.offer
                Text(if (offer.peerName == "Device ${offer.device}") {
                    "Share this phone’s IPv4 Internet connection with the device below?"
                } else {
                    "Allow ${offer.peerName} to use this device for IPv4 Internet access?"
                })
                Text("Account ${state.offer.account}")
                Text("Device ${state.offer.device}")
                if (state.offer.usesAndroidSystemDns) {
                    Text("DNS requests use this phone’s Android DNS settings.")
                    Text("DNS address inside the tunnel: ${state.offer.resolvers.single()}")
                } else Text("DNS servers: ${state.offer.resolvers.joinToString()}")
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(onClick = dismiss) { Text("Cancel and stop accepting") }
                    Button(onClick = { confirm(state.offer) }) { Text("Allow Internet access") }
                }
            }
            is AndroidExitHostLifecycle.State.Connecting -> {
                Text("Waiting for ${state.offer.peerName} to connect…")
                OutlinedButton(onClick = stop) { Text("Stop") }
            }
            is AndroidExitHostLifecycle.State.Serving -> {
                Text("Sharing IPv4 Internet with ${state.offer.peerName}.")
                OutlinedButton(onClick = stop) { Text("Stop sharing") }
            }
            AndroidExitHostLifecycle.State.Stopping -> Text("Stopping Internet sharing…")
            AndroidExitHostLifecycle.State.CleanupPending -> {
                Text("Internet sharing is paused while the previous connection closes.")
                OutlinedButton(onClick = retryCleanup) { Text("Finish closing") }
            }
        }
        val approved = when (state) {
            is AndroidExitHostLifecycle.State.Connecting -> state.offer
            is AndroidExitHostLifecycle.State.Serving -> state.offer
            else -> null
        }
        if (approved != null) {
            var expanded by remember(approved.id, approved.account, approved.device) { mutableStateOf(false) }
            TextButton(
                onClick = { expanded = !expanded },
                modifier = Modifier.semantics { stateDescription = if (expanded) "Expanded" else "Collapsed" },
            ) { Text(if (expanded) "Hide approved device identity" else "Approved device identity") }
            if (expanded) {
                Text("Account ${approved.account}")
                Text("Device ${approved.device}")
            }
        }
    }
}
