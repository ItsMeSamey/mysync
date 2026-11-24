package com.smallthingz.centeral.transfer

import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp

internal data class IncomingOfferRef(val id: String, val offerId: String, val sender: TransferRecipient)

internal data class IncomingFileReview(val owner: TransferOwner, val offers: Set<IncomingOfferRef>) {
    fun includes(entry: TransferView): Boolean = entry.incomingOfferReference() in offers
}

private fun TransferView.incomingOfferReference(): IncomingOfferRef? {
    val offer = offer ?: return null
    if (!incoming || !incomingSessionOpen || phase != TransferPhase.AwaitingDestination ||
        destinationUri != null || historicalReceipt || canResolve) return null
    return IncomingOfferRef(id, offer.id, recipient)
}

internal fun TransferRuntimeSnapshot.incomingFileReview(accountId: String, accountGeneration: Long): IncomingFileReview? {
    val snapshot = transfer ?: return null
    val owner = snapshot.owner ?: return null
    if (attaching || retiring || snapshot.retiring || owner.accountId != accountId || owner.accountGeneration != accountGeneration) return null
    val byId = snapshot.entries.groupingBy { it.id }.eachCount()
    val offers = snapshot.entries.mapNotNull { if (byId[it.id] == 1) it.incomingOfferReference() else null }.toSet()
    return offers.takeIf { it.isNotEmpty() }?.let { IncomingFileReview(owner, it) }
}

/** Observe the service-owned inbox while the Devices surface can show the action. */
@Composable
internal fun rememberIncomingFileReview(runtime: FileTransferRuntime, accountId: String, accountGeneration: Long,
    active: Boolean): IncomingFileReview? {
    var review by remember(runtime, accountId, accountGeneration, active) {
        mutableStateOf(if (active) runtime.incomingReview(accountId, accountGeneration) else null)
    }
    DisposableEffect(runtime, accountId, accountGeneration, active) {
        val subscription = if (active) runtime.subscribe { review = runtime.incomingReview(accountId, accountGeneration) } else null
        onDispose { subscription?.close() }
    }
    return review
}

@Composable
internal fun ReviewIncomingFilesButton(review: IncomingFileReview, current: () -> IncomingFileReview?,
    onReview: (IncomingFileReview) -> Unit) {
    OutlinedButton(onClick = { if (current() == review) onReview(review) },
        modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp)) {
        Text(if (review.offers.size == 1) "Review incoming file" else "Review incoming files (${review.offers.size})",
            Modifier.semantics { liveRegion = LiveRegionMode.Polite })
    }
}
