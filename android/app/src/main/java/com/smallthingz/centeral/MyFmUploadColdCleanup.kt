package com.smallthingz.centeral

import android.content.ContentProviderClient
import android.content.Context
import android.net.Uri
import android.os.Looper

/** Future private native implementation must prove original durable owner
 * death/retirement and enforce exact old binding. Neither current session
 * nor a new Binder anchor is equivalent to the old owner. No default/native
 * fake implementation, and no active caller or generic route. */
internal interface MyFmUploadColdNativeOwner {
    fun authorizeObservation(original: MyFmUploadColdOriginal, endpoint: MyFmUploadEndpointIdentity)
    /** Return true only after actual native retains and durably records exact
     * cleanup receipt, including staging/durable recovery evidence. */
    fun observeRetirement(original: MyFmUploadColdOriginal, receipt: ByteArray,
        observedEndpoint: MyFmUploadEndpointIdentity?): Boolean
    fun observeAcknowledgement(original: MyFmUploadColdOriginal, receipt: ByteArray)
}

/** Dedicated cleanup-only client. Never calls status/grant/open/request or
 * constructs a replacement anchor. The current pinned MyFM endpoint can
 * report the exact old native durable record; unobserved remains debt. */
internal class MyFmUploadColdCleanup private constructor(
    private val app: Context, private val original: MyFmUploadColdOriginal,
    private val endpoint: MyFmUploadEndpointIdentity, private val client: ContentProviderClient,
    private val native: MyFmUploadColdNativeOwner,
) : AutoCloseable {
    private var closed = false

    companion object {
        fun acquire(app: Context, original: MyFmUploadColdOriginal,
            native: MyFmUploadColdNativeOwner): MyFmUploadColdCleanup {
            check(Looper.myLooper() != Looper.getMainLooper())
            val endpoint = verifiedMyFmUploadEndpoint(app) ?: error("Typed folder provider unavailable")
            native.authorizeObservation(original, endpoint)
            val client = app.contentResolver.acquireContentProviderClient(
                Uri.parse("content://$MYFM_UPLOAD_AUTHORITY")) ?: error("Typed folder provider unavailable")
            try {
                check(verifiedMyFmUploadEndpoint(app) == endpoint)
                return MyFmUploadColdCleanup(app, original, endpoint, client, native)
            } catch (failure: Throwable) {
                client.close()
                throw failure
            }
        }
    }

    @Synchronized fun observe(): MyFmUploadBrokerWire.AbandonObservation {
        check(!closed && Looper.myLooper() != Looper.getMainLooper())
        check(verifiedMyFmUploadEndpoint(app) == endpoint)
        native.authorizeObservation(original, endpoint)
        val binding = original.originalBindingForCleanup()
        val reply = client.call("cold_abandon", null,
            MyFmUploadBrokerWire.coldExtras(original.grant, original.attempt, binding))
            ?: error("Original folder cold observation unavailable")
        val observation = MyFmUploadBrokerWire.abandonObservation(reply, original.grant, original.attempt,
            original.binding, cold = true)
        if (observation is MyFmUploadBrokerWire.AbandonObservation.Retirement) {
            val raw = observation.receiptForOriginalCleanup()
            val after = verifiedMyFmUploadEndpoint(app)?.takeIf { it == endpoint }
            val durable = native.observeRetirement(original, raw, after)
            if (durable && after != null) {
                // Native actual durable exact receipt proof precedes the
                // cleanup ACK; no re-open or removal of unknown journal debt.
                check(verifiedMyFmUploadEndpoint(app) == endpoint)
                val ack = client.call("cold_ack", null,
                    MyFmUploadBrokerWire.coldAckExtras(original.grant, original.attempt, binding, raw))
                    ?: error("Original folder cold acknowledgement unavailable")
                MyFmUploadBrokerWire.acknowledge(ack)
                native.observeAcknowledgement(original, raw)
            }
        }
        return observation
    }

    @Synchronized override fun close() { if (!closed) { closed = true; client.close() } }
}
