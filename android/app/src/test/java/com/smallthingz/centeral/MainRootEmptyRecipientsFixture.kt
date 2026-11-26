package com.smallthingz.centeral

import com.smallthingz.centeral.transfer.FileTransferRuntime
import com.smallthingz.centeral.transfer.TransferOwner
import com.smallthingz.centeral.transfer.TransferRecipient
import com.smallthingz.centeral.transfer.TransferRuntimeSnapshot
import com.smallthingz.centeral.transfer.TransferSnapshot
import org.robolectric.annotation.Implementation
import org.robolectric.annotation.Implements
import org.robolectric.annotation.RealObject
import org.robolectric.shadow.api.Shadow
import java.util.concurrent.CompletableFuture

/** The shortcut screen consumes two reads: the displayed owner and its confirmed recipient list. */
@Implements(value = FileTransferRuntime::class, isInAndroidSdk = false)
internal class MainRootEmptyRecipientsFixture {
    @RealObject private lateinit var runtime: FileTransferRuntime
    private var displayed: TransferSnapshot? = null
    private var confirmedReads = 0

    fun withEmptyRecipients(accountId: String, generation: Long, exercise: () -> Unit) {
        check(displayed == null && snapshot().transfer == null)
        displayed = TransferSnapshot(TransferOwner(accountId, generation, "navigation-fixture"), emptyList(), null, false)
        try {
            exercise()
            check(confirmedReads > 0) { "The workspace never read recipients for the displayed account" }
        } finally {
            displayed = null
            confirmedReads = 0
        }
    }

    @Implementation
    fun snapshot(): TransferRuntimeSnapshot {
        val actual: TransferRuntimeSnapshot = Shadow.directlyOn(runtime, FileTransferRuntime::class.java, "snapshot")
        val projection = displayed ?: return actual
        check(actual.transfer == null && !actual.attaching && !actual.retiring && actual.error == null)
        return actual.copy(transfer = projection)
    }

    @Implementation
    fun connectedRecipients(owner: TransferOwner, observed: () -> Boolean): CompletableFuture<List<TransferRecipient>> {
        check(displayed?.owner == owner && observed())
        confirmedReads++
        return CompletableFuture.completedFuture(emptyList())
    }
}
