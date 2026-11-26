package com.smallthingz.centeral.transfer

import android.view.View
import com.smallthingz.centeral.nativeui.CenteralNativeUi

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

/** The Devices route owns this subscription only while it can present the action. */
internal fun observeIncomingFileReview(
    runtime: FileTransferRuntime, accountId: String, accountGeneration: Long,
    changed: (IncomingFileReview?) -> Unit,
): AutoCloseable {
    var last = runtime.incomingReview(accountId, accountGeneration)
    changed(last)
    return runtime.subscribe {
        val latest = runtime.incomingReview(accountId, accountGeneration)
        if (latest != last) { last = latest; changed(latest) }
    }
}

internal fun ReviewIncomingFilesButton(
    ui: CenteralNativeUi, review: IncomingFileReview, current: () -> IncomingFileReview?,
    onReview: (IncomingFileReview) -> Unit,
): View = ui.button(if (review.offers.size == 1) "Review incoming file"
        else "Review incoming files (${review.offers.size})") {
    if (current() == review) onReview(review)
}.apply { accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE }
